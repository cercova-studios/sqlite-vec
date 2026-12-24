use serde_json::Value;
use std::path::Path;
use std::process::Command;

pub fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .arg("--git-dir")
        .arg(repo.join(".git"))
        .arg("--work-tree")
        .arg(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

pub fn cli(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_vecsearch"))
        .arg("--data-dir")
        .arg(dir.join("data"))
        .args(["--format", "json"])
        .args(args)
        .output()
        .unwrap()
}

pub fn run(dir: &Path, args: &[&str]) -> Value {
    let out = cli(dir, args);
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

pub fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.rs"), "fn needle() {} // é\n").unwrap();
    std::fs::write(root.join("src/b.rs"), "fn needle() {}\n").unwrap();
    std::fs::write(root.join("src/binary"), [0, 1, 2]).unwrap();
    std::fs::write(root.join("other.rs"), "fn needle() {}").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "src", "other.rs"]);
    git(root, &["commit", "-qm", "initial"]);
    let report = run(
        root,
        &["ingest-code", "code", root.join("src").to_str().unwrap()],
    );
    assert_eq!(report["files"], 2);
    assert_eq!(report["skipped"], 1);
    dir
}
