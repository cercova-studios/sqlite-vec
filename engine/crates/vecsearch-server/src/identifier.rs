use crate::evidence::{Citation, checked, digest, stale};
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

pub fn search(engine: &Engine, index: &str, name: &str, cancel: Cancel) -> Result<Value, DslError> {
    let mut chars = name.chars();
    if !chars.next().is_some_and(|c| c == '_' || is_xid_start(c)) || !chars.all(is_xid_continue) {
        return Err(DslError::invalid(
            "expected one identifier",
            "use a case-sensitive name such as parse_args",
        ));
    }
    let mut files = Vec::new();
    let mut occurrences = 0;
    let mut remaining = 65536usize;
    for (path, file) in snapshot(engine, index, &cancel)? {
        let mut lines = Vec::new();
        for (i, line) in file.body.lines().enumerate() {
            let count = line
                .split(|c| !is_xid_continue(c))
                .filter(|word| *word == name)
                .count();
            if count > 0 {
                remaining = remaining.checked_sub(1).ok_or_else(|| {
                    DslError::invalid("more than 65536 matching lines", "index a smaller folder")
                })?;
                occurrences += count;
                lines.push((i + 1, line));
            }
        }
        if !lines.is_empty() {
            let citation = FileCitation {
                check: file.check(index, &path),
                path,
            };
            files.push(json!({"citation":citation,"lines":lines}));
        }
    }
    Ok(
        json!({"files":files,"occurrences":occurrences,"coverage":{"complete":true,"truncated":false}}),
    )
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
