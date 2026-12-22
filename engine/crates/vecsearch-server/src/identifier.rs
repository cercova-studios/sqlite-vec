use crate::citation::{Citation, checked, digest, stale};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use unicode_ident::{is_xid_continue, is_xid_start};
use vecsearch_core::Engine;
use vecsearch_dsl::{DslError, Hit};

type Cancel = Option<Arc<AtomicBool>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileCitation {
    path: String,
    check: String,
}

struct File {
    revision: String,
    sha256: String,
    body: String,
}

impl File {
    fn check(&self, index: &str, path: &str) -> String {
        digest(&json!([index, path, self.revision, self.sha256]).to_string())
    }

    fn assemble(parts: Vec<(Citation, String)>) -> Result<Self, DslError> {
        let first = &parts[0].0;
        let mut file = Self {
            revision: first.revision.clone(),
            sha256: first.file_sha256.clone(),
            body: String::new(),
        };
        let mut line = 1;
        for (span, text) in parts {
            if span.revision != file.revision
                || span.file_sha256 != file.sha256
                || span.byte_start != file.body.len()
                || span.line_start != line
                || span.id != format!("{}:{}", span.path, span.byte_start)
                || span.byte_end > 1024 * 1024
            {
                return Err(stale());
            }
            line = span.line_end + usize::from(text.ends_with('\n'));
            file.body.push_str(&text);
        }
        if digest(&file.body) != file.sha256 {
            return Err(stale());
        }
        Ok(file)
    }
}

// A span can split an identifier or its neighboring character. Reassemble
// before tokenizing, and reject gaps instead of reporting partial results.
fn snapshot(
    engine: &Engine,
    index: &str,
    cancel: &Cancel,
) -> Result<BTreeMap<String, File>, DslError> {
    let mut groups = BTreeMap::<String, Vec<(Citation, String)>>::new();
    let mut bytes = 0;
    let mut count = 0;
    let mut revision = None;
    engine.visit_sources(index, |id, raw| {
        if cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return Err(DslError::Cancelled);
        }
        let hit = Hit {
            index: index.into(),
            id,
            score: None,
            source: Some(serde_json::from_str(&raw).map_err(|_| stale())?),
        };
        let (span, text) = checked(&hit)?;
        bytes += text.len();
        count += 1;
        if bytes > 16 * 1024 * 1024
            || count > 8192
            || span.path.len() > 4096
            || revision.get_or_insert_with(|| span.revision.clone()) != &span.revision
        {
            return Err(stale());
        }
        groups
            .entry(span.path.clone())
            .or_default()
            .push((span, text.into()));
        Ok(())
    })?;
    if groups.is_empty() {
        return Err(DslError::invalid(
            "empty code index",
            "import a folder with ingest-code",
        ));
    }
    groups
        .into_iter()
        .map(|(path, mut parts)| {
            parts.sort_unstable_by_key(|(span, _)| span.byte_start);
            Ok((path, File::assemble(parts)?))
        })
        .collect()
}

const MAX_LINES: usize = 256;
const MAX_BYTES: usize = 65536;
const MAX_FILES: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    index: String,
    name: String,
    limit: Option<usize>,
    cursor: Option<String>,
}

