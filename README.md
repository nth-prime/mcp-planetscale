# mcp-planetscale

A Rust binary MCP (Model Context Protocol) server that gives any MCP-compatible host read/write access to a PlanetScale (MySQL-compatible) database over stdio.

## How it works

The binary reads newline-delimited JSON-RPC 2.0 from stdin and writes responses to stdout. An MCP host starts the process, performs a capability handshake, and then calls tools by name. No HTTP server, no ports, no daemon - just a process with pipes.

The database connection is lazy: the binary responds to the MCP handshake instantly and only connects to PlanetScale on the first actual tool call.

## Prerequisites

- [Rust](https://rustup.rs) (stable)
- A PlanetScale database with a set of credentials (username + password, or a full connection string from the dashboard)

## Build

```powershell
cargo build --release
```

The binary is written to:

On Linux/macOS:

```text
target/release/mcp-planetscale
```

On Windows:

```text
target\release\mcp-planetscale.exe
```

## Configuration

Credentials are supplied exclusively via environment variables - no config files and no `.env` files. This keeps secrets out of the filesystem and version control.

### Option A - Single connection string (recommended)

Get this from the PlanetScale dashboard under **Connect -> Connect with: General**.

```text
DATABASE_URL=mysql://username:password@aws.connect.psdb.cloud:3306/database_name?sslaccept=strict
```

### Option B - Individual variables

```text
PS_USERNAME=your_username
PS_PASSWORD=your_password
PS_DATABASE=your_database_name
PS_HOST=aws.connect.psdb.cloud     # optional, this is the default
PS_PORT=3306                       # optional, defaults to 3306
```

TLS is always enabled regardless of which option is used. The `sslaccept=strict` query parameter in `DATABASE_URL` is parsed and ignored by this server, because TLS is enforced unconditionally via the MySQL driver's `SslOpts`.

## Registering with an MCP host

Register the built binary in your MCP host config and provide credentials through environment variables. The exact config format depends on the host, but the server contract is the same: start the binary and pass `DATABASE_URL` or the individual `PS_*` variables.

Generic example:

```json
{
  "command": "/absolute/path/to/mcp-planetscale",
  "env": {
    "DATABASE_URL": "mysql://user:password@aws.connect.psdb.cloud:3306/dbname?sslaccept=strict"
  }
}
```

### Claude Code example

Use the Claude Code CLI to register the server. This writes to `~/.claude.json`.

```powershell
claude mcp add planetscale `
  "<absolute-path-to-binary>" `
  --scope user `
  -e DATABASE_URL="mysql://user:password@aws.connect.psdb.cloud:3306/dbname?sslaccept=strict"
```

After registering, reload your Claude Code session (`Ctrl+Shift+P` -> `Developer: Reload Window` in VS Code).

Verify registration:

```powershell
claude mcp list
```

### Codex / OpenAI agents example

Add an entry to your MCP host config:

```json
{
  "command": "/absolute/path/to/mcp-planetscale",
  "env": {
    "DATABASE_URL": "mysql://user:password@aws.connect.psdb.cloud:3306/dbname?sslaccept=strict"
  }
}
```

## Available tools

| Tool | Description |
|---|---|
| `query` | Execute a read-only statement: SELECT, SHOW, EXPLAIN, DESCRIBE, WITH. Returns rows as a JSON array. |
| `execute` | Execute a write statement: INSERT, UPDATE, DELETE, CREATE, ALTER, DROP, TRUNCATE. Returns affected row count and last insert ID. |
| `list_tables` | List all tables in the connected database. |
| `describe_table` | Show column definitions for a table (name, type, nullability, key, default, extra). |
| `show_create_table` | Return the full CREATE TABLE DDL for a table. |
| `show_indexes` | List all indexes on a table including primary keys and unique constraints. |
| `list_databases` | List all databases visible to the current user. |
| `table_status` | Show table metadata: engine, estimated row count, data/index size, timestamps. Accepts an optional `like` pattern. |

The `query` tool enforces read-only access - it rejects any statement that does not begin with `SELECT`, `SHOW`, `EXPLAIN`, `DESCRIBE`, or `WITH`. Use `execute` for anything that modifies data or schema.

Table name arguments (`describe_table`, `show_create_table`, `show_indexes`) are validated to contain only alphanumeric characters and underscores, preventing SQL injection in contexts where parameterized queries are not applicable.

## Project layout

```text
mcp-planetscale/
|-- src/
|   `-- main.rs          # entire server - single flat file
|-- Cargo.toml
|-- Cargo.lock
|-- .env.example         # credential reference (safe to commit)
|-- .gitignore
`-- README.md
```

## Security notes

- Credentials are never read from disk at runtime - environment variables only.
- `.env.example` is a reference document; no `.env` file is loaded.
- The `query` tool is restricted to read statements by inspecting the first keyword.
- Identifier arguments are validated against an allowlist of safe characters before being interpolated into SQL.
- TLS is always enforced for the PlanetScale connection.
- The binary runs with whatever OS-level permissions the MCP host grants it. Treat `DATABASE_URL` as a secret of the same sensitivity as your database password.
