//! Replays what database tools send to find out what a database has, so that they keep
//! working: DBeaver when it lists and opens tables, and psql for its `\d` commands. The
//! queries in `clients/` were recorded from a real PostgreSQL, with `log_statement = all`.
//!
//! In them, `{oid:orders}` stands for the OID of a table, which differs between servers.

use std::{
    error::Error,
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
};

use bytes::BytesMut;
use postgres::{
    Client, NoTls,
    types::{IsNull, ToSql, Type, to_sql_checked},
};

/// A running server, which is stopped at the end.
struct Server {
    process: Child,
    port: u16,
    path: PathBuf,
}

impl Server {
    fn start(name: &str) -> Self {
        let name = format!("visaldb-clients-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let config = r#"{ "listen": "127.0.0.1:0", "files": "data", "admin": false }"#;
        fs::write(path.join("config.json"), config).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_visaldb"));
        command.arg("serve").arg(path.join("config.json"));
        let mut process = command.stdout(Stdio::piped()).spawn().unwrap();
        // The databases come first.
        let output = BufReader::new(process.stdout.take().unwrap());
        let mut lines = output.lines().map_while(Result::ok);
        let line = lines.find(|line| line.starts_with("listening on"));
        let line = line.unwrap_or_default();
        let port = line.trim().rsplit(':').next().unwrap().parse().unwrap();
        Self {
            process,
            port,
            path,
        }
    }

    fn connect(&self) -> Client {
        let parameters = format!(
            "host=127.0.0.1 port={} user=anyone dbname=postgres",
            self.port
        );
        Client::connect(&parameters, NoTls).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Tables like those of Northwind that the recordings looked at, with something of each kind
/// that the tools show.
const SCHEMA: &str = "
CREATE TABLE customers (
    customer_id VARCHAR(5) PRIMARY KEY,
    company_name VARCHAR(40) NOT NULL,
    contact_name VARCHAR(30),
    country VARCHAR(15) DEFAULT 'Cambodia',
    CONSTRAINT name_is_long_enough CHECK (length(company_name) > 1)
);
CREATE TABLE orders (
    order_id SERIAL PRIMARY KEY,
    customer_id VARCHAR(5) REFERENCES customers (customer_id),
    order_date DATE,
    freight REAL CHECK (freight >= 0),
    note TEXT
);
CREATE INDEX orders_by_date ON orders (order_date DESC);
CREATE UNIQUE INDEX orders_by_lower_note ON orders (lower(note)) WHERE note IS NOT NULL;
CREATE TABLE order_details (
    order_id INTEGER NOT NULL REFERENCES orders (order_id) ON DELETE CASCADE,
    product_id SMALLINT NOT NULL,
    unit_price NUMERIC(10, 2) NOT NULL,
    quantity SMALLINT NOT NULL DEFAULT 1,
    discount REAL NOT NULL,
    PRIMARY KEY (order_id, product_id)
);
CREATE VIEW big_orders AS SELECT order_id, freight FROM orders WHERE freight > 100;
CREATE SEQUENCE invoice_numbers;
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.note := coalesce(NEW.note, TG_ARGV[0]);
    RETURN NEW;
END $$;
CREATE TRIGGER orders_touch BEFORE INSERT OR UPDATE OF note ON orders
    FOR EACH ROW WHEN (NEW.freight > 0) EXECUTE FUNCTION touch('none');
INSERT INTO customers VALUES ('ALFKI', 'Alfreds Futterkiste', 'Maria Anders', 'Germany');
INSERT INTO orders (customer_id, order_date, freight) VALUES ('ALFKI', '1997-08-25', 29.46);
INSERT INTO order_details VALUES (1, 28, 45.60, 15, 0);
";

struct Recorded {
    sql: String,
    params: Vec<Option<String>>,
}

fn read(file: &str) -> Vec<Recorded> {
    let path = format!("{}/tests/clients/{file}", env!("CARGO_MANIFEST_DIR"));
    let all: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let all = all.as_array().unwrap().iter().map(|each| Recorded {
        sql: each["sql"].as_str().unwrap().to_owned(),
        params: each["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().map(str::to_owned))
            .collect(),
    });
    all.collect()
}

/// A parameter as the client wrote it, as text, sent as whatever type the server asks for.
#[derive(Debug)]
struct Text(Option<String>);

impl ToSql for Text {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        let Some(text) = &self.0 else {
            return Ok(IsNull::Yes);
        };
        match *ty {
            Type::INT2 => text.parse::<i16>()?.to_sql(ty, out),
            Type::INT4 => text.parse::<i32>()?.to_sql(ty, out),
            Type::INT8 => text.parse::<i64>()?.to_sql(ty, out),
            Type::OID => text.parse::<u32>()?.to_sql(ty, out),
            Type::BOOL => matches!(text.as_str(), "t" | "true" | "on" | "1").to_sql(ty, out),
            _ => text.as_str().to_sql(ty, out),
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

/// Queries that may fail, because the tool goes on without their result: a text in the query,
/// and why.
const MAY_FAIL: &[(&str, &str)] = &[(
    "WITH RECURSIVE part_tree",
    "DBeaver reads the size of a table with it, and logs that it cannot",
)];

/// Runs the recorded queries, and returns those that failed, with why.
fn replay(client: &mut Client, file: &str) -> Vec<String> {
    let recorded = read(file);
    let oid = |client: &mut Client, table: &str| -> String {
        let sql = "SELECT oid::text FROM pg_catalog.pg_class WHERE relname = $1";
        match client.query_one(sql, &[&table]) {
            Ok(row) => row.get(0),
            Err(_) => "0".into(),
        }
    };
    let mut failed = Vec::new();
    for (number, each) in recorded.iter().enumerate() {
        let mut fill = |text: &str| {
            let mut text = text.to_owned();
            while let Some(start) = text.find("{oid:") {
                let end = start + text[start..].find('}').unwrap();
                let found = oid(client, &text[start + 5..end]);
                text.replace_range(start..=end, &found);
            }
            text
        };
        let sql = fill(&each.sql);
        let params: Vec<Text> = each
            .params
            .iter()
            .map(|p| Text(p.as_deref().map(&mut fill)))
            .collect();
        let params: Vec<&(dyn ToSql + Sync)> = params.iter().map(|p| p as _).collect();
        let result = match params.is_empty() {
            // As the tools send them: without parameters, psql uses the simple protocol.
            true => client.simple_query(&sql).map(|_| ()),
            false => client.query(&sql, &params).map(|_| ()),
        };
        let may_fail = MAY_FAIL.iter().any(|(text, _)| sql.contains(text));
        if let Err(error) = result.or_else(|error| if may_fail { Ok(()) } else { Err(error) }) {
            let reason = match error.as_db_error() {
                Some(db) => db.message().to_owned(),
                None => error.to_string(),
            };
            let start: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
            let start: String = start.chars().take(100).collect();
            failed.push(format!("{file} #{number}: {reason}\n    {start}"));
        }
    }
    failed
}

fn check(file: &str) {
    let server = Server::start(file);
    let mut client = server.connect();
    client.batch_execute(SCHEMA).unwrap();
    let failed = replay(&mut client, file);
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

#[test]
fn dbeaver_can_show_the_tables() {
    check("dbeaver.json");
}

#[test]
fn psql_can_describe_the_tables() {
    check("psql.json");
}

#[test]
fn jdbc_can_describe_the_tables() {
    check("jdbc.json");
}
