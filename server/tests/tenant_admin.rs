//! `ctxone-hub tenant` (ctx-multi-tenant-hub t-006): the commands that edit a
//! tenants file, the binary running them, purge deleting a disabled tenant's
//! rows from Postgres, its ASD judgment store's included, and nothing else,
//! and export and import carrying a tenant's data to another tenant or to a
//! SQLite store.
//!
//! The Postgres tests are skipped unless `TEST_DATABASE_URL` is set;
//! `CTXONE_REQUIRE_POSTGRES` turns the skip into a failure (CI sets both).
//! Tenant names are random, so a shared database is fine.

#[path = "support/row_security.rs"]
mod row_security;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agentstategraph_core::ObjectId;
use agentstategraph_storage::tokio_postgres;
use agentstategraph_storage::{PostgresStorage, SqliteStorage};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use ctxone_hub::asd_sync::AsdStores;
use ctxone_hub::http;
use ctxone_hub::tenant::{Tenant, TenantsFile};
use ctxone_hub::tenant_admin::{Console, TENANT_TABLES, purge_rows, run};
use ctxone_hub::tenant_cache::{PostgresTenants, ROOT_TENANT, TenantCache};
use ctxone_hub::tenant_export::{HubRows, read_pg_rows, read_sqlite_rows, store_refs};

/// What a `ctxone-hub tenant` command printed, and its exit code.
#[derive(Debug)]
struct Ran {
    code: i32,
    out: String,
    err: String,
}

/// Run `ctxone-hub tenant <args>` with no terminal to ask on, and no wait
/// before a purge deletes.
fn tenant_cmd(args: &[&str]) -> Ran {
    ran(args, None)
}

/// [`tenant_cmd`], answering purge's question with `answer`.
fn tenant_cmd_answering(args: &[&str], answer: &str) -> Ran {
    ran(args, Some(answer))
}

