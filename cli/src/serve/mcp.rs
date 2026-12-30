//! MCP, the protocol that lets an agent such as Claude use the server: `POST /mcp` on the
//! address of the admin pages.
//!
//! It is JSON-RPC, one request and one answer, and nothing is kept between requests. An agent
//! sends the token of a role, and may do what that role may do. Without users there is no
//! token, as everyone who can connect may do everything.
//!
//! Two revisions of the protocol are answered. Until 2025-11-25 a client starts with
//! `initialize`. Since 2026-07-28 there is no such start: each request says its version in
//! `_meta`, and `server/discover` says what the server can do.

use std::time::SystemTime;

use axum::{
    Json,
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use super::{
    insights::{self, Order, Wanted},
    query::{self, Query, Refused},
    refused_logins,
    server::Server,
};

/// The revisions that start with `initialize`, the newest first.
const WITH_START: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The revision where each request stands alone.
const ALONE: &str = "2026-07-28";

/// Where a request of [`ALONE`] says its version, and what the client can do.
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

/// The most that one request may be, such as a script that creates the tables.
const MAX_BODY: usize = 16 << 20;

/// Rows of one result that an agent gets. It pays for each, and can ask for fewer.
const MAX_ROWS: usize = 200;

/// Statements that `insights` shows, if the agent does not say how many. It pays for each.
const STATEMENTS: usize = 20;

/// The most that it may ask for.
const MOST_STATEMENTS: usize = 200;

/// How long a client may keep what `server/discover` and `tools/list` said: it is the same
/// until the server is another version.
const KEEP_MS: u64 = 300_000;

/// What statements work, as the binary was built with it, so that it is never of another
/// version.
const REFERENCE: &str = include_str!("../../../docs/sql.md");

/// What `query` answers to a statement that would change something, for who could run it.
const ONLY_READS: &str = "the tool `query` only reads, and this statement would change \
                          something: run it with the tool `execute`";

/// What an agent is told first.
const INSTRUCTIONS: &str = "\
visaldb is a database that speaks a part of PostgreSQL's SQL. Do not guess what works: \
`reference` has the statements, functions and types of this version, by topic. `schema` shows \
how the tables of a database were created.

`query` only reads. `execute` changes data and tables. Every database has branches, which are \
exact copies that cost nothing: before a change that could go wrong on `main`, such as a \
migration, make a branch with `branch`, run it there with `execute`, look at the result, and \
only then run it on `main`. `restore` puts a branch back to an earlier time and keeps what it \
replaces.

What a tool may do depends on the role of the token: a reader only reads, an editor also \
changes data and tables and makes branches, and an admin may do everything. `status` says \
which databases there are, and what the role is in each.

When something is slow, `insights` says which statements took the most time in the last \
hours, and how many rows each read. EXPLAIN with `query` then shows why.";

/// Answers one request to `/mcp`.
pub async fn answer(server: &'static Server, request: Request) -> Response {
    if request.method() != axum::http::Method::POST {
        // There is nothing to wait for, as the server never speaks first.
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let headers = request.headers().clone();
    if !is_own_origin(&headers) {
        // A page of another site, in a browser that can reach this server.
        return plain(StatusCode::FORBIDDEN, "requests of other sites are refused");
    }
    let Some(user) = user(server, &headers) else {
        let mut response = plain(
            StatusCode::UNAUTHORIZED,
            "send the token of a role: Authorization: Bearer vdb_...",
        );
        let challenge = HeaderValue::from_static("Bearer realm=\"visaldb\"");
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, challenge);
        return response;
    };
    let body = axum::body::to_bytes(request.into_body(), MAX_BODY).await;
    let message: Option<Value> = body
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok());
    let Some(message) = message else {
        return problem(
            StatusCode::BAD_REQUEST,
            &Value::Null,
            -32700,
            "this is not JSON",
            None,
        );
    };
    let method = message.get("method").and_then(Value::as_str);
    let (Some(method), true) = (method, message.is_object()) else {
        let reason =
            "send one JSON-RPC request: { \"jsonrpc\": \"2.0\", \"id\": 1, \"method\": ... }";
        return problem(StatusCode::BAD_REQUEST, &Value::Null, -32600, reason, None);
    };
    let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
        // A notification, such as that the client is ready. There is nothing to answer.
        return StatusCode::ACCEPTED.into_response();
    };
    let empty = json!({});
    let parameters = message.get("params").unwrap_or(&empty);
    let meta = parameters.get("_meta");
    let stands_alone = meta.and_then(|meta| meta.get(VERSION_KEY)).is_some();
    if let Err((code, reason, data)) = check_version(&headers, method, parameters) {
        return problem(StatusCode::BAD_REQUEST, id, code, &reason, data);
    }

    // What only a request that stands alone has in its result.
    let complete = |mut result: Value, is_kept: bool| {
        if stands_alone {
            result["resultType"] = json!("complete");
            if is_kept {
                result["ttlMs"] = json!(KEEP_MS);
                result["cacheScope"] = json!("public");
            }
        }
        result
    };
    let version = env!("CARGO_PKG_VERSION");
    let result = match method {
        "initialize" => {
            let wanted = parameters.get("protocolVersion").and_then(Value::as_str);
            let known = WITH_START.iter().find(|known| Some(**known) == wanted);
            json!({
                "protocolVersion": known.unwrap_or(&WITH_START[0]),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "visaldb", "version": version },
                "instructions": INSTRUCTIONS,
            })
        }
        "server/discover" => complete(
            json!({
                "supportedVersions": [ALONE],
                "capabilities": { "tools": {} },
                "instructions": INSTRUCTIONS,
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": { "name": "visaldb", "version": version },
                },
            }),
            true,
        ),
        "ping" => json!({}),
        "tools/list" => complete(json!({ "tools": tools() }), true),
        "tools/call" => {
            let name = parameters
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !tools().iter().any(|tool| tool["name"] == name) {
                let reason = format!("Unknown tool: {name}");
                return problem(StatusCode::OK, id, -32602, &reason, None);
            }
            let arguments = parameters.get("arguments").and_then(Value::as_object);
            let arguments = arguments.cloned().unwrap_or_default();
            let (text, is_error) = match call(server, &user, name, &arguments).await {
                Ok(text) => (text, false),
                Err(reason) => (reason, true),
            };
            let content = json!([{ "type": "text", "text": text }]);
            complete(json!({ "content": content, "isError": is_error }), false)
        }
        _ => {
            let status = match stands_alone {
                true => StatusCode::NOT_FOUND,
                false => StatusCode::OK,
            };
            let reason = format!("Method not found: {method}");
            return problem(status, id, -32601, &reason, None);
        }
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn plain(status: StatusCode, reason: &str) -> Response {
    (status, Json(json!({ "error": reason }))).into_response()
}

