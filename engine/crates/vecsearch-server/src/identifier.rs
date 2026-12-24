use crate::citation::{Citation, checked, digest, stale};
use crate::python_sites::{Kind, Sites};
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
    kind: Option<Kind>,
    limit: Option<usize>,
    max_bytes: Option<usize>,
    cursor: Option<String>,
}

impl Request {
    fn validate(&self) -> Result<(), DslError> {
        if self
            .max_bytes
            .is_some_and(|n| self.limit.is_some() || !(1024..=MAX_BYTES).contains(&n))
        {
            return Err(DslError::invalid(
                "invalid byte budget",
                "use 1024 to 65536 bytes without a line limit",
            ));
        }
        if self.limit.is_some_and(|n| !(1..=MAX_LINES).contains(&n)) {
            return Err(DslError::invalid(
                "invalid page limit",
                "use 1 to 256 lines",
            ));
        }
        let mut chars = self.name.chars();
        if !chars.next().is_some_and(|c| c == '_' || is_xid_start(c)) || !chars.all(is_xid_continue)
        {
            return Err(DslError::invalid(
                "expected one identifier",
                "use a case-sensitive name such as parse_args",
            ));
        }
        Ok(())
    }

    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, DslError> {
        let usage = || {
            DslError::invalid(
                "invalid identifier arguments",
                "use identifier INDEX NAME [--kind definition|call] [--limit 1..256 | --max-bytes 1024..65536] [--cursor TOKEN]",
            )
        };
        let index = args.next().ok_or_else(usage)?;
        let name = args.next().ok_or_else(usage)?;
        let mut limit = None;
        let mut kind = None;
        let mut max_bytes = None;
        let mut cursor = None;
        while let Some(flag) = args.next() {
            let value = args.next().ok_or_else(usage)?;
            match flag.as_str() {
                "--kind" if kind.is_none() => {
                    kind = Some(serde_json::from_value(Value::String(value)).map_err(|_| usage())?)
                }
                "--limit" if limit.is_none() => limit = Some(value.parse().map_err(|_| usage())?),
                "--max-bytes" if max_bytes.is_none() => {
                    max_bytes = Some(value.parse().map_err(|_| usage())?)
                }
                "--cursor" if cursor.is_none() => cursor = Some(value),
                _ => return Err(usage()),
            }
        }
        Ok(Self {
            index,
            name,
            kind,
            limit,
            max_bytes,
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
    fn envelope(&self, identity: &str, offset: usize, more: bool, scope: Option<&Value>) -> Value {
        let next = more.then(|| page_cursor(identity, offset + self.returned));
        let mut data = json!({"occurrences":self.occurrences,"coverage":{"complete":offset==0 && !more,
            "truncated":more,"has_more":more,"next_cursor":next}});
        if let Some(scope) = scope {
            if scope["unparsed_files"] != 0 {
                data["coverage"]["complete"] = json!(false);
            }
            data["scope"] = scope.clone();
        }
        data
    }

    // Count the exact bytes added inside the files array, including separators.
    fn last_size(&self) -> usize {
        let file = self.files.last().unwrap();
        if file.lines.len() == 1 {
            serde_json::to_vec(file).unwrap().len() + usize::from(self.files.len() > 1)
        } else {
            serde_json::to_vec(file.lines.last().unwrap())
                .unwrap()
                .len()
                + 1
        }
    }

    fn pop(&mut self, count: usize) {
        let file = self.files.last_mut().unwrap();
        let (_, text) = file.lines.pop().unwrap();
        self.bytes -= text.len();
        self.returned -= 1;
        self.occurrences -= count;
        if file.lines.is_empty() {
            self.files.pop();
        }
    }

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

// First try the whole result without a cursor. If the envelope overflows,
// remove only trailing lines until the continuation and receipt fit too.
fn byte_page<'a>(
    matches: impl Iterator<Item = (&'a String, &'a String, usize, &'a str, usize)>,
    budget: usize,
    identity: &str,
    offset: usize,
    scope: Option<&Value>,
    limit: Option<usize>,
) -> Result<(Page, bool), DslError> {
    let mut page = Page::default();
    let mut sizes = Vec::new();
    let mut used = 0;
    let mut more = false;
    for (path, check, number, line, count) in matches {
        if line.len() > budget - used {
            more = true;
            break;
        }
        if !page.push(limit, path, check, number, line, count)? {
            more = true;
            break;
        }
        let size = page.last_size();
        if size > budget - used {
            page.pop(count);
            more = true;
            break;
        }
        used += size;
        sizes.push((size, count));
    }
    loop {
        if more && page.returned == 0 {
            return Err(DslError::invalid(
                "no complete matching line fits the byte budget",
                "increase --max-bytes or use unpaged search",
            ));
        }
        let mut header = page.envelope(identity, offset, more, scope);
        header["verification"] = receipt(page.files.len(), page.returned);
        header["files"] = json!([]);
        if used + header.to_string().len() + 1 <= budget {
            return Ok((page, more));
        }
        let (size, count) = sizes.pop().ok_or_else(stale)?;
        used -= size;
        page.pop(count);
        more = true;
    }
}

fn matching_lines<'a>(
    source: &'a BTreeMap<String, File>,
    checks: &'a [String],
    name: &'a str,
    sites: Option<&'a Sites<'_>>,
) -> impl Iterator<Item = (&'a String, &'a String, usize, &'a str, usize)> {
    source
        .iter()
        .zip(checks)
        .flat_map(move |((path, file), check)| {
            let counts = sites.and_then(|s| s.lines.get(path.as_str()));
            file.body.lines().enumerate().filter_map(move |(i, line)| {
                let count = if sites.is_some() {
                    *counts?.get(&(i + 1))?
                } else {
                    line.split(|c| !is_xid_continue(c))
                        .filter(|word| *word == name)
                        .count()
                };
                (count > 0).then_some((path, check, i + 1, line, count))
            })
        })
}

fn line_page<'a>(
    matches: impl Iterator<Item = (&'a String, &'a String, usize, &'a str, usize)>,
    limit: Option<usize>,
) -> Result<(Page, bool), DslError> {
    let mut page = Page::default();
    for (path, check, number, line, count) in matches {
        if !page.push(limit, path, check, number, line, count)? {
            return Ok((page, true));
        }
    }
    Ok((page, false))
}

pub fn search(engine: &Engine, request: Request, cancel: Cancel) -> Result<Value, DslError> {
    request.validate()?;
    let Request {
        index,
        name,
        kind,
        limit,
        max_bytes,
        cursor,
    } = request;
    let source = snapshot(engine, &index, &cancel)?;
    let sites = kind
        .map(|k| {
            Sites::collect(
                k,
                &name,
                source.iter().map(|(p, f)| (p.as_str(), f.body.as_str())),
            )
        })
        .transpose()?;
    let scope = sites.as_ref().map(|s| {
        json!({"language":"python","kind":kind,"files":s.lines.len(),
            "excluded_files":source.len()-s.lines.len()-s.unparsed,"unparsed_files":s.unparsed})
    });
    let max_bytes = max_bytes.or(kind.map(|_| MAX_BYTES));
    let limit = limit.or_else(|| (cursor.is_some() && max_bytes.is_none()).then_some(MAX_LINES));
    let checks: Vec<_> = source
        .iter()
        .map(|(path, file)| file.check(&index, path))
        .collect();
    let identity = match kind {
        Some(k) => digest(&json!([name, k, checks]).to_string()),
        None => digest(&json!([name, checks]).to_string()),
    };
    let offset = resume(cursor.as_deref(), &identity)?;
    let matches = matching_lines(&source, &checks, &name, sites.as_ref()).skip(offset);
    let (page, more) = if let Some(budget) = max_bytes {
        byte_page(matches, budget, &identity, offset, scope.as_ref(), limit)?
    } else {
        line_page(matches, limit)?
    };
    if page.returned == 0 && more {
        return Err(DslError::invalid(
            "matching line exceeds 65536 bytes",
            "use unpaged identifier search",
        ));
    }
    if offset > 0 && page.returned == 0 {
        return Err(stale());
    }
    let mut response = page.envelope(&identity, offset, more, scope.as_ref());
    if limit.is_some() || max_bytes.is_some() {
        // Verify the actual page against the same snapshot, before delivery.
        response["verification"] = check_lines(&index, source, &page.files)?;
    }
    response["files"] = json!(page.files);
    if max_bytes.is_some_and(|budget| response.to_string().len() + 1 > budget) {
        return Err(DslError::Storage {
            reason: "identifier response exceeded byte budget".into(),
        });
    }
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
    Ok(receipt(excerpts.len(), lines))
}

fn receipt(files: usize, lines: usize) -> Value {
    json!({"verified_files":files,"verified_lines":lines})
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
