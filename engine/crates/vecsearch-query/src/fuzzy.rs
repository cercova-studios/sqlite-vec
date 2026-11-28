use std::collections::{HashMap, HashSet};
use vecsearch_dsl::{DslError, Fuzziness};

/// Shared query/document tokenizer matching native FTS5 alphanumeric+underscore
/// lowercase word splitting.
pub fn tokenize_text(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect()
}

/// Resolve the effective edit distance for a single query token given an optional
/// `Fuzziness` setting (`0`, `1`, `2`, or `"AUTO"`).
pub fn resolve_max_dist(token: &str, fuzziness: Option<&Fuzziness>) -> usize {
    match fuzziness {
        None => 0,
        Some(Fuzziness::Distance(d)) => (*d as usize).min(2),
        Some(Fuzziness::Auto(_)) => {
            let len = token.chars().count();
            if len <= 2 {
                0
            } else if len <= 5 {
                1
            } else {
                2
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedToken {
    pub raw: String,
    pub fuzzy_terms: Vec<String>,
}

/// Expand every token in `raw_text` using the shared `FuzzyLexicon`.
/// Used identically by both native `LocalShard` (SQLite FTS5) and browser
/// `SnapshotReader` (`vecsearch-wasm`).
pub fn expand_query_tokens(
    raw_text: &str,
    fuzziness: Option<&Fuzziness>,
    lexicon: Option<&FuzzyLexicon>,
    max_expansions: usize,
) -> Vec<ExpandedToken> {
    let tokens = tokenize_text(raw_text);
    let mut out = Vec::with_capacity(tokens.len());
    for raw in tokens {
        let max_dist = resolve_max_dist(&raw, fuzziness);
        let fuzzy_terms = if max_dist > 0 {
            lexicon
                .map(|lex| lex.expand(&raw, max_dist, max_expansions))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        out.push(ExpandedToken { raw, fuzzy_terms });
    }
    out
}

/// Format shared `ExpandedToken`s into a SQLite FTS5 `MATCH` expression.
pub fn build_fts5_expr(
    expanded: &[ExpandedToken],
    fields: Option<&[String]>,
    mapped_text_fields: &[String],
) -> Result<String, DslError> {
    if expanded.is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::with_capacity(expanded.len());
    for tok in expanded {
        let mut alts = Vec::with_capacity(1 + tok.fuzzy_terms.len());
        alts.push(format!("\"{}\"*", tok.raw));
        for term in &tok.fuzzy_terms {
            alts.push(format!("\"{term}\""));
        }
        let group = if alts.len() == 1 {
            alts.pop().unwrap()
        } else {
            format!("({})", alts.join(" OR "))
        };
        parts.push(group);
    }
    let expr = parts.join(" AND ");
    if let Some(cols) = fields {
        let valid: Vec<String> = cols
            .iter()
            .filter(|c| mapped_text_fields.contains(*c))
            .map(|c| format!("\"{c}\""))
            .collect();
        if valid.is_empty() {
            return Err(DslError::invalid(
                "none of the requested match fields are mapped as type 'text'",
                "map text fields as type \"text\" in PUT /{index}",
            ));
        }
        let col_prefix = format!("{{{}}} :", valid.join(" "));
        let scoped: Vec<String> = expanded
            .iter()
            .map(|tok| {
                let mut alts = Vec::with_capacity(1 + tok.fuzzy_terms.len());
                alts.push(format!("{col_prefix} \"{}\"*", tok.raw));
                for term in &tok.fuzzy_terms {
                    alts.push(format!("{col_prefix} \"{term}\""));
                }
                if alts.len() == 1 {
                    alts.pop().unwrap()
                } else {
                    format!("({})", alts.join(" OR "))
                }
            })
            .collect();
        Ok(scoped.join(" AND "))
    } else {
        Ok(expr)
    }
}

/// Compact SymSpell-style delete-neighborhood index built lazily from a term
/// vocabulary (`(term, doc_freq)`) and shared identically across native SQLite
/// (`fts5vocab`) and browser WASM snapshots.
#[derive(Default)]
pub struct FuzzyLexicon {
    pub data_version: i64,
    /// All terms stored once: `(term, doc_freq)`.
    terms: Vec<(String, u64)>,
    /// Exact term -> index in `terms`.
    exact: HashMap<String, u32>,
    /// 1-delete and 2-delete keys -> candidate term indices in `terms`.
    deletes: HashMap<String, Vec<u32>>,
}

impl FuzzyLexicon {
    pub fn build(data_version: i64, vocab: Vec<(String, u64)>) -> Self {
        let mut exact = HashMap::with_capacity(vocab.len());
        let mut deletes: HashMap<String, Vec<u32>> = HashMap::with_capacity(vocab.len() * 3);

        for (idx, (term, _df)) in vocab.iter().enumerate() {
            let tid = idx as u32;
            exact.insert(term.clone(), tid);

            let chars: Vec<char> = term.chars().collect();
            if chars.len() < 3 || chars.len() > 24 {
                continue;
            }
            let mut seen = HashSet::new();
            for i in 0..chars.len() {
                let d1 = delete_char(&chars, i);
                if seen.insert(d1.clone()) {
                    let entry = deletes.entry(d1.clone()).or_default();
                    if entry.len() < 64 {
                        entry.push(tid);
                    }
                }
                if chars.len() <= 14 && chars.len() >= 5 {
                    let c1: Vec<char> = d1.chars().collect();
                    for j in i..c1.len() {
                        let d2 = delete_char(&c1, j);
                        if seen.insert(d2.clone()) {
                            let entry = deletes.entry(d2).or_default();
                            if entry.len() < 32 {
                                entry.push(tid);
                            }
                        }
                    }
                }
            }
        }

        Self {
            data_version,
            terms: vocab,
            exact,
            deletes,
        }
    }

    pub fn term_count(&self) -> usize {
        self.terms.len()
    }

    /// Returns up to `max_results` fuzzy expansions within `max_dist` (1 or 2),
    /// ordered by `(edit_distance ASC, doc_freq DESC, term ASC)`.
    pub fn expand(&self, query: &str, max_dist: usize, max_results: usize) -> Vec<String> {
        if max_dist == 0 || max_results == 0 || self.terms.is_empty() {
            return Vec::new();
        }
        let max_dist = max_dist.min(2);
        let qchars: Vec<char> = query.chars().collect();
        if qchars.len() < 3 || qchars.len() > 24 {
            return Vec::new();
        }

        let mut cand_ids: HashSet<u32> = HashSet::new();
        if let Some(list) = self.deletes.get(query) {
            cand_ids.extend(list.iter().copied());
        }

        let mut q_deletes: Vec<String> = Vec::new();
        for i in 0..qchars.len() {
            let d1 = delete_char(&qchars, i);
            if let Some(&tid) = self.exact.get(&d1) {
                cand_ids.insert(tid);
            }
            if let Some(list) = self.deletes.get(&d1) {
                cand_ids.extend(list.iter().copied());
            }
            if max_dist >= 2 && qchars.len() <= 16 {
                q_deletes.push(d1);
            }
        }

        if max_dist >= 2 {
            let mut seen_d2 = HashSet::new();
            for d1 in q_deletes {
                let c1: Vec<char> = d1.chars().collect();
                for j in 0..c1.len() {
                    let d2 = delete_char(&c1, j);
                    if !seen_d2.insert(d2.clone()) {
                        continue;
                    }
                    if let Some(&tid) = self.exact.get(&d2) {
                        cand_ids.insert(tid);
                    }
                    if let Some(list) = self.deletes.get(&d2) {
                        cand_ids.extend(list.iter().copied());
                    }
                }
            }
        }

        let mut scored: Vec<(usize, u64, &str)> = Vec::new();
        for tid in cand_ids {
            let (ref term, df) = self.terms[tid as usize];
            if term == query {
                continue;
            }
            let dist = damerau_levenshtein(&qchars, term, max_dist);
            if dist <= max_dist {
                scored.push((dist, df, term.as_str()));
            }
        }
        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(b.2))
        });
        scored
            .into_iter()
            .take(max_results)
            .map(|(_, _, t)| t.to_string())
            .collect()
    }
}

fn delete_char(chars: &[char], skip: usize) -> String {
    let mut s = String::with_capacity(chars.len());
    for (idx, &c) in chars.iter().enumerate() {
        if idx != skip {
            s.push(c);
        }
    }
    s
}

/// Optimal string alignment (Damerau-Levenshtein: handles transpositions like
/// `distribtued` -> `distributed` as edit distance 1) with early exit.
pub fn damerau_levenshtein(a: &[char], b_str: &str, max_dist: usize) -> usize {
    let b: Vec<char> = b_str.chars().collect();
    let la = a.len();
    let lb = b.len();
    if la.abs_diff(lb) > max_dist {
        return max_dist + 1;
    }
    let mut prev2 = vec![0usize; lb + 1];
    let mut prev = (0..=lb).collect::<Vec<_>>();
    let mut curr = vec![0usize; lb + 1];

    for i in 1..=la {
        curr[0] = i;
        let mut row_min = curr[0];
        for j in 1..=lb {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(prev2[j - 2] + 1);
            }
            curr[j] = val;
            row_min = row_min.min(val);
        }
        if row_min > max_dist {
            return max_dist + 1;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[lb]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_transposition_insertion_deletion_and_ranks_by_distance_then_df() {
        let lex = FuzzyLexicon::build(
            1,
            vec![
                ("distributed".into(), 50),
                ("running".into(), 100),
                ("ruining".into(), 5),
                ("sqlite".into(), 80),
                ("database".into(), 40),
            ],
        );
        assert_eq!(lex.expand("distribtued", 1, 5), vec!["distributed"]);
        let hits = lex.expand("runing", 1, 5);
        assert_eq!(hits[0], "running");
        assert_eq!(lex.expand("sqlte", 1, 5), vec!["sqlite"]);
        assert_eq!(lex.expand("databse", 2, 5), vec!["database"]);
    }
}
