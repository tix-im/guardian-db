//! The SQL engine, called in process through prepared statements (the path a server takes
//! for the extended query protocol, without the protocol).

use super::{Client, OpenOptions, Target, content_seed, start_node, stop_node};
use crate::Result;
use crate::common::node::BenchNode;
use crate::common::payload;
use guardian_db::sql::{
    Database, ExecResult, GuardianRelationalStorage, MemoryStorage, Prepared, RelationalStorage,
    Session, SqlValue, open_sql,
};
use std::hint::black_box;
use std::sync::Arc;

/// Text primary key on purpose: on replicated storage the key becomes part of a document
/// key, where a key that is a prefix of another deletes it (`1` and `10`).
pub(crate) const CREATE_TABLE: &str = "CREATE TABLE guardian_bench (id TEXT PRIMARY KEY, tenant TEXT NOT NULL, payload TEXT NOT NULL)";
pub(crate) const INSERT: &str =
    "INSERT INTO guardian_bench (id, tenant, payload) VALUES ($1, $2, $3)";
const SELECT: &str = "SELECT id, tenant, payload FROM guardian_bench WHERE id = $1";
pub(crate) const UPDATE: &str = "UPDATE guardian_bench SET payload = $2 WHERE id = $1";
pub(crate) const DELETE: &str = "DELETE FROM guardian_bench WHERE id = $1";
/// Bounded by key rather than by `LIMIT`: keys are dense, and a different literal per
/// scan length would measure the parser instead.
const SCAN: &str =
    "SELECT id, tenant, payload FROM guardian_bench WHERE id >= $1 AND id < $2 ORDER BY id";

pub(crate) fn tenant(index: u64) -> String {
    format!("tenant-{:03}", index % 100)
}

pub struct InMemory(Arc<Database<MemoryStorage>>);

impl Target for InMemory {
    type Client = SqlClient<MemoryStorage>;
    const PERSISTENT: bool = false;

    async fn open(_: &OpenOptions) -> Result<Self> {
        let database = Arc::new(Database::new(Arc::new(MemoryStorage::new()), "bench"));
        create_table(&database).await?;
        Ok(Self(database))
    }

    async fn client(&self) -> Result<Self::Client> {
        SqlClient::new(self.0.clone())
    }

    async fn close(self) {}
}

pub struct Replicated {
    node: BenchNode,
    database: Arc<Database<GuardianRelationalStorage>>,
}

impl Target for Replicated {
    type Client = SqlClient<GuardianRelationalStorage>;
    const PERSISTENT: bool = true;
    const WRITES_BLOCK: bool = true;
    const NOTES: &'static [&'static str] = &[
        "replicated storage has no cache of decoded tables: every statement loads its tables \
         from the document store",
    ];

    async fn open(options: &OpenOptions) -> Result<Self> {
        let node = start_node(&options.dir).await?;
        let database = open_sql(&node.db, "bench-sql").await?;
        create_table(&database).await?;
        Ok(Self { node, database })
    }

    async fn client(&self) -> Result<Self::Client> {
        SqlClient::new(self.database.clone())
    }

    async fn close(self) {
        drop(self.database);
        stop_node(self.node).await;
    }
}

async fn create_table<S: RelationalStorage + 'static>(database: &Arc<Database<S>>) -> Result<()> {
    Session::new(database.clone(), "bench")
        .execute(CREATE_TABLE)
        .await?;
    Ok(())
}

pub struct SqlClient<S: RelationalStorage + 'static> {
    session: Session<S>,
    statements: Statements,
}

struct Statements {
    insert: Prepared,
    select: Prepared,
    update: Prepared,
    delete: Prepared,
    scan: Prepared,
}

impl<S: RelationalStorage + 'static> SqlClient<S> {
    fn new(database: Arc<Database<S>>) -> Result<Self> {
        let session = Session::new(database, "bench");
        let statements = Statements {
            insert: session.prepare(INSERT)?,
            select: session.prepare(SELECT)?,
            update: session.prepare(UPDATE)?,
            delete: session.prepare(DELETE)?,
            scan: session.prepare(SCAN)?,
        };
        Ok(Self {
            session,
            statements,
        })
    }

    /// Executes a data-modifying statement that must affect exactly one row.
    async fn modify(
        session: &mut Session<S>,
        statement: &Prepared,
        params: &[SqlValue],
    ) -> Result<()> {
        let result = session.execute_one(&statement.statement, params).await?;
        let tag = result.command_tag();
        if tag.rsplit(' ').next() == Some("1") {
            Ok(())
        } else {
            Err(format!("expected one affected row, got `{tag}`").into())
        }
    }

    async fn rows(
        session: &mut Session<S>,
        statement: &Prepared,
        params: &[SqlValue],
    ) -> Result<usize> {
        match session.execute_one(&statement.statement, params).await? {
            ExecResult::Rows { rows, .. } => Ok(black_box(rows).len()),
            ExecResult::Command { tag } => Err(format!("expected rows, got `{tag}`").into()),
        }
    }
}

fn text(value: String) -> SqlValue {
    SqlValue::Text(value)
}

impl<S: RelationalStorage + 'static> Client for SqlClient<S> {
    type Value = String;

    fn value(&self, index: u64, version: u64, bytes: usize) -> String {
        payload::text(content_seed(index, version), bytes)
    }

    async fn insert(&mut self, index: u64, value: String) -> Result<()> {
        let params = [text(payload::key(index)), text(tenant(index)), text(value)];
        Self::modify(&mut self.session, &self.statements.insert, &params).await
    }

    async fn read(&mut self, index: u64) -> Result<bool> {
        let params = [text(payload::key(index))];
        Ok(Self::rows(&mut self.session, &self.statements.select, &params).await? == 1)
    }

    async fn update(&mut self, index: u64, value: String) -> Result<()> {
        let params = [text(payload::key(index)), text(value)];
        Self::modify(&mut self.session, &self.statements.update, &params).await
    }

    async fn scan(&mut self, start: u64, count: usize) -> Result<usize> {
        let params = [
            text(payload::key(start)),
            text(payload::key(start + count as u64)),
        ];
        Self::rows(&mut self.session, &self.statements.scan, &params).await
    }

    async fn delete(&mut self, index: u64) -> Result<()> {
        let params = [text(payload::key(index))];
        Self::modify(&mut self.session, &self.statements.delete, &params).await
    }
}
