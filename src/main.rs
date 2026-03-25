// MCP stdio server — PlanetScale / MySQL
// Reads newline-delimited JSON-RPC 2.0 from stdin, writes responses to stdout.
// Credentials: DATABASE_URL env var (preferred) or PS_HOST/PS_USERNAME/PS_PASSWORD/PS_DATABASE.
// Credentials must be supplied as environment variables — no .env file support.

use std::env;
use std::io::{self, BufRead, BufWriter, Write};

use mysql::prelude::*;
use mysql::{OptsBuilder, Pool, PooledConn, Row, SslOpts};
use serde::Deserialize;
use serde_json::{json, Value};

// No .env loading — credentials must come from the process environment.

// ---------------------------------------------------------------------------
// JSON-RPC helpers
// ---------------------------------------------------------------------------

fn send(out: &mut impl Write, msg: Value) {
    let _ = writeln!(out, "{}", serde_json::to_string(&msg).unwrap_or_default());
    let _ = out.flush();
}

fn ok_response(id: Option<Value>, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn err_response(id: Option<Value>, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Wrap a result value in the MCP tool-call content envelope.
fn mcp_content(text: String, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error
    })
}

// ---------------------------------------------------------------------------
// MySQL value → serde_json::Value
// ---------------------------------------------------------------------------

fn mysql_val(v: mysql::Value) -> Value {
    use mysql::Value::*;
    match v {
        NULL => Value::Null,
        Bytes(b) => match String::from_utf8(b) {
            Ok(s) => Value::String(s),
            Err(e) => Value::String(format!("<binary: {} bytes>", e.into_bytes().len())),
        },
        Int(i) => json!(i),
        UInt(u) => json!(u),
        Float(f) => json!(f as f64),
        Double(d) => json!(d),
        Date(yr, mo, da, h, mi, s, us) => Value::String(format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}",
            yr, mo, da, h, mi, s, us
        )),
        Time(neg, days, h, m, s, us) => Value::String(format!(
            "{}{:02}:{:02}:{:02}.{:06}",
            if neg { "-" } else { "" },
            days as u64 * 24 + h as u64,
            m,
            s,
            us
        )),
    }
}

fn rows_to_json(rows: Vec<Row>) -> Value {
    let count = rows.len();
    let data: Vec<Value> = rows
        .into_iter()
        .map(|mut row| {
            // Collect column names before mutably borrowing row for take()
            let cols: Vec<String> = row
                .columns_ref()
                .iter()
                .map(|c| c.name_str().to_string())
                .collect();
            let mut obj = serde_json::Map::new();
            for (i, name) in cols.into_iter().enumerate() {
                let v = row
                    .take::<mysql::Value, usize>(i)
                    .unwrap_or(mysql::Value::NULL);
                obj.insert(name, mysql_val(v));
            }
            Value::Object(obj)
        })
        .collect();
    json!({"rows": data, "row_count": count})
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

fn run_query(conn: &mut PooledConn, sql: &str) -> Result<Value, String> {
    conn.query(sql)
        .map(rows_to_json)
        .map_err(|e| e.to_string())
}

/// Allow only simple alphanumeric + underscore identifiers to prevent injection
/// in DESCRIBE / SHOW statements where parameterised queries aren't applicable.
fn validate_identifier(name: &str) -> Result<(), String> {
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err(format!("Invalid identifier '{}'. Only letters, digits and underscores are allowed.", name));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tool dispatch
// ---------------------------------------------------------------------------

fn dispatch(conn: &mut PooledConn, tool: &str, args: &Value) -> Result<Value, String> {
    match tool {
        // ── Read ─────────────────────────────────────────────────────────────
        "query" => {
            let sql = args["sql"].as_str().ok_or("Missing required argument: sql")?;
            let first = sql
                .trim()
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_lowercase();
            if !["select", "show", "explain", "describe", "desc", "with"]
                .contains(&first.as_str())
            {
                return Err(
                    "The query tool only accepts SELECT / SHOW / EXPLAIN / DESCRIBE / WITH. \
                     Use execute for INSERT, UPDATE, DELETE, or DDL."
                        .into(),
                );
            }
            run_query(conn, sql)
        }

        // ── Write ─────────────────────────────────────────────────────────────
        "execute" => {
            let sql = args["sql"].as_str().ok_or("Missing required argument: sql")?;
            conn.query_drop(sql).map_err(|e| e.to_string())?;
            let affected = conn.affected_rows();
            let last_id = conn.last_insert_id();
            Ok(json!({
                "affected_rows": affected,
                "last_insert_id": last_id,
                "message": format!("{} row(s) affected", affected)
            }))
        }

        // ── Schema inspection ─────────────────────────────────────────────────
        "list_tables" => run_query(conn, "SHOW TABLES"),

        "describe_table" => {
            let t = args["table"].as_str().ok_or("Missing required argument: table")?;
            validate_identifier(t)?;
            run_query(conn, &format!("DESCRIBE `{}`", t))
        }

        "show_create_table" => {
            let t = args["table"].as_str().ok_or("Missing required argument: table")?;
            validate_identifier(t)?;
            run_query(conn, &format!("SHOW CREATE TABLE `{}`", t))
        }

        "show_indexes" => {
            let t = args["table"].as_str().ok_or("Missing required argument: table")?;
            validate_identifier(t)?;
            run_query(conn, &format!("SHOW INDEX FROM `{}`", t))
        }

        "list_databases" => run_query(conn, "SHOW DATABASES"),

        "table_status" => {
            let sql = match args.get("like").and_then(|v| v.as_str()) {
                Some(pat) => {
                    if !pat
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '%' | '-'))
                    {
                        return Err("Invalid LIKE pattern. Use alphanumeric characters, underscores, hyphens, and % wildcards.".into());
                    }
                    format!("SHOW TABLE STATUS LIKE '{}'", pat)
                }
                None => "SHOW TABLE STATUS".to_string(),
            };
            run_query(conn, &sql)
        }

        _ => Err(format!("Unknown tool: '{}'", tool)),
    }
}

