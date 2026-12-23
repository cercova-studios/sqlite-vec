use super::*;
use evidence_ledger::Ledger;
use std::path::PathBuf;

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Selection {
    #[default]
    Chronological,
    Linked,
    Packet,
    Oldest,
    Chains,
    Local,
    Index,
}

impl Selection {
    pub fn is_packet(self) -> bool {
        matches!(
            self,
            Self::Packet | Self::Oldest | Self::Chains | Self::Local
        )
    }

    pub fn parse(name: Option<&str>) -> Result<Self> {
        match name {
            None => Ok(Self::Chronological),
            Some("linked") => Ok(Self::Linked),
            Some("packet") => Ok(Self::Packet),
            Some("oldest") => Ok(Self::Oldest),
            Some("chains") => Ok(Self::Chains),
            Some("local") => Ok(Self::Local),
            Some("index") => Ok(Self::Index),
            _ => Err(Error::invalid(
                "Use selection linked, index, packet, oldest, chains or local",
            )),
        }
    }
}

/// Optional trusted host settings. Never deserialize journal paths or
/// transport byte counts from a tool request.
#[derive(Default, Clone)]
pub struct Investigation {
    pub selection: Selection,
    pub journals: Option<PathBuf>,
    pub compact: bool,
    pub total_budget: Option<usize>,
    /// Exact request and response framing, excluding the compact JSON result.
    pub overhead: usize,
}

pub(super) struct Page {
    one_shot: bool,
    limit: usize,
    budget: usize,
    total: Option<usize>,
    debit: usize,
    binding: String,
    plain_cursor: bool,
    out: Value,
    items: Vec<Value>,
    used: usize,
}

impl Page {
    pub fn new(
        mut out: Value,
        budget: usize,
        limit: usize,
        host: &Investigation,
        selection: Option<String>,
    ) -> Result<Self> {
        let total = host.total_budget;
        let plain_cursor = total.is_none() && !host.compact && selection.is_none();
        if total.is_some_and(|n| !(1024..=1048576).contains(&n)) {
            return Err(Error::invalid("Use a total budget of 1024–1048576 bytes"));
        }
        let binding = json!([
            match (host.compact, selection.is_some()) {
                (true, true) => "investigation-g1",
                (true, false) => "investigation-f1",
                _ => "investigation-v2",
            },
            out["scope"],
            out["source_sha256"],
            selection,
            total
        ])
        .to_string();
        if let Some(key) = selection {
            out["selection_sha256"] = json!(key);
        }
        out["recovery"] = json!("unknown");
        out["coverage"] = json!("complete");
        out["next_cursor"] = Value::Null;
        out["findings"] = json!([]);
        Ok(Self {
            one_shot: host.selection != Selection::Chronological,
            limit,
            budget,
            total,
            debit: host.overhead,
            binding,
            plain_cursor,
            out,
            items: vec![],
            used: 0,
        })
    }

    fn token(&self, run: i64, id: i64, spent: usize) -> String {
        if self.plain_cursor {
            return super::token(&self.out, run, id);
        }
        let pos = format!("{run}.{id}.{spent:08x}");
        format!(
            "{}.{pos}",
            hash(format!("{}:{pos}", self.binding).as_bytes())
        )
    }