fn ran(args: &[&str], answer: Option<&str>) -> Ran {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let answer = answer.map(|a| format!("{a}\n"));
    let mut reply = || Ok(answer.clone().unwrap_or_default());
    let ask: Option<&mut dyn FnMut() -> std::io::Result<String>> = match answer {
        Some(_) => Some(&mut reply),
        None => None,
    };
    let mut console = Console {
        out: &mut out,
        err: &mut err,
        ask,
    };
    let code = run(&args, &mut console, Duration::ZERO);
    Ran {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

/// The tenant `token` reaches through the file at `path`, as a Hub reads it.
fn reaches(path: &Path, token: &str) -> Option<String> {
    TenantsFile::open(path)
        .unwrap()
        .lookup(token)
        .map(|t| t.to_string())
}

fn tenants_file() -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tenants");
    let shown = path.to_str().unwrap().to_owned();
    (dir, path, shown)
}

/// Add `name` and return its token.
fn add(file: &str, name: &str) -> String {
    let r = tenant_cmd(&["add", name, "--tenants-file", file]);
    assert_eq!(r.code, 0, "{r:?}");
    r.out.trim().to_owned()
}

#[test]
fn add_prints_the_token_alone_and_list_shows_the_tenants() {
    let (_dir, path, file) = tenants_file();
    let r = tenant_cmd(&["add", "alice", "--tenants-file", &file]);
    assert_eq!(r.code, 0, "{r:?}");
    // Only the token on stdout, for a script to read.
    assert_eq!(r.out.lines().count(), 1, "{r:?}");
    let token = r.out.trim();
    assert!(token.starts_with("ctx_"), "{r:?}");
    assert!(r.err.contains("Added tenant alice"), "{r:?}");
    assert_eq!(reaches(&path, token).as_deref(), Some("alice"));

    add(&file, "bob");
    assert_eq!(
        tenant_cmd(&["disable", "bob", "--tenants-file", &file]).code,
        0
    );
    let r = tenant_cmd(&["list", "--tenants-file", &file]);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(r.out, "alice\t1 token\nbob\tdisabled (1 token)\n");

    let r = tenant_cmd(&["add", "alice", "--tenants-file", &file]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("already has tenant alice"), "{r:?}");
}

#[test]
fn rotate_disable_and_enable_change_which_tokens_work() {
    let (_dir, path, file) = tenants_file();
    let first = add(&file, "alice");

    let r = tenant_cmd(&["rotate", "alice", "--tenants-file", &file]);
    assert_eq!(r.code, 0, "{r:?}");
    let second = r.out.trim();
    assert_eq!(reaches(&path, &first), None);
    assert_eq!(reaches(&path, second).as_deref(), Some("alice"));

    let r = tenant_cmd(&["disable", "alice", "--tenants-file", &file]);
    assert!(r.err.contains("Disabled tenant alice's 1 token"), "{r:?}");
    assert_eq!(reaches(&path, second), None);
    let r = tenant_cmd(&["disable", "alice", "--tenants-file", &file]);
    assert!(r.err.contains("already disabled"), "{r:?}");
    let r = tenant_cmd(&["rotate", "alice", "--tenants-file", &file]);
    assert_eq!(r.code, 1, "{r:?}");

    let r = tenant_cmd(&["enable", "alice", "--tenants-file", &file]);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(reaches(&path, second).as_deref(), Some("alice"));

    let r = tenant_cmd(&["rotate", "bob", "--tenants-file", &file]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("has no tenant bob"), "{r:?}");
}

#[test]
fn commands_used_wrongly_exit_with_usage() {
    let (_dir, _path, file) = tenants_file();
    let help = tenant_cmd(&[]);
    assert_eq!(help.code, 0);
    assert!(help.out.contains("Usage: ctxone-hub tenant"), "{help:?}");
    for args in [
        vec!["frob", "--tenants-file", &file],
        vec!["add", "--tenants-file", &file],
        vec!["add", "Alice", "--tenants-file", &file],
        vec!["add", "alice", "bob", "--tenants-file", &file],
        vec!["list", "alice", "--tenants-file", &file],
        vec!["add", "alice", "--tenants-file"],
        vec!["add", "alice", "--bogus", "--tenants-file", &file],
    ] {
        let r = tenant_cmd(&args);
        assert_eq!(r.code, 64, "{args:?}: {r:?}");
        assert!(r.err.contains("Usage:"), "{args:?}: {r:?}");
    }
    // Nothing was written.
    assert!(!Path::new(&file).exists());
}

#[test]
fn purge_refuses_before_deleting_anything() {
    let (_dir, path, file) = tenants_file();
    let token = add(&file, "alice");
    // Never reached: each refusal comes first.
    let db = "postgres://nobody@unused.invalid/none";

    let r = tenant_cmd(&[
        "purge",
        "alice",
        "--tenants-file",
        &file,
        "--database-url",
        db,
        "--yes",
    ]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("Disable it first"), "{r:?}");

    tenant_cmd(&["disable", "alice", "--tenants-file", &file]);
    let purge = [
        "purge",
        "alice",
        "--tenants-file",
        &file,
        "--database-url",
        db,
    ];
    let r = tenant_cmd(&purge);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("Run it from a terminal"), "{r:?}");
    let r = tenant_cmd_answering(&purge, "bob");
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("Type the tenant's name"), "{r:?}");
    assert!(r.err.contains("nothing was deleted"), "{r:?}");

    // Still there, disabled.
    tenant_cmd(&["enable", "alice", "--tenants-file", &file]);
    assert_eq!(reaches(&path, &token).as_deref(), Some("alice"));

    // A tenant the file doesn't list, or a file that isn't there, could be a
    // wrong --tenants-file with the tenant in use elsewhere.
    let r = tenant_cmd(&[
        "purge",
        "bob",
        "--tenants-file",
        &file,
        "--database-url",
        db,
        "--yes",
    ]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("has no tenant bob"), "{r:?}");
    let missing = format!("{file}-typo");
    let r = tenant_cmd(&[
        "purge",
        "alice",
        "--tenants-file",
        &missing,
        "--database-url",
        db,
        "--yes",
    ]);
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.err.contains("there's no tenants file at"), "{r:?}");
    assert!(!Path::new(&missing).exists());
}

#[test]
fn a_missing_tenants_file_is_named_not_made() {
    let (_dir, path, file) = tenants_file();
    for args in [
        vec!["list", "--tenants-file", &file],
        vec!["disable", "alice", "--tenants-file", &file],
        vec!["rotate", "alice", "--tenants-file", &file],
    ] {
        let r = tenant_cmd(&args);
        assert_eq!(r.code, 1, "{args:?}: {r:?}");
        assert!(
            r.err.contains("there's no tenants file at"),
            "{args:?}: {r:?}"
        );
    }
    assert!(!path.exists());
}

#[test]
fn the_binary_runs_tenant_commands() {
    let (_dir, path, file) = tenants_file();
    let hub = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_ctxone-hub"))
            .arg("tenant")
            .args(args)
            .env_remove("CTXONE_TENANTS_FILE")
            .output()
            .unwrap()
    };
    let added = hub(&["add", "alice", "--tenants-file", &file]);
    assert!(added.status.success(), "{added:?}");
    let token = String::from_utf8(added.stdout).unwrap();
    assert_eq!(reaches(&path, token.trim()).as_deref(), Some("alice"));

    let listed = hub(&["list", "--tenants-file", &file]);
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "alice\t1 token\n");
    let wrong = hub(&["frob"]);
    assert_eq!(wrong.status.code(), Some(64), "{wrong:?}");
}

