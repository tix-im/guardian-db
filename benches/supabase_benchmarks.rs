#![cfg(feature = "supabase")]
//! Supabase-compatible gateway benchmarks: REST, RPC, GraphQL and API-key handling.
//!
//! ```bash
//! cargo bench --features supabase --bench supabase_benchmarks
//! cargo bench --features supabase --bench supabase_benchmarks -- supabase/rest
//! ```
//!
//! Requests go straight into the axum `Router` (`tower::ServiceExt::oneshot`): routing,
//! middleware, JWT verification, SQL generation, execution and JSON rendering are
//! measured, sockets and HTTP parsing are not. Storage is in memory.
//!
//! Building the request is part of each measurement (`supabase/auth/health` bounds that
//! cost from above); parsing the response body is not. Every response's status is
//! checked; the content is checked once, before measuring, where it could be wrong
//! without the status showing it.

mod common;
#[path = "common/crit.rs"]
mod crit;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use common::{knobs, payload, rt};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use guardian_db::sql::{Database, MemoryStorage, Session};
use guardian_db::supabase::project::ProjectKeys;
use guardian_db::supabase::{
    AppState, Claims, ServiceConfig, SupabaseCompatProject, build_router, jwt,
};
use serde_json::{Value, json};
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tower::ServiceExt;

const JWT_SECRET: &str = "benchmark-jwt-secret-value-0123456789abcdef";
const TENANTS: usize = 100;
const PAGE: usize = 10;

struct Gateway {
    app: Router,
    keys: ProjectKeys,
    /// Access token of a signed-in user, as GoTrue would issue it.
    user_token: String,
    db: Arc<Database<MemoryStorage>>,
    rows: usize,
}

/// A request template. `oneshot` consumes its request, so one is built per iteration.
#[derive(Clone)]
struct Call<'a> {
    method: &'static str,
    uri: String,
    apikey: Option<&'a str>,
    bearer: Option<&'a str>,
    prefer: Option<&'static str>,
    body: Option<String>,
    expect: StatusCode,
}

impl<'a> Call<'a> {
    fn get(uri: impl Into<String>, apikey: &'a str) -> Self {
        Self {
            method: "GET",
            uri: uri.into(),
            apikey: Some(apikey),
            bearer: None,
            prefer: None,
            body: None,
            expect: StatusCode::OK,
        }
    }

    fn post(uri: impl Into<String>, apikey: &'a str, body: &Value) -> Self {
        Self {
            method: "POST",
            body: Some(body.to_string()),
            ..Self::get(uri, apikey)
        }
    }

    fn request(&self) -> Request<Body> {
        let mut builder = Request::builder().method(self.method).uri(&self.uri);
        if let Some(apikey) = self.apikey {
            builder = builder.header("apikey", apikey);
        }
        if let Some(bearer) = self.bearer {
            builder = builder.header("authorization", format!("Bearer {bearer}"));
        }
        if let Some(prefer) = self.prefer {
            builder = builder.header("prefer", prefer);
        }
        match &self.body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(Body::from(body.clone())),
            None => builder.body(Body::empty()),
        }
        .expect("valid request")
    }
}

impl Gateway {
    /// A gateway over `todos` with `rows` rows. Integer keys are fine here: the prefix-key
    /// hazard described in `payload::key` concerns replicated storage only.
    async fn new(rows: usize) -> Self {
        let db = Arc::new(Database::new(Arc::new(MemoryStorage::new()), "app"));
        let now = chrono::Utc::now();
        let keys = ProjectKeys::from_secret(JWT_SECRET, now.timestamp()).expect("project keys");

        let mut claims = Claims::api_key(
            "authenticated",
            now.timestamp(),
            now.timestamp() + 24 * 3600,
        );
        claims.sub = Some("6f1c0f9e-3b7a-4d1e-9c57-0a1b2c3d4e5f".to_string());
        claims.aud = Some("authenticated".to_string());
        let user_token = jwt::sign(&claims, JWT_SECRET).expect("sign user token");

        let values: Vec<String> = (0..rows)
            .map(|i| {
                format!(
                    "({i}, 'tenant-{:03}', '{}', {})",
                    i % TENANTS,
                    payload::text(i as u64, 32),
                    i % 2 == 0
                )
            })
            .collect();
        let mut session = Session::new(db.clone(), "postgres");
        session
            .execute(&format!(
                "CREATE TABLE todos (id int PRIMARY KEY, tenant text, title text, done boolean);
                 INSERT INTO todos VALUES {};",
                values.join(", ")
            ))
            .await
            .expect("seed todos");
        session
            .execute(
                "CREATE FUNCTION add_one(n int) RETURNS int LANGUAGE SQL AS $$ SELECT $1 + 1 $$",
            )
            .await
            .expect("create function");

        let project = SupabaseCompatProject::shell("app", "http://127.0.0.1", keys.clone(), now);
        let app = build_router(AppState::new(db.clone(), project, ServiceConfig::default()));
        Self {
            app,
            keys,
            user_token,
            db,
            rows,
        }
    }

