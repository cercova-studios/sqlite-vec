const INPUTS: [&str; 4] = ["sqlite-vec.c", "sqlite-vec.h", "sqlite3.h", "sqlite3ext.h"];

fn main() {
    for file in INPUTS {
        println!("cargo:rerun-if-changed={file}");
    }
    let mut build = cc::Build::new();
    build
        .file("sqlite-vec.c")
        .define("SQLITE_CORE", None)
        .define("SQLITE_VEC_STATIC", None);
    #[cfg(feature = "exact-flat")]
    {
        build.define("SQLITE_VEC_ENABLE_EXACT_FLAT", Some("1"));
        exact_flat_id(&build);
    }
    build.compile("sqlite_vec0");
}

#[cfg(feature = "exact-flat")]
fn exact_flat_id(build: &cc::Build) {
    use sha2::{Digest, Sha256};

    let compiler = build.get_compiler();
    let mut digest = Sha256::new();
    for file in INPUTS {
        let bytes = std::fs::read(file).expect("read exact-flat build input");
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    let version = compiler
        .to_command()
        .arg("--version")
        .output()
        .expect("identify exact-flat C compiler");
    assert!(version.status.success(), "identify exact-flat C compiler");
    digest.update(Sha256::digest(version.stdout));
    for arg in compiler.args() {
        let bytes = arg.as_encoded_bytes();
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    println!(
        "cargo:rustc-env=SQLITE_VEC_EXACT_FLAT_BUILD_ID={:x}",
        digest.finalize()
    );
}