// -- Purge on Postgres --

fn url() -> Option<String> {
    match std::env::var("TEST_DATABASE_URL") {
        Ok(u) if !u.is_empty() => Some(u),
        _ => {
            let required =
                std::env::var("CTXONE_REQUIRE_POSTGRES").is_ok_and(|v| !v.is_empty() && v != "0");
            assert!(
                !required,
                "CTXONE_REQUIRE_POSTGRES is set, but TEST_DATABASE_URL isn't"
            );
            eprintln!("skip: TEST_DATABASE_URL not set");
            None
        }
    }
}

/// A tenant name no other test run uses.
fn fresh(tag: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{tag}-{}", &id[..12])
}

struct PgHub {
    app: axum::Router,
    data: TenantCache,
    /// Where the Hub keeps its tenants' ASD judgment stores.
    asd: AsdStores,
    file: TenantsFile,
    path: String,
    _dir: tempfile::TempDir,
}

/// A Hub on Postgres whose tenants file `ctxone-hub tenant` edits, re-read on
/// every request.
async fn pg_hub(url: &str) -> PgHub {
    let root = PostgresStorage::connect_tenant_with_pool_size(url, ROOT_TENANT, 4)
        .await
        .expect("connect");
    let tenants = Arc::new(PostgresTenants::new(root).expect("tenants"));
    let opener = tenants.clone();
    let asd = tokio::task::spawn_blocking(move || opener.asd_stores())
        .await
        .unwrap()
        .expect("ASD stores");
    let data = TenantCache::new(tenants);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tenants");
    std::fs::write(&path, "").unwrap();
    let file = TenantsFile::open_with_reload(&path, Duration::ZERO).unwrap();
    let app = http::multi_tenant_router(
        http::HubConfig {
            mcp_http: true,
            serve_sync: true,
            asd_sync: Some(asd.clone()),
            ..Default::default()
        },
        http::MultiTenant {
            resolver: Arc::new(file.clone()),
            data: data.clone(),
        },
    );
    PgHub {
        app,
        data,
        asd,
        file,
        path: path.to_str().unwrap().to_owned(),
        _dir: dir,
    }
}

fn request(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("x-ctxone-session", "purge-session");
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    let mut req = b.body(body).unwrap();
    req.extensions_mut().insert(ConnectInfo(
        "203.0.113.7:40000".parse::<SocketAddr>().unwrap(),
    ));
    req
}

async fn call(app: &axum::Router, req: Request<Body>) -> (StatusCode, String) {
    let resp = app.clone().oneshot(req).await.expect("router call");
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn ok(app: &axum::Router, token: &str, method: &str, uri: &str, body: Value) -> String {
    let body = (!body.is_null()).then_some(body);
    let (status, text) = call(app, request(method, uri, token, body)).await;
    assert!(status.is_success(), "{method} {uri}: {status}: {text}");
    text
}

/// Give a tenant data in as many tables as the API reaches: a project and its
/// path, facts and their search index, a closed plan's epoch, a reminder, a
/// taint, session statistics and an MCP session.
async fn seed(hub: &PgHub, token: &str, marker: &str) {
    let post = |uri: &'static str, body: Value| ok(&hub.app, token, "POST", uri, body);
    post(
        "/api/projects",
        json!({ "id": "app", "remote_url": "https://git.example.com/app.git", "local_path": "/work/app" }),
    )
    .await;
    for fact in ["pins the release train", "keeps the changelog"] {
        post(
            "/api/memory/remember",
            json!({ "fact": format!("{marker} {fact}"), "context": "ops" }),
        )
        .await;
    }
    post("/api/plans", json!({ "name": "shipped" })).await;
    post("/api/plans/shipped/tasks", json!({ "title": "ship it" })).await;
    post("/api/plans/shipped/tasks/t-001/start", json!({})).await;
    post(
        "/api/plans/shipped/tasks/t-001/complete",
        json!({ "proof": { "kind": "text", "value": "shipped" } }),
    )
    .await;
    post(
        "/api/plans/shipped/close",
        json!({ "summary": format!("{marker} shipped") }),
    )
    .await;
    post("/api/plans/backfill_epochs", Value::Null).await;
    post(
        "/api/reminders",
        json!({ "title": "rotate keys", "instructions": "rotate them", "due_at": "2099-01-01T00:00:00Z" }),
    )
    .await;
    post(
        "/api/taint",
        json!({
            "path": "/memory/ops", "name": format!("{marker}-hold"), "kind": "taint",
            "effect": "warn", "reason": "held", "agent_id": "itest",
        }),
    )
    .await;
    for uri in [
        "/api/memory/recall?topic=release",
        // Builds the leaf index that search reads.
        "/api/state/main/search?query=release",
    ] {
        ok(&hub.app, token, "GET", uri, Value::Null).await;
    }
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "itest", "version": "0" }
        }
    });
    let mut req = request("POST", "/mcp", token, Some(init));
    let headers = req.headers_mut();
    headers.insert("host", "hub.example.test".parse().unwrap());
    headers.insert(
        "accept",
        "application/json, text/event-stream".parse().unwrap(),
    );
    let (status, text) = call(&hub.app, req).await;
    assert_eq!(status, StatusCode::OK, "initialize: {text}");
}

