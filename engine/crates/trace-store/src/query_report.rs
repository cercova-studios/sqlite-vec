//! Render one authorized query page without opening a second snapshot.
use crate::{Error, MAX_OUTPUT, Request, Result, encoding::compact, read, report::escape};
use serde_json::{Value, json};
use std::path::Path;

/// Return the normal page metadata with HTML in place of columns and rows.
/// Export is explicit because the document includes the caller's SQL and bindings.
pub fn query_report(
    db: &Path,
    scope: &str,
    pin: Option<&str>,
    request: Request,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> Result<Value> {
    let Request::Query {
        sql,
        params,
        limit,
        cursor,
    } = &request
    else {
        return Err(Error::invalid("Use a query to export a result page"));
    };
    let mut replay = json!({"sql":sql, "limit":limit.unwrap_or(50)});
    if let Some(value) = params {
        replay["params"] = value.clone();
    }
    if let Some(value) = cursor {
        replay["cursor"] = json!(value);
    }
    let mut page = read(db, scope, pin, request, cancelled)?;
    replay["snapshot"] = page["source_sha256"].clone();
    let html = render(&page, &replay);
    let obj = page.as_object_mut().unwrap();
    obj.remove("columns");
    obj.remove("rows");
    page["html"] = Value::String(html);
    if compact(&page).len() >= MAX_OUTPUT {
        return Err(Error::new(
            "result_too_large",
            "Reduce the page limit, columns or bindings for HTML export",
        ));
    }
    Ok(page)
}

fn render(page: &Value, replay: &Value) -> String {
    let mut table = String::new();
    for column in page["columns"].as_array().unwrap() {
        table.push_str("<th scope=col>");
        table.push_str(&escape(column.as_str().unwrap()));
        table.push_str("</th>");
    }
    table.push_str("</tr></thead><tbody>");
    for row in page["rows"].as_array().unwrap() {
        table.push_str("<tr>");
        for cell in row.as_array().unwrap() {
            table.push_str("<td>");
            match cell {
                Value::Null => table.push_str("<em>NULL</em>"),
                Value::String(s) => table.push_str(&escape(s)),
                _ => table.push_str(&cell.to_string()),
            }
            table.push_str("</td>");
        }
        table.push_str("</tr>");
    }
    let status = if page["truncated"] == true {
        "More rows available"
    } else if page["returned"] == 0 {
        "No matching rows on this page"
    } else {
        "End of query results"
    };
    let more = page["next_cursor"]
        .as_str()
        .map_or_else(String::new, |cursor| {
            format!("<p>Next cursor</p><code>{}</code>", escape(cursor))
        });
    format!(
        include_str!("query_report.html"),
        scope = escape(page["scope"].as_str().unwrap()),
        version = escape(page["version"].as_str().unwrap()),
        pin = escape(page["source_sha256"].as_str().unwrap()),
        count = page["returned"],
        status = status,
        table = table,
        next = escape(page["next"].as_str().unwrap_or_default()),
        more = more,
        replay = escape(&format!("{replay:#}"))
    )
}
