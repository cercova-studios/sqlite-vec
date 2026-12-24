//! Compile the complete batch before dispatch. Catalog binding remains in statement order.
use super::*;
use crate::graph::compiler::parse::{Parser, lex};

pub(super) enum Statement {
    Begin,
    Commit,
    Rollback,
    Checkpoint,
    Define(String, Definition),
    Copy(String, String),
    Create(String, Fields),
    Link(Anchor, Anchor, String, Fields),
    Set(Anchor, String, Input),
    Delete(Anchor),
    Cast(Input),
    Read(Box<Read>),
}

pub(super) struct Anchor {
    pub variable: String,
    pub label: String,
    pub key: String,
    pub value: Input,
}

pub(super) type Fields = Vec<(String, Input)>;
pub(super) enum Input {
    Param(String),
    Literal(Value),
}

impl Input {
    pub fn get<'a>(&'a self, params: &'a Value) -> Result<&'a Value> {
        match self {
            Self::Param(key) => params.get(key).ok_or(Error::Invalid),
            Self::Literal(value) => Ok(value),
        }
    }
}

fn quoted(p: &mut Parser<'_>) -> Result<String> {
    let (&word, rest) = p.0.split_first().ok_or(Error::Invalid)?;
    p.0 = rest;
    Ok(word
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .ok_or(Error::Invalid)?
        .into())
}

fn input(p: &mut Parser<'_>) -> Result<Input> {
    if p.0.first() == Some(&"$") {
        return Ok(Input::Param(p.parameter()?));
    }
    if p.0.first().is_some_and(|t| t.starts_with('\'')) {
        return Ok(Input::Literal(Value::String(quoted(p)?)));
    }
    let negative = p.take("-");
    let (&word, rest) = p.0.split_first().ok_or(Error::Invalid)?;
    p.0 = rest;
    let number = if negative {
        format!("-{word}")
    } else {
        word.into()
    };
    Ok(Input::Literal(Value::from(
        number.parse::<i64>().map_err(|_| Error::Invalid)?,
    )))
}

fn fields(p: &mut Parser<'_>) -> Result<Fields> {
    let mut fields = vec![];
    if p.take("{") {
        loop {
            let name = p.name()?;
            if fields.iter().any(|(k, _)| k == &name) {
                return Err(Error::Invalid);
            }
            p.expect(":")?;
            fields.push((name, input(p)?));
            if !p.take(",") {
                break;
            }
        }
        p.expect("}")?;
    }
    Ok(fields)
}

fn anchor(p: &mut Parser<'_>) -> Result<Anchor> {
    p.expect("(")?;
    let variable = p.name()?;
    p.expect(":")?;
    let label = p.name()?;
    let mut f = fields(p)?;
    if f.len() != 1 {
        return Err(Error::Invalid);
    }
    let (key, value) = f.remove(0);
    p.expect(")")?;
    Ok(Anchor {
        variable,
        label,
        key,
        value,
    })
}