/// Give `tenant`'s ASD judgment store a repo's judgment, as a sync leaves it.
async fn seed_asd(hub: &PgHub, tenant: &str) {
    let tenant = Tenant::new(tenant).unwrap();
    let stores = hub.asd.clone();
    tokio::task::spawn_blocking(move || {
        let asd = stores.open(Some(&tenant)).expect("open the ASD store");
        asd.create_namespace("app-1a2b3c4d").unwrap();
        let repo =
            asd.fork_namespace(agentstategraph_core::Namespace::new("app-1a2b3c4d").unwrap());
        repo.init().unwrap();
        repo.branch("judgment", "main").unwrap();
        repo.set_json(
            "judgment",
            "/asd/v1/ledger/e1",
            &json!({ "claim": "the release train runs weekly" }),
            agentstategraph::CommitOptions::new(
                "itest",
                agentstategraph_core::IntentCategory::Checkpoint,
                "judge",
            ),
        )
        .unwrap();
    })
    .await
    .unwrap();
}

/// A connection of the test's own, to count rows.
async fn db(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(connection);
    client
}

/// Every table of the database with a `tenant_id` column, whether or not
/// purge knows it.
async fn tenant_id_tables(db: &tokio_postgres::Client) -> Vec<String> {
    db.query(
        "SELECT c.table_name::text FROM information_schema.columns c
         JOIN information_schema.tables t
           ON t.table_schema = c.table_schema AND t.table_name = c.table_name
         WHERE c.table_schema = current_schema() AND c.column_name = 'tenant_id'
           AND t.table_type = 'BASE TABLE'
         ORDER BY 1",
        &[],
    )
    .await
    .unwrap()
    .iter()
    .map(|r| r.get(0))
    .collect()
}

/// `tenant`'s row count in each of `tables`.
async fn rows(db: &tokio_postgres::Client, tables: &[String], tenant: &str) -> Vec<(String, i64)> {
    let mut counts = Vec::new();
    for table in tables {
        let n: i64 = db
            .query_one(
                &format!("SELECT count(*) FROM \"{table}\" WHERE tenant_id = $1"),
                &[&tenant],
            )
            .await
            .unwrap()
            .get(0);
        counts.push((table.clone(), n));
    }
    counts
}

fn count(counts: &[(String, i64)], table: &str) -> i64 {
    counts
        .iter()
        .find(|(t, _)| t == table)
        .map_or(0, |(_, n)| *n)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn purge_deletes_every_row_of_the_tenant_and_nothing_else() {
    let Some(url) = url() else { return };
    purge_deletes(&url, &url).await;
}

/// With row-level security on, purge's connection works for the tenant it
/// deletes: one working for another tenant would delete nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_row_security_on_purge_deletes_every_row_of_the_tenant() {
    let Some(url) = url() else { return };
    let schema = row_security::Schema::new(&url, "purge").await;
    let app_url = schema.app_url.clone();
    tokio::task::spawn_blocking(move || row_security::switch_on(&app_url))
        .await
        .unwrap();
    purge_deletes(&schema.app_url, &schema.admin_url).await;
    schema.drop().await;
}