/// An answer that says what was wrong with the request itself.
fn problem(
    status: StatusCode,
    id: &Value,
    code: i32,
    reason: &str,
    data: Option<Value>,
) -> Response {
    let mut error = json!({ "code": code, "message": reason });
    if let Some(data) = data {
        error["data"] = data;
    }
    let body = json!({ "jsonrpc": "2.0", "id": id, "error": error });
    (status, Json(body)).into_response()
}

/// A browser says which site a request is from, and other programs do not. Only the pages of
/// this server may ask.
fn is_own_origin(headers: &HeaderMap) -> bool {
    let text = |name| {
        headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
    };
    let Some(origin) = text(header::ORIGIN) else {
        return true;
    };
    let host = origin.split_once("://").map(|(_, host)| host);
    host.is_some() && host == text(header::HOST)
}

/// Who asks: the role of the token, or nobody in particular on a server without users, where
/// the name is empty and everyone may do everything. `None` if the token is of no role.
fn user(server: &Server, headers: &HeaderMap) -> Option<String> {
    if !server.roles.has_users() {
        return Some(String::new());
    }
    let sent = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (kind, token) = sent.split_once(' ')?;
    if !kind.eq_ignore_ascii_case("bearer") {
        return None;
    }
    server.roles.of_token(token.trim())
}

/// A code of JSON-RPC, what to say, and more about it.
type Mismatch = (i32, String, Option<Value>);