fn variable(p: &mut Parser<'_>, name: &str) -> Result<()> {
    if p.name()? != name {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn mutation(p: &mut Parser<'_>) -> Result<Statement> {
    let a = anchor(p)?;
    if p.take("DELETE") {
        variable(p, &a.variable)?;
        return Ok(Statement::Delete(a));
    }
    if p.take("SET") {
        variable(p, &a.variable)?;
        p.expect(".")?;
        let field = p.name()?;
        p.expect("=")?;
        return Ok(Statement::Set(a, field, input(p)?));
    }
    p.expect(",")?;
    let b = anchor(p)?;
    if a.variable == b.variable {
        return Err(Error::Invalid);
    }
    p.expect("CREATE")?;
    p.expect("(")?;
    variable(p, &a.variable)?;
    for word in [")", "-", "[", ":"] {
        p.expect(word)?
    }
    let label = p.name()?;
    let values = fields(p)?;
    for word in ["]", "-", ">", "("] {
        p.expect(word)?
    }
    variable(p, &b.variable)?;
    p.expect(")")?;
    Ok(Statement::Link(a, b, label, values))
}

fn data_type(p: &mut Parser<'_>) -> Result<Type> {
    match p.name()?.to_ascii_uppercase().as_str() {
        "STRING" => Ok(Type::String),
        "INT64" => Ok(Type::Integer),
        "BOOLEAN" => Ok(Type::Bool),
        "DOUBLE" => Ok(Type::Real),
        "FLOAT" => {
            p.expect("[")?;
            let dim = p.number()?;
            p.expect("]")?;
            if !(1..=4096).contains(&dim) {
                return Err(Error::Invalid);
            }
            Ok(Type::Vector(dim as usize))
        }
        _ => Err(Error::Invalid),
    }
}

fn definition(p: &mut Parser<'_>) -> Result<Statement> {
    let node = p.take("NODE");
    if !node {
        p.expect("REL")?
    }
    p.expect("TABLE")?;
    let label = p.name()?;
    p.expect("(")?;
    let endpoints = if node {
        None
    } else {
        p.expect("FROM")?;
        let source = p.name()?;
        p.expect("TO")?;
        Some((source, p.name()?))
    };
    let mut fields = vec![];
    let mut key = None;
    if node || p.take(",") {
        loop {
            if p.take("PRIMARY") {
                p.expect("KEY")?;
                p.expect("(")?;
                if key.replace(p.name()?).is_some() {
                    return Err(Error::Invalid);
                }
                p.expect(")")?;
            } else {
                let name = p.name()?;
                if fields.iter().any(|(f, _)| f == &name) {
                    return Err(Error::Invalid);
                }
                let ty = data_type(p)?;
                if p.take("PRIMARY") {
                    p.expect("KEY")?;
                    if key.replace(name.clone()).is_some() {
                        return Err(Error::Invalid);
                    }
                }
                fields.push((name, ty));
            }
            if !p.take(",") {
                break;
            }
        }
    }
    p.expect(")")?;
    let def = Definition {
        fields,
        key,
        endpoints,
    };
    def.validate()?;
    Ok(Statement::Define(label, def))
}

fn copy(p: &mut Parser<'_>) -> Result<Statement> {
    let label = p.name()?;
    p.expect("FROM")?;
    let name = quoted(p)?;
    for token in ["(", "header", "=", "true", ",", "delim", "=", "','", ")"] {
        p.expect(token)?
    }
    Ok(Statement::Copy(label, name))
}

fn create(p: &mut Parser<'_>) -> Result<Statement> {
    if !p.take("(") {
        return definition(p);
    }
    p.expect(":")?;
    let label = p.name()?;
    let props = fields(p)?;
    p.expect(")")?;
    Ok(Statement::Create(label, props))
}

fn parse(tokens: &[&str]) -> Result<Statement> {
    let mut p = Parser(tokens);
    let action = match p.name()?.to_ascii_uppercase().as_str() {
        "BEGIN" => {
            p.expect("TRANSACTION")?;
            Statement::Begin
        }
        "COMMIT" => Statement::Commit,
        "ROLLBACK" => Statement::Rollback,
        "CHECKPOINT" => Statement::Checkpoint,
        "COPY" => copy(&mut p)?,
        "CREATE" => create(&mut p)?,
        "MATCH" if tokens.iter().any(|t| t.eq_ignore_ascii_case("RETURN")) => {
            return Ok(Statement::Read(Box::new(Read::parse(&tokens.join(" "))?)));
        }
        "MATCH" => mutation(&mut p)?,
        "RETURN" => {
            p.expect("CAST")?;
            p.expect("(")?;
            let arg = input(&mut p)?;
            for t in ["AS", "INT64", ")"] {
                p.expect(t)?
            }
            Statement::Cast(arg)
        }
        _ => return Err(Error::Invalid),
    };
    if !p.0.is_empty() {
        return Err(Error::Invalid);
    }
    Ok(action)
}

pub(super) fn batch(text: &str) -> Result<Vec<Statement>> {
    let tokens = lex(text)?;
    let tokens = tokens.strip_suffix(&[";"]).unwrap_or(&tokens);
    tokens.split(|t| *t == ";").map(parse).collect()
}