/// A Hub on `url`, and purge, delete a tenant's rows; `count_url` counts them,
/// as a role that sees every tenant's.
async fn purge_deletes(url: &str, count_url: &str) {
    let url = url.to_owned();
    let hub = pg_hub(&url).await;
    let (alice, bob) = (fresh("purged"), fresh("kept"));
    let alice_token = add(&hub.path, &alice);
    let bob_token = add(&hub.path, &bob);
    seed(&hub, &alice_token, "alpha").await;
    seed(&hub, &bob_token, "bravo").await;
    seed_asd(&hub, &alice).await;
    seed_asd(&hub, &bob).await;
    let data = hub.data.clone();
    tokio::task::spawn_blocking(move || data.flush_all())
        .await
        .unwrap();

    let db = db(count_url).await;
    let tables = tenant_id_tables(&db).await;
    let alice_before = rows(&db, &tables, &alice).await;
    let bob_before = rows(&db, &tables, &bob).await;
    let alice_asd = ctxone_hub::asd_sync::tenant_id(&alice);
    let bob_asd = ctxone_hub::asd_sync::tenant_id(&bob);
    let alice_asd_before = rows(&db, &tables, &alice_asd).await;
    let bob_asd_before = rows(&db, &tables, &bob_asd).await;
    for table in ["objects", "commits", "namespaces", "refs"] {
        assert!(
            count(&alice_asd_before, table) > 0,
            "the seed left the ASD store's {table} empty: {alice_asd_before:?}"
        );
    }
    for table in [
        "objects",
        "commits",
        "namespaces",
        "refs",
        "epochs",
        "reminders",
        "taints",
        "leaf_rows",
        "ctxone_projects",
        "ctxone_project_paths",
        "ctxone_sessions",
        "ctxone_mcp_sessions",
    ] {
        assert!(
            count(&alice_before, table) > 0,
            "the seed left {table} empty: {alice_before:?}"
        );
    }

    // Disabled, and closed by the Hub, as purge's wait assumes.
    assert_eq!(
        tenant_cmd(&["disable", &alice, "--tenants-file", &hub.path]).code,
        0
    );
    assert_eq!(
        hub.data.close_refused(&hub.file),
        [Tenant::new(&alice).unwrap()]
    );

    let args = [
        "purge".to_string(),
        alice.clone(),
        "--tenants-file".into(),
        hub.path.clone(),
        "--database-url".into(),
        url.clone(),
        "--yes".into(),
    ];
    let r = std::thread::spawn(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        tenant_cmd(&args)
    })
    .join()
    .unwrap();
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.err.contains(&format!("Purged tenant {alice}")), "{r:?}");

    // Every table, purge's list or not, holds none of alice's rows, even
    // after the Hub flushes again: it closed alice, so it has nothing of
    // alice's to write.
    let data = hub.data.clone();
    tokio::task::spawn_blocking(move || data.flush_all())
        .await
        .unwrap();
    let alice_after = rows(&db, &tables, &alice).await;
    assert!(
        alice_after.iter().all(|(_, n)| *n == 0),
        "left behind: {alice_after:?}"
    );
    let alice_asd_after = rows(&db, &tables, &alice_asd).await;
    assert!(
        alice_asd_after.iter().all(|(_, n)| *n == 0),
        "left behind in the ASD store: {alice_asd_after:?}"
    );
    assert_eq!(rows(&db, &tables, &bob).await, bob_before);
    assert_eq!(rows(&db, &tables, &bob_asd).await, bob_asd_before);
    let r = tenant_cmd(&["list", "--tenants-file", &hub.path]);
    assert_eq!(r.out, format!("{bob}\t1 token\n"));
    let (_, recalled) = call(
        &hub.app,
        request("GET", "/api/memory/recall?topic=release", &bob_token, None),
    )
    .await;
    assert!(
        recalled.contains("bravo pins the release train"),
        "{recalled}"
    );

    // Added again, the name starts with nothing.
    let again = add(&hub.path, &alice);
    let (status, recalled) = call(
        &hub.app,
        request("GET", "/api/memory/recall?topic=release", &again, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{recalled}");
    assert!(!recalled.contains("alpha"), "{recalled}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn purge_refuses_a_database_with_a_tenant_table_it_does_not_know() {
    let Some(url) = url() else { return };
    let hub = pg_hub(&url).await;
    let alice = fresh("unpurged");
    let token = add(&hub.path, &alice);
    seed(&hub, &token, "alpha").await;

    let db = db(&url).await;
    let tables = tenant_id_tables(&db).await;
    let before = rows(&db, &tables, &alice).await;
    // Every table with a tenant_id is one purge knows.
    let unknown: Vec<&String> = tables
        .iter()
        .filter(|t| !TENANT_TABLES.contains(&t.as_str()))
        .collect();
    assert!(unknown.is_empty(), "purge doesn't know {unknown:?}");

    // As if `commits` were a table added after this list.
    let known: Vec<&'static str> = TENANT_TABLES
        .iter()
        .copied()
        .filter(|t| *t != "commits")
        .collect();
    let storage = PostgresStorage::connect_tenant_with_pool_size(&url, ROOT_TENANT, 1)
        .await
        .unwrap();
    let pool = storage.tenant_pool();
    let tenant = Tenant::new(&alice).unwrap();
    let err = tokio::task::spawn_blocking(move || purge_rows(&pool, &tenant, &known))
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.contains("doesn't know: commits"), "{err}");
    assert!(err.contains("nothing was deleted"), "{err}");
    assert_eq!(rows(&db, &tables, &alice).await, before);
}

// -- Export and import --

#[test]
fn export_and_import_refuse_before_reaching_the_database() {
    let (dir, _path, file) = tenants_file();
    add(&file, "alice");
    // Never reached: each refusal comes first.
    let db = "postgres://nobody@unused.invalid/none";
    let taken = dir.path().join("taken");
    std::fs::write(&taken, "mine").unwrap();
    let taken = taken.to_str().unwrap();
    let new = dir.path().join("new");
    let new = new.to_str().unwrap();
    let not_export = dir.path().join("notes.txt");
    std::fs::write(&not_export, "just some notes\n").unwrap();
    let not_export = not_export.to_str().unwrap();
    let missing_file = format!("{file}-typo");

    for (args, says) in [
        (
            vec!["export", "bob", "--out", new, "--tenants-file", &file],
            "has no tenant bob",
        ),
        (
            vec!["export", "alice", "--out", taken, "--tenants-file", &file],
            "export never replaces a file",
        ),
        (
            vec![
                "export",
                "alice",
                "--out",
                new,
                "--tenants-file",
                &missing_file,
            ],
            "there's no tenants file at",
        ),
        (
            vec!["import", "bob", "--in", not_export, "--tenants-file", &file],
            "has no tenant bob",
        ),
        (
            vec!["import", "alice", "--in", new, "--tenants-file", &file],
            "can't read",
        ),
        (
            vec![
                "import",
                "alice",
                "--in",
                not_export,
                "--tenants-file",
                &file,
            ],
            "isn't a CTXone tenant export",
        ),
        (
            vec!["import", "--in", not_export, "--path", new],
            "isn't a CTXone tenant export",
        ),
    ] {
        let mut args = args;
        args.extend(["--database-url", db]);
        let r = tenant_cmd(&args);
        assert_eq!(r.code, 1, "{args:?}: {r:?}");
        assert!(r.err.contains(says), "{args:?}: {r:?}");
    }
    for args in [
        vec!["export", "alice", "--tenants-file", &file],
        vec!["import", "alice", "--tenants-file", &file],
        vec!["import", "alice", "--in", taken, "--path", new],
        vec!["import", "--path", new],
        vec!["export", "alice", "--in", taken, "--tenants-file", &file],
        vec!["import", "alice", "--out", taken, "--tenants-file", &file],
        vec!["purge", "alice", "--path", new, "--tenants-file", &file],
    ] {
        let r = tenant_cmd(&args);
        assert_eq!(r.code, 64, "{args:?}: {r:?}");
        assert!(r.err.contains("Usage:"), "{args:?}: {r:?}");
    }
    assert_eq!(std::fs::read_to_string(taken).unwrap(), "mine");
    assert!(!Path::new(new).exists());
    assert!(!Path::new(&missing_file).exists());
}

/// Run `ctxone-hub tenant <args>` on a thread of its own: the commands that
/// reach the database block, which a test's runtime can't.
fn tenant_cmd_blocking(args: &[&str]) -> Ran {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    std::thread::spawn(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        tenant_cmd(&args)
    })
    .join()
    .unwrap()
}