/// Whether the request is of a revision that is known here, and says the same in its headers
/// as in its body, which is what something between the client and the server goes by.
fn check_version(headers: &HeaderMap, method: &str, parameters: &Value) -> Result<(), Mismatch> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let sent = header("mcp-protocol-version");
    let meta = parameters.get("_meta");
    let Some(version) = meta.and_then(|meta| meta.get(VERSION_KEY)) else {
        // It started with `initialize`, and says the version that it got there.
        return match sent {
            Some(sent) if !WITH_START.contains(&sent) && sent != ALONE => {
                let reason = format!("MCP-Protocol-Version {sent} is not supported");
                Err((-32600, reason, None))
            }
            _ => Ok(()),
        };
    };
    if version != ALONE {
        let data = json!({ "supported": [ALONE], "requested": version });
        let reason = "Unsupported protocol version".to_owned();
        return Err((-32022, reason, Some(data)));
    }
    if meta.and_then(|meta| meta.get(CAPABILITIES_KEY)).is_none() {
        let reason = format!("Invalid params: _meta needs {CAPABILITIES_KEY}");
        return Err((-32602, reason, None));
    }
    // A header that is missing is let through: only one that says something else is a sign
    // that the request is not what it looks like.
    let name = parameters.get("name").and_then(Value::as_str);
    let checks = [
        ("mcp-protocol-version", Some(ALONE)),
        ("mcp-method", Some(method)),
        ("mcp-name", name.filter(|_| method == "tools/call")),
    ];
    for (name, expected) in checks {
        if let (Some(sent), Some(expected)) = (header(name), expected)
            && sent != expected
        {
            let reason =
                format!("Header mismatch: {name} is {sent:?}, and the body says {expected:?}");
            return Err((-32020, reason, None));
        }
    }
    Ok(())
}

/// The tools, as `tools/list` has them.
fn tools() -> Vec<Value> {
    let text = |description: &str| json!({ "type": "string", "description": description });
    let number = |description: &str| json!({ "type": "integer", "description": description });
    let database = || text("The name of the database, as `status` lists them.");
    let branch = || text("The branch to use. Without it, `main`.");
    let tool = |name: &str, description: &str, properties: Value, needed: &[&str], hints: Value| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": needed,
                "additionalProperties": false,
            },
            "annotations": hints,
        })
    };
    // Nothing outside the server is touched by any of them.
    let reads = json!({ "readOnlyHint": true, "openWorldHint": false });
    let adds = json!({
        "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false,
    });
    let changes = json!({
        "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false,
    });
    vec![
        tool(
            "query",
            "Runs SQL statements that only read, such as SELECT and EXPLAIN, and returns the \
             rows as JSON. A statement that would change something is refused. At most 200 \
             rows of a result come back, so use LIMIT, conditions or aggregates.",
            json!({
                "database": database(),
                "sql": text("One or more statements, separated by semicolons."),
                "branch": branch(),
            }),
            &["database", "sql"],
            reads.clone(),
        ),
        tool(
            "execute",
            "Runs SQL statements that may change data, tables, databases or users, one after \
             another, and stops at the first that fails. Several statements are one \
             transaction only between BEGIN and COMMIT. Try a change that could go wrong on a \
             branch first: make one with `branch`, and name it here.",
            json!({
                "database": text(
                    "The name of the database, as `status` lists them. Leave it out for \
                     statements about databases and users, such as CREATE DATABASE.",
                ),
                "sql": text("One or more statements, separated by semicolons."),
                "branch": branch(),
            }),
            &["sql"],
            changes.clone(),
        ),
        tool(
            "schema",
            "Shows how the tables, indexes, views and triggers of a database were created, as \
             the CREATE statements that would make them again.",
            json!({
                "database": database(),
                "table": text("Only this table or view. Without it, everything."),
                "branch": branch(),
            }),
            &["database"],
            reads.clone(),
        ),
        tool(
            "branch",
            "Makes a branch: an exact copy of another branch, as it is now or as it was at an \
             earlier time. It costs nothing until it changes. Needs an editor.",
            json!({
                "database": database(),
                "name": text("The name of the new branch: letters, digits and underscores."),
                "from": text("The branch to copy. Without it, `main`."),
                "at": text("A time in UTC, such as 2026-12-20 14:03, to copy it as it was then."),
            }),
            &["database", "name"],
            adds,
        ),
        tool(
            "restore",
            "Puts a branch back to how it was at an earlier time. What it replaces is kept as \
             the branch named in `keeping`, so this can be undone. Needs an admin.",
            json!({
                "database": database(),
                "to": text("The time in UTC to go back to, such as 2026-12-20 14:03."),
                "keeping": text("The name of a new branch that keeps the state from before."),
                "branch": text("The branch to put back. Without it, `main`."),
            }),
            &["database", "to", "keeping"],
            changes,
        ),
        tool(
            "reference",
            "The SQL that this version of visaldb supports: statements, functions, types, and \
             what differs from PostgreSQL. Without a topic, lists the topics. Read it before \
             writing SQL that you are not sure works here.",
            json!({
                "topic": text("A topic of the list, or a part of its name, such as `time series`."),
            }),
            &[],
            reads.clone(),
        ),
        tool(
            "insights",
            "The statements that took the most in the last hours, to find what is slow or runs \
             too often. Runs are counted by the shape of their statement, where every constant \
             is a `?`, for each database. Each has its calls, the seconds of all runs together \
             and of the longest one, the rows it read, wrote and returned, and its failures. \
             Many rows read for few returned is often a missing index. `total` is of all \
             statements, also of those that are not listed. Nothing is kept longer than a day, \
             or after the server starts again.",
            json!({
                "database": text("Only of this database. Without it, of all that you may use."),
                "hours": number(
                    "How many hours back, from 0 for only the hour that runs to 24. Without \
                     it, 24.",
                ),
                "order": json!({
                    "type": "string",
                    "enum": Order::NAMES,
                    "description": "What to sort by, the highest first. Without it, `time`: \
                                    the seconds of all runs together. `mean` is the seconds \
                                    of one run.",
                }),
                "limit": number("The most statements, up to 200. Without it, 20."),
            }),
            &[],
            reads.clone(),
        ),
        tool(
            "status",
            "The version of the server, who you are, the databases you can use and what you may \
             do in each. For an admin, also the last logins that were refused, and why.",
            json!({}),
            &[],
            reads,
        ),
    ]
}

