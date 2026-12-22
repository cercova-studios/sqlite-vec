//! Lossless projection of checked citations. Only adjacent observations
//! from the same source record share coordinates and a digest.
use super::{Result, invalid};
use crate::window::{KINDS, index};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

type Citation = (i64, String, i64, i64, i64, String);

/// One run of checked event IDs. Commit to the expanded, named findings.
#[derive(Default)]
pub(super) struct Index {
    run: Option<i64>,
    anchor: i64,
    digest: Sha256,
    bytes: Vec<u8>,
}

pub(super) fn unsigned(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn relative(out: &mut Vec<u8>, delta: i64) {
    unsigned(out, ((delta << 1) ^ (delta >> 63)) as u64);
}

impl Index {
    pub(super) fn append(
        &mut self,
        run: i64,
        id: i64,
        harness: &str,
        journal: &str,
        ids: &[i64],
        named: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        if self.run != Some(run) {
            *self = Self {
                run: Some(run),
                ..Self::default()
            };
            append_digest(&mut self.bytes, journal)?;
            self.bytes.resize(64, 0);
        }
        if id <= self.anchor
            || ids.len() > 4
            || !ids.contains(&id)
            || ids.iter().any(|id| !(1..=200_000).contains(id))
        {
            return Err(invalid());
        }
        let tag = ((id - self.anchor) << 2) | (ids.len() - 1) as i64;
        unsigned(&mut self.bytes, tag as u64);
        for event in ids {
            if *event != id {
                relative(&mut self.bytes, event - id);
            }
        }
        self.anchor = id;
        self.digest.update(named.to_string());
        self.bytes[32..64].copy_from_slice(&self.digest.clone().finalize());
        let source = index(&["codex", "claude-code"], harness)?;
        Ok(serde_json::json!({"i1":[run,source,URL_SAFE_NO_PAD.encode(&self.bytes)]}))
    }
}

pub(super) fn append_digest(bytes: &mut Vec<u8>, digest: &str) -> Result<()> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid());
    }
    for i in (0..64).step_by(2) {
        bytes.push(u8::from_str_radix(&digest[i..i + 2], 16).map_err(|_| invalid())?);
    }
    Ok(())
}

pub(super) fn records(
    journal: Option<&str>,
    citations: &[Citation],
) -> Result<(Vec<Vec<i64>>, String)> {
    let mut digests = Vec::new();
    if let Some(journal) = journal {
        append_digest(&mut digests, journal)?;
    }
    let mut records = Vec::new();
    for group in citations.chunk_by(|a, b| a.2 == b.2) {
        let (_, _, line, offset, size, hash) = &group[0];
        append_digest(&mut digests, hash)?;
        let mut record = vec![*line, *offset, *size];
        for (id, kind, ..) in group {
            record.extend([*id, index(KINDS, kind)? as i64]);
        }
        records.push(record);
    }
    Ok((records, URL_SAFE_NO_PAD.encode(digests)))
}
