//! Resolve recorded POSIX paths without consulting the reader's filesystem.
use super::{TargetSource, hash};
use serde_json::Value;

// Codex also records cwd as a file URL. Only an empty authority names
// the local machine unambiguously. Decode once, before joining the operand.
fn local_directory(uri: &str) -> Option<String> {
    let raw = uri.strip_prefix("file:///")?;
    if raw.starts_with('/') || raw.contains("//") {
        return None;
    }
    let mut directory = String::from("/");
    for segment in raw.trim_end_matches('/').split('/') {
        let decoded = decode_segment(segment)?;
        if matches!(decoded.as_str(), "." | "..") {
            return None;
        }
        directory.push_str(&decoded);
        directory.push('/');
    }
    Some(directory)
}

fn decode_segment(s: &str) -> Option<String> {
    let mut bytes = s.bytes();
    let mut decoded = Vec::with_capacity(s.len());
    while let Some(b) = bytes.next() {
        let value = match b {
            b'%' => {
                let hi = char::from(bytes.next()?).to_digit(16)?;
                let lo = char::from(bytes.next()?).to_digit(16)?;
                (hi * 16 + lo) as u8
            }
            b if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b) => b,
            _ => return None,
        };
        if value.is_ascii_control() || matches!(value, b'/' | b'\\') {
            return None;
        }
        decoded.push(value);
    }
    String::from_utf8(decoded).ok()
}

fn path_key(cwd: &str, path: &str) -> Option<String> {
    if path.is_empty() || path.ends_with('/') || path.contains('\0') || path.ends_with("/.") {
        return None;
    }
    let absolute = if path.starts_with('/') {
        path.to_owned()
    } else {
        if !cwd.starts_with('/') {
            return None;
        }
        format!("{}/{path}", cwd.trim_end_matches('/'))
    };
    // Parent traversal can cross a symlink. Never collapse it lexically.
    if absolute.split('/').any(|part| part == "..") {
        return None;
    }
    let mut spelling = String::new();
    for part in absolute.split('/').skip(1) {
        if part == "." {
            continue;
        }
        if part.is_empty() {
            return None;
        }
        spelling.push('/');
        spelling.push_str(part);
    }
    (!spelling.is_empty()).then(|| hash(spelling.as_bytes()))
}

pub(super) fn marker_key(path: &str) -> Option<String> {
    if !path.starts_with('/') || path.len() > 4096 {
        return None;
    }
    path_key("/", path)
}

// Deliberately no shell interpreter. Accept only single literal operands.
fn literal_words(args: &[Value]) -> Option<Vec<&str>> {
    match args {
        [shell, flags, script]
            if matches!(
                shell.as_str()?,
                "sh" | "bash" | "zsh" | "/bin/sh" | "/bin/bash" | "/bin/zsh"
            ) && matches!(flags.as_str()?, "-lc" | "-c") =>
        {
            let line = script.as_str()?;
            if !line
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" /._-".contains(&b))
            {
                return None;
            }
            Some(line.split_ascii_whitespace().collect())
        }
        _ => args.iter().map(Value::as_str).collect(),
    }
}
fn operand(args: &[Value]) -> Option<(&str, TargetSource)> {
    let words = literal_words(args)?;
    let (&file, command) = words.split_last()?;
    if file.starts_with('-') || file.is_empty() {
        return None;
    }
    let source = match command {
        ["cat" | "/bin/cat" | "/usr/bin/cat"] | ["rtk", "read"] => TargetSource::LiteralRead,
        ["node"] if file.ends_with(".js") || file.ends_with(".mjs") => TargetSource::ScriptOperand,
        [exe] | [exe, "-B"]
            if file.ends_with(".py") && matches!(exe.rsplit('/').next()?, "python" | "python3") =>
        {
            TargetSource::ScriptOperand
        }
        _ => return None,
    };
    Some((file, source))
}

/// The flag is true for a normalized absolute path, false for the symbolic
/// `[cwd, path]` spelling, which can never equal a declared absolute target.
pub(super) fn command(
    item: &Value,
    cwd: &str,
    args: &[Value],
) -> Option<(String, TargetSource, bool)> {
    let parsed = item["parsed_cmd"].as_array()?.as_slice();
    let (path, source) = match parsed {
        [one] if one["path"].is_string() => {
            let source = if one["type"] == "read" {
                TargetSource::ParsedRead
            } else {
                TargetSource::ParsedPath
            };
            (one["path"].as_str()?, source)
        }
        [] => operand(args)?,
        [one] if one["type"] == "unknown" => operand(args)?,
        _ => return None,
    };
    if !path.starts_with('/') && cwd.starts_with("file:") {
        let directory = local_directory(cwd)?;
        if !path.split('/').any(|part| part == "..") {
            return Some((path_key(&directory, path)?, source, true));
        }
    }
    // Older journals can use a symbolic cwd or a parent component. Preserve
    // exact parsed spellings within that cwd, without claiming an absolute match.
    let (key, exact) = match path_key(cwd, path) {
        Some(key) => (key, true),
        None if matches!(source, TargetSource::ParsedRead | TargetSource::ParsedPath)
            && !path.is_empty() =>
        {
            (
                hash(serde_json::json!([cwd, path]).to_string().as_bytes()),
                false,
            )
        }
        None => return None,
    };
    Some((key, source, exact))
}

#[test]
fn encoded_directories_keep_literal_percent_and_unicode() {
    assert_eq!(
        local_directory("file:///my%20dir/%C3%A9/a%23b/%252f").as_deref(),
        Some("/my dir/é/a#b/%2f/")
    );
    assert_eq!(local_directory("file:///a+b").as_deref(), Some("/a+b/"));
    for bad in [
        "file:///a%",
        "file:///a%2",
        "file:///a%xx",
        "file:///a/%2e%2E/b",
        "file://user@host/a",
        "file:///a%0ab",
        "file:///a%2Fb",
        "file:///a%5Cb",
        "file:///a//b",
        "file:///a?b",
        "file:///a#b",
    ] {
        assert!(local_directory(bad).is_none());
    }
}
