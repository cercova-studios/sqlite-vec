use rusqlite::{Connection, LoadExtensionGuard, params};
use serde_json::json;
use std::{
    error::Error,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

const USAGE: &str = "usage: search-lab-fixture DIRECTORY --extension PATH";

fn create(directory: &Path, extension: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let extension = extension.canonicalize()?;
    fs::create_dir_all(directory)?;
    let directory = directory.canonicalize()?;
    let database = directory.join("fixture.db");
    let config = directory.join("config.json");
    File::create_new(&database)?;
    let mut db = Connection::open(&database)?;
    // SAFETY: The caller supplies a trusted SQLite extension on the command line.
    unsafe {
        let _guard = LoadExtensionGuard::new(&db)?;
        db.load_extension(&extension, None::<&str>)?;
    }
    let tx = db.transaction()?;
    tx.execute_batch(
        "create table documents(id integer primary key, document_id text, tenant text,
          valid_from integer, valid_to integer, invalidated_at integer, source_id text,
          body text, start_ms integer, end_ms integer);
        create virtual table vectors using vec0(embedding float[2]);
        create virtual table lexical using fts5(body);
        create table edges(src integer, dst integer);",
    )?;
    let records = [
        (
            "ours",
            0,
            None,
            None,
            "Deploy a small database safely.",
            [1, 0],
        ),
        (
            "ours",
            0,
            None,
            None,
            "Deploy a small database safely.",
            [1, 0],
        ),
        (
            "ours",
            0,
            None,
            None,
            "Graph expansion finds related functions.",
            [0, 2],
        ),
        (
            "ours",
            0,
            None,
            None,
            "A rollback retains earlier database evidence.",
            [3, 0],
        ),
        (
            "ours",
            0,
            None,
            None,
            "An isolated node has useful evidence.",
            [4, 0],
        ),
        ("other", 0, None, None, "deploy deploy deploy", [0, 0]),
        ("ours", 0, Some(100), None, "deploy", [0, 0]),
        ("ours", 101, None, None, "deploy", [0, 0]),
        ("ours", 0, None, Some(90), "deploy", [0, 0]),
        (
            "ours",
            100,
            Some(101),
            None,
            "Deploy a service with evidence.",
            [2, 0],
        ),
    ];
    for (id, (tenant, start, end, invalid, body, vector)) in (1_i64..).zip(records) {
        tx.execute(
            "insert into documents values (?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                format!("doc:{id}"),
                tenant,
                start,
                end,
                invalid,
                format!("source:{id}"),
                body,
                id * 1000,
                id * 1000 + 500
            ],
        )?;
        tx.execute(
            "insert into lexical(rowid,body) values (?,?)",
            params![id, body],
        )?;
        tx.execute(
            "insert into vectors(rowid,embedding) values (?,?)",
            params![id, serde_json::to_string(&vector)?],
        )?;
    }
    tx.execute_batch(
        "insert into edges values (1,2),(1,3),(2,4),(3,4),(4,1),(1,2),(4,4),(6,1),(1,7);
        create view admitted_edges as select src,dst from edges
          where src in (select id from documents where tenant='ours' and invalidated_at is null
            and valid_from<=100 and (valid_to is null or valid_to>100))
          and dst in (select id from documents where tenant='ours' and invalidated_at is null
            and valid_from<=100 and (valid_to is null or valid_to>100));",
    )?;
    let value = json!({
        "database": database, "extension": extension,
        "corpora": {"demo": {
            "documents":"documents", "vectors":"vectors", "fts":"lexical",
            "edges":"admitted_edges", "tenant":"ours", "as_of":100, "dimensions":2,
            "graph":{"node_type":"Function","edge_type":"CALLS"}
        }}
    });
    let mut out = File::create_new(&config)?;
    tx.commit()?;
    serde_json::to_writer_pretty(&mut out, &value)?;
    writeln!(out)?;
    Ok(config)
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().ok_or(USAGE)?;
    if first == "--help" || first == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    let (directory, extension) = if first == "--extension" {
        let extension = args.next().ok_or(USAGE)?;
        (args.next().ok_or(USAGE)?, extension)
    } else {
        if args.next().as_deref() != Some("--extension".as_ref()) {
            return Err(USAGE.into());
        }
        (first, args.next().ok_or(USAGE)?)
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    println!(
        "{}",
        create(Path::new(&directory), Path::new(&extension))?.display()
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