// ---------------------------------------------------------------------------
// MCP tool manifest
// ---------------------------------------------------------------------------

fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "query",
                "description": "Execute a read-only SQL statement (SELECT, SHOW, EXPLAIN, DESCRIBE, WITH). Returns all rows as a JSON array of objects.",
                "inputSchema": {
                    "type": "object",
                    "required": ["sql"],
                    "properties": {
                        "sql": {
                            "type": "string",
                            "description": "The SQL query to execute. Must be a read statement."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "execute",
                "description": "Execute a write SQL statement: INSERT, UPDATE, DELETE, CREATE TABLE, ALTER TABLE, DROP TABLE, TRUNCATE, or any other DDL/DML. Returns affected row count and last insert ID.",
                "inputSchema": {
                    "type": "object",
                    "required": ["sql"],
                    "properties": {
                        "sql": {
                            "type": "string",
                            "description": "The SQL statement to execute."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "list_tables",
                "description": "List all tables in the currently connected database.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "describe_table",
                "description": "Show column definitions for a table: column name, data type, nullability, key type, default value, and extra info (e.g. auto_increment).",
                "inputSchema": {
                    "type": "object",
                    "required": ["table"],
                    "properties": {
                        "table": {
                            "type": "string",
                            "description": "Table name. Alphanumeric characters and underscores only."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "show_create_table",
                "description": "Return the full CREATE TABLE DDL statement for a table, including all columns, constraints, and indexes.",
                "inputSchema": {
                    "type": "object",
                    "required": ["table"],
                    "properties": {
                        "table": {
                            "type": "string",
                            "description": "Table name."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "show_indexes",
                "description": "List all indexes on a table, including primary keys, unique constraints, and secondary indexes, with column membership and cardinality.",
                "inputSchema": {
                    "type": "object",
                    "required": ["table"],
                    "properties": {
                        "table": {
                            "type": "string",
                            "description": "Table name."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "list_databases",
                "description": "List all databases visible to the current user on this server.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "table_status",
                "description": "Show table metadata for the current database: storage engine, estimated row count, data/index size, auto-increment value, and creation/update timestamps.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "like": {
                            "type": "string",
                            "description": "Optional LIKE pattern to filter tables (e.g. 'order%'). Supports % wildcard."
                        }
                    },
                    "additionalProperties": false
                }
            }
        ]
    })
}

// ---------------------------------------------------------------------------
// Connection pool
// ---------------------------------------------------------------------------

/// Parse a mysql:// URL manually so we can always apply SslOpts and safely
/// ignore any query parameters (e.g. sslaccept=strict) the crate doesn't know.
fn opts_from_url(url: &str) -> Result<OptsBuilder, Box<dyn std::error::Error>> {
    let rest = url
        .strip_prefix("mysql://")
        .ok_or("DATABASE_URL must start with mysql://")?;

    let (userinfo, hostpath) = rest
        .split_once('@')
        .ok_or("DATABASE_URL: missing '@'")?;

    let (user, pass) = userinfo
        .split_once(':')
        .ok_or("DATABASE_URL: missing ':' between user and password")?;

    // Drop any query string before splitting host/db
    let hostpath = hostpath.split('?').next().unwrap_or(hostpath);

    let (hostport, db) = hostpath
        .split_once('/')
        .ok_or("DATABASE_URL: missing '/<database>'")?;

    let (host, port) = match hostport.split_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().unwrap_or(3306)),
        None => (hostport, 3306u16),
    };

    Ok(OptsBuilder::new()
        .ip_or_hostname(Some(host.to_owned()))
        .tcp_port(port)
        .user(Some(user.to_owned()))
        .pass(Some(pass.to_owned()))
        .db_name(Some(db.to_owned()))
        .ssl_opts(SslOpts::default()))
}

fn connect() -> Result<Pool, Box<dyn std::error::Error>> {
    // Prefer a single DATABASE_URL (PlanetScale provides this in the dashboard).
    if let Ok(url) = env::var("DATABASE_URL") {
        return Ok(Pool::new(opts_from_url(&url)?)?);
    }

    // Fall back to individual variables.
    let host = env::var("PS_HOST")
        .or_else(|_| env::var("DB_HOST"))
        .unwrap_or_else(|_| "aws.connect.psdb.cloud".into());

    let user = env::var("PS_USERNAME")
        .or_else(|_| env::var("DB_USER"))
        .map_err(|_| "Set DATABASE_URL  or  PS_USERNAME + PS_PASSWORD + PS_DATABASE")?;

    let pass = env::var("PS_PASSWORD")
        .or_else(|_| env::var("DB_PASSWORD"))
        .map_err(|_| "Set DATABASE_URL  or  PS_USERNAME + PS_PASSWORD + PS_DATABASE")?;

    let db = env::var("PS_DATABASE")
        .or_else(|_| env::var("DB_NAME"))
        .map_err(|_| "Set DATABASE_URL  or  PS_USERNAME + PS_PASSWORD + PS_DATABASE")?;

    let port: u16 = env::var("PS_PORT")
        .or_else(|_| env::var("DB_PORT"))
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3306);

    let opts = OptsBuilder::new()
        .ip_or_hostname(Some(host))
        .tcp_port(port)
        .user(Some(user))
        .pass(Some(pass))
        .db_name(Some(db))
        .ssl_opts(SslOpts::default()); // required by PlanetScale

    Ok(Pool::new(opts)?)
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Rpc {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

fn main() {
    // Pool is created lazily on the first tool call so the process starts
    // instantly and responds to `initialize` before touching the network.
    let mut pool: Option<Pool> = None;

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) if !l.trim().is_empty() => l,
            Ok(_) => continue,
            Err(_) => break,
        };

        let rpc: Rpc = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                send(
                    &mut out,
                    json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {"code": -32700, "message": format!("Parse error: {}", e)}
                    }),
                );
                continue;
            }
        };

        let id = rpc.id.clone();

        let response = match rpc.method.as_str() {
            "initialize" => ok_response(
                id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "mcp-planetscale", "version": "1.0.0"}
                }),
            ),

            // Notifications: no response required.
            m if m.starts_with("notifications/") => continue,

            "ping" => ok_response(id, json!({})),

            "tools/list" => ok_response(id, tools_list()),

            "tools/call" => {
                let tool_name = rpc.params["name"].as_str().unwrap_or("");
                let args = &rpc.params["arguments"];

                // Connect on first use; reuse the pool for subsequent calls.
                if pool.is_none() {
                    match connect() {
                        Ok(p) => pool = Some(p),
                        Err(e) => {
                            let response = ok_response(
                                id,
                                mcp_content(format!("Configuration error: {}", e), true),
                            );
                            send(&mut out, response);
                            continue;
                        }
                    }
                }

                match pool.as_ref().unwrap().get_conn() {
                    Err(e) => ok_response(
                        id,
                        mcp_content(format!("Connection error: {}", e), true),
                    ),
                    Ok(mut conn) => match dispatch(&mut conn, tool_name, args) {
                        Ok(v) => ok_response(
                            id,
                            mcp_content(
                                serde_json::to_string_pretty(&v).unwrap_or_default(),
                                false,
                            ),
                        ),
                        Err(e) => ok_response(id, mcp_content(format!("Error: {}", e), true)),
                    },
                }
            }

            _ => err_response(id, -32601, "Method not found"),
        };

        send(&mut out, response);
    }
}
