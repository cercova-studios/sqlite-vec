use sqlite_vec_search_lab::receipt::{Presets, Query, Result, run_receipt_replay};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
};

const USAGE: &str = "usage: search-lab-receipt --config PATH --queries PATH [--corpus NAME] [--cascade] [--revision-repair] [--output PATH]";

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut config = None;
    let mut queries = None;
    let mut output = None;
    let mut corpus = "demo".to_owned();
    let mut presets = Presets {
        cascade: false,
        repair: false,
    };
    while let Some(arg) = args.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let mut value = || {
            inline
                .map(str::to_owned)
                .or_else(|| args.next())
                .filter(|value| !value.starts_with("--"))
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match flag {
            "-h" | "--help" if inline.is_none() => {
                println!("{USAGE}");
                return Ok(());
            }
            "--config" => config = Some(PathBuf::from(value()?)),
            "--queries" => queries = Some(PathBuf::from(value()?)),
            "--output" => output = Some(PathBuf::from(value()?)),
            "--corpus" => corpus = value()?,
            "--cascade" if inline.is_none() => presets.cascade = true,
            "--revision-repair" if inline.is_none() => presets.repair = true,
            _ => return Err(USAGE.into()),
        }
    }
    let config = config.ok_or(USAGE)?;
    let queries: Vec<Query> = serde_json::from_slice(&fs::read(queries.ok_or(USAGE)?)?)?;
    let binary = std::env::current_exe()?.with_file_name(format!(
        "sqlite-vec-search-lab{}",
        std::env::consts::EXE_SUFFIX
    ));
    let report = run_receipt_replay(&binary, &config, &corpus, &queries, presets, 1, None)?;
    let mut out: Box<dyn Write> = if let Some(path) = output {
        Box::new(File::create(path)?)
    } else {
        Box::new(io::stdout().lock())
    };
    serde_json::to_writer_pretty(&mut out, &report)?;
    writeln!(out)?;
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