/// Every ref of AgentStateGraph tenant `id`'s store on `url`, with its target.
async fn refs(url: &str, id: &str) -> BTreeMap<String, ObjectId> {
    let (url, id) = (url.to_owned(), id.to_owned());
    tokio::task::spawn_blocking(move || {
        let root = PostgresStorage::connect_tenant_blocking(&url, ROOT_TENANT, 1).unwrap();
        store_refs(&root.for_tenant(&id).unwrap()).unwrap()
    })
    .await
    .unwrap()
}

/// `tenant`'s rows of the Hub's tables on `url`.
async fn hub_rows(url: &str, tenant: &str) -> HubRows {
    let (url, tenant) = (url.to_owned(), Tenant::new(tenant).unwrap());
    tokio::task::spawn_blocking(move || {
        let root = PostgresStorage::connect_tenant_blocking(&url, ROOT_TENANT, 1).unwrap();
        read_pg_rows(&root.tenant_pool(), &tenant).unwrap()
    })
    .await
    .unwrap()
}

/// What a tenant's token reads back through the Hub: its recall and plans.
async fn reads(hub: &PgHub, token: &str) -> String {
    let mut text = ok(
        &hub.app,
        token,
        "GET",
        "/api/memory/recall?topic=release",
        Value::Null,
    )
    .await;
    text.push_str(&ok(&hub.app, token, "GET", "/api/plans", Value::Null).await);
    text
}