impl Request {
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, DslError> {
        let usage = || {
            DslError::invalid(
                "invalid identifier arguments",
                "use identifier INDEX NAME [--limit 1..256] [--cursor TOKEN]",
            )
        };
        let index = args.next().ok_or_else(usage)?;
        let name = args.next().ok_or_else(usage)?;
        let mut limit = None;
        let mut cursor = None;
        while let Some(flag) = args.next() {
            let value = args.next().ok_or_else(usage)?;
            match flag.as_str() {
                "--limit" if limit.is_none() => limit = Some(value.parse().map_err(|_| usage())?),
                "--cursor" if cursor.is_none() => cursor = Some(value),
                _ => return Err(usage()),
            }
        }
        Ok(Self {
            index,
            name,
            limit,
            cursor,
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Excerpt {
    citation: FileCitation,
    lines: Vec<(usize, String)>,
}

fn page_cursor(snapshot: &str, offset: usize) -> String {
    format!("{offset}.{}", digest(&format!("{snapshot}:{offset}")))
}

fn resume(cursor: Option<&str>, snapshot: &str) -> Result<usize, DslError> {
    let Some(token) = cursor else { return Ok(0) };
    let offset = token
        .split_once('.')
        .and_then(|(n, _)| n.parse().ok())
        .ok_or_else(stale)?;
    if offset == 0 || token != page_cursor(snapshot, offset) {
        return Err(stale());
    }
    Ok(offset)
}

#[derive(Default)]
struct Page {
    files: Vec<Excerpt>,
    occurrences: usize,
    returned: usize,
    bytes: usize,
}

impl Page {
    fn push(
        &mut self,
        limit: Option<usize>,
        path: &str,
        check: &str,
        number: usize,
        line: &str,
        count: usize,
    ) -> Result<bool, DslError> {
        let new_file = self.files.last().is_none_or(|f| f.citation.path != path);
        if let Some(max) = limit {
            if self.returned == max
                || self.bytes + line.len() > MAX_BYTES
                || (new_file && self.files.len() == MAX_FILES)
            {
                return Ok(false);
            }
        } else if self.returned == 65536 {
            return Err(DslError::invalid(
                "more than 65536 matching lines",
                "use --limit to page results",
            ));
        }
        if new_file {
            self.files.push(Excerpt {
                citation: FileCitation {
                    path: path.into(),
                    check: check.into(),
                },
                lines: Vec::new(),
            });
        }
        self.files
            .last_mut()
            .unwrap()
            .lines
            .push((number, line.into()));
        self.bytes += line.len();
        self.occurrences += count;
        self.returned += 1;
        Ok(true)
    }
}

pub fn search(engine: &Engine, request: Request, cancel: Cancel) -> Result<Value, DslError> {
    let Request {
        index,
        name,
        limit,
        cursor,
    } = request;
    if limit.is_some_and(|n| !(1..=MAX_LINES).contains(&n)) {
        return Err(DslError::invalid(
            "invalid page limit",
            "use 1 to 256 lines",
        ));
    }
    let mut chars = name.chars();
    if !chars.next().is_some_and(|c| c == '_' || is_xid_start(c)) || !chars.all(is_xid_continue) {
        return Err(DslError::invalid(
            "expected one identifier",
            "use a case-sensitive name such as parse_args",
        ));
    }
    let source = snapshot(engine, &index, &cancel)?;
    let limit = limit.or_else(|| cursor.as_ref().map(|_| MAX_LINES));
    let checks: Vec<_> = source
        .iter()
        .map(|(path, file)| file.check(&index, path))
        .collect();
    let identity = digest(&json!([name, checks]).to_string());
    let offset = resume(cursor.as_deref(), &identity)?;
    let matches = source
        .iter()
        .zip(&checks)
        .flat_map(|((path, file), check)| {
            let name = &name;
            file.body.lines().enumerate().filter_map(move |(i, line)| {
                let count = line
                    .split(|c| !is_xid_continue(c))
                    .filter(|word| *word == name)
                    .count();
                (count > 0).then_some((path, check, i + 1, line, count))
            })
        });
    let mut page = Page::default();
    let mut more = false;
    for (path, check, number, line, count) in matches.skip(offset) {
        if !page.push(limit, path, check, number, line, count)? {
            more = true;
            break;
        }
    }
    let Page {
        files,
        occurrences,
        returned,
        ..
    } = page;
    if returned == 0 && more {
        return Err(DslError::invalid(
            "matching line exceeds 65536 bytes",
            "use unpaged identifier search",
        ));
    }
    if offset > 0 && returned == 0 {
        return Err(stale());
    }
    let next = more.then(|| page_cursor(&identity, offset + returned));
    let mut response = json!({"occurrences":occurrences,"coverage":{"complete":offset==0 && !more,
        "truncated":more,"has_more":more,"next_cursor":next}});
    if limit.is_some() {
        // Verify the actual page against the same snapshot, before delivery.
        response["verification"] = check_lines(&index, source, &files)?;
    }
    response["files"] = json!(files);
    Ok(response)
}

pub fn verify(
    engine: &Engine,
    index: &str,
    excerpts: Vec<Excerpt>,
    cancel: Cancel,
) -> Result<Value, DslError> {
    let lines: usize = excerpts.iter().map(|e| e.lines.len()).sum();
    let bytes: usize = excerpts
        .iter()
        .flat_map(|e| &e.lines)
        .map(|(_, s)| s.len())
        .sum();
    if !(1..=MAX_FILES).contains(&excerpts.len())
        || lines > MAX_LINES
        || bytes > MAX_BYTES
        || excerpts.iter().any(|e| e.lines.is_empty())
    {
        return Err(DslError::invalid(
            "invalid verification batch",
            "pass one bounded identifier page with at least one line",
        ));
    }
    check_lines(index, snapshot(engine, index, &cancel)?, &excerpts)
}

fn check_lines(
    index: &str,
    mut files: BTreeMap<String, File>,
    excerpts: &[Excerpt],
) -> Result<Value, DslError> {
    let mut lines = 0;
    for excerpt in excerpts {
        let FileCitation { path, check } = &excerpt.citation;
        let file = files.remove(path).ok_or_else(stale)?;
        if file.check(index, path) != *check {
            return Err(stale());
        }
        let mut actual = file.body.lines().enumerate();
        for (number, text) in &excerpt.lines {
            if actual.find(|(i, _)| i + 1 == *number).map(|(_, s)| s) != Some(text.as_str()) {
                return Err(stale());
            }
            lines += 1;
        }
    }
    Ok(json!({"verified_files":excerpts.len(),"verified_lines":lines}))
}

pub fn fetch(
    engine: &Engine,
    index: &str,
    citations: Vec<FileCitation>,
    cancel: Cancel,
) -> Result<Value, DslError> {
    let mut seen = HashSet::new();
    if !(1..=64).contains(&citations.len()) || citations.iter().any(|c| !seen.insert(&c.path)) {
        return Err(DslError::invalid(
            "expected 1 to 64 unique file citations",
            "pass citations from identifier",
        ));
    }
    let mut files = snapshot(engine, index, &cancel)?;
    let mut rows = Vec::new();
    for citation in citations {
        let file = files.remove(&citation.path).ok_or_else(stale)?;
        if file.check(index, &citation.path) != citation.check {
            return Err(stale());
        }
        rows.push(json!({"citation":citation,"body":file.body,"revision":file.revision,"file_sha256":file.sha256}));
    }
    Ok(json!({"rows":rows,"coverage":{"complete":true}}))
}
