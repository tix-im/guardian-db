//! SQL over the PostgreSQL wire protocol, driven by tokio-postgres, one connection per
//! client.
//!
//! Writes use prepared statements. Reads use the simple query protocol, because the
//! server does not describe the result columns of a statement (it answers `NoData`), and
//! tokio-postgres rejects rows with undescribed columns. Values in those queries are
//! generated record keys, so there is nothing to escape.

use super::sql::{CREATE_TABLE, DELETE, INSERT, UPDATE, tenant};
use super::{Client, OpenOptions, Target, content_seed};
use crate::Result;
use crate::common::payload;
use guardian_db::pgwire::serve_on;
use guardian_db::sql::{Database, MemoryStorage};
use std::hint::black_box;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_postgres::types::Type;
use tokio_postgres::{NoTls, SimpleQueryMessage, Statement};

pub struct PgWire {
    connection: String,
    /// The in-process server; `None` with `--pg-conn`.
    server: Option<JoinHandle<()>>,
}

impl Target for PgWire {
    type Client = PgClient;
    const PERSISTENT: bool = false;
    const NOTES: &'static [&'static str] = &[
        "insert, update and delete are prepared statements; read and scan use the simple query \
         protocol",
        "resource usage is that of this process: client and server together by default, the \
         client alone with --pg-conn",
    ];

    async fn open(options: &OpenOptions) -> Result<Self> {
        let target = match &options.pg_conn {
            Some(connection) => Self {
                connection: connection.clone(),
                server: None,
            },
            None => {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                let database = Arc::new(Database::new(Arc::new(MemoryStorage::new()), "bench"));
                let server = tokio::spawn(async move {
                    if let Err(error) = serve_on(listener, database, "bench").await {
                        eprintln!("warning: pgwire server stopped: {error}");
                    }
                });
                Self {
                    connection: format!(
                        "host=127.0.0.1 port={port} user=bench password=bench dbname=bench"
                    ),
                    server: Some(server),
                }
            }
        };
        let client = connect(&target.connection).await?;
        client
            .batch_execute("DROP TABLE IF EXISTS guardian_bench")
            .await?;
        client.batch_execute(CREATE_TABLE).await?;
        Ok(target)
    }

    async fn client(&self) -> Result<PgClient> {
        let client = connect(&self.connection).await?;
        // Typed, because the server reports no parameters for a plain `prepare`.
        let text = [Type::TEXT, Type::TEXT, Type::TEXT];
        Ok(PgClient {
            insert: client.prepare_typed(INSERT, &text).await?,
            update: client.prepare_typed(UPDATE, &text[..2]).await?,
            delete: client.prepare_typed(DELETE, &text[..1]).await?,
            client,
        })
    }

    async fn close(self) {
        if let Some(server) = self.server {
            server.abort();
        }
    }
}

async fn connect(connection: &str) -> Result<tokio_postgres::Client> {
    let (client, driver) = tokio_postgres::connect(connection, NoTls)
        .await
        .map_err(|e| format!("cannot connect to the PostgreSQL server: {e}"))?;
    // Ends by itself once the client is dropped.
    tokio::spawn(driver);
    Ok(client)
}

pub struct PgClient {
    client: tokio_postgres::Client,
    insert: Statement,
    update: Statement,
    delete: Statement,
}

impl PgClient {
    async fn rows(&self, query: &str) -> Result<usize> {
        let messages = black_box(self.client.simple_query(query).await?);
        let is_row = |m: &&SimpleQueryMessage| matches!(m, SimpleQueryMessage::Row(_));
        Ok(messages.iter().filter(is_row).count())
    }
}

fn one_row(affected: u64) -> Result<()> {
    if affected == 1 {
        Ok(())
    } else {
        Err(format!("expected one affected row, got {affected}").into())
    }
}

impl Client for PgClient {
    type Value = String;

    fn value(&self, index: u64, version: u64, bytes: usize) -> String {
        payload::text(content_seed(index, version), bytes)
    }

    async fn insert(&mut self, index: u64, value: String) -> Result<()> {
        let (id, tenant) = (payload::key(index), tenant(index));
        one_row(
            self.client
                .execute(&self.insert, &[&id, &tenant, &value])
                .await?,
        )
    }

    async fn read(&mut self, index: u64) -> Result<bool> {
        let id = payload::key(index);
        let query = format!("SELECT id, tenant, payload FROM guardian_bench WHERE id = '{id}'");
        Ok(self.rows(&query).await? == 1)
    }

    async fn update(&mut self, index: u64, value: String) -> Result<()> {
        let id = payload::key(index);
        one_row(self.client.execute(&self.update, &[&id, &value]).await?)
    }

    async fn scan(&mut self, start: u64, count: usize) -> Result<usize> {
        let (start, end) = (payload::key(start), payload::key(start + count as u64));
        let query = format!(
            "SELECT id, tenant, payload FROM guardian_bench \
             WHERE id >= '{start}' AND id < '{end}' ORDER BY id"
        );
        self.rows(&query).await
    }

    async fn delete(&mut self, index: u64) -> Result<()> {
        let id = payload::key(index);
        one_row(self.client.execute(&self.delete, &[&id]).await?)
    }
}
