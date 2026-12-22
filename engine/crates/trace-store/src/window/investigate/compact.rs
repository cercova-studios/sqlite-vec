//! Lossless projection of checked citations. Only adjacent observations
//! from the same source record share coordinates and a digest.
use super::{Result, invalid};
use crate::window::{KINDS, index};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

type Citation = (i64, String, i64, i64, i64, String);

fn append_digest(bytes: &mut Vec<u8>, digest: &str) -> Result<()> {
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
