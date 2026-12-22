//! v1 hashes the ASCII representation of a sorted (tool, arguments) tuple.
//! Keep number lexemes until hashing. In particular a decimal is not an f64.
use crate::store::{Error, Result};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, MapAccess, Visitor},
};
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt::{self, Write},
};

type Fields<'a> = BTreeMap<String, &'a RawValue>;
pub(crate) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
struct Object<'a>(Fields<'a>);
impl<'a> Deserialize<'a> for Object<'a> {
    fn deserialize<D: Deserializer<'a>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Unique;
        impl<'a> Visitor<'a> for Unique {
            type Value = Object<'a>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON object with unique keys")
            }
            fn visit_map<M: MapAccess<'a>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut fields = BTreeMap::new();
                while let Some((k, v)) = map.next_entry()? {
                    if fields.insert(k, v).is_some() {
                        return Err(M::Error::custom("duplicate JSON key"));
                    }
                }
                Ok(Object(fields))
            }
        }
        d.deserialize_map(Unique)
    }
}

fn invalid() -> Error {
    Error::invalid("expected valid UTF-8 JSON with unique keys")
}
fn string(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote || c == '\\' => {
                out.push('\\');
                out.push(c);
            }
            ' '..='~' => out.push(c),
            _ => {
                let n = c as u32;
                if n <= 255 {
                    write!(out, "\\x{n:02x}").unwrap()
                } else if n <= 65535 {
                    write!(out, "\\u{n:04x}").unwrap()
                } else {
                    write!(out, "\\U{n:08x}").unwrap()
                }
            }
        }
    }
    out.push(quote);
    out
}

// Decimal's scientific notation starts below 1e-6 or for a positive exponent.
// Trailing zeroes record precision and participate in retry identity.
fn number(raw: &str) -> Result<String> {
    if !raw.contains(['.', 'E', 'e']) {
        if raw.trim_start_matches('-').len() > 4300 {
            return Err(invalid());
        }
        return Ok(if raw == "-0" { "0" } else { raw }.into());
    }
    let sign = if raw.starts_with('-') { "-" } else { "" };
    let raw = raw.trim_start_matches('-');
    let (mantissa, exp) = raw.split_once(['e', 'E']).unwrap_or((raw, "0"));
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{frac}");
    let digits = digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let e = exp
        .parse::<i64>()
        .map_err(|_| invalid())?
        .checked_sub(frac.len() as i64)
        .ok_or_else(invalid)?;
    let point = (digits.len() as i64).checked_add(e).ok_or_else(invalid)?;
    if point > 1_000_000_000_000_000_000 || e < -1_999_999_999_999_999_997 {
        return Err(invalid());
    }
    let value = if e > 0 || point < -5 {
        let mut coeff = digits.to_owned();
        if digits.len() > 1 {
            coeff.insert(1, '.')
        }
        format!("{coeff}E{:+}", point - 1)
    } else if e == 0 {
        digits.into()
    } else if point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let mut s = digits.to_owned();
        s.insert(point as usize, '.');
        s
    };
    Ok(format!("Decimal('{sign}{value}')"))
}

fn repr(raw: &str, depth: usize) -> Result<String> {
    if depth > 128 {
        return Err(invalid());
    }
    match raw.as_bytes()[0] {
        b'{' => {
            let Object(fields) = serde_json::from_str(raw).map_err(|_| invalid())?;
            let mut parts = Vec::with_capacity(fields.len());
            for (k, v) in fields {
                parts.push(format!("{}: {}", string(&k), repr(v.get(), depth + 1)?));
            }
            Ok(format!("{{{}}}", parts.join(", ")))
        }
        b'[' => {
            let items: Vec<&RawValue> = serde_json::from_str(raw).map_err(|_| invalid())?;
            let parts = items
                .into_iter()
                .map(|v| repr(v.get(), depth + 1))
                .collect::<Result<Vec<_>>>()?;
            Ok(format!("[{}]", parts.join(", ")))
        }
        b'"' => Ok(string(
            &serde_json::from_str::<String>(raw).map_err(|_| invalid())?,
        )),
        b'n' => Ok("None".into()),
        b'f' => Ok("False".into()),
        b't' => Ok("True".into()),
        _ => number(raw),
    }
}

pub fn event(line: &[u8], scope: &str) -> Result<Option<(Value, Option<String>)>> {
    let Object(fields) = serde_json::from_slice(line).map_err(|_| invalid())?;
    let mut obj = serde_json::Map::new();
    let mut args = None;
    for (k, v) in fields {
        match k.as_str() {
            "args" if v.get().starts_with('{') => args = Some(repr(v.get(), 1)?),
            "scope" | "run" | "id" | "seq" | "parent" | "kind" | "tool" | "tokens" | "status" => {
                if v.get().starts_with(['{', '[']) {
                    repr(v.get(), 1)?;
                }
                // An integer -0 is zero. serde_json otherwise decodes it as a float.
                let raw = if v.get() == "-0" { "0" } else { v.get() };
                obj.insert(k, serde_json::from_str(raw).map_err(|_| invalid())?);
            }
            _ => {
                repr(v.get(), 1)?;
            }
        }
    }
    let event = Value::Object(obj);
    if event["scope"]
        .as_str()
        .ok_or_else(|| Error::invalid("expected an object with a string scope"))?
        != scope
    {
        return Ok(None);
    }
    let signature = if event["kind"] == "call" {
        let Some((tool, args)) = event["tool"].as_str().filter(|t| !t.is_empty()).zip(args) else {
            return Err(Error::invalid("calls need a tool name and an args object"));
        };
        Some(hash(format!("({}, {args})", string(tool)).as_bytes()))
    } else {
        None
    };
    Ok(Some((event, signature)))
}

/// Reject repeated keys before decoding parameters or saved reports.
pub fn parse_json(bytes: &[u8]) -> Result<Value> {
    let raw: &RawValue = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    repr(raw.get(), 0)?;
    serde_json::from_slice(bytes).map_err(|_| invalid())
}

// v1 page identities include JSON float spelling, including the exponent sign
// and at least two exponent digits (e.g. 1e-07). Do not rewrite SQL strings.
struct CursorFormat;
impl serde_json::ser::Formatter for CursorFormat {
    fn write_f64<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        if value == 0.0 || (1e-4..1e16).contains(&value.abs()) {
            return write!(writer, "{value:?}");
        }
        let s = format!("{value:e}");
        let (coefficient, exp) = s.split_once('e').unwrap();
        write!(writer, "{coefficient}e{:+03}", exp.parse::<i32>().unwrap())
    }
}

// Keep the ASCII JSON byte budget and cursor fingerprints of the v1 CLI.
pub(crate) fn compact(v: &Value) -> String {
    let mut bytes = Vec::new();
    v.serialize(&mut serde_json::Serializer::with_formatter(
        &mut bytes,
        CursorFormat,
    ))
    .unwrap();
    let text = String::from_utf8(bytes).unwrap();
    if text.is_ascii() && !text.contains('\x7f') {
        return text;
    }
    let mut out = String::new();
    for c in text.encode_utf16() {
        if c < 127 {
            out.push(c as u8 as char)
        } else {
            write!(out, "\\u{c:04x}").unwrap()
        }
    }
    out
}