/// Runs a tool. An error is for the agent to read, and to do better with.
async fn call(
    server: &'static Server,
    user: &str,
    name: &str,
    arguments: &Map<String, Value>,
) -> Result<String, String> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    let needed = |key: &str| {
        let value = text(key).filter(|value| !value.trim().is_empty());
        value.ok_or_else(|| format!("`{key}` is missing"))
    };
    let branch = text("branch").map(str::to_owned);
    let run = |sql: String, branch: Option<String>, read_only: Option<&'static str>| async move {
        // What is about the server itself is in no database.
        let Some(database) = text("database").filter(|name| !name.trim().is_empty()) else {
            return match read_only {
                Some(_) => Err("`database` is missing".to_owned()),
                None => ran(query::run_on_server(server, user.to_owned(), sql).await),
            };
        };
        let query = Query {
            database: database.to_owned(),
            branch,
            sql,
            user: user.to_owned(),
            counts: true,
            read_only,
        };
        ran(query::run(server, query).await)
    };
    match name {
        "query" => run(needed("sql")?.to_owned(), branch, Some(ONLY_READS)).await,
        "execute" => run(needed("sql")?.to_owned(), branch, None).await,
        "schema" => {
            let (database, table) = (needed("database")?.to_owned(), text("table"));
            let table = table.map(str::to_owned);
            let shown = query::schema(server, user.to_owned(), database, branch, table.clone());
            match (shown.await.map_err(|refused| refused.reason)?, table) {
                (shown, Some(table)) if shown.is_empty() => {
                    Err(format!("there is no table or view {table:?}"))
                }
                (shown, _) if shown.is_empty() => Ok("The database has no tables.".to_owned()),
                (shown, _) => Ok(shown),
            }
        }
        "branch" => {
            let mut sql = format!("CREATE BRANCH {}", branch_name(needed("name")?)?);
            if let Some(from) = text("from") {
                sql += &format!(" FROM {}", branch_name(from)?);
            }
            if let Some(at) = text("at") {
                sql += &format!(" AT {}", time(at)?);
            }
            needed("database")?;
            run(sql, None, None).await
        }
        "restore" => {
            let branch = branch_name(text("branch").unwrap_or("main"))?;
            let (to, keeping) = (time(needed("to")?)?, branch_name(needed("keeping")?)?);
            needed("database")?;
            let sql = format!("RESTORE {branch} TO {to} KEEPING {keeping}");
            run(sql, None, None).await
        }
        "reference" => Ok(reference(text("topic"))),
        "insights" => {
            let number = |key: &str| arguments.get(key).and_then(Value::as_u64);
            let order = match text("order") {
                Some(name) => Order::of(name)
                    .ok_or_else(|| format!("`order` is one of: {}", Order::NAMES.join(", ")))?,
                None => Order::default(),
            };
            let limit = number("limit").map_or(STATEMENTS, |limit| limit as usize);
            let wanted = Wanted {
                hours: number("hours").unwrap_or(insights::HOURS),
                database: text("database").map(str::to_owned),
                order,
                limit: limit.min(MOST_STATEMENTS),
                by_hour: false,
            };
            Ok(server.insights(user, &wanted).to_string())
        }
        "status" => Ok(status(server, user).to_string()),
        _ => Err(format!("there is no tool {name:?}")),
    }
}

