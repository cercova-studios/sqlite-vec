use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vecsearch_dsl::{DslError, Hit};

pub fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Citation {
    pub index: String,
    pub id: String,
    pub revision: String,
    pub path: String,
    pub file_sha256: String,
    pub span_sha256: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub line_start: usize,
    pub line_end: usize,
}

pub(crate) fn stale() -> DslError {
    DslError::Conflict {
        reason: "stale or invalid code citation".into(),
        hint: "search the current index again".into(),
    }
}

/// Shared by graph records and code citations. Offsets are in UTF-8 bytes.
pub(crate) fn valid_span(body: &str, start: usize, end: usize, sha256: &str) -> bool {
    !body.is_empty()
        && body.len() <= 4096
        && end.checked_sub(start) == Some(body.len())
        && sha256 == digest(body)
}

impl Citation {
    pub(crate) fn check(&self) -> String {
        digest(&serde_json::to_string(self).expect("serialize citation"))
    }
}

// Ordinary documents may use the same field names. Only a citation that names
// this exact hit marks it as code, and then every other check must pass.
pub(crate) fn is_code(hit: &Hit) -> bool {
    hit.source.as_ref().is_some_and(|doc| {
        doc["code_id"] == hit.id
            && serde_json::from_value::<Citation>(doc["code_span"].clone())
                .is_ok_and(|span| span.index == hit.index && span.id == hit.id)
    })
}

pub(crate) fn checked(hit: &Hit) -> Result<(Citation, &str), DslError> {
    let doc = hit.source.as_ref().ok_or_else(stale)?;
    let span: Citation = serde_json::from_value(doc["code_span"].clone()).map_err(|_| stale())?;
    let body = doc["body"].as_str().ok_or_else(stale)?;
    if hit.index != span.index
        || hit.id != span.id
        || doc["code_id"] != hit.id
        || doc["path"] != span.path
        || !valid_span(body, span.byte_start, span.byte_end, &span.span_sha256)
        || span.line_start == 0
        || span.line_end.checked_sub(span.line_start) != Some(body.lines().count() - 1)
    {
        return Err(stale());
    }
    Ok((span, body))
}
