mod case_fold;

use ort::{session::Session, value::Tensor};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    error::Error,
    fs::File,
    io::{self, BufRead, Write},
    path::Path,
    sync::LazyLock,
};
use tokenizers::{PaddingParams, Tokenizer, TruncationParams};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]+").unwrap());
const WEIGHTS: [f64; 8] = [
    0.06817565701620244,
    0.11127288874344365,
    0.23152136004985274,
    0.06425507746071465,
    0.511374526985553,
    0.18881391395632247,
    0.30728329697624773,
    0.39378562583040444,
];

#[derive(Deserialize)]
struct Request {
    query: String,
    candidates: Vec<Candidate>,
}

#[derive(Deserialize)]
struct Candidate {
    id: i64,
    title: String,
    body: String,
    keyword_rank: Option<u32>,
    vector_rank: Option<u32>,
    keyword_bm25: Option<f64>,
    vector_distance: Option<f64>,
}

#[derive(Serialize)]
struct Score {
    id: i64,
    score: f64,
}

fn words(text: &str) -> Vec<&str> {
    WORD.find_iter(text).map(|word| word.as_str()).collect()
}

fn rank_feature(
    rank: Option<u32>,
    value: Option<f64>,
    transform: impl FnOnce(f64) -> f64,
) -> Result<(f64, f64)> {
    match rank {
        Some(rank) if rank != 0 => {
            let feature = transform(value.ok_or("ranked candidate is missing a branch score")?);
            if !feature.is_finite() {
                return Err("candidate produced a non-finite branch feature".into());
            }
            Ok((1.0 / f64::from(rank), feature))
        }
        _ => Ok((0.0, 0.0)),
    }
}

fn shortlist(request: &Request) -> Result<Vec<&Candidate>> {
    if request.candidates.len() > 25 {
        return Err("expected at most 25 candidates".into());
    }
    let query = case_fold::fold(&request.query);
    let query_words = words(&query);
    let query_terms: HashSet<_> = query_words.iter().copied().collect();
    let term_count = query_terms.len().max(1) as f64;
    let mut scored = Vec::with_capacity(request.candidates.len());
    for (rank, item) in request.candidates.iter().enumerate() {
        let title = case_fold::fold(&item.title);
        let body = case_fold::fold(&item.body);
        let title_words = words(&title);
        let title_terms: HashSet<_> = title_words.iter().copied().collect();
        let body_terms: HashSet<_> = words(&body).into_iter().collect();
        let phrase = query_words.len() > 1
            && title_words
                .windows(query_words.len())
                .any(|w| w == query_words);
        let (lexical, bm25) =
            rank_feature(item.keyword_rank, item.keyword_bm25, |bm25| (-bm25).ln_1p())?;
        let (dense, distance) = rank_feature(item.vector_rank, item.vector_distance, |d| {
            1.0 - d * d / 2.0
        })?;
        let features = [
            (25 - rank) as f64 / 25.0,
            lexical,
            dense,
            bm25,
            distance,
            query_terms.intersection(&title_terms).count() as f64 / term_count,
            query_terms.intersection(&body_terms).count() as f64 / term_count,
            u8::from(phrase) as f64,
        ];
        let score: f64 = features.into_iter().zip(WEIGHTS).map(|(x, w)| x * w).sum();
        scored.push((item, score));
    }
    scored.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.id.cmp(&b.id)));
    Ok(scored.into_iter().take(15).map(|(item, _)| item).collect())
}

fn verify(path: &Path, expected: &str) -> Result<()> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    if format!("{:x}", digest.finalize()) != expected {
        return Err(format!("unexpected MiniLM asset: {}", path.display()).into());
    }
    Ok(())
}

struct MiniLm {
    tokenizer: Tokenizer,
    session: Session,
}

