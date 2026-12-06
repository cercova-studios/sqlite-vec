use super::{Adapter, Corpus, OUTPUT_BYTES, Rejected, Result, reject};
use rusqlite::named_params;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct DigestCache {
    digests: HashMap<(String, i64), String>,
    pub(super) bytes_hashed: usize,
}

impl DigestCache {
    fn digest(&mut self, table: &str, file_id: i64, content: &[u8]) -> String {
        if let Some(existing) = self.digests.get(&(table.to_owned(), file_id)) {
            return existing.clone();
        }
        self.bytes_hashed += content.len();
        let hash = format!("{:x}", Sha256::digest(content));
        self.digests.insert((table.to_owned(), file_id), hash.clone());
        hash
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceFiles {
    pub repository: String,
    pub files: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceSpan {
    corpus: String,
    pub(super) id: i64,
    pub(super) repository: String,
    pub(super) revision: String,
    pub(super) path: String,
    pub(super) file_sha256: String,
    pub(super) byte_start: usize,
    pub(super) byte_end: usize,
    line_start: usize,
    line_end: usize,
}

pub(super) fn stale_span() -> Rejected {
    reject(
        "stale_span",
        "source span is unavailable or changed; search again",
    )
}

impl Adapter {
    // The locator and returned bytes come from the operation's same SQLite snapshot.
    pub(super) fn read_span<T>(
        &self,
        corpus: &str,
        c: &Corpus,
        files: &SourceFiles,
        id: i64,
        read: impl FnOnce(SourceSpan, &str) -> Result<T>,
    ) -> Result<T> {
        self.read_span_cached(corpus, c, files, id, None, read)
    }

    pub(super) fn read_span_cached<T>(
        &self,
        corpus: &str,
        c: &Corpus,
        files: &SourceFiles,
        id: i64,
        cache: Option<&mut DigestCache>,
        read: impl FnOnce(SourceSpan, &str) -> Result<T>,
    ) -> Result<T> {
        self.read_span_with_source(corpus, c, files, id, cache, |span, body, _| {
            read(span, body)
        })
    }

    pub(super) fn read_span_with_source<T>(
        &self,
        corpus: &str,
        c: &Corpus,
        files: &SourceFiles,
        id: i64,
        mut cache: Option<&mut DigestCache>,
        read: impl FnOnce(SourceSpan, &str, &[u8]) -> Result<T>,
    ) -> Result<T> {
        let mut stmt = self.db.prepare_cached(&format!(
            "select f.id, f.path, f.revision, f.content, d.byte_start, d.byte_end, d.body
             from \"{}\" d join \"{}\" f on f.id=d.file_id
             where d.id=:id and d.id in ({})",
            c.documents,
            files.files,
            c.eligible()
        ))?;
        let mut rows =
            stmt.query(named_params! {":id":id, ":tenant":c.tenant, ":as_of":c.as_of})?;
        let row = rows.next()?.ok_or_else(stale_span)?;
        let file_id: i64 = row.get(0)?;
        let path: String = row.get(1)?;
        let revision: String = row.get(2)?;
        if path.len() > 4096
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
            || path.contains('\0')
            || revision.trim().is_empty()
            || revision.len() > 512
        {
            return Err(reject(
                "schema_error",
                "expected a repository-relative path and revision",
            ));
        }
        let content = row
            .get_ref(3)?
            .as_blob()
            .map_err(|_| reject("schema_error", "source content must be a BLOB"))?;
        let start = usize::try_from(row.get::<_, i64>(4)?).map_err(|_| stale_span())?;
        let end = usize::try_from(row.get::<_, i64>(5)?).map_err(|_| stale_span())?;
        let bytes = content
            .get(start..end)
            .filter(|s| !s.is_empty())
            .ok_or_else(stale_span)?;
        let body = row
            .get_ref(6)?
            .as_str()
            .map_err(|_| reject("schema_error", "document body must be UTF-8 text"))?;
        if bytes != body.as_bytes() {
            return Err(stale_span());
        }
        let file_sha256 = match cache.as_deref_mut() {
            Some(c) => c.digest(&files.files, file_id, content),
            None => format!("{:x}", Sha256::digest(content)),
        };
        let newlines = |s: &[u8]| s.iter().filter(|&&b| b == b'\n').count();
        let line_start = 1 + newlines(&content[..start]);
        let span = SourceSpan {
            corpus: corpus.to_owned(),
            id,
            repository: files.repository.clone(),
            revision,
            path,
            file_sha256,
            byte_start: start,
            byte_end: end,
            line_start,
            line_end: line_start + newlines(&bytes[..bytes.len() - 1]),
        };
        let result = read(span, body, content)?;
        if rows.next()?.is_some() {
            return Err(reject(
                "schema_error",
                "source span maps to multiple files or documents",
            ));
        }
        Ok(result)
    }

    pub(super) fn fetch_spans(
        &self,
        corpus: &str,
        c: &Corpus,
        files: &SourceFiles,
        args: &Map<String, Value>,
    ) -> Result<Value> {
        let spans = args
            .get("spans")
            .and_then(Value::as_array)
            .filter(|a| args.len() == 1 && (1..=64).contains(&a.len()))
            .ok_or_else(|| {
                reject(
                    "invalid_input",
                    "fetch requires 1 to 64 search or traversal spans for this corpus",
                )
            })?;
        let mut rows = Vec::with_capacity(spans.len());
        let mut ids = HashSet::new();
        let mut body_bytes = 0;
        for value in spans {
            let expected: SourceSpan = serde_json::from_value(value.clone())
                .map_err(|e| reject("invalid_input", format!("invalid source span: {e}")))?;
            if !ids.insert(expected.id) {
                return Err(reject("invalid_input", "span IDs must be unique"));
            }
            let row = self.read_span(corpus, c, files, expected.id, |span, body| {
                if expected != span {
                    return Err(stale_span());
                }
                body_bytes += body.len();
                if body_bytes > OUTPUT_BYTES {
                    return Err(reject(
                        "output_limit",
                        "source spans exceed the output limit; request fewer spans",
                    ));
                }
                Ok(json!({"id":span.id, "span":span, "body":body}))
            })?;
            rows.push(row);
        }
        Ok(
            json!({"returned":rows.len(), "rows":rows, "requested":spans.len(), "truncated":false, "complete":true}),
        )
    }
}
