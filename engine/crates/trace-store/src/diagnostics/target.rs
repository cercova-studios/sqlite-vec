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

fn shell_line(args: &[Value]) -> Option<&str> {
    match args {
        [shell, flags, script]
            if matches!(
                shell.as_str()?,
                "sh" | "bash" | "zsh" | "/bin/sh" | "/bin/bash" | "/bin/zsh"
            ) && matches!(flags.as_str()?, "-lc" | "-c") =>
        {
            script.as_str()
        }
        _ => None,
    }
}

// Deliberately no shell interpreter. Accept only single literal operands.
fn literal_words(args: &[Value]) -> Option<Vec<&str>> {
    match shell_line(args) {
        Some(line) => {
            if !line.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || b" /._-".contains(&b)
                    || (b == b'=' && line.starts_with("env "))
            }) {
                return None;
            }
            Some(line.split_ascii_whitespace().collect())
        }
        None => args.iter().map(Value::as_str).collect(),
    }
}
// Only plain assignments may precede the interpreter. In particular,
// env -C would invalidate resolution against the recorded directory.
fn interpreter_args<'a, 'b>(mut words: &'a [&'b str]) -> Option<&'a [&'b str]> {
    if let Some(rest) = words.strip_prefix(&["env"]) {
        words = rest;
        while let Some((name, _)) = words.first()?.split_once('=') {
            if name.is_empty()
                || name.starts_with(|c: char| c.is_ascii_digit())
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return None;
            }
            words = &words[1..];
        }
    }
    let (exe, args) = words.split_first()?;
    if !matches!(exe.rsplit('/').next()?, "python" | "python3") || exe.starts_with('-') {
        return None;
    }
    Some(args.strip_prefix(&["-B"]).unwrap_or(args))
}

fn python_target<'a>(words: &[&'a str]) -> Option<(&'a str, TargetSource)> {
    match interpreter_args(words)? {
        ["-m", "pytest", "-q", path] | ["-m", "pytest", path]
            if !path.starts_with('-') && !path.contains(':') && !path.contains('=') =>
        {
            Some((path, TargetSource::PytestSelector))
        }
        [script, ..] if !script.starts_with('-') && script.ends_with(".py") => {
            Some((script, TargetSource::ScriptOperand))
        }
        _ => None,
    }
}

fn operand(args: &[Value]) -> Option<(&str, TargetSource)> {
    let words = literal_words(args)?;
    if let Some(target) = python_target(&words) {
        return Some(target);
    }
    let positive = |n: &str| n.parse::<u32>().is_ok_and(|v| v > 0);
    let (file, source) = match words.as_slice() {
        [
            "rtk",
            "read",
            file,
            "--head-lines" | "--tail-lines" | "--max-lines",
            n,
        ] if positive(n) => (*file, TargetSource::LiteralRead),
        ["head" | "tail", "-n", n, file] if positive(n) => (*file, TargetSource::LiteralRead),
        ["head" | "tail" | "cat" | "/bin/cat" | "/usr/bin/cat", file] | ["rtk", "read", file] => {
            (*file, TargetSource::LiteralRead)
        }
        ["node", file] if file.ends_with(".js") || file.ends_with(".mjs") => {
            (*file, TargetSource::ScriptOperand)
        }
        _ => return None,
    };
    if file.starts_with('-') || file.is_empty() {
        return None;
    }
    Some((file, source))
}

// Recognize a recorded query, never a resolved remote or a filesystem path.
// Only a final single-quoted jq filter may contain shell punctuation.
fn query_words(args: &[Value]) -> Option<Vec<&str>> {
    let Some(line) = shell_line(args) else {
        return args.iter().map(Value::as_str).collect();
    };
    if line.contains(['\r', '\n']) {
        return None;
    }
    let prefix = match line.split_once(" --jq '") {
        Some((prefix, filter)) if prefix.starts_with("gh ") => {
            if filter.strip_suffix('\'')?.contains('\'') {
                return None;
            }
            prefix
        }
        _ => line,
    };
    prefix
        .split_ascii_whitespace()
        .map(|word| {
            let quoted = word.strip_prefix('\'').and_then(|s| s.strip_suffix('\''));
            let value = quoted.unwrap_or(word);
            value
                .bytes()
                .all(|b| {
                    b.is_ascii_alphanumeric()
                        || b"/._-,:@".contains(&b)
                        || (quoted.is_some() && b == b'*')
                })
                .then_some(value)
        })
        .collect()
}

fn repo_name(name: &str) -> bool {
    name.split_once('/').is_some_and(|(owner, repo)| {
        !owner.is_empty() && !repo.is_empty() && !name.starts_with('-') && !repo.contains('/')
    })
}

fn github_query(words: &[&str]) -> bool {
    let options = match words {
        ["api", endpoint] => return !endpoint.starts_with('-') && !endpoint.is_empty(),
        ["issue", "list", options @ ..] => options,
        ["issue", "artifact", "view", issue, id, options @ ..]
            if issue.parse::<u64>().is_ok() && id.parse::<u64>().is_ok() =>
        {
            options
        }
        _ => return false,
    };
    let mut repo = false;
    for pair in options.chunks(2) {
        match pair {
            ["-R" | "--repo", name] if !repo && repo_name(name) => repo = true,
            ["--state" | "--limit" | "--json" | "--jq", value] if !value.starts_with('-') => (),
            _ => return false,
        }
    }
    repo
}

pub(super) fn query_target(item: &Value, args: &[Value]) -> Option<TargetSource> {
    let parsed = item["parsed_cmd"].as_array()?;
    if !parsed.is_empty()
        && !(parsed.len() == 1 && parsed[0]["type"] == "unknown" && !parsed[0]["path"].is_string())
    {
        return None;
    }
    let words = query_words(args)?;
    let source = match words.as_slice() {
        ["git", "ls-remote", rest @ ..] => {
            let rest = rest.strip_prefix(&["--symref"]).unwrap_or(rest);
            if rest.is_empty() || rest.iter().any(|w| w.is_empty() || w.starts_with('-')) {
                return None;
            }
            TargetSource::GitRemote
        }
        ["gh", rest @ ..] if github_query(rest) => TargetSource::GithubQuery,
        _ => return None,
    };
    Some(source)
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
