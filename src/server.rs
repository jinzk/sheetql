use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use serde_json::{Value as JsonValue, json};

use crate::database::Schema;
use crate::engine::{self, QueryResult};
use crate::error::Error;
use crate::printer::{self, OutputFormat};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Serve a JSONL protocol on stdin/stdout: one request per line, one response
/// per line. Returns on stdin EOF or an `{"op":"exit"}` request.
pub fn run(schema: &mut Schema, export_root: Option<&str>) -> Result<(), Error> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();

    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => return Err(format!("Cannot read request: {error}").into()),
        }
        if line.len() > MAX_REQUEST_BYTES {
            write_response(
                &mut output,
                &error_response(
                    "invalid_request",
                    format!("Request exceeds the {} byte limit", MAX_REQUEST_BYTES),
                ),
            )?;
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }

        let request: JsonValue = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                write_response(
                    &mut output,
                    &error_response("invalid_json", format!("Invalid JSON: {error}")),
                )?;
                continue;
            }
        };

        let request_id = request.get("id").cloned();
        let response = match handle_request(schema, &request, export_root) {
            Outcome::Respond(response) => response,
            Outcome::Exit => {
                let response = add_id(json!({ "ok": true }), request_id.as_ref());
                write_response(&mut output, &response)?;
                return Ok(());
            }
        };
        write_response(&mut output, &add_id(response, request_id.as_ref()))?;
    }
    Ok(())
}

enum Outcome {
    Respond(JsonValue),
    Exit,
}

/// Handle a single request.
fn handle_request(schema: &mut Schema, request: &JsonValue, export_root: Option<&str>) -> Outcome {
    let op = request.get("op").and_then(JsonValue::as_str).unwrap_or("");
    match op {
        "query" => Outcome::Respond(handle_query(schema, request)),
        "list" => Outcome::Respond(handle_list(schema)),
        "export" => Outcome::Respond(handle_export(schema, request, export_root)),
        "exit" => Outcome::Exit,
        _ => Outcome::Respond(error_response(
            "invalid_request",
            format!("Unknown op `{op}`, expected one of: query, list, export, exit"),
        )),
    }
}

fn handle_query(schema: &mut Schema, request: &JsonValue) -> JsonValue {
    let sql = request.get("sql").and_then(JsonValue::as_str).unwrap_or("");
    if sql.is_empty() {
        return error_response("invalid_request", "query requires a non-empty `sql`");
    }

    let format = request
        .get("format")
        .and_then(JsonValue::as_str)
        .unwrap_or("json");
    let output_format = match printer::OutputFormat::parse(format) {
        Some(output_format) => output_format,
        None => {
            return error_response(
                "invalid_request",
                format!("Unknown format `{format}`, expected one of: json, csv, yaml, table"),
            );
        }
    };

    let db = request.get("db").and_then(JsonValue::as_str);
    let start = Instant::now();
    let result = run_query_with_db(schema, sql, db);
    respond_with_result(
        result,
        "query_error",
        start.elapsed().as_millis() as u64,
        |result| {
            let rows: Vec<Vec<JsonValue>> = result
                .rows
                .iter()
                .map(|row| row.iter().map(printer::value_to_json).collect())
                .collect();
            let text = printer::render(output_format, &result.columns, &result.rows);
            json!({
                "ok": true,
                "columns": result.columns,
                "rows": rows,
                "text": text,
                "stats": {
                    "elapsed_ms": result.stats.elapsed_ms,
                    "input_rows": result.stats.input_rows,
                    "output_rows": result.stats.output_rows,
                },
            })
        },
    )
}

fn handle_list(schema: &Schema) -> JsonValue {
    let databases: Vec<JsonValue> = schema
        .databases
        .iter()
        .map(|database| {
            let tables: Vec<JsonValue> = database
                .tables
                .iter()
                .map(|table| json!({ "name": table.name, "columns": table.columns }))
                .collect();
            json!({ "name": database.name, "tables": tables })
        })
        .collect();
    json!({
        "ok": true,
        "data": {
            "current": schema.current_database(),
            "databases": databases,
        }
    })
}