/// Export `tenant` with the Hub on `url`'s tenants file to a new file in
/// `dir`, as `role_url`, and return the file.
fn export_to(hub: &PgHub, tenant: &str, role_url: &str, dir: &Path) -> PathBuf {
    let out = dir.join(format!("{tenant}.export"));
    let r = tenant_cmd_blocking(&[
        "export",
        tenant,
        "--out",
        out.to_str().unwrap(),
        "--tenants-file",
        &hub.path,
        "--database-url",
        role_url,
    ]);
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.out.is_empty(), "{r:?}");
    assert!(
        r.err.contains(&format!("Exported tenant {tenant}")),
        "{r:?}"
    );
    assert!(r.err.contains("data store: "), "{r:?}");
    // Counts, never a token or the tenant's data (every seed's facts are
    // about a "release train").
    assert!(
        !r.err.contains("ctx_") && !r.err.contains("release"),
        "{r:?}"
    );
    out
}

fn import_into(hub: &PgHub, tenant: &str, file: &Path, role_url: &str) -> Ran {
    tenant_cmd_blocking(&[
        "import",
        tenant,
        "--in",
        file.to_str().unwrap(),
        "--tenants-file",
        &hub.path,
        "--database-url",
        role_url,
    ])
}

/// A disabled tenant's export, taken before a purge, loads into a new tenant
/// with every ref of both its stores where it was and its rows of the Hub's
/// tables, and into a new SQLite store just the same. A tenant that isn't
/// empty is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tenant_round_trips_through_export_and_import() {
    let Some(url) = url() else { return };
    let hub = pg_hub(&url).await;
    let (alice, bob, carol) = (fresh("exported"), fresh("imported"), fresh("other"));
    let alice_token = add(&hub.path, &alice);
    let bob_token = add(&hub.path, &bob);
    let carol_token = add(&hub.path, &carol);
    seed(&hub, &alice_token, "alpha").await;
    seed(&hub, &carol_token, "charlie").await;
    seed_asd(&hub, &alice).await;
    let data = hub.data.clone();
    tokio::task::spawn_blocking(move || data.flush_all())
        .await
        .unwrap();
    // Before a purge: disabled, and closed by the Hub.
    assert_eq!(
        tenant_cmd(&["disable", &alice, "--tenants-file", &hub.path]).code,
        0
    );
    assert_eq!(
        hub.data.close_refused(&hub.file),
        [Tenant::new(&alice).unwrap()]
    );

    let dir = tempfile::tempdir().unwrap();
    let file = export_to(&hub, &alice, &url, dir.path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let r = import_into(&hub, &bob, &file, &url);
    assert_eq!(r.code, 0, "{r:?}");
    assert!(
        r.err
            .contains(&format!("Imported tenant {alice}'s export of ")),
        "{r:?}"
    );
    assert!(r.out.is_empty(), "{r:?}");
    assert!(
        !r.err.contains("ctx_") && !r.err.contains("release"),
        "{r:?}"
    );

    let (alice_asd, bob_asd) = (
        ctxone_hub::asd_sync::tenant_id(&alice),
        ctxone_hub::asd_sync::tenant_id(&bob),
    );
    let alice_refs = refs(&url, &alice).await;
    let alice_asd_refs = refs(&url, &alice_asd).await;
    assert!(
        alice_refs.keys().any(|r| r.starts_with("app/")),
        "{alice_refs:?}"
    );
    assert!(
        alice_asd_refs.contains_key("app-1a2b3c4d/judgment"),
        "{alice_asd_refs:?}"
    );
    assert_eq!(refs(&url, &bob).await, alice_refs);
    assert_eq!(refs(&url, &bob_asd).await, alice_asd_refs);
    let rows = hub_rows(&url, &alice).await;
    assert!(
        !rows.projects.is_empty() && !rows.projects[0].local_paths.is_empty(),
        "{rows:?}"
    );
    assert!(!rows.sessions.is_empty(), "{rows:?}");
    assert_eq!(hub_rows(&url, &bob).await, rows);

    // Bob's token reads alice's memory and plans, and nothing of carol's.
    let read = reads(&hub, &bob_token).await;
    assert!(read.contains("alpha pins the release train"), "{read}");
    assert!(read.contains("shipped"), "{read}");
    assert!(!read.contains("charlie"), "{read}");

    // Into a tenant that isn't empty, nothing is imported.
    for tenant in [&bob, &carol] {
        let before = refs(&url, tenant).await;
        let r = import_into(&hub, tenant, &file, &url);
        assert_eq!(r.code, 1, "{r:?}");
        assert!(r.err.contains("isn't empty"), "{r:?}");
        assert!(r.err.contains("Nothing was imported"), "{r:?}");
        assert_eq!(refs(&url, tenant).await, before);
    }

    // And into a new SQLite store, for a single-tenant Hub.
    let db = dir.path().join("ctxone.db");
    let r = tenant_cmd_blocking(&[
        "import",
        "--in",
        file.to_str().unwrap(),
        "--path",
        db.to_str().unwrap(),
    ]);
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.err.contains("ctxone-hub --path"), "{r:?}");
    let sqlite_refs = |path: PathBuf| {
        tokio::task::spawn_blocking(move || store_refs(&SqliteStorage::open(path).unwrap()))
    };
    assert_eq!(sqlite_refs(db.clone()).await.unwrap().unwrap(), alice_refs);
    assert_eq!(
        sqlite_refs(ctxone_hub::asd_sync::sqlite_path(&db))
            .await
            .unwrap()
            .unwrap(),
        alice_asd_refs
    );
    assert_eq!(read_sqlite_rows(&db).unwrap(), rows);

    // A single-tenant Hub on it, started as `ctxone-hub --path` starts one,
    // serves alice's memory, plans and projects.
    let storage = SqliteStorage::open(&db).unwrap();
    let repo = Arc::new(agentstategraph::Repository::new(Box::new(storage)));
    repo.init().unwrap();
    ctxone_hub::migrations::migrate_asg(&repo).unwrap();
    ctxone_hub::migrations::run_migrations(&repo).unwrap();
    let path = db.to_str().unwrap().to_owned();
    let sessions = Arc::new(ctxone_hub::memory_tools::SessionRegistry::load_from_db(
        &path,
    ));
    let single = http::router_with_db_path(
        repo,
        sessions,
        http::HubConfig::default(),
        Some(path),
        false,
    );
    for (uri, says) in [
        (
            "/api/memory/recall?topic=release",
            "alpha pins the release train",
        ),
        ("/api/plans", "shipped"),
        ("/api/projects", "/work/app"),
    ] {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let (status, text) = call(&single, req).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {text}");
        assert!(text.contains(says), "{uri}: {text}");
    }
}