    async fn send(&self, call: &Call<'_>) -> Bytes {
        let response = self
            .app
            .clone()
            .oneshot(call.request())
            .await
            .expect("infallible service");
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        assert_eq!(status, call.expect, "{}: {body:?}", call.uri);
        body
    }

    async fn send_json(&self, call: &Call<'_>) -> Value {
        serde_json::from_slice(&self.send(call).await).expect("JSON response")
    }

    fn tenant_rows(&self) -> usize {
        self.rows / TENANTS
    }
}

fn gateways(runtime: &Runtime) -> Vec<Gateway> {
    knobs::sweep(&[200], &[1_000], &[1_000, 10_000])
        .into_iter()
        .map(|rows| runtime.block_on(Gateway::new(rows)))
        .collect()
}

/// PostgREST-style reads. `rows` in the benchmark id is the table size.
fn rest_reads(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let gateways = gateways(&runtime);
    let mut group = c.benchmark_group("supabase/rest");
    for gateway in &gateways {
        let anon = gateway.keys.anon_key.as_str();

        let list = Call::get(
            format!(
                "/rest/v1/todos?select=id,title,done&tenant=eq.tenant-007&order=id.desc&limit={PAGE}"
            ),
            anon,
        );
        let page = runtime.block_on(gateway.send_json(&list));
        assert_eq!(
            page.as_array().map(Vec::len),
            Some(PAGE.min(gateway.tenant_rows()))
        );
        group.bench_function(BenchmarkId::new("list_filtered", gateway.rows), |b| {
            b.to_async(&runtime).iter(|| gateway.send(&list))
        });

        let single = Call::get("/rest/v1/todos?select=*&id=eq.42", anon);
        let row = runtime.block_on(gateway.send_json(&single));
        assert_eq!(row[0]["id"], 42);
        group.bench_function(BenchmarkId::new("get_by_id", gateway.rows), |b| {
            b.to_async(&runtime).iter(|| gateway.send(&single))
        });

        // `count=exact` makes the gateway run a second, counting statement.
        let counted = Call {
            prefer: Some("count=exact"),
            expect: StatusCode::PARTIAL_CONTENT,
            ..Call::get(
                format!("/rest/v1/todos?select=id&order=id&limit={PAGE}"),
                anon,
            )
        };
        group.bench_function(BenchmarkId::new("list_count_exact", gateway.rows), |b| {
            b.to_async(&runtime).iter(|| gateway.send(&counted))
        });
    }
    group.finish();

    let gateway = &gateways[0];
    let rpc = Call::post(
        "/rest/v1/rpc/add_one",
        &gateway.keys.anon_key,
        &json!({"n": 41}),
    );
    let answer = runtime.block_on(gateway.send(&rpc));
    assert!(String::from_utf8_lossy(&answer).contains("42"));
    let mut group = c.benchmark_group("supabase/rpc");
    group.bench_function("sql_function", |b| {
        b.to_async(&runtime).iter(|| gateway.send(&rpc))
    });
    group.finish();
}

