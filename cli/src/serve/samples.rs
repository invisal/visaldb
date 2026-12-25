//! Sample data for a new database, which the server downloads only when someone picks it.
//!
//! The files are what `pg_dump` wrote, from <https://github.com/neondatabase/postgres-sample-dbs>.
//! Each is of one commit and is checked, so nobody can later change what runs here. To add
//! one, try it first with psql: all of it must load.

use std::{fmt::Display, thread, time::Duration};

use ::aws_lc_rs::digest::{SHA256, digest};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use serde_json::{Value as Json, json};
use visaldb::{
    Error,
    sql::{Connection, statement_end},
    store::{MAIN_BRANCH, PageStore},
};

use pgwire::tokio::tokio_rustls::rustls::crypto::aws_lc_rs;

use super::{
    STACK_BYTES, is_empty,
    server::{Refusal, Server},
    settings::Request,
};

const FROM: &str = "https://raw.githubusercontent.com/neondatabase/postgres-sample-dbs/\
                    b54cb67534bf20775803b181b7a1c6f573422161";

/// For the whole file. The largest has 13 MB.
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(120);

pub struct Sample {
    /// Also the name of the file.
    id: &'static str,
    title: &'static str,
    description: &'static str,
    tables: u32,
    rows: u32,
    bytes: usize,
    license: &'static str,
    sha256: &'static str,
}

const SAMPLES: &[Sample] = &[
    Sample {
        id: "chinook",
        title: "Chinook",
        description: "A music store: artists, albums, customers and invoices",
        tables: 11,
        rows: 15_607,
        bytes: 417_024,
        license: "MIT",
        sha256: "414f17776790b21c3ca94d71ff6c672a5c0a77364cfb7d567edcc7fef3ce6039",
    },
    Sample {
        id: "netflix",
        title: "Netflix",
        description: "Films and shows",
        tables: 1,
        rows: 8_807,
        bytes: 3_304_470,
        license: "CC0",
        sha256: "68bdd7534d893b9dd085b4a06a09a5e8527645c4803b6df09a1d8d02f8f7fd7b",
    },
    Sample {
        id: "lego",
        title: "Lego",
        description: "Sets, parts and colors",
        tables: 8,
        rows: 633_250,
        bytes: 12_962_616,
        license: "CC0",
        sha256: "3d89b1f0f0bd3d3e41512bc36ec6ff96f5abe18154be53f4a56daefedc6fe7ac",
    },
    Sample {
        id: "happiness_index",
        title: "World Happiness",
        description: "How happy each country is",
        tables: 1,
        rows: 156,
        bytes: 9_622,
        license: "CC0",
        sha256: "3e11b10922ce77e3c1ed3668402c0a6ab4beb2e5856519668ae95147d25f6495",
    },
    Sample {
        id: "periodic_table",
        title: "Periodic Table",
        description: "The chemical elements",
        tables: 1,
        rows: 118,
        bytes: 17_195,
        license: "ISC",
        sha256: "1bb449febc21692bddabc7158febe43d87f0f9778656fa71ba901a8ac5a098ad",
    },
];

pub fn find(id: &str) -> Option<&'static Sample> {
    SAMPLES.iter().find(|sample| sample.id == id)
}

pub fn describe() -> Json {
    let samples = SAMPLES.iter().map(|sample| {
        json!({
            "id": sample.id,
            "title": sample.title,
            "description": sample.description,
            "tables": sample.tables,
            "rows": sample.rows,
            "bytes": sample.bytes,
            "license": sample.license,
        })
    });
    Json::Array(samples.collect())
}

/// Creates a database with a sample in it, or none at all if anything fails.
pub async fn create(
    server: &'static Server,
    name: String,
    sample: &'static Sample,
) -> Result<(), Refusal> {
    let (answer, answered) = tokio::sync::oneshot::channel();
    // A thread of its own, so that the other pages go on, with room for deep statements.
    let thread = thread::Builder::new()
        .name("sample".to_owned())
        .stack_size(STACK_BYTES);
    let started = thread.spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let result = match runtime {
            Ok(runtime) => runtime.block_on(create_now(server, &name, sample)),
            Err(error) => Err(failed(error)),
        };
        let _ = answer.send(result);
    });
    started.map_err(failed)?;
    answered
        .await
        .unwrap_or_else(|_| Err(failed("it stopped unexpectedly")))
}

fn failed(reason: impl Display) -> Refusal {
    Refusal("58030", format!("cannot load the sample: {reason}"))
}

async fn create_now(server: &'static Server, name: &str, sample: &Sample) -> Result<(), Refusal> {
    // Before the download, which would be for nothing.
    server.check_new(name)?;
    let sql = download(sample).await?;
    let _running = server
        .begin()
        .ok_or_else(|| failed("the server is shutting down"))?;
    server.create(name)?;
    let loaded = match server.attach(name) {
        Some(attached) => {
            let mut connection = attached.0.database.connect(MAIN_BRANCH);
            load(&mut connection, &sql).await.map_err(failed)
        }
        None => Err(failed("someone has dropped the database")),
    };
    if let Err(Refusal(code, reason)) = loaded {
        // The pages may be asking for its size right now, which keeps it.
        for _ in 0..20 {
            match server.drop(name, "") {
                Err(Refusal("55006", _)) => tokio::time::sleep(Duration::from_millis(100)).await,
                Ok(()) | Err(Refusal("3D000", _)) => return Err(Refusal(code, reason)),
                Err(_) => break,
            }
        }
        let reason = format!("{reason}. Database {name:?} has only a part of it: drop it");
        return Err(Refusal(code, reason));
    }
    Ok(())
}