/// The name of a branch as it can be in a statement. Others are refused, and not quoted.
fn branch_name(name: &str) -> Result<&str, String> {
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let starts_well = name
        .bytes()
        .next()
        .is_some_and(|first| !first.is_ascii_digit());
    match starts_well && name.bytes().all(is_plain) {
        true => Ok(name),
        false => Err(format!(
            "{name:?} cannot be the name of a branch here: use letters, digits and underscores"
        )),
    }
}

/// A time as a text of SQL.
fn time(text: &str) -> Result<String, String> {
    let is_plain =
        |character: char| character.is_ascii_alphanumeric() || " -:.+".contains(character);
    match !text.is_empty() && text.chars().all(is_plain) {
        true => Ok(format!("'{text}'")),
        false => Err(format!("{text:?} is not a time such as 2026-12-20 14:03")),
    }
}

/// What the statements gave, as a text for the agent. With fewer rows than the pages get.
fn ran(result: Result<Value, Refused>) -> Result<String, String> {
    let mut answer = result.map_err(|refused| refused.reason)?;
    let failed = answer
        .get("error")
        .filter(|error| !error.is_null())
        .cloned();
    if let Some(results) = answer.get_mut("results").and_then(Value::as_array_mut) {
        for result in results {
            let Some(rows) = result.get_mut("rows").and_then(Value::as_array_mut) else {
                continue;
            };
            if rows.len() > MAX_ROWS {
                rows.truncate(MAX_ROWS);
                result["truncated"] = json!(true);
            }
            if result["truncated"] == true {
                let all = &result["row_count"];
                let shown = result["rows"].as_array().map_or(0, Vec::len);
                result["note"] = json!(format!(
                    "only the first {shown} of {all} rows: use LIMIT, a condition or an \
                     aggregate to get what you need"
                ));
            }
        }
    }
    match failed {
        // What ran before it is there too, so that it is known how far it got.
        Some(_) => Err(answer.to_string()),
        None => Ok(answer.to_string()),
    }
}

/// A part of the reference: what is under each heading whose name has `topic` in it. Without
/// one, or if there is none, the names of the headings.
fn reference(topic: Option<&str>) -> String {
    // The name of each heading, how deep it is, and the line where it starts.
    let lines: Vec<&str> = REFERENCE.lines().collect();
    let mut headings = Vec::new();
    let mut in_code = false;
    for (number, line) in lines.iter().enumerate() {
        in_code ^= line.starts_with("```");
        let depth = line.bytes().take_while(|byte| *byte == b'#').count();
        if !in_code && (2..=3).contains(&depth) && line[depth..].starts_with(' ') {
            headings.push((line[depth..].trim(), depth, number));
        }
    }
    let wanted = topic.map(|topic| topic.trim().to_lowercase());
    let wanted = wanted.filter(|topic| !topic.is_empty());
    // A topic by its whole name is only that one: `time` is not also `time series`.
    let is_whole = |name: &str| {
        wanted
            .as_ref()
            .is_some_and(|wanted| name.to_lowercase() == *wanted)
    };
    let has_whole = headings.iter().any(|(name, ..)| is_whole(name));
    let mut found = String::new();
    let mut until = 0;
    for (position, (name, depth, start)) in headings.iter().enumerate() {
        let is_part = wanted
            .as_ref()
            .is_some_and(|wanted| name.to_lowercase().contains(wanted));
        let is_wanted = if has_whole { is_whole(name) } else { is_part };
        // Not again what a heading above it has brought already.
        if !is_wanted || *start < until {
            continue;
        }
        let later = headings[position + 1..].iter();
        let next = later.clone().find(|(_, other, _)| other <= depth);
        until = next.map_or(lines.len(), |(_, _, line)| *line);
        found += &lines[*start..until].join("\n");
        found.push('\n');
    }
    if !found.is_empty() {
        return found;
    }
    let mut list = match &wanted {
        Some(wanted) => format!("No topic has {wanted:?} in its name. The topics:\n"),
        None => "The topics of the SQL reference. Ask for one by its name:\n".to_owned(),
    };
    for (name, depth, _) in &headings {
        list += &format!("{}- {name}\n", if *depth == 3 { "  " } else { "" });
    }
    list
}

