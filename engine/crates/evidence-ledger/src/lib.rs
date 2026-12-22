//! Per-investigation byte accounting and membership for one immutable scope.
//! The caller supplies a canonical pin, a unique menu and verified observation IDs.
//! Membership is necessary for a citation. The caller still has to prove the claim.
#![forbid(unsafe_code)]

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Unknown,
    Incomplete,
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Pin,
    Membership,
    Budget,
    Exchange,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pin => "missing or mismatched investigation pin",
            Self::Membership => "duplicate or out-of-scope evidence ID",
            Self::Budget => "investigation byte limit exceeded",
            Self::Exchange => "invalid or unfinished evidence exchange",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Debug)]
enum State {
    Ready,
    Pending(usize),
    Failed,
}

/// A ledger belongs to one investigation. Drop it on transport failure.
/// A pending or failed exchange prevents further admissions and final delivery.
#[derive(Debug)]
pub struct Ledger {
    pin: Box<str>,
    menu: Vec<(i64, bool)>,
    closed: bool,
    seen: usize,
    remaining: usize,
    reserve: usize,
    actual: usize,
    charged: usize,
    state: State,
}

impl Ledger {
    /// Set closed only if the menu exhausts the scope being measured.
    pub fn new(
        pin: &str,
        menu: &[i64],
        closed: bool,
        cap: usize,
        plan: usize,
        reserve: usize,
    ) -> Result<Self, Error> {
        if pin.is_empty() {
            return Err(Error::Pin);
        }
        let remaining = cap
            .checked_sub(plan)
            .and_then(|n| n.checked_sub(reserve))
            .ok_or(Error::Budget)?;
        let mut menu: Vec<_> = menu.iter().map(|id| (*id, false)).collect();
        menu.sort_unstable();
        if menu.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(Error::Membership);
        }
        Ok(Self {
            pin: pin.into(),
            menu,
            closed,
            seen: 0,
            remaining,
            reserve,
            actual: plan,
            charged: plan,
            state: State::Ready,
        })
    }

    pub fn remaining(&self) -> usize {
        self.remaining
    }
    pub fn seen(&self) -> usize {
        self.seen
    }
    pub fn coverage(&self) -> Coverage {
        if !self.closed {
            Coverage::Unknown
        } else if self.seen == self.menu.len() {
            Coverage::Complete
        } else {
            Coverage::Incomplete
        }
    }
    pub fn fits(&self, quote: usize) -> bool {
        matches!(self.state, State::Ready) && quote <= self.remaining
    }

    /// Debit the deterministic request plus response ceiling before any I/O.
    pub fn admit(&mut self, quote: usize) -> Result<(), Error> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::Exchange);
        }
        if quote > self.remaining {
            return Err(Error::Budget);
        }
        self.remaining -= quote;
        self.charged += quote;
        self.state = State::Pending(quote);
        Ok(())
    }

    fn index(&self, id: i64) -> Result<usize, Error> {
        self.menu
            .binary_search_by_key(&id, |entry| entry.0)
            .map_err(|_| Error::Membership)
    }

    /// Settle once. For a rejected reply pass no IDs and stop the investigation.
    /// Previously observed IDs count once for coverage. Each exchange still costs its full quote.
    pub fn settle(&mut self, pin: &str, actual: usize, ids: &[i64]) -> Result<(), Error> {
        let State::Pending(quote) = std::mem::replace(&mut self.state, State::Failed) else {
            return Err(Error::Exchange);
        };
        if pin != self.pin.as_ref() {
            return Err(Error::Pin);
        }
        if actual > quote {
            return Err(Error::Budget);
        }
        if ids.len() > self.menu.len() {
            return Err(Error::Membership);
        }
        let mut indices = ids
            .iter()
            .map(|&id| self.index(id))
            .collect::<Result<Vec<_>, _>>()?;
        indices.sort_unstable();
        if indices.windows(2).any(|w| w[0] == w[1]) {
            return Err(Error::Membership);
        }
        for i in indices {
            if !self.menu[i].1 {
                self.menu[i].1 = true;
                self.seen += 1;
            }
        }
        self.actual += actual;
        self.state = State::Ready;
        Ok(())
    }

    pub fn pending(&self, id: i64) -> bool {
        self.index(id).is_ok_and(|i| !self.menu[i].1)
    }

    /// Check the entire distinct citation group against verified observations.
    pub fn supports(&self, pin: &str, ids: &[i64]) -> bool {
        matches!(self.state, State::Ready)
            && pin == self.pin.as_ref()
            && !ids.is_empty()
            && ids.len() <= self.menu.len()
            && ids
                .iter()
                .all(|&id| self.index(id).is_ok_and(|i| self.menu[i].1))
            && {
                let mut sorted = ids.to_vec();
                sorted.sort_unstable();
                !sorted.windows(2).any(|w| w[0] == w[1])
            }
    }

    /// Return (actual, charged), including the final delivery in both totals.
    pub fn finish(self, delivery: usize) -> Result<(usize, usize), Error> {
        if !matches!(self.state, State::Ready) {
            return Err(Error::Exchange);
        }
        if delivery > self.reserve {
            return Err(Error::Budget);
        }
        Ok((self.actual + delivery, self.charged + delivery))
    }
}
