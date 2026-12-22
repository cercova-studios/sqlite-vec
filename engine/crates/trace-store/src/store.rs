//! Shared store invariants and SQLite error mapping.
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
pub const VERSION: &str = "trace-store/v1";
pub const MAX_OUTPUT: usize = 65536;
pub const MAX_SQL: usize = 8192;
pub const MAX_ROWS: usize = 200;

#[derive(Debug)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
}
pub type Result<T> = std::result::Result<T, Error>;
impl Error {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_input", message)
    }
    pub fn json(&self) -> Value {
        let mut value =
            json!({"error":self.code,"message":self.message.chars().take(300).collect::<String>()});
        if self.message.starts_with("no such column:") {
            value["next"] =
                json!("Check the table alias and inspect tables in describe for valid columns.");
        } else if self.code.starts_with("SQLITE_") {
            value["next"] = json!(
                "Check columns and allowed functions with describe. Narrow the query before retrying."
            );
        }
        value
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::invalid(e.to_string())
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::*;
        let code = match e.sqlite_error_code() {
            Some(DatabaseBusy) => "SQLITE_BUSY",
            Some(DatabaseLocked) => "SQLITE_LOCKED",
            Some(CannotOpen) => "SQLITE_CANTOPEN",
            Some(AuthorizationForStatementDenied) => "SQLITE_AUTH",
            Some(OperationInterrupted) => {
                return Self::new("SQLITE_INTERRUPT", "Query interrupted. Narrow the scan");
            }
            Some(TooBig) => "SQLITE_TOOBIG",
            Some(NotADatabase) => "SQLITE_NOTADB",
            Some(ReadOnly) => "SQLITE_READONLY",
            _ => "SQLITE_ERROR",
        };
        // SqlInputError's Display includes the entire caller-supplied SQL.
        let detail = match e {
            rusqlite::Error::SqlInputError { msg, .. } => msg,
            _ => e.to_string(),
        };
        Self::new(code, detail)
    }
}

pub(crate) fn check_scope(scope: &str) -> Result<()> {
    use unicode_general_category::{GeneralCategory::*, get_general_category};
    // The v1 printable rule excludes Unicode separators and "other" categories
    // except ASCII space. Combining marks remain significant in scope names.
    if scope.is_empty()
        || scope.chars().count() > 128
        || scope.chars().any(|c| {
            c != ' '
                && matches!(
                    get_general_category(c),
                    Control
                        | Format
                        | PrivateUse
                        | Unassigned
                        | LineSeparator
                        | SpaceSeparator
                        | ParagraphSeparator
                )
        })
    {
        return Err(Error::invalid(
            "use a printable scope of 1 to 128 characters",
        ));
    }
    Ok(())
}

pub(crate) fn open(path: &Path, write: bool) -> Result<Connection> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    Ok(db)
}