impl MiniLm {
    fn open(directory: &Path) -> Result<Self> {
        let model = directory.join("model.onnx");
        let tokenizer_path = directory.join("tokenizer.json");
        verify(
            &model,
            "c623d0bcb99f4622beb413eaef00cfbe5db20df9f1dd982da4b4f26022881870",
        )?;
        verify(
            &tokenizer_path,
            "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66",
        )?;
        let mut tokenizer =
            Tokenizer::from_file(tokenizer_path).map_err(|error| error.to_string())?;
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: 128,
                ..Default::default()
            }))
            .map_err(|error| error.to_string())?;
        tokenizer.with_padding(Some(PaddingParams::default()));
        let environment = match std::env::var_os("ORT_DYLIB_PATH") {
            Some(runtime) => ort::init_from(runtime)?,
            None => ort::init(),
        }
        .build()?;
        let session = Session::builder(&environment)?
            .with_auto_device(ort::session::builder::AutoDevicePolicy::PreferCPU)
            .map_err(|error| error.to_string())?
            .with_intra_threads(4)
            .map_err(|error| error.to_string())?
            .with_inter_threads(1)
            .map_err(|error| error.to_string())?
            .commit_from_file(model)?;
        Ok(Self { tokenizer, session })
    }

    fn score(&mut self, request: &Request) -> Result<Vec<Score>> {
        let selected = shortlist(request)?;
        if selected.is_empty() {
            return Ok(Vec::new());
        }
        let pairs: Vec<_> = selected
            .iter()
            .map(|item| {
                let passage = format!("{} {}", item.title, item.body);
                (request.query.clone(), passage.trim().to_owned())
            })
            .collect();
        let tokens = self
            .tokenizer
            .encode_batch(pairs, true)
            .map_err(|error| error.to_string())?;
        let shape = [selected.len(), tokens[0].len()];
        let mut inputs = Vec::new();
        for input in self.session.inputs() {
            let values: Vec<i64> = tokens
                .iter()
                .flat_map(|item| {
                    match input.name() {
                        "input_ids" => item.get_ids(),
                        "attention_mask" => item.get_attention_mask(),
                        "token_type_ids" => item.get_type_ids(),
                        _ => &[],
                    }
                    .iter()
                    .copied()
                    .map(i64::from)
                })
                .collect();
            if values.len() != shape[0] * shape[1] {
                return Err(format!("unsupported MiniLM input: {}", input.name()).into());
            }
            inputs.push((
                input.name().to_owned(),
                Tensor::from_array((shape, values))?,
            ));
        }
        let output = self.session.run(inputs)?;
        let (_, logits) = output
            .get("logits")
            .ok_or("missing MiniLM logits")?
            .try_extract_tensor::<f32>()?;
        if logits.len() != selected.len() || logits.iter().any(|score| !score.is_finite()) {
            return Err("MiniLM returned an invalid score array".into());
        }
        Ok(selected
            .into_iter()
            .zip(logits)
            .map(|(item, &score)| Score {
                id: item.id,
                score: f64::from(score),
            })
            .collect())
    }
}

const USAGE: &str = "usage: minilm-cascade [--serve] MODEL_DIRECTORY";

fn run() -> Result<()> {
    let mut serve = false;
    let mut model = None;
    for arg in std::env::args_os().skip(1) {
        if arg == "--help" || arg == "-h" {
            println!("{USAGE}");
            return Ok(());
        }
        if arg == "--serve" {
            serve = true;
        } else if model.is_none() && !arg.to_string_lossy().starts_with('-') {
            model = Some(arg);
        } else {
            return Err(USAGE.into());
        }
    }
    let mut minilm = MiniLm::open(Path::new(&model.ok_or(USAGE)?))?;
    let mut output = io::stdout().lock();
    let input = io::stdin().lock();
    let mut reply = |request: Request| -> Result<()> {
        serde_json::to_writer(&mut output, &minilm.score(&request)?)?;
        output.write_all(b"\n")?;
        output.flush()?;
        Ok(())
    };
    if serve {
        for line in input.lines() {
            reply(serde_json::from_str(&line?)?)?;
        }
    } else {
        reply(serde_json::from_reader(input)?)?;
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortlist_case_folds_and_prefers_contiguous_title_phrase() {
        let request: Request = serde_json::from_str(
            r#"{"query":"STRASSE_SQL","candidates":[
            {"id":1,"title":"SQL Straße","body":"","keyword_rank":null,"vector_rank":null},
            {"id":2,"title":"Straße SQL","body":"","keyword_rank":null,"vector_rank":null}
        ]}"#,
        )
        .unwrap();
        let picked = shortlist(&request).unwrap();
        assert_eq!(
            picked.iter().map(|item| item.id).collect::<Vec<_>>(),
            [2, 1]
        );
    }
}
