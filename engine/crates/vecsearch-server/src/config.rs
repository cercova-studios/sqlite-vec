use std::path::{Path, PathBuf};
use vecsearch_dsl::OutputFormat;

/// AXI Principle 10: Ambient context from `.vecsearch.toml` and env vars.
#[derive(Debug, Clone, Default)]
pub struct AmbientConfig {
    pub data_dir: Option<PathBuf>,
    pub default_index: Option<String>,
    pub format: Option<String>,
}

fn parse_simple_toml(raw: &str) -> AmbientConfig {
    let mut cfg = AmbientConfig::default();
    for line in raw.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
        if val.is_empty() {
            continue;
        }
        match key {
            "data_dir" => cfg.data_dir = Some(PathBuf::from(val)),
            "default_index" => cfg.default_index = Some(val),
            "format" => cfg.format = Some(val),
            _ => {}
        }
    }
    cfg
}

impl AmbientConfig {
    pub fn discover(start: &Path) -> Self {
        let mut dir = Some(start);
        while let Some(cur) = dir {
            let candidate = cur.join(".vecsearch.toml");
            if candidate.is_file() {
                if let Ok(raw) = std::fs::read_to_string(&candidate) {
                    let mut cfg = parse_simple_toml(&raw);
                    if let Some(rel) = &cfg.data_dir {
                        if rel.is_relative() {
                            cfg.data_dir = Some(cur.join(rel));
                        }
                    }
                    return cfg;
                }
            }
            dir = cur.parent();
        }
        Self::default()
    }

    pub fn resolve_data_dir(&self, cli_override: Option<PathBuf>) -> PathBuf {
        if let Some(p) = cli_override {
            return p;
        }
        if let Ok(env_dir) = std::env::var("VECSEARCH_DATA_DIR") {
            if !env_dir.trim().is_empty() {
                return PathBuf::from(env_dir);
            }
        }
        if let Some(p) = &self.data_dir {
            return p.clone();
        }
        PathBuf::from(".vecsearch-data")
    }

    pub fn resolve_format(&self, cli_override: Option<OutputFormat>) -> OutputFormat {
        if let Some(f) = cli_override {
            return f;
        }
        if let Some(ref s) = self.format {
            if s.eq_ignore_ascii_case("json") {
                return OutputFormat::Json;
            }
        }
        OutputFormat::Toon
    }
}
