use super::*;

pub(super) fn identifier(word: &str) -> bool {
    word.len() <= 128
        && word.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
        && word.bytes().all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

// Tokens borrow the input. Each frontend decides which literals are allowed.
pub(in crate::graph) fn lex(mut input: &str) -> Result<Vec<&str>> {
    if input.len() > crate::graph::REQUEST_BYTES || !input.is_ascii() {
        return Err(invalid("expected a bounded ASCII graph read"));
    }
    let mut tokens = Vec::new();
    while !input.is_empty() {
        input = input.trim_start();
        let Some(first) = input.as_bytes().first() else {
            break;
        };
        if tokens.len() >= 512 {
            return Err(invalid("too many graph tokens"));
        }
        let size = match first {
            b'\'' => {
                input[1..]
                    .find('\'')
                    .ok_or_else(|| invalid("unterminated field name"))?
                    + 2
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' => input
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                .count(),
            c if b"().,[]:*-<>=$;{}".contains(c) => 1,
            _ => return Err(invalid("unsupported graph token")),
        };
        tokens.push(&input[..size]);
        input = &input[size..];
    }
    Ok(tokens)
}

pub(in crate::graph) struct Parser<'a>(pub(in crate::graph) &'a [&'a str]);

impl Parser<'_> {
    pub(in crate::graph) fn take(&mut self, expected: &str) -> bool {
        if self
            .0
            .first()
            .is_some_and(|t| t.eq_ignore_ascii_case(expected))
        {
            self.0 = &self.0[1..];
            true
        } else {
            false
        }
    }
    pub(in crate::graph) fn expect(&mut self, expected: &str) -> Result<()> {
        if self.take(expected) {
            Ok(())
        } else {
            Err(invalid(format!("expected {expected} in graph read")))
        }
    }
    pub(in crate::graph) fn name(&mut self) -> Result<String> {
        let Some((&word, tail)) = self.0.split_first() else {
            return Err(invalid("missing identifier"));
        };
        if !identifier(word) {
            return Err(invalid("invalid graph identifier"));
        }
        self.0 = tail;
        Ok(word.into())
    }
    pub(in crate::graph) fn number(&mut self) -> Result<u32> {
        let Some((&word, tail)) = self.0.split_first() else {
            return Err(invalid("missing integer"));
        };
        self.0 = tail;
        word.parse()
            .map_err(|_| invalid("expected a nonnegative integer"))
    }
    pub(in crate::graph) fn parameter(&mut self) -> Result<String> {
        self.expect("$")?;
        self.name()
    }
    fn predicate(&mut self) -> Result<Predicate> {
        let variable = self.name()?;
        self.expect(".")?;
        let field = self.name()?;
        let membership = self.take("IN");
        if !membership {
            self.expect("=")?;
        }
        Ok(Predicate {
            variable,
            field,
            membership,
            parameter: self.parameter()?,
        })
    }
    fn step(&mut self) -> Result<Step> {
        let reverse = self.take("<");
        self.expect("-")?;
        self.expect("[")?;
        let edge = if self.take(":") {
            None
        } else {
            let name = self.name()?;
            self.expect(":")?;
            Some(name)
        };
        let edge_type = self.name()?;
        let hops = if self.take("*") {
            let count = self.number()?;
            if self.take(".") {
                self.expect(".")?;
                if count != self.number()? {
                    return Err(invalid("only exact walk lengths are supported"));
                }
            }
            Some(u8::try_from(count).map_err(invalid)?)
        } else {
            None
        };
        self.expect("]")?;
        self.expect("-")?;
        let direction = if reverse {
            Direction::In
        } else if self.take(">") {
            Direction::Out
        } else {
            Direction::Either
        };
        self.expect("(")?;
        let to = self.name()?;
        let node_type = self.take(":").then(|| self.name()).transpose()?;
        self.expect(")")?;
        Ok(Step {
            direction,
            edge,
            edge_type,
            hops,
            to,
            node_type,
        })
    }

    fn expression(&mut self) -> Result<SortKey> {
        let name = self.name()?;
        if self.take(".") {
            return Ok(SortKey::Expr(Expr::Field(name, self.name()?)));
        }
        if !self.take("(") {
            return Ok(SortKey::Alias(name));
        }
        let expr = if name.eq_ignore_ascii_case("count") {
            if self.take("*") {
                Expr::Count(None)
            } else {
                let var = self.name()?;
                if self.take(".") {
                    Expr::CountField(var, self.name()?)
                } else {
                    Expr::Count(Some(var))
                }
            }
        } else if name.eq_ignore_ascii_case("array_cosine_similarity") {
            let variable = self.name()?;
            self.expect(".")?;
            let field = self.name()?;
            self.expect(",")?;
            Expr::Cosine(variable, field, self.parameter()?)
        } else if name.eq_ignore_ascii_case("properties") {
            self.expect("rels")?;
            self.expect("(")?;
            let path = self.name()?;
            self.expect(")")?;
            self.expect(",")?;
            let Some((&token, tail)) = self.0.split_first() else {
                return Err(invalid("missing edge field"));
            };
            let field = token
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .ok_or_else(|| invalid("expected a quoted field"))?;
            self.0 = tail;
            Expr::RelIds(path, field.into())
        } else {
            return Err(invalid("unsupported graph function"));
        };
        self.expect(")")?;
        Ok(SortKey::Expr(expr))
    }

    fn projection(&mut self, read: &mut Read) -> Result<()> {
        self.expect("RETURN")?;
        read.distinct = self.take("DISTINCT");
        loop {
            let SortKey::Expr(expr) = self.expression()? else {
                return Err(invalid("expected a property or aggregate"));
            };
            let alias = self.take("AS").then(|| self.name()).transpose()?;
            read.columns.push((expr, alias));
            if !self.take(",") {
                break;
            }
        }
        if self.take("ORDER") {
            self.expect("BY")?;
            loop {
                let expr = self.expression()?;
                let desc = self.take("DESC");
                if !desc {
                    self.take("ASC");
                }
                read.order.push((expr, desc));
                if !self.take(",") {
                    break;
                }
            }
        }
        if self.take("SKIP") {
            read.skip = self.number()?;
        }
        if self.take("LIMIT") {
            read.limit = Some(self.number()?);
        }
        self.take(";");
        if !self.0.is_empty() {
            return Err(invalid("unexpected trailing graph input"));
        }
        Ok(())
    }
}

pub(super) fn parse(input: &str) -> Result<Read> {
    let tokens = lex(input)?;
    let mut p = Parser(&tokens);
    p.expect("MATCH")?;
    let path = if p.take("(") {
        None
    } else {
        let name = p.name()?;
        p.expect("=")?;
        p.expect("(")?;
        Some(name)
    };
    let start = p.name()?;
    p.expect(":")?;
    let mut read = Read::scan(&start, &p.name()?);
    read.path = path;
    if p.take("{") {
        let field = p.name()?;
        p.expect(":")?;
        read.filter = Some(Predicate {
            variable: start.clone(),
            field,
            parameter: p.parameter()?,
            membership: false,
        });
        p.expect("}")?;
    }
    p.expect(")")?;
    while matches!(p.0.first(), Some(&"-" | &"<")) {
        read.steps.push(p.step()?);
    }
    if read.filter.is_none() && p.take("WHERE") {
        read.filter = Some(p.predicate()?);
    }
    if p.take("OPTIONAL") {
        p.expect("MATCH")?;
        p.expect("(")?;
        if p.name()? != start {
            return Err(invalid("optional match must begin at the start node"));
        }
        p.expect(")")?;
        let step = p.step()?;
        let predicate = p.take("WHERE").then(|| p.predicate()).transpose()?;
        read.optional = Some((step, predicate));
    }
    p.projection(&mut read)?;
    Ok(read)
}