fn handle_export(schema: &mut Schema, request: &JsonValue, export_root: Option<&str>) -> JsonValue {
    let sql = request.get("sql").and_then(JsonValue::as_str).unwrap_or("");
    if sql.is_empty() {
        return error_response("invalid_request", "export requires a non-empty `sql`");
    }
    let path = request
        .get("path")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    if path.is_empty() {
        return error_response("invalid_request", "export requires a `path`");
    }
    let overwrite = request
        .get("overwrite")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let export_path = match resolve_export_path(path, export_root) {
        Ok(path) => path,
        Err(error) => return error_response("invalid_request", error.to_string()),
    };

    let db = request.get("db").and_then(JsonValue::as_str);
    let start = Instant::now();
    let result = run_query_with_db(schema, sql, db);
    respond_with_result(
        result,
        "export_error",
        start.elapsed().as_millis() as u64,
        |result| {
            let content = printer::render(OutputFormat::Csv, &result.columns, &result.rows);
            match write_export(&export_path, &content, overwrite) {
                Ok(()) => json!({ "ok": true, "path": export_path.to_string_lossy() }),
                Err(error) => error_response("export_error", error.to_string()),
            }
        },
    )
}

/// Run a query, optionally scoped to `db` for this request only. The process
/// wide `USE` state is restored afterwards. `INTO OUTFILE` clauses are
/// rejected: file writes must go through the sandboxed `export` op.
fn run_query_with_db(
    schema: &mut Schema,
    sql: &str,
    db: Option<&str>,
) -> Result<QueryResult, Error> {
    let (sql, outfile) = engine::split_outfile(sql);
    if outfile.is_some() {
        return Err("INTO OUTFILE is not supported over the server protocol; \
                    use the `export` op instead"
            .to_string()
            .into());
    }
    let previous = schema.current_database().map(str::to_string);
    if let Some(db) = db {
        schema.set_current_database(db)?;
    }
    let result = engine::run_query(schema, &sql);
    match previous {
        Some(previous) => {
            let _ = schema.set_current_database(&previous);
        }
        None => schema.clear_current_database(),
    }
    result
}

fn respond_with_result(
    result: Result<QueryResult, Error>,
    error_code: &str,
    elapsed_ms: u64,
    ok: impl FnOnce(&QueryResult) -> JsonValue,
) -> JsonValue {
    match result {
        Ok(result) => {
            let mut response = ok(&result);
            response["elapsed_ms"] = json!(elapsed_ms);
            response
        }
        Err(error) => {
            let mut response = error_response(error_code, error.to_string());
            response["elapsed_ms"] = json!(elapsed_ms);
            response
        }
    }
}

fn write_export(path: &Path, content: &str, overwrite: bool) -> Result<(), Error> {
    if overwrite {
        return std::fs::write(path, content).map_err(|error| {
            Error::message(format!("Cannot write file `{}`: {error}", path.display()))
        });
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                format!("Output file `{}` already exists", path.display())
            } else {
                format!("Cannot write file `{}`: {error}", path.display())
            }
        })?;
    file.write_all(content.as_bytes())
        .map_err(|error| Error::message(format!("Cannot write file `{}`: {error}", path.display())))
}

fn resolve_export_path(path: &str, export_root: Option<&str>) -> Result<PathBuf, Error> {
    let requested = Path::new(path);
    let Some(root) = export_root else {
        return Ok(requested.to_path_buf());
    };
    if requested.is_absolute()
        || requested
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("Export path must be relative and cannot contain `..`"
            .to_string()
            .into());
    }
    let root = Path::new(root);
    let joined = root.join(requested);

    // Existing symlinks must not provide an escape hatch from the configured root.
    if joined.exists() {
        let root = root
            .canonicalize()
            .map_err(|error| format!("Cannot resolve export root `{}`: {error}", root.display()))?;
        let target = joined.canonicalize().map_err(|error| {
            format!("Cannot resolve export path `{}`: {error}", joined.display())
        })?;
        if !target.starts_with(&root) {
            return Err("Export path must stay within the export root"
                .to_string()
                .into());
        }
    }

    Ok(joined)
}

fn write_response(output: &mut impl Write, response: &JsonValue) -> Result<(), Error> {
    let line = serde_json::to_string(response)
        .map_err(|error| format!("Cannot serialize response: {error}"))?;
    writeln!(output, "{line}").map_err(|error| format!("Cannot write response: {error}"))?;
    output
        .flush()
        .map_err(|error| Error::message(format!("Cannot flush response: {error}")))
}

fn error_response(code: &str, error: impl Into<String>) -> JsonValue {
    json!({ "ok": false, "code": code, "error": error.into() })
}