    pub fn position(&mut self, cursor: Option<String>) -> Result<(i64, i64)> {
        let Some(c) = cursor else { return Ok((0, 0)) };
        let bad = || {
            Error::new(
                "invalid_cursor",
                "Use the same investigation, snapshot and total budget",
            )
        };
        let mut fields = c.split('.');
        fields.next();
        let mut number = || {
            fields
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|n| *n > 0)
                .ok_or_else(bad)
        };
        let run = number()?;
        let id = number()?;
        let spent = fields
            .next()
            .map(|n| usize::from_str_radix(n, 16))
            .transpose()
            .map_err(|_| bad())?
            .unwrap_or(0);
        if spent > self.total.unwrap_or(0) || c != self.token(run, id, spent) {
            return Err(bad());
        }
        self.debit = self.debit.checked_add(spent).ok_or_else(bad)?;
        Ok((run, id))
    }

    // The cursor uses fixed-width spend. Iterate only when the decimal
    // receipt itself grows a digit.
    fn envelope(
        &self,
        run: i64,
        id: i64,
        more: bool,
        used: usize,
        coverage: &str,
    ) -> Result<Option<Value>> {
        let mut out = self.out.clone();
        out["coverage"] = json!(coverage);
        let mut spent = 0;
        loop {
            out["next_cursor"] = json!(more.then(|| self.token(run, id, spent)));
            if self.total.is_some() {
                out["spent"] = json!(spent);
            }
            let size = out.to_string().len() + used;
            if size > self.budget {
                return Ok(None);
            }
            let Some(total) = self.total else {
                return Ok(Some(out));
            };
            // Trial envelopes never leave the process. Charge the exact response
            // against the cursor prefix and trusted framing before returning it.
            let Ok(ledger) = Ledger::new(&self.binding, &[], false, total, self.debit, size) else {
                return Ok(None);
            };
            let (cost, _) = ledger.finish(size).map_err(|_| super::invalid())?;
            if cost == spent {
                return Ok(Some(out));
            }
            spent = cost;
        }
    }

    // Grow one run at a time. Keep the last whole prefix if the next
    // checked chain or its receipt would exceed either byte cap.
    pub fn push_index(&mut self, item: Value, run: i64, more: bool, last: bool) -> Result<bool> {
        let replace = self.items.last().is_some_and(|v| v["i1"][0] == run);
        if !replace && self.items.len() == self.limit {
            self.out = self
                .envelope(0, 0, false, self.used, "limit")?
                .ok_or_else(invalid)?;
            return Ok(false);
        }
        let mut used = self.used + item.to_string().len();
        if replace {
            used -= self.items.last().unwrap().to_string().len();
        } else if !self.items.is_empty() {
            used += 1;
        }
        let coverage = if !more {
            "complete"
        } else if last {
            "limit"
        } else {
            "budget"
        };
        let Some(out) = self.envelope(0, 0, false, used, coverage)? else {
            if self.items.is_empty() {
                self.out["coverage"] = json!("budget");
            }
            return Ok(false);
        };
        if replace {
            self.items.pop();
        }
        self.items.push(item);
        self.out = out;
        self.used = used;
        Ok(true)
    }

    pub fn push(&mut self, item: Value, run: i64, id: i64, more: bool) -> Result<bool> {
        let used = self.used + item.to_string().len() + usize::from(!self.items.is_empty());
        let terminal = self.one_shot
            || self
                .total
                .is_some_and(|cap| cap.saturating_sub(self.debit) < 1024);
        let coverage = if !more {
            "complete"
        } else if (self.one_shot || !terminal) && self.items.len() + 1 == self.limit {
            "limit"
        } else {
            "budget"
        };
        let Some(out) = self.envelope(run, id, more && !terminal, used, coverage)? else {
            if self.items.is_empty() && self.total.is_none() {
                return Err(Error::new(
                    "result_too_large",
                    "Increase the investigation budget to fit one complete finding",
                ));
            }
            if self.items.is_empty() {
                self.out["coverage"] = json!("budget");
            }
            return Ok(false);
        };
        self.used = used;
        self.out = out;
        self.items.push(item);
        Ok(self.items.len() < self.limit)
    }

    pub fn finish(mut self) -> Result<Value> {
        // A continuation must have room for another exchange. Never
        // advertise a fresh allowance once the chain is nearly spent.
        if let Some(total) = self.total
            && self.out["next_cursor"].is_string()
            && total - (self.out["spent"].as_u64().unwrap() as usize) < 1024
        {
            self.out = self
                .envelope(0, 0, false, self.used, "budget")?
                .ok_or_else(super::invalid)?;
        } else if self.items.is_empty() && self.total.is_some() {
            self.out = self
                .envelope(0, 0, false, 0, self.out["coverage"].as_str().unwrap())?
                .ok_or_else(|| Error::new("budget_exhausted", "Stop this investigation"))?;
        }
        self.out["findings"] = Value::Array(self.items);
        Ok(self.out)
    }
}

#[test]
fn terminal_page_spends_the_cursor_space_on_a_whole_group() {
    let host = Investigation {
        compact: true,
        total_budget: Some(1024),
        overhead: 520,
        ..Default::default()
    };
    let header = json!({"version":agent::VERSION,"scope":"demo","source_sha256":"a".repeat(64),"g1":[1,3,0,2]});
    let mut page = Page::new(header, 1024, 1, &host, Some("b".repeat(64))).unwrap();
    let group = json!({"g":[1,"codex","c".repeat(64),[
        [10,10,20,"missing_target",null,[]],
        [20,20,30,"missing_target",null,[]]
    ]]});
    assert!(
        page.envelope(1, 1, true, group.to_string().len(), "limit")
            .unwrap()
            .is_none()
    );
    assert!(!page.push(group.clone(), 1, 1, true).unwrap());
    let out = page.finish().unwrap();
    assert_eq!(out["findings"], json!([group]));
    assert!(out["next_cursor"].is_null());
    assert_eq!(out["coverage"], "budget");
    assert_eq!(out["spent"], host.overhead + out.to_string().len());
}
