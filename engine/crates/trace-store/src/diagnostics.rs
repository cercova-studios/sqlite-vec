//! Read-only, source-pinned diagnostics. A repeat is an observation, never a retry claim.
use crate::{Error, Harness, Result, encoding::hash, parse_json};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

mod journal;
mod target;
#[cfg(test)]
mod tests;

/// Optional second boundary line. This declares a target without reading that file.
pub fn target_marker(id: &str, path: &str) -> Result<Value> {
    let key=target::marker_key(path).filter(|_|!id.is_empty()).ok_or_else(||Error::invalid(
        "Use an absolute file path of at most 4096 bytes without empty or parent components"
    ))?;
    Ok(serde_json::json!({"trace_target_v1":[hash(id.as_bytes()),key]}))
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetSource {
    Declared,
    ParsedRead,
    ParsedPath,
    LiteralRead,
    ScriptOperand,
    PytestSelector,
    GitRemote,
    GithubQuery,
    ClaudeFile,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Citation {
    pub line: usize,
    pub offset: usize,
    pub size: usize,
    pub digest: String,
    /// Zero-based Claude content block, absent for a Codex command record.
    pub block: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub harness: &'static str,
    pub journal_sha256: String,
    pub journal_bytes: usize,
    pub reads: Vec<Read>,
    pub failures: Vec<Failure>,
}

#[derive(Debug, Serialize)]
pub struct Read {
    pub target_source: TargetSource,
    pub request: Citation,
    pub result: Citation,
    pub comparison: Comparison,
    pub prior: Option<Citation>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    FirstObserved,
    Repeated,
    Changed,
    DifferentRequest,
}

#[derive(Debug, Serialize)]
pub struct Failure {
    pub target_source: Option<TargetSource>,
    /// Set only when the failing command supplied an explicit target marker.
    pub declared_target: bool,
    pub request: Citation,
    pub result: Citation,
    pub next_request: Option<Citation>,
    pub completed_between: usize,
    /// Result citations join to the read comparisons in this same report.
    pub related_reads: Vec<Citation>,
    pub status: Status,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    NoObservedRepeat,
    AmbiguousRepeat,
    ConflictingTarget,
    MissingTarget,
    QueryOnly,
    NoVerifiedRead,
    EvidenceObserved,
}

impl Failure {
    fn evidence_status(&self) -> Status {
        match self.target_source {
            None => Status::MissingTarget,
            Some(TargetSource::GitRemote | TargetSource::GithubQuery) => Status::QueryOnly,
            Some(_) if self.related_reads.is_empty() => Status::NoVerifiedRead,
            Some(_) => Status::EvidenceObserved,
        }
    }
}

struct Call {
    claude_read: bool,
    target_source: Option<TargetSource>,
    request: Citation,
    signature: String,
    target: Option<String>,
    start: i64,
    end: i64,
    result: Option<Citation>,
    failed: bool,
    output: Option<String>,
}

#[derive(Default)]
struct Journal {
    calls: Vec<Call>,
    // One-based source lines. Missing parent breaks the chain.
    parents: Vec<usize>,
}

impl Journal {
    fn before(&self, earlier: usize, mut later: usize) -> bool {
        if self.parents.is_empty() {
            return earlier < later;
        }
        while later > earlier {
            later = self.parents[later - 1];
        }
        later == earlier
    }

    fn finished_before(&self, a: &Call, b: &Call) -> bool {
        a.end < b.start
            && a.result
                .as_ref()
                .is_some_and(|end| self.before(end.line, b.request.line))
    }

    fn comparison(&self, current: &Call, visible: &[&Call]) -> Read {
        let prior = visible
            .iter()
            .copied()
            .filter(|p| p.target == current.target && self.finished_before(p, current))
            // A return to an earlier value is repeated evidence, even after a change.
            .max_by_key(|p| {
                (
                    p.output == current.output,
                    p.signature == current.signature,
                    p.end,
                    p.request.line,
                )
            });
        let comparison = match prior {
            None => Comparison::FirstObserved,
            Some(p) if p.output == current.output => Comparison::Repeated,
            Some(p) if p.signature != current.signature => Comparison::DifferentRequest,
            Some(_) => Comparison::Changed,
        };
        Read {
            target_source: current.target_source.expect("reads require a target"),
            request: current.request.clone(),
            result: current.result.clone().unwrap(),
            comparison,
            prior: prior.and_then(|p| p.result.clone()),
        }
    }

    fn interval(&self, f: &Call, later: &[&Call]) -> Failure {
        let mut finding = Failure {
            declared_target: f.target_source == Some(TargetSource::Declared),
            target_source: f.target_source,
            request: f.request.clone(),
            result: f.result.clone().unwrap(),
            next_request: None,
            completed_between: 0,
            related_reads: vec![],
            status: Status::NoObservedRepeat,
        };
        let mut candidates = later.iter().copied().filter(|x| self.finished_before(f, x));
        let Some(next) = candidates.next() else {
            return finding;
        };
        if candidates
            .any(|x| x.start == next.start || !self.before(next.request.line, x.request.line))
        {
            finding.status = Status::AmbiguousRepeat;
            return finding;
        }
        if f.target.is_some() && next.target.is_some() && f.target != next.target {
            finding.status = Status::ConflictingTarget;
            return finding;
        }
        finding.next_request = Some(next.request.clone());
        for x in &self.calls {
            if x.start < next.start && self.finished_before(f, x) && self.finished_before(x, next) {
                finding.completed_between += 1;
                if x.output.is_some() && x.target == f.target {
                    finding.related_reads.push(x.result.clone().unwrap());
                }
            }
        }
        finding.status = finding.evidence_status();
        finding
    }

    fn report(&self, mut out: Report) -> Report {
        let mut groups: HashMap<&str, Vec<&Call>> = HashMap::new();
        let mut reads = Vec::new();
        for x in &self.calls {
            groups.entry(&x.signature).or_default().push(x);
            if x.output.is_some() {
                out.reads.push(self.comparison(x, &reads));
                reads.push(x);
            }
        }
        for group in groups.values_mut() {
            group.sort_by_key(|x| x.start);
        }
        for f in self.calls.iter().filter(|x| x.failed) {
            out.failures
                .push(self.interval(f, &groups[f.signature.as_str()]));
        }
        out
    }
}

/// Inspect one complete, immutable JSONL prefix. Supply the SHA-256 of its exact bytes.
/// The caller retains the journal. No raw paths, commands or outputs enter the report.
pub fn inspect(harness: Harness, bytes: &[u8], expected: &str) -> Result<Report> {
    if bytes.len() > 64 * 1024 * 1024 || !bytes.ends_with(b"\n") {
        return Err(Error::invalid(
            "Use a complete journal prefix of at most 64 MiB",
        ));
    }
    if hash(bytes) != expected {
        return Err(Error::new("stale_snapshot", "Journal prefix changed"));
    }
    let journal = journal::decode(harness, bytes)?;
    Ok(journal.report(Report {
        harness: harness.name(),
        journal_sha256: expected.into(),
        journal_bytes: bytes.len(),
        reads: vec![],
        failures: vec![],
    }))
}