/// PostgREST-style writes. Each one invalidates the engine's decoded-table cache, so
/// the next write decodes the table again and latency grows with table size.
fn rest_writes(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let gateways = gateways(&runtime);
    let mut group = c.benchmark_group("supabase/rest");
    crit::io_bound(&mut group);
    for gateway in &gateways {
        let service = gateway.keys.service_role_key.as_str();

        let insert = Call {
            prefer: Some("return=representation"),
            expect: StatusCode::CREATED,
            ..Call::post(
                "/rest/v1/todos",
                service,
                &json!({"id": gateway.rows, "tenant": "tenant-new", "title": "new", "done": false}),
            )
        };
        let undo = format!("DELETE FROM todos WHERE id = {}", gateway.rows);
        group.bench_function(BenchmarkId::new("insert", gateway.rows), |b| {
            b.to_async(&runtime).iter_custom(|iterations| {
                let (insert, undo) = (&insert, &undo);
                async move {
                    let mut session = Session::new(gateway.db.clone(), "postgres");
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iterations {
                        let start = Instant::now();
                        black_box(gateway.send(insert).await);
                        elapsed += start.elapsed();
                        // Off the clock: keeps the table at its size.
                        session.execute(undo).await.expect("undo insert");
                    }
                    elapsed
                }
            })
        });

        let patch = Call {
            method: "PATCH",
            prefer: Some("return=representation"),
            ..Call::post(
                "/rest/v1/todos?id=eq.42",
                service,
                &json!({"title": "patched"}),
            )
        };
        let patched = runtime.block_on(gateway.send_json(&patch));
        assert_eq!(patched[0]["title"], "patched");
        group.bench_function(BenchmarkId::new("patch", gateway.rows), |b| {
            b.to_async(&runtime).iter(|| gateway.send(&patch))
        });
    }
    group.finish();
}

/// The pg_graphql-compatible endpoint. The schema is derived from the catalog on every
/// request, which is included.
fn graphql(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let gateways = gateways(&runtime);
    let mut group = c.benchmark_group("supabase/graphql");
    for gateway in &gateways {
        let query = format!(
            r#"{{ todosCollection(first: {PAGE}, filter: {{ tenant: {{ eq: "tenant-007" }} }}) {{
                edges {{ node {{ id title done }} }}
            }} }}"#
        );
        let call = Call::post(
            "/graphql/v1",
            &gateway.keys.anon_key,
            &json!({"query": query}),
        );
        // GraphQL reports failures with status 200, so check the payload.
        let response = runtime.block_on(gateway.send_json(&call));
        assert_eq!(
            response["data"]["todosCollection"]["edges"]
                .as_array()
                .map(Vec::len),
            Some(PAGE.min(gateway.tenant_rows())),
            "{response}"
        );
        group.bench_function(BenchmarkId::new("collection_filtered", gateway.rows), |b| {
            b.to_async(&runtime).iter(|| gateway.send(&call))
        });
    }
    group.finish();
}

/// What authentication costs per request.
///
/// - `health`: unauthenticated route, the floor for routing and middleware.
/// - `anon_key` / `service_key`: one token verified (the `apikey` header).
/// - `user_token`: a second one verified (the `Authorization` bearer).
/// - `rejected_key`: a bad signature, turned away before any SQL runs.
/// - `verify_api_key`: the HMAC-SHA256 JWT check alone, without a router.
///
/// The authenticated variants issue the same one-row read, so subtract among them.
fn auth(c: &mut Criterion) {
    let runtime = rt::current_thread();
    let gateway = runtime.block_on(Gateway::new(knobs::pick(200, 1_000, 1_000)));
    let anon = gateway.keys.anon_key.as_str();
    let uri = "/rest/v1/todos?select=id&id=eq.42";
    let foreign = ProjectKeys::from_secret(
        "a-different-secret-value-0123456789abcdef",
        chrono::Utc::now().timestamp(),
    )
    .expect("foreign keys");

    let calls = [
        (
            "health",
            Call {
                apikey: None,
                ..Call::get("/health", anon)
            },
        ),
        ("anon_key", Call::get(uri, anon)),
        (
            "service_key",
            Call::get(uri, gateway.keys.service_role_key.as_str()),
        ),
        (
            "user_token",
            Call {
                bearer: Some(&gateway.user_token),
                ..Call::get(uri, anon)
            },
        ),
        (
            "rejected_key",
            Call {
                expect: StatusCode::UNAUTHORIZED,
                ..Call::get(uri, foreign.anon_key.as_str())
            },
        ),
    ];
    let mut group = c.benchmark_group("supabase/auth");
    for (name, call) in &calls {
        group.bench_function(*name, |b| b.to_async(&runtime).iter(|| gateway.send(call)));
    }
    let now = chrono::Utc::now().timestamp();
    group.bench_function("verify_api_key", |b| {
        b.iter(|| {
            gateway
                .keys
                .verify_api_key(black_box(anon), now)
                .expect("valid key")
        })
    });
    group.finish();
}

criterion_group! {
    name = benches;
    config = crit::criterion();
    targets = rest_reads, rest_writes, graphql, auth
}
criterion_main!(benches);