/// How the server is, for whoever asks.
fn status(server: &Server, user: &str) -> Value {
    let is_admin = server.roles.is_admin(user);
    let databases = server.databases(user).into_iter().map(|database| {
        json!({
            "name": database["name"],
            "you_are": database["level"],
            "problem": database["problem"],
        })
    });
    let mut status = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "you": if user.is_empty() { Value::Null } else { json!(user) },
        "admin": is_admin,
        "has_users": server.roles.has_users(),
        "tls_for_clients": server.tls.is_some(),
        "databases": databases.collect::<Vec<_>>(),
    });
    if is_admin {
        let now = SystemTime::now();
        let refused = refused_logins().into_iter().map(|(when, what)| {
            let ago = now.duration_since(when).unwrap_or_default().as_secs();
            json!({ "seconds_ago": ago, "what": what })
        });
        status["refused_logins"] = refused.collect();
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_is_found_by_topic() {
        let topics = reference(None);
        assert!(
            topics.contains("- Statements\n") && topics.contains("  - Branches\n"),
            "{topics}"
        );
        let branches = reference(Some("branches"));
        assert!(branches.starts_with("### Branches\n"), "{branches}");
        assert!(branches.contains("CREATE BRANCH") && !branches.contains("### Databases"));
        // A heading brings what is under it, once.
        let statements = reference(Some("STATEMENTS"));
        assert_eq!(statements.matches("### Branches").count(), 1);
        assert!(!statements.contains("## Users"));
        assert!(reference(Some("nothing like it")).contains("No topic has"));
        // The whole name of a topic is only that topic, and a part of a name is all with it.
        let time = reference(Some("time"));
        assert!(
            time.starts_with("### Time\n") && !time.contains("### Time series"),
            "{time}"
        );
        let both = reference(Some("tim"));
        assert!(both.contains("### Time\n") && both.contains("### Time series"));
    }

    #[test]
    fn only_plain_names_and_times_get_into_a_statement() {
        assert_eq!(branch_name("fix_2"), Ok("fix_2"));
        for wrong in ["", "2fix", "a b", "a;DROP", "a\"", "a-b"] {
            assert!(branch_name(wrong).is_err(), "{wrong}");
        }
        assert_eq!(
            time("2026-12-20 14:03:05.5+00").unwrap(),
            "'2026-12-20 14:03:05.5+00'"
        );
        for wrong in ["", "now'", "1; DROP", "a\\b"] {
            assert!(time(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_request_says_the_same_in_its_headers() {
        let alone =
            json!({ "name": "query", "_meta": { VERSION_KEY: ALONE, CAPABILITIES_KEY: {} } });
        let mut headers = HeaderMap::new();
        assert!(check_version(&headers, "tools/call", &alone).is_ok());
        headers.insert("mcp-method", HeaderValue::from_static("tools/call"));
        headers.insert("mcp-name", HeaderValue::from_static("query"));
        headers.insert("mcp-protocol-version", HeaderValue::from_static(ALONE));
        assert!(check_version(&headers, "tools/call", &alone).is_ok());
        headers.insert("mcp-name", HeaderValue::from_static("execute"));
        assert_eq!(
            check_version(&headers, "tools/call", &alone).unwrap_err().0,
            -32020
        );
        // The name is only that of a tool.
        assert!(check_version(&headers, "tools/list", &alone).is_err());
        headers.insert("mcp-method", HeaderValue::from_static("tools/list"));
        assert!(check_version(&headers, "tools/list", &alone).is_ok());

        let other = json!({ "_meta": { VERSION_KEY: "2030-01-01", CAPABILITIES_KEY: {} } });
        assert_eq!(
            check_version(&headers, "tools/list", &other).unwrap_err().0,
            -32022
        );
        let without = json!({ "_meta": { VERSION_KEY: ALONE } });
        assert_eq!(
            check_version(&headers, "tools/list", &without)
                .unwrap_err()
                .0,
            -32602
        );
        // One that started with `initialize`.
        let old = json!({});
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("2025-06-18"),
        );
        assert!(check_version(&headers, "tools/list", &old).is_ok());
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static("1999-01-01"),
        );
        assert!(check_version(&headers, "tools/list", &old).is_err());
    }
}