async fn download(sample: &Sample) -> Result<String, Refusal> {
    let failed = |reason: &dyn Display| {
        let reason = format!("cannot download the sample from GitHub: {reason}");
        Refusal("58030", reason)
    };
    let get = async {
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(aws_lc_rs::default_provider())
            .map_err(|error| failed(&error))?
            .https_only()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new()).build::<_, Empty<Bytes>>(connector);
        let address = format!("{FROM}/{}.sql", sample.id);
        let address = address.parse().map_err(|error| failed(&error))?;
        let answer = client.get(address).await.map_err(|error| {
            // Its own text only says that connecting failed, and not why.
            let mut cause: &dyn std::error::Error = &error;
            while let Some(source) = cause.source() {
                cause = source;
            }
            failed(&cause)
        })?;
        if !answer.status().is_success() {
            return Err(failed(&answer.status()));
        }
        let body = Limited::new(answer.into_body(), sample.bytes)
            .collect()
            .await;
        Ok(body.map_err(|error| failed(&error))?.to_bytes())
    };
    let bytes = tokio::time::timeout(DOWNLOAD_LIMIT, get)
        .await
        .map_err(|_| failed(&"it takes too long"))??;
    let sum: String = digest(&SHA256, &bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if sum != sample.sha256 {
        return Err(failed(&"it is not the file that was expected"));
    }
    String::from_utf8(bytes.into()).map_err(|error| failed(&error))
}

/// Runs what `pg_dump` wrote, as psql would.
async fn load<S: PageStore>(
    connection: &mut Connection<'_, S>,
    mut sql: &str,
) -> Result<(), Error> {
    while let Some(end) = statement_end(sql) {
        let (statement, rest) = sql.split_at(end);
        sql = rest;
        // SET and such are about the session of psql.
        if is_empty(statement) || Request::parse(without_comments(statement)).is_some() {
            continue;
        }
        let prepared = connection.prepare(statement)?;
        if prepared.command() == "COPY" {
            let (data, rest) = copy_data(sql);
            sql = rest;
            connection.begin_copy(&prepared).await?;
            connection.copy(&prepared, data.as_bytes()).await?;
        } else {
            connection.run(&prepared, &[]).await?;
        }
    }
    Ok(())
}

/// Without the comments and empty lines before the statement.
fn without_comments(mut statement: &str) -> &str {
    loop {
        statement = statement.trim_start();
        match statement.strip_prefix("--") {
            Some(comment) => statement = comment.split_once('\n').map_or("", |(_, rest)| rest),
            None => return statement,
        }
    }
}

/// Splits what follows a COPY into its lines and what comes after the `\.` that ends them.
fn copy_data(sql: &str) -> (&str, &str) {
    let sql = sql.split_once('\n').map_or("", |(_, rest)| rest);
    let mut position = 0;
    for line in sql.split_inclusive('\n') {
        let after = position + line.len();
        if line.trim_end() == "\\." {
            return (&sql[..position], &sql[after..]);
        }
        position = after;
    }
    (sql, "")
}

#[cfg(test)]
mod tests {
    use visaldb::{Database, relational::Value, store::MemoryStore};

    use super::*;

    fn block_on<T>(work: impl Future<Output = T>) -> T {
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        runtime.unwrap().block_on(work)
    }

    #[test]
    fn a_dump_loads() {
        let database = Database::new(MemoryStore::new());
        let mut connection = database.connect(MAIN_BRANCH);
        let dump = "--\n-- PostgreSQL database dump; with a semicolon\n--\n\n\
            SET statement_timeout = 0;\n\
            SELECT pg_catalog.set_config('search_path', '', false);\n\n\
            --\n-- Name: t; Type: TABLE\n--\n\n\
            CREATE TABLE public.t (\n    id integer NOT NULL,\n    name text\n);\n\n\
            COPY public.t (id, name) FROM stdin;\n\
            1\tit's; one\n2\t\\N\n\\.\n\n\n\
            COPY public.t (id, name) FROM stdin;\n\\.\n\n\
            ALTER TABLE ONLY public.t\n    ADD CONSTRAINT t_pkey PRIMARY KEY (id);\n\n\
            --\n-- PostgreSQL database dump complete\n--\n\n";
        block_on(load(&mut connection, dump)).unwrap();
        let rows = connection
            .prepare("SELECT name FROM t ORDER BY id")
            .unwrap();
        let rows = block_on(connection.run(&rows, &[])).unwrap().rows;
        assert_eq!(rows, [[Value::Text("it's; one".into())], [Value::Null]]);
        // The first that fails ends it.
        assert!(block_on(load(&mut connection, "SELECT 1; SELECT * FROM missing;")).is_err());
    }
}