/// With row-level security on, the Hub's own role, which owns nothing and
/// doesn't skip it, exports a tenant and imports it into another: each store
/// is read and written on a connection that works for it, so an export holds
/// that tenant's rows and nothing of another's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_row_security_on_the_hubs_own_role_exports_and_imports() {
    let Some(url) = url() else { return };
    let schema = row_security::Schema::new(&url, "export").await;
    let app_url = schema.app_url.clone();
    tokio::task::spawn_blocking(move || row_security::switch_on(&app_url))
        .await
        .unwrap();
    let hub = pg_hub(&schema.app_url).await;
    let serving = schema.non_owner_url().await;
    let (alice, bob, carol) = (fresh("exported"), fresh("imported"), fresh("other"));
    let alice_token = add(&hub.path, &alice);
    let bob_token = add(&hub.path, &bob);
    let carol_token = add(&hub.path, &carol);
    seed(&hub, &alice_token, "alpha").await;
    seed(&hub, &carol_token, "charlie").await;
    seed_asd(&hub, &alice).await;
    seed_asd(&hub, &carol).await;
    let data = hub.data.clone();
    tokio::task::spawn_blocking(move || data.flush_all())
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let file = export_to(&hub, &alice, &serving, dir.path());
    let r = import_into(&hub, &bob, &file, &serving);
    assert_eq!(r.code, 0, "{r:?}");

    // Counted as a role that sees every tenant's rows.
    let admin = &schema.admin_url;
    let alice_asd = ctxone_hub::asd_sync::tenant_id(&alice);
    let alice_refs = refs(admin, &alice).await;
    let alice_asd_refs = refs(admin, &alice_asd).await;
    let bob_refs = refs(admin, &bob).await;
    assert_eq!(bob_refs, alice_refs);
    assert_eq!(
        refs(admin, &ctxone_hub::asd_sync::tenant_id(&bob)).await,
        alice_asd_refs
    );
    assert_eq!(hub_rows(admin, &bob).await, hub_rows(admin, &alice).await);
    let carol_targets: Vec<ObjectId> = refs(admin, &carol)
        .await
        .into_values()
        .chain(
            refs(admin, &ctxone_hub::asd_sync::tenant_id(&carol))
                .await
                .into_values(),
        )
        .collect();
    assert!(
        bob_refs.values().all(|t| !carol_targets.contains(t)),
        "bob has carol's commits"
    );
    let read = reads(&hub, &bob_token).await;
    assert!(read.contains("alpha pins the release train"), "{read}");
    assert!(!read.contains("charlie"), "{read}");
    schema.drop().await;
}