fn add_id(mut response: JsonValue, id: Option<&JsonValue>) -> JsonValue {
    if let Some(id) = id {
        response["id"] = id.clone();
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value;
    use serde_json::json;

    fn respond(schema: &mut Schema, request: &JsonValue) -> JsonValue {
        match handle_request(schema, request, None) {
            Outcome::Respond(response) => response,
            Outcome::Exit => panic!("unexpected exit outcome"),
        }
    }

    fn schema() -> Schema {
        let mut schema = Schema::new();
        let mut database = crate::database::Database::named("data_sales_csv");
        database.add_table(crate::database::Table {
            name: "people".to_string(),
            columns: vec!["id".to_string(), "name".to_string(), "city".to_string()],
            rows: vec![
                vec![
                    Value::Int(1),
                    Value::Text("alice".to_string()),
                    Value::Text("LA".to_string()),
                ],
                vec![
                    Value::Int(2),
                    Value::Text("bob".to_string()),
                    Value::Text("NY".to_string()),
                ],
                vec![Value::Int(3), Value::Text("carol".to_string()), Value::Null],
            ],
        });
        schema.add_database(database);
        schema
    }

    #[test]
    fn query_rejects_into_outfile_writes() {
        let mut schema = schema();
        let path = std::env::temp_dir().join(format!("sheetql_srv_out_{}.csv", std::process::id()));
        let path = path.to_string_lossy().into_owned();
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": format!("SELECT 1 AS x INTO OUTFILE '{path}'") }),
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"].as_str().unwrap().contains("INTO OUTFILE"),
            "got: {response}"
        );
        assert!(
            !std::path::Path::new(&path).exists(),
            "no file may be written"
        );
        // The export op remains available for controlled writes.
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn query_returns_rows_and_text() {
        let mut schema = schema();
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": "SELECT name, city FROM people ORDER BY id" }),
        );
        assert_eq!(response["ok"], true);
        assert_eq!(response["columns"], json!(["name", "city"]));
        assert_eq!(
            response["rows"],
            json!([["alice", "LA"], ["bob", "NY"], ["carol", null]])
        );
        assert!(response["text"].as_str().is_some());
        assert!(response["elapsed_ms"].as_u64().is_some());
    }

    #[test]
    fn query_error_does_not_panic() {
        let mut schema = schema();
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": "SELECT nope FROM missing" }),
        );
        assert_eq!(response["ok"], false);
        assert!(response["error"].as_str().is_some());
    }

    #[test]
    fn query_with_db_is_scoped_to_the_request() {
        let mut schema = schema();
        schema
            .set_current_database("data_sales_csv")
            .expect("database exists");
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": "SELECT name FROM people ORDER BY id", "db": "data_sales_csv" }),
        );
        assert_eq!(response["ok"], true);
        assert_eq!(schema.current_database(), Some("data_sales_csv"));
    }

    #[test]
    fn query_with_unknown_db_fails() {
        let mut schema = schema();
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": "SELECT 1", "db": "nope" }),
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("Unknown database")
        );
    }

    #[test]
    fn query_with_unknown_format_fails() {
        let mut schema = schema();
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": "SELECT 1", "format": "xml" }),
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("Unknown format")
        );
    }

    #[test]
    fn query_without_sql_fails() {
        let mut schema = schema();
        let response = respond(&mut schema, &json!({ "op": "query" }));
        assert_eq!(response["ok"], false);
    }

    #[test]
    fn exit_op_returns_exit_outcome() {
        let mut schema = schema();
        assert!(matches!(
            handle_request(&mut schema, &json!({ "op": "exit" }), None),
            Outcome::Exit
        ));
    }

    #[test]
    fn missing_op_reports_unknown_op() {
        let mut schema = schema();
        let response = respond(&mut schema, &json!({ "sql": "SELECT 1" }));
        assert_eq!(response["ok"], false);
        assert_eq!(response["code"], "invalid_request");
        assert!(response["error"].as_str().unwrap().contains("Unknown op"));
    }

    #[test]
    fn export_root_rejects_absolute_and_parent_paths() {
        let mut schema = schema();
        // Use a platform-native absolute path: `C:\out.csv` is only absolute
        // on Windows, and `/out.csv` only on Unix.
        let absolute = std::env::temp_dir().join("sheetql_export_absolute.csv");
        let absolute = absolute.to_str().expect("temp path is utf-8");
        for path in ["../out.csv", absolute] {
            let response = match handle_request(
                &mut schema,
                &json!({ "op": "export", "sql": "SELECT 1", "path": path }),
                Some("exports"),
            ) {
                Outcome::Respond(response) => response,
                Outcome::Exit => panic!("unexpected exit outcome"),
            };
            assert_eq!(response["ok"], false);
            assert_eq!(response["code"], "invalid_request");
        }
    }

    #[test]
    fn request_id_is_echoed_in_server_response() {
        let mut schema = schema();
        let response = match handle_request(&mut schema, &json!({ "id": 7, "op": "list" }), None) {
            Outcome::Respond(response) => response,
            Outcome::Exit => panic!("unexpected exit outcome"),
        };
        let response = add_id(response, Some(&json!(7)));
        assert_eq!(response["id"], 7);
    }

    #[test]
    fn query_scoping_restores_previous_database_even_on_error() {
        let mut schema = schema();
        schema
            .set_current_database("data_sales_csv")
            .expect("database exists");
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": "SELECT nope FROM missing", "db": "data_sales_csv" }),
        );
        assert_eq!(response["ok"], false);
        assert_eq!(schema.current_database(), Some("data_sales_csv"));
    }

    #[test]
    fn query_scoping_with_no_previous_database_stays_none() {
        let mut schema = schema();
        let response = respond(
            &mut schema,
            &json!({ "op": "query", "sql": "SELECT name FROM people ORDER BY id", "db": "data_sales_csv" }),
        );
        assert_eq!(response["ok"], true);
        assert_eq!(schema.current_database(), None);
    }

    #[test]
    fn list_reports_databases_tables_and_columns() {
        let mut schema = schema();
        let response = respond(&mut schema, &json!({ "op": "list" }));
        assert_eq!(response["ok"], true);
        assert_eq!(response["data"]["current"], serde_json::Value::Null);
        assert_eq!(
            response["data"]["databases"][0]["name"],
            json!("data_sales_csv")
        );
        assert_eq!(
            response["data"]["databases"][0]["tables"][0]["name"],
            json!("people")
        );
        assert_eq!(
            response["data"]["databases"][0]["tables"][0]["columns"],
            json!(["id", "name", "city"])
        );
    }

    #[test]
    fn export_writes_csv_and_respects_overwrite() {
        let mut schema = schema();
        let path = std::env::temp_dir().join(format!("sheetql_export_{}.csv", std::process::id()));
        let path = path.to_string_lossy().into_owned();
        let response = respond(
            &mut schema,
            &json!({ "op": "export", "sql": "SELECT name, city FROM people ORDER BY id", "path": path }),
        );
        assert_eq!(response["ok"], true);
        let content = std::fs::read_to_string(&path).expect("file written");
        assert!(content.starts_with("name,city\n"));
        assert!(content.contains("alice,LA"));
        assert!(content.contains("carol,NULL"));
        assert!(content.contains("bob,NY"));

        let again = respond(
            &mut schema,
            &json!({ "op": "export", "sql": "SELECT 1 AS x", "path": path, "overwrite": true }),
        );
        assert_eq!(again["ok"], true);

        let no_overwrite = respond(
            &mut schema,
            &json!({ "op": "export", "sql": "SELECT 1 AS x", "path": path, "overwrite": false }),
        );
        assert_eq!(no_overwrite["ok"], false);
        assert!(
            no_overwrite["error"]
                .as_str()
                .unwrap()
                .contains("already exists")
        );

        let default_no_overwrite = respond(
            &mut schema,
            &json!({ "op": "export", "sql": "SELECT 1 AS x", "path": path }),
        );
        assert_eq!(default_no_overwrite["ok"], false);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn export_without_sql_or_path_fails() {
        let mut schema = schema();
        assert_eq!(
            respond(&mut schema, &json!({ "op": "export", "path": "x.csv" }))["ok"],
            false
        );
        assert_eq!(
            respond(&mut schema, &json!({ "op": "export", "sql": "SELECT 1" }))["ok"],
            false
        );
    }

    #[test]
    fn unknown_op_returns_error() {
        let mut schema = schema();
        let response = respond(&mut schema, &json!({ "op": "frobnicate" }));
        assert_eq!(response["ok"], false);
        assert!(response["error"].as_str().unwrap().contains("Unknown op"));
    }

    #[test]
    fn export_uses_csv_format_even_for_quoted_values() {
        let mut schema = schema();
        let path =
            std::env::temp_dir().join(format!("sheetql_export_quote_{}.csv", std::process::id()));
        let path = path.to_string_lossy().into_owned();
        let response = respond(
            &mut schema,
            &json!({ "op": "export", "sql": "SELECT 'a,b' AS x", "path": path }),
        );
        assert_eq!(response["ok"], true);
        let content = std::fs::read_to_string(&path).expect("file written");
        assert_eq!(content, "x\n\"a,b\"\n");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn response_serializes_as_single_line() {
        let mut schema = schema();
        let response = respond(&mut schema, &json!({ "op": "list" }));
        let line = serde_json::to_string(&response).expect("serializes");
        assert!(!line.contains('\n'));
        assert!(line.starts_with("{\""));
    }
}
