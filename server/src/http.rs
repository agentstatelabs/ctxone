//! HTTP REST API for CtxOne Hub.
//!
//! Exposes:
//!   - Basic read endpoints that the Lens web UI needs (health, stats, state, log, search)
//!   - Memory-oriented write endpoints matching the MCP tools (remember, recall, context, etc.)
//!   - Token savings endpoint: GET /api/stats/tokens

use std::sync::Arc;
use std::sync::atomic::Ordering;

use std::net::SocketAddr;

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    middleware::Next,
    response::IntoResponse,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tower_http::cors::{Any, CorsLayer};
use tracing::{debug, info, instrument, warn};

use agentstategraph::{CallContext, CommitOptions, Repository};
use agentstategraph_core::{IntentCategory, Namespace};

use crate::asd_pool::AsdProcessPool;
use crate::graph_write::set_json_if_changed;
use crate::memory_tools::{
    DEFAULT_AGENT_ID, DEFAULT_SESSION_ID, ModelUsage, SESSION_DISCOVERY_MAX_DEPTH,
    SESSION_NODE_ROOT, SessionRegistry, SessionSnapshot, SessionStats, SessionUsage,
    ensure_flat_size, run_prime, run_recall,
};
use crate::plan_tools;
use crate::rate_limit;
use crate::reminder_tools;
use crate::session_links;
use crate::tenant_cache::{Tenancy, TenantCache, TenantState};

/// Hub-wide HTTP configuration.
///
/// The `Default` impl is derived — the zero value for `rate_limit_rpm`
/// (disabled) is deliberately the library default so in-process tests
/// using `tower::ServiceExt::oneshot` (no real peer IP) work without
/// flakes. The Hub binary sets this explicitly from the
/// `--rate-limit-rpm` CLI flag (which defaults to 600 in production).
#[derive(Clone, Debug, Default)]
pub struct HubConfig {
    /// Requests-per-minute per peer IP. `0` disables rate limiting.
    pub rate_limit_rpm: u32,
    /// Named ASD repos with pre-known base URLs: (name, base_url) pairs.
    /// Each entry exposes GET /api/code/{name}/* proxied to <base_url>/api/v1/*.
    /// Parsed from repeated --asd-url name=http://... flags.
    pub asd_repos: Vec<(String, String)>,
    /// Named ASD repos managed by the process pool: (name, db_path) pairs.
    /// The hub spawns `asd-serve` on demand for each repo and kills it after
    /// idle timeout.  Parsed from repeated --asd-repo name=/path/db flags.
    pub asd_pool_repos: Vec<(String, String)>,
    /// Override path to the `asd-serve` binary. `None` → use PATH.
    pub asd_serve_binary: Option<String>,
    /// Idle timeout (seconds) before the pool kills a spawned asd-serve child.
    /// `None` → AsdProcessPool default.
    pub asd_idle_timeout_secs: Option<u64>,
    /// When true, mount the MCP tool surface at `/mcp` (Streamable HTTP) so a
    /// single daemon serves MCP + REST + Lens. Off by default so unit tests
    /// and library callers build a plain REST router. See [`crate::mcp_http`].
    pub mcp_http: bool,
    /// Agent id stamped on commits made through the `/mcp` surface (parity with
    /// `ctxone-hub --agent-id`). Only read when `mcp_http` is true.
    pub agent_id: String,
    /// Optional bearer token guarding the whole HTTP surface (REST + `/mcp`).
    /// When set, requests must send `Authorization: Bearer <token>`, except
    /// from loopback peers unless `require_auth_on_loopback` is set. With
    /// neither this nor `auth_token_file`, no per-request auth is enforced (the
    /// binary warns at startup if bound non-loopback). See [`crate::mcp_http`]
    /// and the auth middleware in this module.
    pub auth_token: Option<String>,
    /// Bearer tokens read from a file and re-read while the hub runs, so they
    /// rotate without a restart (see [`AuthTokenFile`]). Accepted alongside
    /// `auth_token`. From `--auth-token-file`.
    pub auth_token_file: Option<AuthTokenFile>,
    /// Make loopback peers send the bearer token too. Off by default, so the
    /// local CLI, Lens and agents work without one; turn it on when a proxy or
    /// sidecar on 127.0.0.1 fronts the hub, since every request then arrives
    /// from loopback. No effect without a token. From
    /// `--require-auth-on-loopback`.
    pub require_auth_on_loopback: bool,
    /// Extra browser origins allowed to call the API (beyond same-origin, which
    /// is always allowed). A request carrying an `Origin` header that is neither
    /// same-origin nor in this list is rejected (CSRF/DNS-rebinding guard), and
    /// only these origins get CORS response headers. Non-browser clients (CLI,
    /// native MCP) send no `Origin` and are unaffected. From `--allowed-origin`.
    pub allowed_origins: Vec<String>,
    /// Allow browser requests only from `allowed_origins`, never because the
    /// `Origin` matches the request's `Host`. For a hosted hub: behind an
    /// ingress, or under DNS rebinding, `Host` is whatever the caller sent.
    /// From `--strict-origin`.
    pub strict_origin: bool,
    /// Override path to the `ctx` CLI binary used by `POST /api/sessions/sync`
    /// to re-ingest local Claude Code transcripts. `None` → resolve `"ctx"` on
    /// PATH. From `--ctx-binary`.
    pub ctx_binary: Option<String>,
    /// The hub's own loopback base URL (e.g. `http://127.0.0.1:3001`), passed to
    /// the spawned `ctx ingest-session --all` as `--server` so it ingests back
    /// into this hub. `None` on library/test callers (session-sync then targets
    /// the default port). Built from the bind addr by the binary.
    pub self_base_url: Option<String>,
    /// Shared background-sweep toggle. `None` on library/test callers (the
    /// builder substitutes a disabled, non-persisted one). The Hub binary
    /// constructs it from the persisted preference + env seed and keeps a clone
    /// for the sweep loop.
    pub autosync: Option<Autosync>,
    /// Serve AgentStateGraph's sync protocol at `/sync/v1/{store}/…`, behind
    /// the same auth, so other stores push to this Hub's and fetch from it
    /// (ctx-hub-sync t-015, [`crate::sync_service`]). Off by default. From
    /// `--serve-sync`.
    pub serve_sync: bool,
    /// The most one push may send, in bytes. `None` keeps AgentStateGraph's
    /// default (256 MiB). From `--sync-max-push-mb`.
    pub sync_max_push_bytes: Option<u64>,
    /// Where each tenant's ASD judgment store is kept. With `serve_sync`, it's
    /// served at `/asd/sync/v1/{store}/…` behind the same auth
    /// (asd-hub-sync t-012, [`crate::asd_sync`]). `None` serves no ASD sync.
    pub asd_sync: Option<crate::asd_sync::AsdStores>,
    /// Where this machine keeps sync tokens, normally `~/.ctxone`
    /// ([`crate::sync_client`]). `None` reads none; a remote's token then
    /// comes from the environment variable it names.
    pub sync_home: Option<std::path::PathBuf>,
    /// Shared with the background sync loop, so a request and the loop never
    /// sync at once. `None` makes one for the router alone.
    pub sync_lock: Option<Arc<tokio::sync::Mutex<()>>>,
    /// A single-tenant Postgres hub's tables for the project registry and
    /// session stats, on AgentStateGraph's pool (see [`crate::hub_store`]).
    /// `None` for SQLite (whose tables live in `db_path`) and memory. A
    /// multi-tenant Hub's tenants get theirs from their opener.
    pub postgres_tables: Option<crate::hub_store::PgStore>,
}

/// What makes a Hub multi-tenant (see [`multi_tenant_router`]).
#[derive(Clone, Debug)]
pub struct MultiTenant {
    /// Maps each request's bearer token to its tenant. Every request needs
    /// one, loopback included, and rate limits are per tenant (see
    /// [`crate::tenant`]). Replaces `auth_token` and `auth_token_file`.
    pub resolver: Arc<dyn crate::tenant::TenantResolver>,
    /// Each tenant's data, opened on its first request (see
    /// [`crate::tenant_cache`]).
    pub data: TenantCache,
}

/// Runtime state of the background session sweep, shared between the HTTP
/// handlers (which toggle it) and the sweep loop (which reads it each tick).
///
/// Cheap to clone — everything is behind an `Arc` — so it travels inside the
/// cloned-per-request `HubState` and still refers to one shared switch. The
/// preference is persisted to `path` (JSON) so a toggle survives a restart; the
/// env var only seeds the very first run.
#[derive(Clone, Debug)]
pub struct Autosync {
    enabled: Arc<std::sync::atomic::AtomicBool>,
    interval: Arc<std::sync::atomic::AtomicU64>,
    path: Arc<Option<std::path::PathBuf>>,
}

impl Autosync {
    /// Smallest cadence we let a caller set — a runaway toggle at 1s would peg
    /// the machine re-walking every transcript.
    pub const MIN_INTERVAL: u64 = 30;

    /// Build from the persisted file if present, else from the env seed
    /// (`CTXONE_SESSION_SYNC_INTERVAL_SECS` > 0 → enabled at that cadence).
    pub fn new(path: Option<std::path::PathBuf>, env_interval: u64) -> Self {
        let (mut enabled, mut interval) = (env_interval > 0, env_interval.max(Self::MIN_INTERVAL));
        if let Some(p) = &path
            && let Ok(text) = std::fs::read_to_string(p)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        {
            enabled = v
                .get("enabled")
                .and_then(|x| x.as_bool())
                .unwrap_or(enabled);
            interval = v
                .get("interval_secs")
                .and_then(|x| x.as_u64())
                .unwrap_or(interval)
                .max(Self::MIN_INTERVAL);
        }
        Self {
            enabled: Arc::new(std::sync::atomic::AtomicBool::new(enabled)),
            interval: Arc::new(std::sync::atomic::AtomicU64::new(interval)),
            path: Arc::new(path),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn interval_secs(&self) -> u64 {
        self.interval.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn set_interval_secs(&self, secs: u64) {
        self.interval.store(
            secs.max(Self::MIN_INTERVAL),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Write the current preference to disk (best-effort; a failure only means
    /// the toggle won't survive a restart, never a request error).
    pub fn persist(&self) {
        if let Some(p) = self.path.as_ref() {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let body = serde_json::json!({
                "enabled": self.enabled(),
                "interval_secs": self.interval_secs(),
            });
            let _ = std::fs::write(p, body.to_string());
        }
    }
}

/// What every tenant of the Hub shares. On a multi-tenant Hub, what acts on
/// the Hub machine itself is empty or off: no ASD repos, no `ctx` binary, no
/// autosync, no SQLite file.
pub struct HubShared {
    /// Whether requests may reach what acts on the Hub machine itself (see
    /// [`MACHINE_LOCAL_ROUTES`]). False on a multi-tenant Hub.
    pub machine_local: bool,
    /// Background session-sweep toggle (Lens autosync).
    pub autosync: Autosync,
    /// Path to the live sqlite db file, or None for memory/postgres.
    pub db_path: Option<String>,
    /// Named ASD repos with pre-known base URLs (static, no pool).
    pub asd_repos: Arc<Vec<(String, String)>>,
    /// Process pool for dynamically spawned `asd-serve` instances.
    pub asd_pool: Option<Arc<AsdProcessPool>>,
    /// Path to the `ctx` CLI binary for `POST /api/sessions/sync`. `None` → PATH.
    pub ctx_binary: Option<String>,
    /// The hub's own loopback base URL, passed to `ctx ingest-session --all`.
    pub self_base_url: Option<String>,
    /// The tokens the hub accepts, so its own `ctx` subprocesses can be given
    /// one (`CTX_TOKEN`) and get through the auth it enforces.
    pub ctx_auth: AuthTokens,
    /// Project detections still running on the blocking pool, including ones
    /// whose request already timed out. See [`run_detect_bounded`].
    pub detects_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    /// Where this machine keeps sync tokens (`<home>/sync-tokens/<remote>`,
    /// [`crate::sync_client`]). `None` reads none.
    pub sync_home: Option<std::path::PathBuf>,
    /// One sync at a time, whether a request or the background loop asks.
    pub sync_lock: Arc<tokio::sync::Mutex<()>>,
}

/// The REST router's state. It holds no data of its own: handlers take a
/// [`HubState`], built for each request from the request's tenant.
#[derive(Clone)]
pub struct Hub {
    tenancy: Tenancy,
    shared: Arc<HubShared>,
}

/// A request's view of the Hub: its tenant's data, and what every tenant
/// shares. Handlers take it as an extractor. On a multi-tenant Hub it comes
/// from the tenant the auth layer attached to the request, so a handler has no
/// way to reach another tenant's data.
#[derive(Clone)]
pub struct HubState {
    pub repo: Arc<Repository>,
    pub sessions: Arc<SessionRegistry>,
    /// Where the project registry and session stats live: the sqlite file, or
    /// the Postgres tables. `None` for the memory backend.
    pub store: Option<crate::hub_store::HubStore>,
    /// The request's tenant. `None` on a single-tenant Hub.
    pub tenant: Option<crate::tenant::Tenant>,
    /// The tenant's state, which `repo`, `sessions` and `store` come from.
    /// Holding it keeps the tenant open while the request runs.
    pub data: Arc<TenantState>,
    pub hub: Arc<HubShared>,
}

impl axum::extract::FromRequestParts<Hub> for HubState {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        hub: &Hub,
    ) -> Result<Self, Self::Rejection> {
        let (tenant, data) = hub.tenancy.state_for(&parts.extensions).await?;
        Ok(HubState {
            repo: data.repo.clone(),
            sessions: data.sessions.clone(),
            store: data.store.clone(),
            tenant,
            data,
            hub: hub.shared.clone(),
        })
    }
}

impl HubState {
    /// Resolve the session for this request. Always returns a valid
    /// `Arc<SessionStats>` — if the session didn't exist, it's
    /// created on the fly.
    fn session_for(&self, id: &SessionId) -> Arc<SessionStats> {
        self.sessions.get_or_create(&id.0)
    }

    /// Repository scoped to the request's namespace. `"default"` returns
    /// the base repo; anything else forks a sibling Repository sharing the
    /// same storage but keyed on `(namespace, branch)` at the ref layer.
    /// Forking is cheap (no data copy). The namespace must already exist —
    /// ref operations in an unknown namespace surface as 404 via
    /// [`internal_error`]'s `NamespaceNotFound` mapping.
    fn repo_for(&self, ns: &NamespaceId) -> Result<Arc<Repository>, (StatusCode, String)> {
        if ns.0 == Namespace::DEFAULT {
            return Ok(self.repo.clone());
        }
        // The personal namespace sits beside every workspace, so any request
        // may name it, and the first one creates it (ctx-hub-sync t-003).
        if ns.0 == crate::personal::PERSONAL_NAMESPACE {
            return crate::personal::open_for_write(&self.repo)
                .map(Arc::new)
                .map_err(internal_error);
        }
        let namespace =
            Namespace::new(ns.0.as_str()).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        Ok(Arc::new(self.repo.fork_namespace(namespace)))
    }
}

/// Extractor for the session identifier carried by the
/// `X-CTXone-Session` request header. Falls back to `"default"` when
/// the header is absent or malformed.
#[derive(Debug, Clone)]
pub struct SessionId(pub String);

impl<S> axum::extract::FromRequestParts<S> for SessionId
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let id = parts
            .headers
            .get("x-ctxone-session")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_SESSION_ID.to_string());
        Ok(SessionId(id))
    }
}

/// Extractor for the namespace this request operates in. Resolution
/// order: `?namespace=` query parameter (explicit in the URL wins),
/// then the `X-CTXone-Namespace` header, then `"default"`. Namespaces
/// are created by registering a project (`POST /api/projects`) — ref
/// operations in a namespace that doesn't exist return 404.
#[derive(Debug, Clone)]
pub struct NamespaceId(pub String);

impl<S> axum::extract::FromRequestParts<S> for NamespaceId
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        // Valid namespace names are ASCII [A-Za-z0-9_-], so no
        // percent-decoding is needed; an encoded (thus invalid) name
        // fails Namespace::new with a 400 downstream.
        // Emptiness is filtered per source, NOT once at the end: a bare
        // `?namespace=` used to win the `or_else` as `Some("")` and then get
        // filtered away, so a malformed query silently suppressed a perfectly
        // good header and the request fell through to `default`.
        let from_query = parts
            .uri
            .query()
            .and_then(|q| {
                q.split('&').find_map(|pair| {
                    let (k, v) = pair.split_once('=')?;
                    (k == "namespace").then(|| v.trim().to_string())
                })
            })
            .filter(|s| !s.is_empty());
        let explicit = from_query.or_else(|| {
            parts
                .headers
                .get("x-ctxone-namespace")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

        match explicit {
            Some(id) => Ok(NamespaceId(id)),
            None => {
                // This extractor only runs for namespace-scoped handlers, so
                // an absent namespace here means a caller is operating on a
                // workspace it never named. Silently answering "default" is
                // how sessions from ~40 repos ended up in one workspace, and
                // how a ranking got rendered under the wrong branch. Falling
                // back is still the compatible behaviour, but it is no longer
                // a secret.
                let route = parts
                    .extensions
                    .get::<axum::extract::MatchedPath>()
                    .map_or_else(|| parts.uri.path(), |route| route.as_str());
                warn_implicit_namespace(route);
                Ok(NamespaceId(Namespace::DEFAULT.to_string()))
            }
        }
    }
}

/// Warn once per route (`/api/plans/{name}`) that a namespace-scoped request
/// arrived without one.
///
/// Deduped because a polling client would otherwise bury the log in identical
/// lines; the first occurrence per route is what tells you which caller still
/// needs updating. By route, not by path: paths carry the plan names and
/// session ids clients choose, so a set of them would grow without bound, and
/// on a multi-tenant Hub one tenant's requests would mute the warning for
/// another's.
fn warn_implicit_namespace(route: &str) {
    if first_time_for_route(route) {
        tracing::warn!(
            route,
            "request has no namespace; assuming 'default'. Send X-CTXone-Namespace \
             (or ?namespace=) to name the workspace explicitly."
        );
    }
}

/// True the first time `route` is seen this process.
///
/// Split out from the warning so the dedup can be tested without capturing
/// log output.
fn first_time_for_route(route: &str) -> bool {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    match seen.lock() {
        Ok(mut s) => s.insert(route.to_string()),
        // A poisoned lock must not take the request down; warning twice is
        // strictly better than failing here.
        Err(_) => true,
    }
}

/// Extractor for the agent identifier carried by the `X-CTXone-Agent`
/// request header. Falls back to `"ctxone"` when the header is absent
/// or empty. The agent ID is what `ctx blame` displays in the "who"
/// column, so setting it correctly is the cheapest way to answer the
/// question "which tool wrote this fact?".
///
/// It also keeps the device the `X-CTXone-Device` header names, if that's a
/// plausible id (ctx-hub-sync t-016): every commit made for the request
/// carries both, through [`AgentId::caller`].
#[derive(Debug, Clone)]
pub struct AgentId(pub String, Option<String>);

impl AgentId {
    /// The caller as AgentStateGraph records it on a commit: this agent, and
    /// the device the request named.
    pub fn caller(&self) -> CallContext {
        crate::caller::caller(self.0.clone(), self.1.clone())
    }

    /// The device the request named, if plausible.
    pub fn device(&self) -> Option<&str> {
        self.1.as_deref()
    }

    /// Commit options for a write made for this caller.
    pub fn commit_options(
        &self,
        category: IntentCategory,
        description: impl Into<String>,
    ) -> CommitOptions {
        self.caller().commit_options(category, description)
    }
}

impl<S> axum::extract::FromRequestParts<S> for AgentId
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let id = parts
            .headers
            .get("x-ctxone-agent")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_AGENT_ID.to_string());
        Ok(AgentId(
            id,
            crate::caller::device_from_headers(&parts.headers),
        ))
    }
}

/// Build the Hub router with default config.
///
/// Call sites typically construct an empty `SessionRegistry` via
/// `Arc::new(SessionRegistry::new())`. The registry grows as
/// requests arrive and each new `X-CTXone-Session` header is seen.
pub fn router(repo: Arc<Repository>, sessions: Arc<SessionRegistry>) -> Router {
    router_with_config(repo, sessions, HubConfig::default())
}

/// Build the Hub router and attach a sqlite db path. Used by main()
/// when storage is sqlite — the path is what `/api/admin/backup`
/// VACUUMs INTO. Memory/postgres builds use the path-less variants.
pub fn router_with_db_path(
    repo: Arc<Repository>,
    sessions: Arc<SessionRegistry>,
    config: HubConfig,
    db_path: Option<String>,
    with_lens: bool,
) -> Router {
    let mut router = router_with_config_inner(repo, sessions, config, db_path);
    if with_lens {
        router = router.fallback(crate::lens::lens_handler);
    }
    router
}

/// Build the Hub router with Lens UI mounted at `/`.
///
/// API routes (`/api/*`) are handled normally. Every other path falls
/// through to the embedded Lens SPA — index.html is served as the
/// catch-all for client-side routing. Start the Hub with `--lens` to
/// activate this router.
pub fn router_with_lens(
    repo: Arc<Repository>,
    sessions: Arc<SessionRegistry>,
    config: HubConfig,
) -> Router {
    router_with_config(repo, sessions, config).fallback(crate::lens::lens_handler)
}

/// Build the Hub router with explicit HTTP configuration. Convenience
/// wrapper that defaults `db_path` to None (admin/backup endpoints
/// will refuse with a 400 — they need an explicit sqlite path).
pub fn router_with_config(
    repo: Arc<Repository>,
    sessions: Arc<SessionRegistry>,
    config: HubConfig,
) -> Router {
    router_with_config_inner(repo, sessions, config, None)
}

/// Build a multi-tenant Hub's router: each request reaches the data of the
/// tenant its bearer token belongs to (docs/design/MULTI_TENANT_HUB.md).
/// `config.auth_token`, `auth_token_file` and `postgres_tables` don't apply,
/// and neither does what acts on the Hub machine itself: the ASD repos, the
/// `ctx` binary and autosync. Those routes answer 404 (see
/// [`MACHINE_LOCAL_ROUTES`]).
pub fn multi_tenant_router(config: HubConfig, tenants: MultiTenant) -> Router {
    build_router(
        Tenancy::Many(tenants.data),
        Some(tenants.resolver),
        config,
        None,
    )
}

/// How often an [`AuthTokenFile`] is re-read.
const TOKEN_FILE_RELOAD: std::time::Duration = std::time::Duration::from_secs(1);

/// Bearer tokens read from a file: one per line, with blank lines and `#`
/// comments ignored. The file is re-read at most once a second, so tokens
/// rotate without a restart: add the new token as a line, move clients to it,
/// then remove the old line. Every listed token is accepted, and an empty file
/// accepts none. If a later read fails, the tokens last read stay in force and
/// a warning is logged, so a passing error neither opens nor locks the hub; to
/// revoke every token, empty the file rather than delete it.
#[derive(Clone)]
pub struct AuthTokenFile {
    inner: Arc<TokenFileInner>,
}

struct TokenFileInner {
    path: std::path::PathBuf,
    reload: std::time::Duration,
    state: std::sync::Mutex<TokenFileState>,
}

struct TokenFileState {
    tokens: Vec<String>,
    read_at: std::time::Instant,
}

impl std::fmt::Debug for AuthTokenFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The path only, never the tokens.
        f.debug_struct("AuthTokenFile")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

impl AuthTokenFile {
    /// Read `path` now, failing if it can't be read, and re-read it at most
    /// once a second from then on.
    pub fn open(path: impl Into<std::path::PathBuf>) -> std::io::Result<Self> {
        Self::open_with_reload(path, TOKEN_FILE_RELOAD)
    }

    /// [`open`](Self::open) with another re-read interval (tests use zero).
    pub fn open_with_reload(
        path: impl Into<std::path::PathBuf>,
        reload: std::time::Duration,
    ) -> std::io::Result<Self> {
        let path = path.into();
        let tokens = read_token_file(&path)?;
        Ok(Self {
            inner: Arc::new(TokenFileInner {
                path,
                reload,
                state: std::sync::Mutex::new(TokenFileState {
                    tokens,
                    read_at: std::time::Instant::now(),
                }),
            }),
        })
    }

    /// The file's path.
    pub fn path(&self) -> &std::path::Path {
        &self.inner.path
    }

    /// The tokens in force, re-reading the file when it's due.
    pub fn tokens(&self) -> Vec<String> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.read_at.elapsed() >= self.inner.reload {
            state.read_at = std::time::Instant::now();
            match read_token_file(&self.inner.path) {
                Ok(tokens) => state.tokens = tokens,
                Err(e) => warn!(
                    path = %self.inner.path.display(),
                    error = %e,
                    "auth token file unreadable; keeping the tokens last read"
                ),
            }
        }
        state.tokens.clone()
    }
}

fn read_token_file(path: &std::path::Path) -> std::io::Result<Vec<String>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect())
}

/// The bearer tokens the hub accepts: a fixed token (`--auth-token`) and the
/// lines of a token file (`--auth-token-file`). Cheap to clone.
#[derive(Clone, Default)]
pub struct AuthTokens {
    fixed: Option<Arc<String>>,
    file: Option<AuthTokenFile>,
}

impl std::fmt::Debug for AuthTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Whether a fixed token is set, never its value.
        f.debug_struct("AuthTokens")
            .field("fixed", &self.fixed.is_some())
            .field("file", &self.file)
            .finish()
    }
}

impl AuthTokens {
    /// The tokens from `fixed` (an empty string counts as unset) and `file`.
    pub fn new(fixed: Option<String>, file: Option<AuthTokenFile>) -> Self {
        Self {
            fixed: fixed.filter(|t| !t.is_empty()).map(Arc::new),
            file,
        }
    }

    /// Whether a token source is configured. Without one nothing is enforced.
    pub fn is_configured(&self) -> bool {
        self.fixed.is_some() || self.file.is_some()
    }

    /// Whether `presented` is a token the hub accepts right now.
    pub fn accepts(&self, presented: &str) -> bool {
        self.fixed
            .as_deref()
            .is_some_and(|t| constant_time_eq(presented, t))
            || self
                .file
                .as_ref()
                .is_some_and(|f| f.tokens().iter().any(|t| constant_time_eq(presented, t)))
    }

    /// A token for the hub's own `ctx` subprocesses, sent as `CTX_TOKEN`: the
    /// fixed token, else the token file's first line.
    pub fn for_children(&self) -> Option<String> {
        self.fixed.as_deref().cloned().or_else(|| {
            self.file
                .as_ref()
                .and_then(|f| f.tokens().into_iter().next())
        })
    }
}

/// State for the bearer-auth middleware.
#[derive(Clone)]
struct AuthState {
    tokens: AuthTokens,
    /// Let loopback peers through without a token (the default).
    loopback_exempt: bool,
    /// Multi-tenant mode: resolve the token to a tenant instead.
    tenants: Option<Arc<dyn crate::tenant::TenantResolver>>,
}

/// The authority (`host[:port]`) of an `Origin` header value, lowercased and
/// with the scheme stripped. `http://Localhost:3001` → `localhost:3001`.
/// Returns `None` for opaque origins like `null`.
fn origin_authority(origin: &str) -> Option<String> {
    let rest = origin.split_once("://").map(|(_, a)| a).unwrap_or(origin);
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.eq_ignore_ascii_case("null") {
        None
    } else {
        Some(authority.to_ascii_lowercase())
    }
}

/// Is this browser `Origin` allowed to call the hub? Same-origin (the Origin's
/// authority equals the request `Host`) is allowed unless `strict`; otherwise
/// the origin must be in the configured allow-list. Non-browser clients send no
/// `Origin` and never reach this check.
fn origin_is_allowed(origin: &str, host: Option<&str>, allow: &[String], strict: bool) -> bool {
    match origin_authority(origin) {
        None => false, // opaque/`null` origin — never same-origin, never listed
        Some(auth) => {
            if !strict
                && let Some(h) = host
                && auth == h.to_ascii_lowercase()
            {
                return true; // same-origin
            }
            allow.iter().any(|a| {
                a.eq_ignore_ascii_case(origin) || origin_authority(a).is_some_and(|aa| aa == auth)
            })
        }
    }
}

/// State for the Origin-guard middleware: the extra allowed origins, and
/// whether only those are allowed.
#[derive(Clone)]
struct OriginState {
    allowed: Arc<Vec<String>>,
    strict: bool,
}

/// Reject requests carrying a disallowed `Origin` — the CSRF / DNS-rebinding
/// guard. A page you visit in a browser can `fetch()` a loopback hub, and
/// loopback peers are auth-exempt, so without this a malicious site could drive
/// the API. Non-browser clients (CLI, native MCP) send no `Origin` and pass
/// straight through; same-origin (Lens) is always allowed.
async fn require_allowed_origin(
    State(state): State<OriginState>,
    req: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    if let Some(origin) = req
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        let host = req
            .headers()
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok());
        if !origin_is_allowed(origin, host, &state.allowed, state.strict) {
            return (
                StatusCode::FORBIDDEN,
                "cross-origin request rejected (add the origin with --allowed-origin)",
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// Constant-time string comparison, so a wrong token can't be recovered by
/// timing how far the comparison got. Length mismatch returns false but still
/// scans the provided token to keep timing independent of the secret's length.
fn constant_time_eq(provided: &str, expected: &str) -> bool {
    let (a, b) = (provided.as_bytes(), expected.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for (i, &byte) in a.iter().enumerate() {
        diff |= byte ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

/// Whole-surface bearer auth. When a token is configured, every request must
/// carry `Authorization: Bearer <token>`, except from loopback peers while they
/// are exempt (the default: local CLI, Lens and same-host agents work
/// tokenless; `--require-auth-on-loopback` ends that). When no token is
/// configured, nothing is enforced here (the binary warns at startup if it
/// bound to a non-loopback address). A request whose peer address is unknown
/// (no `ConnectInfo`) is treated as untrusted — fail closed.
///
/// In multi-tenant mode every request needs a token, loopback included, since
/// there's no local user. The token's tenant is attached to the request; an
/// unknown token is a 401, and a resolver that can't answer is a 503.
///
/// Either way, a health check without a token gets through
/// ([`is_tokenless_health_check`]), so load balancers and container health
/// checks need no secret. It learns only that the Hub is up.
async fn require_auth(
    State(auth): State<AuthState>,
    mut req: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    if is_tokenless_health_check(&req) {
        return next.run(req).await;
    }

    if let Some(tenants) = &auth.tenants {
        // Owned, so the request isn't borrowed across the await.
        let resolved = match bearer_token(&req).map(str::to_owned) {
            Some(token) if !token.is_empty() => tenants.resolve(&token).await,
            _ => Ok(None),
        };
        return match resolved {
            Ok(Some(tenant)) => {
                req.extensions_mut().insert(tenant);
                next.run(req).await
            }
            Ok(None) => unauthorized(),
            Err(e) => {
                warn!(error = %e, "tenant lookup failed");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "can't look up the token's tenant right now; try again",
                )
                    .into_response()
            }
        };
    }

    if !auth.tokens.is_configured() {
        // No token configured → no per-request enforcement.
        return next.run(req).await;
    }

    // Peer address is attached by `into_make_service_with_connect_info`. Absent
    // in unit tests (oneshot) and any misconfig → treat as non-loopback (fail
    // closed). Tests inject `ConnectInfo` explicitly to exercise both paths.
    let is_loopback = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().is_loopback())
        .unwrap_or(false);
    if is_loopback && auth.loopback_exempt {
        return next.run(req).await;
    }

    match bearer_token(&req) {
        Some(t) if auth.tokens.accepts(t) => next.run(req).await,
        _ => unauthorized(),
    }
}

/// Where `build_router` mounts [`health`]. Its answer is fixed, so it reads no
/// data and opens no tenant.
const HEALTH_PATH: &str = "/api/health";

/// A `GET` or `HEAD` of [`HEALTH_PATH`] with no `Authorization` header. One
/// that sends a token has it checked like any other request, so a wrong token
/// is a 401 here too.
fn is_tokenless_health_check(req: &axum::extract::Request) -> bool {
    req.uri().path() == HEALTH_PATH
        && matches!(
            *req.method(),
            axum::http::Method::GET | axum::http::Method::HEAD
        )
        && !req
            .headers()
            .contains_key(axum::http::header::AUTHORIZATION)
}

/// The token of an `Authorization: Bearer <token>` header.
fn bearer_token(req: &axum::extract::Request) -> Option<&str> {
    req.headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
}

fn unauthorized() -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        "missing or invalid bearer token (Authorization: Bearer <token>)",
    )
        .into_response()
}

/// Put the request's tenant on its span, so its log lines and trace carry
/// the tenant (never the token). Runs inside the request span.
async fn record_tenant(req: axum::extract::Request, next: Next) -> axum::response::Response {
    if let Some(tenant) = req.extensions().get::<crate::tenant::Tenant>() {
        tracing::Span::current().record("ctxone.tenant", tenant.as_str());
    }
    next.run(req).await
}

fn router_with_config_inner(
    repo: Arc<Repository>,
    sessions: Arc<SessionRegistry>,
    config: HubConfig,
    db_path: Option<String>,
) -> Router {
    let store = db_path
        .clone()
        .map(crate::hub_store::HubStore::Sqlite)
        .or_else(|| {
            config
                .postgres_tables
                .clone()
                .map(crate::hub_store::HubStore::Postgres)
        });
    let tenant = TenantState::new(repo, sessions, store);
    build_router(Tenancy::One(Arc::new(tenant)), None, config, db_path)
}

/// The routes that act on the Hub machine itself: session sync, import and
/// autosync run the `ctx` CLI over its transcripts, the admin backup copies
/// its SQLite file, and `/api/code` reaches its ASD repos. A multi-tenant Hub
/// answers them with [`machine_local_off`].
pub const MACHINE_LOCAL_ROUTES: &[&str] = &[
    "/api/sessions/discoverable",
    "/api/sessions/import",
    "/api/sessions/ignore",
    "/api/sessions/unignore",
    "/api/sessions/autosync",
    "/api/sessions/sync",
    "/api/admin/backup",
    "/api/code",
    "/api/code/{*rest}",
    "/api/sync/remotes",
    "/api/sync/remotes/{name}",
    "/api/sync/namespaces/{ns}",
    "/api/sync/status",
    "/api/sync/run",
];

/// A multi-tenant Hub's answer to [`MACHINE_LOCAL_ROUTES`]. Takes no state,
/// so it opens no tenant.
async fn machine_local_off() -> (StatusCode, &'static str) {
    (
        StatusCode::NOT_FOUND,
        "this Hub serves many tenants, so it has nothing that acts on its own machine: no \
         session sync or import, autosync, backups or ASD code intelligence",
    )
}

/// The router for either kind of Hub. `resolver` is set exactly when the Hub
/// is multi-tenant.
fn build_router(
    tenancy: Tenancy,
    resolver: Option<Arc<dyn crate::tenant::TenantResolver>>,
    config: HubConfig,
    db_path: Option<String>,
) -> Router {
    // CORS reflects an Origin only when it's same-origin or explicitly allowed
    // (never `Any`), so cross-origin pages can't read API responses. The
    // Origin-guard middleware below additionally blocks such requests from
    // executing; this layer just supplies correct headers for allowed origins.
    let cors_allow = Arc::new(config.allowed_origins.clone());
    let cors_strict = config.strict_origin;
    let cors = CorsLayer::new()
        .allow_origin(tower_http::cors::AllowOrigin::predicate(
            move |origin: &axum::http::HeaderValue, parts: &axum::http::request::Parts| {
                let host = parts
                    .headers
                    .get(axum::http::header::HOST)
                    .and_then(|v| v.to_str().ok());
                origin
                    .to_str()
                    .map(|o| origin_is_allowed(o, host, &cors_allow, cors_strict))
                    .unwrap_or(false)
            },
        ))
        .allow_methods(Any)
        .allow_headers(Any);

    // Request tracing layer — emits a span per HTTP request. At `info` level
    // you get one line per request with method, URI, status, and latency.
    // At `debug` you also get the request body, at `trace` the response body.
    // A span, a request log line and duration metrics for every request,
    // named by the OpenTelemetry HTTP conventions.
    // The span declares `ctxone.tenant` for `record_tenant` to fill in.
    let trace = oxtel_tower::HttpServerLayer::new().with_span(|info| {
        oxtel_tower::server_span!(
            info,
            otel.status_description = tracing::field::Empty,
            ctxone.tenant = tracing::field::Empty,
        )
    });

    // Rate limiter — returns None when rpm=0 (disabled). Keyed by tenant in
    // multi-tenant mode, by peer IP otherwise.
    let governor = rate_limit::build_layer(config.rate_limit_rpm, resolver.is_some());

    // What acts on the Hub machine itself is configured only for a
    // single-tenant Hub.
    let machine_local = tenancy.machine_local();
    let sync_tenancy = config.serve_sync.then(|| tenancy.clone());
    let asd_sync = config
        .asd_sync
        .clone()
        .filter(|_| config.serve_sync)
        .map(|stores| (tenancy.clone(), stores));
    let asd_repos = Arc::new(if machine_local {
        config.asd_repos.clone()
    } else {
        Vec::new()
    });

    // Build a process pool if any pool repos were configured.
    let asd_pool = if config.asd_pool_repos.is_empty() || !machine_local {
        None
    } else {
        Some(Arc::new(AsdProcessPool::new(
            config.asd_pool_repos.clone(),
            config.asd_serve_binary.clone(),
            config
                .asd_idle_timeout_secs
                .map(std::time::Duration::from_secs),
        )))
    };

    // Prepare the MCP-over-HTTP state before `asd_*` move into the shared
    // state. Only built when enabled (the daemon path); library/test callers
    // leave `mcp_http` false and get a plain REST router. Its services use each
    // tenant's own session registry, so MCP recall/savings land in the same
    // rows the REST side flushes.
    let mcp_state = config.mcp_http.then(|| {
        crate::mcp_http::McpHttpState::new(
            tenancy.clone(),
            config.agent_id.clone(),
            asd_repos.clone(),
            asd_pool.clone(),
            // When a bearer token guards the surface, the auth middleware is the
            // real gate, so relax rmcp's loopback-only Host allow-list to let
            // authenticated remote clients reach /mcp.
            config.auth_token.is_some() || config.auth_token_file.is_some() || resolver.is_some(),
        )
    });

    let state = Hub {
        tenancy,
        shared: Arc::new(HubShared {
            machine_local,
            db_path: db_path.filter(|_| machine_local),
            asd_repos,
            asd_pool,
            ctx_binary: config.ctx_binary.clone().filter(|_| machine_local),
            self_base_url: config.self_base_url.clone().filter(|_| machine_local),
            ctx_auth: AuthTokens::new(config.auth_token.clone(), config.auth_token_file.clone()),
            detects_in_flight: Arc::default(),
            sync_home: config.sync_home.clone().filter(|_| machine_local),
            sync_lock: config.sync_lock.clone().unwrap_or_default(),
            autosync: config
                .autosync
                .clone()
                .filter(|_| machine_local)
                .unwrap_or_else(|| Autosync::new(None, 0)),
        }),
    };

    let mut router = Router::new()
        // Stats (the health check is mounted below, outside the rate limiter)
        .route("/api/tenant", get(request_tenant))
        .route("/api/stats/tokens", get(token_stats))
        .route("/api/stats/tokens/{session_id}", get(session_token_stats))
        .route("/api/stats/sessions", get(list_sessions))
        .route("/api/sessions/imported", get(imported_session_ids))
        .route("/api/stats/backfill_by_model", post(backfill_by_model))
        .route("/api/stats/llm_usage", post(record_llm_usage))
        .route("/api/stats/plan/{plan}/cost", get(plan_cost))
        .route("/api/stats/{ref_name}", get(stats))
        // Read endpoints (for Lens)
        .route("/api/state/{ref_name}", get(get_state))
        .route("/api/state/{ref_name}/paths", get(list_paths))
        .route("/api/state/{ref_name}/search", get(search_values))
        .route("/api/log/{ref_name}", get(get_log))
        // Per-day commit counts for the activity heatmap. Aggregated here so
        // the browser does not fetch thousands of commits just to count them.
        .route("/api/stats/activity/{ref_name}", get(activity_stats))
        .route("/api/blame/{ref_name}", get(blame))
        .route("/api/diff", get(diff_refs))
        .route("/api/merge", post(merge_refs))
        .route("/api/branches", get(list_branches).post(create_branch))
        .route("/api/branches/reset", post(reset_branch))
        .route("/api/branches/{name}", axum::routing::delete(delete_branch))
        // Memory endpoints (high-level)
        .route("/api/memory/remember", post(remember))
        .route("/api/memory/forget", post(forget))
        .route("/api/memory/recall", get(recall))
        .route("/api/memory/context/{project}", get(context))
        .route("/api/memory/prime", post(prime))
        .route("/api/memory/pinned", get(list_pinned))
        .route("/api/memory/summarize_session", post(summarize_session))
        .route("/api/memory/what_changed_since", get(what_changed_since))
        .route("/api/memory/why_did_we", get(why_did_we))
        // On-demand instruction disclosure (t-005). Docs are compiled in, so
        // these need no repo/session — they describe the running binary.
        .route("/api/help", get(help_lookup))
        .route("/api/help/manifest", get(help_manifest))
        // Plan endpoints
        .route("/api/export", get(export_graph))
        .route("/api/import", post(import_graph))
        .route("/api/fsck", post(fsck))
        .route("/api/secrets/scan", get(scan_secrets))
        .route("/api/db/upgrade", post(db_upgrade))
        .route("/api/docs", get(list_docs).post(register_doc))
        .route("/api/plans", get(list_plans).post(create_plan))
        // Static path registered before `/api/plans/{name}` so it wins the match.
        .route("/api/plans/stale", get(stale_plan_tasks))
        .route("/api/plans/backfill_epochs", post(backfill_plan_epochs))
        // Epoch view + download (per-plan sealed checkpoints). `{id}/export`
        // registered before the bare list so path matching is unambiguous.
        .route("/api/epochs/{id}/export", get(export_epoch))
        .route("/api/epochs", get(list_epochs))
        .route("/api/plans/{name}", get(get_plan).delete(delete_plan))
        .route(
            "/api/plans/{name}/tasks",
            get(list_plan_tasks).post(add_plan_task),
        )
        .route(
            "/api/plans/{name}/tasks/{task_id}",
            get(get_plan_task).patch(edit_plan_task),
        )
        .route(
            "/api/plans/{name}/tasks/{task_id}/start",
            post(start_plan_task),
        )
        .route(
            "/api/plans/{name}/tasks/{task_id}/complete",
            post(complete_plan_task),
        )
        .route(
            "/api/plans/{name}/tasks/{task_id}/link",
            post(link_plan_task),
        )
        .route(
            "/api/plans/{name}/tasks/{task_id}/abandon",
            post(abandon_plan_task),
        )
        .route("/api/plans/{name}/next", get(next_plan_task))
        .route("/api/plans/{name}/archive", post(archive_plan))
        .route("/api/plans/{name}/provenance", get(plan_provenance))
        .route(
            "/api/plans/{name}/force_complete",
            post(force_complete_plan),
        )
        .route("/api/plans/{name}/close", post(close_plan_handler))
        .route("/api/plans/{name}/move", post(move_plan_handler))
        .route("/api/plans/{name}/relocate", post(relocate_plan))
        .route("/api/plans/{name}/unpack", post(unpack_plan_descriptions))
        .route("/api/move", post(move_subtree))
        // Reminder endpoints
        .route(
            "/api/reminders",
            get(list_reminders_handler).post(create_reminder_handler),
        )
        .route("/api/reminders/due", get(remind_me_handler))
        .route("/api/reminders/{id}", get(get_reminder_handler))
        .route("/api/reminders/{id}/snooze", post(snooze_reminder_handler))
        .route(
            "/api/reminders/{id}/approve",
            post(approve_reminder_handler),
        )
        .route("/api/reminders/{id}/cancel", post(cancel_reminder_handler))
        .route("/api/reminders/{id}/start", post(start_reminder_handler))
        .route("/api/reminders/{id}/record", post(record_reminder_handler))
        // Session turn capture (full request/response/tool/usage JSON)
        .route(
            "/api/sessions/{sid}/turns",
            get(list_session_turns).put(put_session_turns_bulk),
        )
        .route(
            "/api/sessions/{sid}/turns/{idx}",
            post(put_session_turn).get(get_session_turn),
        )
        // Topic-arc segmentation of a session (t-003).
        .route("/api/sessions/{sid}/segments", get(session_segments))
        .route("/api/sessions/{sid}/starter", get(session_starter))
        // Recall-injection audit for a session (t-004).
        .route("/api/sessions/{sid}/recall-log", get(session_recall_log))
        // Session title (t-016): human-readable name for a session id.
        .route(
            "/api/sessions/{sid}/title",
            axum::routing::put(put_session_title).get(get_session_title),
        )
        .route(
            "/api/sessions/{sid}/meta",
            axum::routing::put(put_session_meta),
        )
        .route(
            "/api/sessions/{sid}/provenance",
            axum::routing::put(put_session_provenance),
        )
        .route(
            "/api/sessions/{sid}/burn",
            axum::routing::put(put_session_burn),
        )
        .route(
            "/api/sessions/{sid}/usage",
            axum::routing::put(put_session_usage),
        )
        .route(
            "/api/sessions/{sid}/analysis",
            get(get_session_analysis).put(put_session_analysis),
        )
        .route("/api/sessions/{sid}", axum::routing::delete(delete_session))
        .route(
            "/api/sessions/{sid}/move",
            axum::routing::post(move_session),
        )
        .route(
            "/api/sessions/{sid}/derive_links",
            axum::routing::post(derive_session_links),
        )
        .route(
            "/api/sessions/{sid}/links",
            axum::routing::post(add_session_link),
        )
        .route("/api/namespaces", get(list_namespaces))
        .route("/api/namespaces/summary", get(namespaces_summary))
        .route("/api/session_tombstones", get(list_session_tombstones))
        // Taint / quarantine / watch
        .route(
            "/api/taint",
            get(list_taints_handler).post(apply_taint_handler),
        )
        .route("/api/taint/check", get(check_taint_handler))
        .route(
            "/api/taint/{id}",
            axum::routing::delete(remove_taint_handler),
        )
        // Projects (namespace registry) — one project = one code repo = one
        // ASG namespace. See crate::project for the registry itself.
        .route(
            "/api/projects",
            get(list_projects_handler).post(register_project_handler),
        )
        .route("/api/projects/detect", get(detect_project_handler))
        .route("/api/projects/{id}", get(get_project_handler))
        .route("/api/projects/{id}/paths", post(add_project_path_handler));

    if machine_local {
        router = router
            .route("/api/sessions/discoverable", get(discoverable_sessions))
            .route("/api/sessions/import", post(import_sessions))
            .route("/api/sessions/ignore", post(ignore_sessions))
            .route("/api/sessions/unignore", post(unignore_sessions))
            .route(
                "/api/sessions/autosync",
                get(get_autosync).post(set_autosync),
            )
            // Session sync (t-019): re-ingest local Claude Code transcripts by
            // spawning the co-located `ctx ingest-session --all` CLI.
            .route("/api/sessions/sync", post(sync_sessions))
            // Admin endpoints
            .route("/api/admin/backup", post(admin_backup))
            // Push to a remote Hub and pull from it (ctx-hub-sync t-006).
            .route(
                "/api/sync/remotes",
                get(sync_list_remotes).post(sync_add_remote),
            )
            .route(
                "/api/sync/remotes/{name}",
                axum::routing::delete(sync_remove_remote),
            )
            .route(
                "/api/sync/namespaces/{ns}",
                axum::routing::put(sync_map_namespace).delete(sync_unmap_namespace),
            )
            .route("/api/sync/status", get(sync_status))
            .route("/api/sync/run", post(sync_run));
        // Mount ASD repo registry + per-repo proxy routes when any repos are
        // configured (either static URLs or pool-managed repos).
        if !state.shared.asd_repos.is_empty() || state.shared.asd_pool.is_some() {
            router = router
                .route("/api/code", get(list_asd_repos))
                .route("/api/code/{repo}/prefetch", post(prefetch_asd_repo))
                .route("/api/code/{repo}/{*path}", get(proxy_asd).post(proxy_asd));
        }
    } else {
        for path in MACHINE_LOCAL_ROUTES {
            router = router.route(path, axum::routing::any(machine_local_off));
        }
    }

    // The health check reads nothing, so it skips the rate limiter: there's
    // nothing to protect, and a limited probe could get a healthy Hub
    // restarted. Its own copies of the layers keep its log line and tenant.
    let health_check = Router::new()
        .route("/api/health", get(health))
        .layer(axum::middleware::from_fn(record_tenant))
        .layer(trace.clone())
        .layer(cors.clone());

    // Raise the request-body limit from Axum's 2 MB default: a whole-session
    // bulk turn write (or an /api/import seed) legitimately runs to many MB, and
    // the default silently 413'd them before the handler's own 128 MiB cap could
    // apply. The handler still enforces SESSION_TURNS_BULK_MAX_BYTES.
    let mut router = router
        .layer(DefaultBodyLimit::max(SESSION_TURNS_BULK_MAX_BYTES))
        .layer(axum::middleware::from_fn(record_tenant))
        .layer(trace)
        .layer(cors)
        .with_state(state);

    // Mount the MCP surface at `/mcp` when enabled. Merged after `with_state`
    // (both are `Router<()>`) so it carries its own `McpHttpState` and sits
    // outside the REST rate limiter — long-lived MCP sessions would otherwise
    // trip the per-IP RPM cap.
    if let Some(mcp_state) = mcp_state {
        router = router.merge(crate::mcp_http::mcp_router(mcp_state));
    }

    // Sync at `/sync/v1`, merged like MCP so the auth layer below covers it.
    // It reads bodies to its own limits, which `DefaultBodyLimit` doesn't set.
    if let Some(tenancy) = sync_tenancy {
        router = router.merge(
            crate::sync_service::router(tenancy, config.sync_max_push_bytes)
                .layer(oxtel_tower::HttpServerLayer::new()),
        );
    }
    // ASD judgment's sync at `/asd/sync/v1`, the same way (asd-hub-sync t-012).
    if let Some((tenancy, stores)) = asd_sync {
        router = router.merge(
            crate::asd_sync::router(tenancy, stores, config.sync_max_push_bytes)
                .layer(oxtel_tower::HttpServerLayer::new()),
        );
    }

    // Apply the rate limiter LAST so it runs FIRST in the request
    // lifecycle (tower layers execute in reverse insertion order).
    // tower_governor's GovernorLayer produces axum-native responses on
    // its own — no HandleErrorLayer wrapping needed. When rpm=0, the
    // build_layer call returns None and rate limiting is completely
    // absent, which is what unit tests using `oneshot` rely on since
    // they have no real peer IP to key against.
    if let Some(layer) = governor {
        router = router.layer(layer);
    }
    router = router.merge(health_check);

    // Bearer auth outermost — runs first, before rate limiting and routing, so
    // unauthenticated non-loopback traffic is rejected before doing any work.
    // Added last = outermost layer. Guards REST + /mcp alike.
    let auth_state = AuthState {
        tokens: AuthTokens::new(config.auth_token.clone(), config.auth_token_file.clone()),
        loopback_exempt: !config.require_auth_on_loopback,
        tenants: resolver,
    };
    router = router.layer(axum::middleware::from_fn_with_state(
        auth_state,
        require_auth,
    ));

    // Origin guard even further out — reject disallowed cross-origin browser
    // requests before auth/rate-limit/routing. Whole-surface (REST + /mcp).
    let origin_state = OriginState {
        allowed: Arc::new(config.allowed_origins.clone()),
        strict: config.strict_origin,
    };
    router = router.layer(axum::middleware::from_fn_with_state(
        origin_state,
        require_allowed_origin,
    ));

    router
}

// -- ASD proxy --

#[derive(Serialize)]
struct AsdRepoInfo {
    name: String,
    url: String,
    /// "static" for pre-running URLs registered via --asd-url; "pool" for
    /// pool-managed children registered via --asd-path.
    source: &'static str,
    /// "running" if a process exists (or the static URL is always assumed
    /// running); "idle" if pool-managed but not yet spawned.
    status: &'static str,
}

/// GET /api/code — list all configured ASD repos (static + pool-managed),
/// each annotated with its `source` and live `status`.
async fn list_asd_repos(s: HubState) -> Json<Vec<AsdRepoInfo>> {
    let mut out: Vec<AsdRepoInfo> = s
        .hub
        .asd_repos
        .iter()
        .map(|(name, url)| AsdRepoInfo {
            name: name.clone(),
            url: url.clone(),
            source: "static",
            status: "running",
        })
        .collect();
    // Append pool repos (without resolving their port — they may not be running yet).
    if let Some(pool) = &s.hub.asd_pool {
        let static_names: std::collections::HashSet<&str> =
            s.hub.asd_repos.iter().map(|(n, _)| n.as_str()).collect();
        for name in pool.repo_names().await {
            if static_names.contains(name.as_str()) {
                continue;
            }
            let status = if pool.is_running(&name).await {
                "running"
            } else {
                "idle"
            };
            out.push(AsdRepoInfo {
                name: name.clone(),
                url: format!("pool:{name}"),
                source: "pool",
                status,
            });
        }
    }
    Json(out)
}

/// POST /api/code/{repo}/prefetch — warm a pool-managed repo by spawning its
/// `asd-serve` child (if not already running). Returns 200 with the base URL
/// once /health passes. Idempotent.
async fn prefetch_asd_repo(s: HubState, Path(repo): Path<String>) -> axum::response::Response {
    match resolve_asd_base(&s, &repo).await {
        Ok(base) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            format!(
                r#"{{"name":"{}","url":"{}","status":"running"}}"#,
                repo, base
            ),
        )
            .into_response(),
        Err(msg) => (StatusCode::NOT_FOUND, msg).into_response(),
    }
}

/// Resolve the base URL for a repo, trying static URLs first then the pool.
async fn resolve_asd_base(s: &HubState, repo: &str) -> Result<String, String> {
    // Static URL wins (user-configured, no process management needed)
    if let Some((_, url)) = s.hub.asd_repos.iter().find(|(n, _)| n == repo) {
        return Ok(url.trim_end_matches('/').to_string());
    }
    // Fall back to process pool
    if let Some(pool) = &s.hub.asd_pool {
        return pool.base_url(repo).await;
    }
    Err(format!("unknown ASD repo: {repo}"))
}

/// Forward GET/POST /api/code/{repo}/{*path} → <asd_url>/api/v1/{path}.
/// Routes to the ASD instance registered under {repo} name (static or pool).
async fn proxy_asd(
    s: HubState,
    Path((repo, path)): Path<(String, String)>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> axum::response::Response {
    let base = match resolve_asd_base(&s, &repo).await {
        Ok(b) => b,
        Err(msg) => return (StatusCode::NOT_FOUND, msg).into_response(),
    };

    let target = match query.filter(|q| !q.is_empty()) {
        Some(q) => format!("{}/api/v1/{}?{}", base, path, q),
        None => format!("{}/api/v1/{}", base, path),
    };

    let client = reqwest::Client::new();
    let upstream = match client.get(&target).send().await {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    };

    let status_u16: u16 = upstream.status().as_u16();
    let status = axum::http::StatusCode::from_u16(status_u16).unwrap_or(StatusCode::BAD_GATEWAY);
    let ct: String = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    // Preserve cache-control when the upstream sets it — asd-serve's SSE
    // endpoint sends `no-cache`, and intermediaries respect it.
    let cache_control = upstream
        .headers()
        .get(reqwest::header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    // Forward the body as a STREAM instead of buffering it. This is what
    // lets `/api/v1/events` (SSE, text/event-stream) work through the
    // proxy — that response never ends, so the old `.bytes().await` would
    // hang forever. Ordinary JSON responses stream through identically
    // (the client sees chunked transfer instead of content-length, which
    // every HTTP client handles), so no content-type branching is needed.
    let body = axum::body::Body::from_stream(upstream.bytes_stream());
    let mut resp = axum::http::Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, ct);
    if let Some(cc) = cache_control {
        resp = resp.header(axum::http::header::CACHE_CONTROL, cc);
    }
    resp.body(body)
        .unwrap_or_else(|e| (StatusCode::BAD_GATEWAY, e.to_string()).into_response())
}

// -- Helpers --

/// Map a `RepoError` to an HTTP status. Missing paths / objects /
/// refs become 404; everything else is a 500 (and logged).
fn internal_error(e: agentstategraph::RepoError) -> (StatusCode, String) {
    use agentstategraph::RepoError;
    use agentstategraph::tree::TreeError;
    let msg = e.to_string();
    let status = match &e {
        RepoError::Tree(TreeError::PathNotFound(_))
        | RepoError::Tree(TreeError::ObjectNotFound(_))
        | RepoError::RefNotFound(_)
        | RepoError::BranchNotFound(_)
        | RepoError::CommitNotFound(_)
        | RepoError::NamespaceNotFound(_)
        | RepoError::Storage(agentstategraph_storage::StorageError::NamespaceNotFound(_)) => {
            StatusCode::NOT_FOUND
        }
        // Ambiguous prefix is a client input problem, not "not found".
        RepoError::AmbiguousCommitPrefix { .. } => StatusCode::BAD_REQUEST,
        RepoError::CrossNamespaceAccessDenied => StatusCode::FORBIDDEN,
        _ => {
            warn!(error = %msg, "request returned 500");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    (status, msg)
}

fn importance_to_confidence(importance: &str) -> f64 {
    match importance {
        "high" => 0.95,
        "medium" => 0.7,
        "low" => 0.4,
        _ => 0.7,
    }
}

fn timestamp_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    format!("{:x}", now.as_nanos())
}

// -- Handlers --

/// `GET /api/health`: the Hub is up. It needs no token
/// ([`is_tokenless_health_check`]), so its answer is the same for everyone.
async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok", "service": "ctxone-hub" }))
}

/// `GET /api/tenant`: the tenant the request's token belongs to, so a client
/// can check a token. `null` on a single-tenant Hub.
async fn request_tenant(
    tenant: Option<axum::Extension<crate::tenant::Tenant>>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "tenant": tenant.map(|t| t.0.to_string()) }))
}

/// `GET /api/stats/tokens` — process-wide aggregate across every session.
///
/// For backward compat this endpoint keeps returning a single
/// snapshot-shaped object. The shape matches `SessionSnapshot`, with
/// `session_id = "_aggregate"` to make the roll-up obvious.
async fn token_stats(s: HubState) -> impl IntoResponse {
    // Refresh the default session's flat-size cache. Since graph size
    // is process-global we only need to populate one cache — the
    // aggregate reads the max across sessions.
    let default_session = s.sessions.get_or_create(DEFAULT_SESSION_ID);
    ensure_flat_size(&s.repo, &default_session, "main");
    Json(s.sessions.aggregate())
}

/// `GET /api/stats/tokens/{session_id}` — stats for a specific session.
///
/// Returns 404 if the session hasn't written anything yet. (The
/// registry auto-creates sessions on header read, so once a client
/// has touched the Hub once, its ID is valid here.)
async fn session_token_stats(
    s: HubState,
    ns: NamespaceId,
    Path(session_id): Path<String>,
) -> Result<Json<SessionSnapshot>, (StatusCode, String)> {
    // Refresh flat-size against the default session so the cache
    // reflects current graph state; the max-across-sessions rule in
    // aggregate() does not help a single-session read.
    let default_session = s.sessions.get_or_create(DEFAULT_SESSION_ID);
    ensure_flat_size(&s.repo, &default_session, "main");

    match s.sessions.snapshot(&session_id) {
        Some(mut snap) => {
            // Best-effort session title (t-016) + meta (t-021). Read from
            // the request's namespace; None when absent.
            if let Ok(repo) = s.repo_for(&ns) {
                snap.name = read_session_title(&repo, "main", &session_id);
                let meta = read_session_meta(&repo, "main", &session_id);
                snap.source = meta.source;
                snap.started_at = meta.started_at;
                snap.updated_at = meta.updated_at;
                snap.models_used = meta.models_used;
            }
            apply_fallback_ratio(&mut snap, s.sessions.aggregate().cumulative_ratio);
            Ok(Json(snap))
        }
        None => Err((
            StatusCode::NOT_FOUND,
            format!("session not found: {}", session_id),
        )),
    }
}

/// `GET /api/stats/sessions` — per-session breakdown.
///
/// Each snapshot's `name` is populated best-effort from the
/// `/sessions/{id}/title` graph node in the request's namespace (t-016);
/// sessions with no ingested title report `name: null`.
/// `GET /api/stats/sessions` — the sessions that live in this workspace.
///
/// The session REGISTRY (token/burn stats) is process-global — one LRU keyed
/// by globally-unique session id — but a session's NODES live in exactly one
/// namespace's graph (Phase 4 moved the pre-existing ones there). So the graph
/// is the source of truth for which workspace a session belongs to, and this
/// filters the global registry down to the sessions actually present in the
/// requested namespace.
///
/// Membership is a shallow `repo.get` on `/sessions/{id}` — it returns the map
/// node without resolving its children, so this stays cheap even for the
/// default namespace's large sessions. It also catches the titleless early
/// sessions (only turns, no title/meta) that a title-based filter would miss.
///
/// Session ids that have a node in this namespace's graph.
///
/// A session counts when it, or one of its children, is a leaf (an atom or
/// an empty map): a session in a named namespace always carries a
/// `title`/`meta` leaf. Reliable for named namespaces, where every session was
/// ingested or moved with a full subtree. Read from [`sessions_view`], so a
/// session's turns are never fetched.
fn session_ids_with_nodes(repo: &Repository) -> std::collections::HashSet<String> {
    session_ids_in(&sessions_view(repo))
}

/// `/sessions` read [`SESSION_DISCOVERY_MAX_DEPTH`] levels deep, in one pass
/// over the store: each session's children, with leaves as values and deeper
/// nodes summarized (`{"_truncated": true, "_keys" | "_len": …}`). Empty when
/// there are no sessions.
fn sessions_view(repo: &Repository) -> serde_json::Map<String, serde_json::Value> {
    match repo.get_json_capped("main", SESSION_NODE_ROOT, SESSION_DISCOVERY_MAX_DEPTH) {
        Ok(serde_json::Value::Object(sessions)) => sessions,
        _ => serde_json::Map::new(),
    }
}

/// The sessions in a [`sessions_view`] that have a leaf, by the rule of the
/// `list_paths` walk this replaced: the session itself is an atom or an empty
/// map, or one of its children is an atom or an empty map.
fn session_ids_in(
    view: &serde_json::Map<String, serde_json::Value>,
) -> std::collections::HashSet<String> {
    use serde_json::Value;
    // A child two levels down: an atom is a value, a map or list a summary.
    let child_is_leaf = |v: &Value| match v {
        Value::Object(summary) => summary
            .get("_keys")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty),
        Value::Array(_) => false,
        _ => true,
    };
    view.iter()
        .filter(|(_, session)| match session {
            Value::Object(children) => children.is_empty() || children.values().any(child_is_leaf),
            Value::Array(items) => items.iter().any(child_is_leaf),
            _ => true,
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// `GET /api/sessions/imported` — every session id that has a `/sessions/{id}`
/// subtree in ANY namespace.
///
/// The CLI's `ctx session list` uses this to flag which discovered transcripts
/// are already imported, regardless of which workspace they landed in. It is
/// the cross-namespace union of [`session_ids_with_nodes`] — the same walk
/// [`list_sessions`] does to compute "placed elsewhere", but returned whole
/// rather than used as a filter. Namespace-agnostic by design, so the request's
/// namespace header is ignored.
async fn imported_session_ids(s: HubState) -> impl IntoResponse {
    let mut ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Ok(names) = s.repo.list_namespaces() {
        for name in names {
            if let Ok(repo) = s.repo_for(&NamespaceId(name.as_str().to_string())) {
                ids.extend(session_ids_with_nodes(&repo));
            }
        }
    }
    // `list_namespaces` may omit the default namespace when it has no refs yet;
    // fold it in explicitly so a default-only install still reports correctly.
    if let Ok(repo) = s.repo_for(&NamespaceId(Namespace::DEFAULT.to_string())) {
        ids.extend(session_ids_with_nodes(&repo));
    }
    let mut out: Vec<String> = ids.into_iter().collect();
    out.sort();
    Json(out)
}

/// `GET /api/stats/sessions` — the sessions that live in this workspace.
///
/// The registry (token/burn stats) is process-global — one LRU keyed by
/// globally-unique session id — but a session's NODES live in one namespace's
/// graph (Phase 4 placed the pre-existing ones). Two kinds of session need
/// different treatment, which is why this is not a single graph check:
///
/// - **Ingested / moved** sessions have a `/sessions/{id}` subtree in exactly
///   one namespace. They show in that workspace.
/// - **Registry-only** sessions — created by `recall` or `record_llm_usage`
///   with a session header but never ingested — have stats and NO node
///   anywhere. Their rightful home is `default`, the catch-all.
///
/// So `default` shows everything NOT placed in a named workspace, and a named
/// workspace shows the sessions whose nodes are actually there. `default` is
/// computed as the complement over named namespaces (each small, one
/// `list_paths` apiece) so a registry-only session is never orphaned.
async fn list_sessions(s: HubState, ns: NamespaceId) -> impl IntoResponse {
    let default_session = s.sessions.get_or_create(DEFAULT_SESSION_ID);
    ensure_flat_size(&s.repo, &default_session, "main");
    let mut snaps = s.sessions.snapshot_all();
    let is_default_ns = ns.0 == Namespace::DEFAULT;

    // Placed elsewhere = has a node in any named namespace. In `default`,
    // everything else (default-resident sessions AND registry-only ghosts)
    // stays.
    let mut placed = std::collections::HashSet::new();
    if is_default_ns {
        if let Ok(names) = s.repo.list_namespaces() {
            for name in names {
                if name.as_str() == Namespace::DEFAULT {
                    continue;
                }
                if let Ok(repo) = s.repo_for(&NamespaceId(name.as_str().to_string())) {
                    placed.extend(session_ids_with_nodes(&repo));
                }
            }
        }
        snaps.retain(|snap| !placed.contains(&snap.session_id));
    }

    // Decorate with title/meta from the workspace being viewed: one view of
    // `/sessions` for titles and turns, and every meta in one batched read,
    // instead of three reads per session.
    if let Ok(repo) = s.repo_for(&ns) {
        let view = sessions_view(&repo);
        let mut here = session_ids_in(&view);
        if !is_default_ns {
            snaps.retain(|snap| here.contains(&snap.session_id));
        }
        here.retain(|id| !placed.contains(id));
        add_usage_rollups(&repo, "main", &mut snaps, &here);
        let meta_paths: Vec<String> = snaps
            .iter()
            .map(|snap| session_meta_path(&snap.session_id))
            .collect();
        let meta_paths: Vec<&str> = meta_paths.iter().map(String::as_str).collect();
        let metas = repo
            .get_json_many("main", &meta_paths)
            .unwrap_or_else(|_| vec![None; meta_paths.len()]);
        let with_turns = crate::turns::sessions(&repo);
        for (snap, meta) in snaps.iter_mut().zip(metas) {
            let node = view.get(&snap.session_id);
            snap.name = node
                .and_then(|n| n.get("title"))
                .and_then(|t| t.as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            let meta = session_meta_from(meta.as_ref());
            snap.source = meta.source;
            snap.started_at = meta.started_at;
            snap.updated_at = meta.updated_at;
            snap.models_used = meta.models_used;
            // Whether a turns node exists. Lets the Sessions view skip the
            // first-turn title probe for turn-less sessions instead of 404-ing
            // on each.
            snap.has_turns = with_turns.contains(&snap.session_id);
        }
    }
    // Lend the workspace-aggregate ratio to sessions that spent tokens but have
    // no recall counters of their own (see `apply_fallback_ratio`). Computed
    // once — it's a roll-up over the same session set.
    let aggregate_ratio = s.sessions.aggregate().cumulative_ratio;
    for snap in &mut snaps {
        apply_fallback_ratio(snap, aggregate_ratio);
    }
    Json(snaps)
}

/// `POST /api/stats/backfill_by_model` — recompute per-model usage from the
/// stored per-turn snapshots for every session in this namespace.
///
/// The per-model split (t-023) only accrues for usage recorded AFTER the
/// feature shipped; historical sessions have an empty `by_model`. But the raw
/// material is already persisted: each stored turn (`crate::turns`)
/// carries its own `model` and `tokens`. This walks those, sums per model, and
/// REPLACES the session's `by_model` — no re-ingest (so no double-counting of
/// the flat totals) and no graph writes (so no memory loss). Idempotent:
/// re-running recomputes the same replacement. Scoped to the request namespace;
/// call once per workspace whose sessions you want backfilled.
///
/// **Bounded per request.** The whole-namespace walk is capped by a wall-clock
/// budget (`max_secs`, default 20s) and an optional `limit`, and returns a
/// `next_offset` cursor plus a `done` flag. A namespace whose db is too large
/// to drain in one request is paged: loop, passing back `offset=next_offset`
/// until `done` is true. This is why the earlier one-shot version timed out on
/// very large dbs. The single-session form (`?session=`, the ingest hot path)
/// ignores the cursor and always processes exactly that session.
#[derive(Deserialize)]
struct BackfillByModelQuery {
    /// Backfill just this one session (idempotent recompute from its stored
    /// turns). The ingest calls this per session so a re-ingest never inflates
    /// the per-model split. Omit to backfill every session in the namespace.
    #[serde(default)]
    session: Option<String>,
    /// Resume cursor for the whole-namespace path: skip this many sessions (in
    /// sorted order) before processing. Callers loop, passing back the
    /// `next_offset` from the previous response until `done` is true.
    #[serde(default)]
    offset: usize,
    /// Optional hard cap on how many sessions this request processes, on top of
    /// the wall-clock budget below.
    #[serde(default)]
    limit: Option<usize>,
    /// Soft wall-clock budget in seconds. The whole-namespace walk stops once
    /// this elapses (after finishing the in-flight session) and returns a
    /// cursor, so a single request can never exceed the HTTP timeout no matter
    /// how large the namespace's db is. `0` is treated as 1.
    #[serde(default = "default_backfill_max_secs")]
    max_secs: u64,
}

fn default_backfill_max_secs() -> u64 {
    20
}

/// Whether a model id belongs to the OpenAI/Codex family, whose usage records
/// count cached tokens INSIDE `input_tokens` (unlike Anthropic, which reports
/// input disjoint from cache_read). Matches `gpt-*`, `codex*` (incl.
/// `codex-auto-review`), and the `o1/o3/o4` reasoning line. Kept in lockstep
/// with the frontend pricing families in `web/src/lib/pricing.ts`.
fn is_openai_family(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.starts_with("gpt-")
        || m.starts_with("codex")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
}

/// Recompute one session's `by_model` split from its stored turns and write it
/// into the registry. Returns `(updated, turns_scanned)`; `updated` is false
/// when the session has no usable turns (its existing split is left untouched —
/// callers that need such sessions zeroed must delete them, since the display
/// falls back to the raw atomics when `by_model` is empty).
fn backfill_one_session(
    repo: &Repository,
    sessions: &crate::memory_tools::SessionRegistry,
    sid: &str,
    models_seen: &mut std::collections::BTreeSet<String>,
) -> (bool, usize) {
    // One read per session: the whole turns subtree as an object keyed by
    // zero-padded index. Missing/non-object subtrees are simply skipped.
    let Some(turns) = crate::turns::read(repo, sid) else {
        return (false, 0);
    };
    let Some(obj) = turns.as_object() else {
        return (false, 0);
    };

    let mut by_model: std::collections::BTreeMap<String, crate::memory_tools::ModelUsage> =
        Default::default();
    let mut scanned = 0usize;
    for turn in obj.values() {
        let model = turn.get("model").and_then(|v| v.as_str()).unwrap_or("");
        // Skip placeholders: empty, "unknown", and angle-bracket sentinels
        // like "<synthetic>" that some stored turns carry.
        if model.is_empty() || model == "unknown" || model.starts_with('<') {
            continue;
        }
        let tok = turn.get("tokens");
        let field = |k: &str| {
            tok.and_then(|t| t.get(k))
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        };
        let cache_read = field("cache_read");
        // OpenAI/Codex report `input_tokens` INCLUDING the cached portion
        // (`cached_input_tokens` → cache_read is a subset of input), whereas
        // Anthropic reports input DISJOINT from cache_read. Summing input +
        // cache_read as-is therefore double-counts the cached tokens for
        // OpenAI-family models — ~2x on cache-heavy sessions. Subtract the
        // cached portion so input means "fresh input" for every provider, the
        // Anthropic convention every downstream sum and cost calc assumes.
        // Idempotent: stored turns keep the provider-native format, so this
        // recomputes the same corrected split however often backfill runs.
        let input = if is_openai_family(model) {
            field("input").saturating_sub(cache_read)
        } else {
            field("input")
        };
        let entry = by_model.entry(model.to_string()).or_default();
        entry.input_tokens += input;
        entry.output_tokens += field("output");
        entry.cache_read_tokens += cache_read;
        // Stored turns use the provider's field name `cache_creation`;
        // ModelUsage calls it cache_create.
        entry.cache_create_tokens += field("cache_creation");
        entry.call_count += 1;
        scanned += 1;
        models_seen.insert(model.to_string());
    }

    if !by_model.is_empty() {
        sessions.get_or_create(sid).set_by_model(by_model);
        (true, scanned)
    } else {
        (false, scanned)
    }
}

async fn backfill_by_model(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<BackfillByModelQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;

    // Single-session path (the ingest hot path): always process just that one
    // session — one turns read is fast enough that no budget is needed.
    if let Some(sid) = q.session.as_deref().filter(|s| !s.is_empty()) {
        let mut models_seen: std::collections::BTreeSet<String> = Default::default();
        let (updated, turns) = backfill_one_session(&repo, &s.sessions, sid, &mut models_seen);
        let sessions_updated = usize::from(updated);
        let turns_scanned = turns;
        if let Some(store) = &s.store {
            s.sessions.flush(store);
        }
        return Ok(Json(serde_json::json!({
            "status": "ok",
            "namespace": ns.0,
            "sessions_updated": sessions_updated,
            "turns_scanned": turns_scanned,
            "models": models_seen,
            "total": 1,
            "processed": 1,
            "next_offset": serde_json::Value::Null,
            "done": true,
        })));
    }

    // Whole-namespace path: bounded per request, resumable via a cursor.
    let budget = std::time::Duration::from_secs(q.max_secs.max(1));
    let p = run_namespace_backfill(&repo, &s.sessions, q.offset, q.limit, budget);

    // Persist so the backfill survives a restart (it's a REPLACE, so flushing
    // the same result again is harmless).
    if let Some(store) = &s.store {
        s.sessions.flush(store);
    }

    Ok(Json(serde_json::json!({
        "status": "ok",
        "namespace": ns.0,
        "sessions_updated": p.sessions_updated,
        "turns_scanned": p.turns_scanned,
        "models": p.models_seen,
        "total": p.total,
        "processed": p.processed,
        "next_offset": match p.next_offset {
            Some(v) => serde_json::json!(v),
            None => serde_json::Value::Null,
        },
        "done": p.next_offset.is_none(),
    })))
}

/// Progress of one whole-namespace backfill request.
struct NsBackfillProgress {
    sessions_updated: usize,
    turns_scanned: usize,
    models_seen: std::collections::BTreeSet<String>,
    processed: usize,
    /// Where to resume from next (`None` once every session has been processed).
    next_offset: Option<usize>,
    total: usize,
}

/// Backfill a slice of a namespace's sessions, stopping at `limit` sessions or
/// when `budget` elapses (whichever first), and report where to resume. Session
/// ids are sorted so the cursor is stable across requests.
fn run_namespace_backfill(
    repo: &Repository,
    sessions: &crate::memory_tools::SessionRegistry,
    offset: usize,
    limit: Option<usize>,
    budget: std::time::Duration,
) -> NsBackfillProgress {
    let mut ids: Vec<String> = session_ids_with_nodes(repo).into_iter().collect();
    ids.sort();
    let total = ids.len();

    let start = std::time::Instant::now();
    let hard_cap = limit.unwrap_or(usize::MAX);
    let mut models_seen: std::collections::BTreeSet<String> = Default::default();
    let mut sessions_updated = 0usize;
    let mut turns_scanned = 0usize;

    let mut idx = offset.min(total);
    let mut processed = 0usize;
    while idx < total && processed < hard_cap {
        let (updated, turns) = backfill_one_session(repo, sessions, &ids[idx], &mut models_seen);
        if updated {
            sessions_updated += 1;
        }
        turns_scanned += turns;
        idx += 1;
        processed += 1;
        // Always make at least one session of progress, then honour the budget.
        if start.elapsed() >= budget {
            break;
        }
    }

    NsBackfillProgress {
        sessions_updated,
        turns_scanned,
        models_seen,
        processed,
        next_offset: if idx >= total { None } else { Some(idx) },
        total,
    }
}

#[derive(Deserialize)]
struct LlmUsageRequest {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    // Accept both spellings: the `ctx` CLI's ingest path posts
    // `cache_creation_tokens` (matching the provider's raw usage field name),
    // while native callers use `cache_create_tokens`. Without the alias the
    // CLI's cache-creation tokens were silently dropped to 0.
    #[serde(default, alias = "cache_creation_tokens")]
    cache_create_tokens: u64,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    /// Token classes the four fields above cannot express, under the
    /// reporting agent's own names (Codex `reasoning_output_tokens`, Gemini
    /// `thoughts`/`tool`, Android Studio's TEXT/IMAGE modality split).
    ///
    /// Captured verbatim and accumulated additively. Callers should send
    /// these *in addition to* the normalised four, not instead of them: the
    /// four remain the cross-agent common denominator that ratios are
    /// computed from.
    #[serde(default)]
    extra_tokens: std::collections::BTreeMap<String, u64>,
}

/// `POST /api/stats/llm_usage` — record one LLM turn's token usage
/// against the caller's session.
///
/// Agents call this after each significant LLM turn with the numbers
/// copied straight from the provider's `usage` field. The Hub
/// accumulates per-session counters and returns the updated
/// `SessionSnapshot` so callers can see the running totals in one
/// round trip.
///
/// The session is resolved via `X-CTXone-Session` (same mechanism as
/// every other endpoint). Unknown sessions are auto-created.
///
/// Returns **400** when the JSON body fails to deserialize (axum's
/// extractor surfaces this automatically). `input_tokens` and
/// `output_tokens` are required; cache tokens, model, and provider
/// are optional. All numeric fields are `u64`, so negative values
/// are rejected by the JSON parser.
#[instrument(skip_all, fields(session = %session_id.0, model = req.model.as_deref().unwrap_or("")))]
async fn record_llm_usage(
    s: HubState,
    session_id: SessionId,
    Json(req): Json<LlmUsageRequest>,
) -> Result<Json<SessionSnapshot>, (StatusCode, String)> {
    let session = s.session_for(&session_id);
    session.record_llm_usage(
        req.input_tokens,
        req.output_tokens,
        req.cache_read_tokens,
        req.cache_create_tokens,
        req.model.clone(),
        req.provider.clone(),
    );
    session.record_extra_tokens(&req.extra_tokens);

    // Refresh the flat-size cache so the returned snapshot's
    // graph-size fields aren't stale — cheap, one walk at worst.
    ensure_flat_size(&s.repo, &session, "main");

    let snap = SessionSnapshot::from_session(&session_id.0, &session);
    info!(
        input = req.input_tokens,
        output = req.output_tokens,
        cache_read = req.cache_read_tokens,
        cache_create = req.cache_create_tokens,
        session = %session_id.0,
        "llm_usage"
    );
    Ok(Json(snap))
}

async fn stats(
    s: HubState,
    ns: NamespaceId,
    Path(ref_name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    repo.stats(&ref_name).map(Json).map_err(internal_error)
}

#[derive(Deserialize)]
struct HelpQuery {
    /// Feature name or phrase; absent -> full catalog.
    topic: Option<String>,
    /// When true, resolve locally only — do not proxy an unknown topic to the
    /// other tool. Set by the proxied child call to break the chain.
    #[serde(default)]
    no_proxy: bool,
}

/// `GET /api/help?topic=<feature|phrase>[&no_proxy=true]` — on-demand
/// instruction disclosure. No repo/session: the docs are compiled into this
/// binary (t-005). On a local miss it proxies to the owning binary (e.g. asd),
/// except on a multi-tenant Hub, which runs no other programs.
async fn help_lookup(
    State(hub): State<Hub>,
    Query(q): Query<HelpQuery>,
) -> Json<serde_json::Value> {
    let proxy = !q.no_proxy && hub.shared.machine_local;
    Json(crate::help::resolve(q.topic.as_deref(), proxy))
}

/// `GET /api/help/manifest` — this binary's lightweight feature index, published
/// so a unified `help` can route across the separate ctx/asd binaries.
async fn help_manifest() -> Json<serde_json::Value> {
    Json(crate::help::manifest())
}

/// The plans in a session's `/session_links/<sid>` sidecar.
fn plans_in_links(links: &serde_json::Value) -> Vec<String> {
    links
        .get("links")
        .and_then(|l| l.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("plan").and_then(|p| p.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// The sessions linked to plans in this workspace, with the plans each is
/// linked to, from one read of `/session_links`. Each session's usage comes
/// from the Hub's statistics, filled in from its usage rollup where they lack
/// it; a linked session with no statistics here, as in an imported workspace,
/// takes its rollup alone (ctx-hub-sync t-005).
fn linked_sessions_with_usage(
    s: &HubState,
    repo: &Repository,
    ref_name: &str,
) -> (
    Vec<SessionSnapshot>,
    std::collections::HashMap<String, Vec<String>>,
) {
    let mut plans_of = std::collections::HashMap::new();
    if let Ok(serde_json::Value::Object(links)) = repo.get_json(ref_name, "/session_links") {
        for (sid, v) in links {
            let ps = plans_in_links(&v);
            if !ps.is_empty() {
                plans_of.insert(sid, ps);
            }
        }
    }
    let mut snaps: Vec<SessionSnapshot> = s
        .sessions
        .snapshot_all()
        .into_iter()
        .filter(|snap| plans_of.contains_key(&snap.session_id))
        .collect();
    let linked: std::collections::HashSet<String> = plans_of.keys().cloned().collect();
    add_usage_rollups(repo, ref_name, &mut snaps, &linked);
    (snaps, plans_of)
}

/// Pure rollup: sum LLM usage across the sessions linked to `plan` (t-002,
/// cost-per-feature — a feature IS a plan). Returns per-session usage + the
/// model, so Lens prices it read-time via pricing.ts (no pricing table in the
/// server). `plans_of` maps session_id -> the plans it's linked to.
fn plan_cost_rollup(
    plan: &str,
    snaps: &[SessionSnapshot],
    plans_of: &std::collections::HashMap<String, Vec<String>>,
) -> serde_json::Value {
    let mut sessions = Vec::new();
    let (mut ti, mut to, mut tcr, mut tcc, mut saved) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for snap in snaps {
        let linked = plans_of
            .get(&snap.session_id)
            .is_some_and(|ps| ps.iter().any(|p| p == plan));
        if !linked {
            continue;
        }
        ti += snap.llm_input_tokens;
        to += snap.llm_output_tokens;
        tcr += snap.llm_cache_read_tokens;
        tcc += snap.llm_cache_create_tokens;
        saved += snap.session_tokens_saved;
        sessions.push(serde_json::json!({
            "session_id": snap.session_id,
            "name": snap.name,
            "llm_input_tokens": snap.llm_input_tokens,
            "llm_output_tokens": snap.llm_output_tokens,
            "llm_cache_read_tokens": snap.llm_cache_read_tokens,
            "llm_cache_create_tokens": snap.llm_cache_create_tokens,
            "last_model": snap.last_model,
            "models_used": snap.models_used,
            "cumulative_ratio": snap.cumulative_ratio,
        }));
    }
    serde_json::json!({
        "plan": plan,
        "session_count": sessions.len(),
        "sessions": sessions,
        "totals": {
            "llm_input_tokens": ti,
            "llm_output_tokens": to,
            "llm_cache_read_tokens": tcr,
            "llm_cache_create_tokens": tcc,
            "ctx_tokens_saved": saved,
        },
    })
}

/// `GET /api/stats/plan/{plan}/cost` — cost-per-feature (t-002). A feature is a
/// plan; the metric sums the LLM usage of every session linked to that plan
/// (via `/session_links`), returning per-session usage + model for read-time
/// pricing in Lens. Limitation: attribution is per-session, so a session that
/// worked multiple plans counts toward each — accurate in the plan=worktree
/// model where one session works one plan.
async fn plan_cost(
    s: HubState,
    ns: NamespaceId,
    Path(plan): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let (snaps, plans_of) = linked_sessions_with_usage(&s, &repo, "main");
    Ok(Json(plan_cost_rollup(&plan, &snaps, &plans_of)))
}

#[derive(Deserialize)]
struct PathQuery {
    path: Option<String>,
    /// Optional depth cap (t-007). When set, nodes deeper than this are
    /// returned as `{ "_truncated": true, ... }` placeholders and their
    /// subtrees are never loaded — a cheap shallow view of a large ref instead
    /// of materializing the whole tree. Absent = full tree (unchanged default).
    max_depth: Option<usize>,
}

async fn get_state(
    s: HubState,
    ns: NamespaceId,
    Path(ref_name): Path<String>,
    Query(q): Query<PathQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let path = q.path.unwrap_or_else(|| "/".to_string());
    match q.max_depth {
        Some(depth) => repo.get_json_capped(&ref_name, &path, depth),
        None => repo.get_json(&ref_name, &path),
    }
    .map(Json)
    .map_err(internal_error)
}

#[derive(Deserialize)]
struct PrefixQuery {
    prefix: Option<String>,
    max_depth: Option<usize>,
}

async fn list_paths(
    s: HubState,
    ns: NamespaceId,
    Path(ref_name): Path<String>,
    Query(q): Query<PrefixQuery>,
) -> Result<Json<Vec<String>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let prefix = q.prefix.unwrap_or_else(|| "/".to_string());
    repo.list_paths(&ref_name, &prefix, q.max_depth)
        .map(Json)
        .map_err(internal_error)
}

#[derive(Deserialize)]
struct ExportQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

/// `GET /api/export` — dump every leaf path+value on a ref into a JSON map. A
/// portable, human-editable snapshot: prune it, then `import` into a fresh db to
/// keep only what you want.
async fn export_graph(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<ExportQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let paths = repo
        .list_paths(&q.ref_name, "/", None)
        .map_err(internal_error)?;
    let mut map = serde_json::Map::new();
    for p in paths {
        // Skip DB-internal schema metadata — it's per-db and only writable by
        // migration commits, so it can't (and shouldn't) be re-imported.
        if p.starts_with("/_meta/") {
            continue;
        }
        if let Ok(v) = repo.get_json(&q.ref_name, &p) {
            map.insert(p, v);
        }
    }
    Ok(Json(serde_json::json!({
        "ref": q.ref_name,
        "namespace": ns.0,
        "count": map.len(),
        "paths": serde_json::Value::Object(map),
    })))
}

#[derive(Deserialize)]
struct SecretsScanQuery {
    /// One branch; every branch when absent.
    #[serde(rename = "ref")]
    ref_name: Option<String>,
    /// Also scan raw session turns, which sync keeps local.
    #[serde(default)]
    turns: bool,
    /// Every namespace in the store, instead of the request's and personal.
    #[serde(default)]
    all: bool,
    /// Stop after this many findings (default 1000, at most 10000).
    limit: Option<usize>,
}

/// `GET /api/secrets/scan` — credential-shaped strings in what would sync
/// (ctx-hub-sync t-017): every branch of the request's namespace and of the
/// personal namespace, or of every namespace with `all`. Raw turns are
/// skipped unless `turns` is set. Findings show a masked match, never the
/// value; see [`crate::secrets`].
async fn scan_secrets(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<SecretsScanQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let mut repos = Vec::new();
    if q.all {
        let mut names: Vec<String> = s
            .repo
            .list_namespaces()
            .map_err(internal_error)?
            .iter()
            .map(|n| n.as_str().to_string())
            .collect();
        if !names.iter().any(|n| n == Namespace::DEFAULT) {
            names.insert(0, Namespace::DEFAULT.to_string());
        }
        for name in names {
            repos.push(s.repo_for(&NamespaceId(name))?);
        }
    } else {
        let repo = s.repo_for(&ns)?;
        // Read beside, not opened for writing: a scan doesn't create it, and
        // skips it until something has.
        let personal_exists = s
            .repo
            .list_namespaces()
            .map_err(internal_error)?
            .iter()
            .any(|n| n.as_str() == crate::personal::PERSONAL_NAMESPACE);
        let personal = crate::personal::beside(&repo)
            .filter(|_| personal_exists)
            .map(Arc::new);
        repos.push(repo);
        repos.extend(personal);
    }
    let opts = crate::secrets::ScanOptions {
        turns: q.turns,
        max_findings: q.limit.unwrap_or(1000).clamp(1, 10_000),
    };
    let only = q.ref_name.clone();
    let turns = q.turns;
    let span = tracing::Span::current();
    // A scan reads every branch, so it runs on the blocking pool.
    let (scanned, report) = tokio::task::spawn_blocking(move || {
        let _span = span.entered();
        let mut scanner = crate::secrets::Scanner::new(opts);
        let mut scanned = Vec::new();
        for repo in &repos {
            for (branch, _) in repo.list_branches(None)? {
                if only.as_ref().is_some_and(|r| *r != branch) || scanner.truncated() {
                    continue;
                }
                // Local-only refs never sync. The turns ref is scanned when
                // turns are asked for; any other, never.
                if crate::local_ref::is_local_ref(&branch)
                    && !(branch == crate::turns::TURNS_REF && turns)
                {
                    continue;
                }
                scanner.scan_ref(repo, &branch)?;
                scanned.push(serde_json::json!({
                    "namespace": repo.namespace().as_str(),
                    "ref": branch,
                }));
            }
        }
        Ok::<_, agentstategraph::RepoError>((scanned, scanner.finish()))
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("secrets scan failed: {e}"),
        )
    })?
    .map_err(internal_error)?;

    Ok(Json(serde_json::json!({
        "scanned": scanned,
        "turns": q.turns,
        "strings": report.strings,
        "findings": report.findings,
        "truncated": report.truncated,
    })))
}

#[derive(Deserialize, Default)]
struct FsckRequest {
    /// When true, rewind every damaged ref to its nearest fully-readable
    /// ancestor commit. Destructive (abandons the dangling commit); the CLI
    /// gates it behind an explicit `--repair` + confirmation.
    #[serde(default)]
    repair: bool,
}

/// `POST /api/fsck` — verify repository integrity across every namespace and
/// branch: walk each branch head's state tree and report any object that is
/// referenced but missing from the store (the "dangling interior node" class
/// of corruption). With `repair: true`, rewind each damaged ref to its nearest
/// fully-readable ancestor. Because no GC ever deletes objects, that ancestor's
/// tree is guaranteed intact and the completed work below the break survives.
async fn fsck(
    s: HubState,
    Json(req): Json<FsckRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Every namespace, plus `default` (which list_namespaces omits — it is the
    // root, not a fork).
    let mut namespaces = s.repo.list_namespaces().map_err(internal_error)?;
    if !namespaces.iter().any(|n| n.as_str() == Namespace::DEFAULT) {
        namespaces.push(
            Namespace::new(Namespace::DEFAULT)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        );
    }

    let mut checked = 0usize;
    let mut problems = Vec::new();

    for ns in namespaces {
        let ns_name = ns.as_str().to_string();
        let repo = s.repo_for(&NamespaceId(ns_name.clone()))?;
        let branches = repo.list_branches(None).map_err(internal_error)?;
        for (branch, head) in branches {
            checked += 1;
            // A branch is damaged if its head commit is missing, or any object
            // reachable from the commit's state tree is missing.
            let missing: String = match repo.first_missing_object(&head) {
                Ok(None) => continue, // healthy
                Ok(Some(id)) => id.to_hex(),
                // A missing head commit (or any read error) is itself a defect.
                Err(e) => e.to_string(),
            };

            let ancestor = repo.nearest_readable_ancestor(&head).ok().flatten();
            let mut repaired = false;
            let mut repaired_to = serde_json::Value::Null;
            if req.repair {
                if let Some(anc) = ancestor {
                    match repo.set_ref(&branch, anc) {
                        Ok(()) => {
                            repaired = true;
                            repaired_to = serde_json::Value::String(anc.to_hex());
                        }
                        Err(e) => {
                            problems.push(serde_json::json!({
                                "namespace": ns_name,
                                "branch": branch,
                                "head": head.to_hex(),
                                "missing_object": missing.clone(),
                                "nearest_readable_ancestor": anc.to_hex(),
                                "repaired": false,
                                "repair_error": e.to_string(),
                            }));
                            continue;
                        }
                    }
                }
            }

            problems.push(serde_json::json!({
                "namespace": ns_name,
                "branch": branch,
                "head": head.to_hex(),
                "missing_object": missing,
                "nearest_readable_ancestor":
                    ancestor.map(|a| a.to_hex()).map(serde_json::Value::String)
                        .unwrap_or(serde_json::Value::Null),
                "repaired": repaired,
                "repaired_to": repaired_to,
            }));
        }
    }

    Ok(Json(serde_json::json!({
        "checked": checked,
        "healthy": checked - problems.len(),
        "problems": problems,
        "repair": req.repair,
    })))
}

#[derive(Deserialize, Default)]
struct DbUpgradeRequest {
    /// Report the current vs target schema version without applying anything.
    #[serde(default)]
    check: bool,
}

/// `POST /api/db/upgrade` — run any pending CTXone schema migrations up to the
/// version this hub binary expects. With `check: true`, only report the version
/// gap. Migrations also run automatically on hub startup; this is the explicit,
/// snapshot-and-fsck-wrapped path the CLI drives. Refuses (409) if the graph is
/// from a NEWER hub than this binary — never downgrades a schema.
async fn db_upgrade(
    s: HubState,
    Json(req): Json<DbUpgradeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let current = crate::migrations::current_schema_version(&s.repo);
    let target = crate::migrations::CTXONE_SCHEMA_VERSION;

    if req.check {
        return Ok(Json(serde_json::json!({
            "current_version": current,
            "target_version": target,
            "pending": current < target,
            "migrated": false,
        })));
    }

    if current < target {
        crate::migrations::run_migrations(&s.repo)
            // NewerGraph / migration failure → 409 Conflict, ref/data untouched.
            .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?;
    }

    let now = crate::migrations::current_schema_version(&s.repo);
    Ok(Json(serde_json::json!({
        "current_version": now,
        "target_version": target,
        "was_version": current,
        "migrated": current < target,
    })))
}

#[derive(Deserialize)]
struct ImportRequest {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    /// `{path: value}` map, as produced by `export` (its `paths` object).
    paths: serde_json::Map<String, serde_json::Value>,
}

/// `POST /api/import` — write a `{path: value}` map onto a ref, to seed a fresh
/// db from a (pruned) export snapshot.
async fn import_graph(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<ImportRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let mut imported = 0usize;
    for (path, value) in &req.paths {
        // Never write DB-internal schema metadata (reserved for migrations).
        if path.starts_with("/_meta/") {
            continue;
        }
        let opts = agent_id.commit_options(
            IntentCategory::Custom("Import".to_string()),
            format!("import {path}"),
        );
        set_json_if_changed(&repo, &req.ref_name, path, value, opts).map_err(internal_error)?;
        imported += 1;
    }
    s.sessions.mark_all_dirty();
    Ok(Json(
        serde_json::json!({ "ref": req.ref_name, "imported": imported }),
    ))
}

/// Slug for a doc registry entry: the path lowercased with runs of non
/// alnum collapsed to `-`. Keeps re-registering the same path idempotent.
fn doc_slug(path: &str) -> String {
    let mut s = String::new();
    let mut dash = false;
    for c in path.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
            dash = false;
        } else if !dash && !s.is_empty() {
            s.push('-');
            dash = true;
        }
    }
    s.trim_matches('-').to_string()
}

#[derive(Deserialize)]
struct DocRegisterRequest {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    path: String,
    status: Option<String>,
    scope: Option<String>,
    owner: Option<String>,
    answers: Option<String>,
    supersedes: Option<String>,
    last_verified_commit: Option<String>,
}

/// `POST /api/docs` — register (or update) a canonical-doc entry so agents can
/// find docs without scanning the repo. Keeps the repo file canonical; this is
/// just the index/pointer.
async fn register_doc(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<DocRegisterRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let slug = doc_slug(&req.path);
    if slug.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "path is required".to_string()));
    }
    let entry = serde_json::json!({
        "path": req.path,
        "status": req.status.unwrap_or_else(|| "canonical".to_string()),
        "scope": req.scope,
        "owner": req.owner,
        "answers": req.answers,
        "supersedes": req.supersedes,
        "last_verified_commit": req.last_verified_commit,
    });
    let opts = agent_id.commit_options(
        IntentCategory::Custom("DocRegistry".to_string()),
        format!("register doc {}", req.path),
    );
    set_json_if_changed(&repo, &req.ref_name, &format!("/docs/{slug}"), &entry, opts)
        .map_err(internal_error)?;
    Ok(Json(entry))
}

/// `GET /api/docs` — list all registered doc entries.
async fn list_docs(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<ExportQuery>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    // set_json stores each entry as a tree, so list_paths returns the leaf
    // FIELDS (…/<slug>/status, …). Collect the distinct slugs, then get_json
    // each `/docs/<slug>` to reassemble the whole object.
    let leaves = repo
        .list_paths(&q.ref_name, "/docs", None)
        .unwrap_or_default();
    let mut slugs = std::collections::BTreeSet::new();
    for p in leaves {
        if let Some(rest) = p.strip_prefix("/docs/")
            && let Some(slug) = rest.split('/').next()
            && !slug.is_empty()
        {
            slugs.insert(slug.to_string());
        }
    }
    let mut out = Vec::new();
    for slug in slugs {
        if let Ok(v) = repo.get_json(&q.ref_name, &format!("/docs/{slug}")) {
            out.push(v);
        }
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct SearchQuery {
    query: String,
    max_results: Option<usize>,
}

async fn search_values(
    s: HubState,
    ns: NamespaceId,
    Path(ref_name): Path<String>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Vec<SearchResult>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let results = repo
        .search_values(&ref_name, &q.query, q.max_results)
        .map_err(internal_error)?;
    let out = results
        .into_iter()
        .map(|(path, value)| SearchResult { path, value })
        .collect();
    Ok(Json(out))
}

#[derive(Serialize)]
struct SearchResult {
    path: String,
    value: String,
}

#[derive(Deserialize)]
struct LogQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ActivityQuery {
    /// Days of history to report, counting back from today. Default 120.
    days: Option<u32>,
}

/// How far back the walk is willing to read before giving up.
///
/// The underlying `repo.log` takes a commit count, not a date, so a day
/// window has to be carved out of a bounded walk. Full-turn capture writes
/// one commit per turn, so a busy day can be thousands — this needs to be
/// large enough that the cap is rare, while still bounding a pathological
/// request. When it does bite, the response says so rather than silently
/// reporting a short history as if it were the whole truth.
const ACTIVITY_SCAN_LIMIT: usize = 50_000;

/// `GET /api/stats/activity?days=N` — commits per day, for the dashboard
/// heatmap.
///
/// Exists because the heatmap previously counted `/api/log?limit=1000`
/// client-side, which charts *a commit-count window, not a time window*:
/// the busier the machine, the less history it showed. On a machine mid
/// session-import, 1000 commits covered 80 minutes.
///
/// Returns `{ days: [{date, count}], truncated, scanned }`. `truncated` is
/// true when the scan hit its cap before reaching the requested cutoff, so
/// the UI can say the history is partial instead of implying a quiet period.
async fn activity_stats(
    s: HubState,
    ns: NamespaceId,
    Path(ref_name): Path<String>,
    Query(q): Query<ActivityQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let days = q.days.unwrap_or(120).clamp(1, 730) as i64;
    let cutoff = chrono::Utc::now().date_naive() - chrono::Duration::days(days - 1);

    let commits = repo
        .log(&ref_name, ACTIVITY_SCAN_LIMIT)
        .map_err(internal_error)?;
    let scanned = commits.len();

    let mut counts: std::collections::BTreeMap<chrono::NaiveDate, u64> = Default::default();
    let mut oldest_seen: Option<chrono::NaiveDate> = None;
    for c in &commits {
        let d = c.timestamp.date_naive();
        oldest_seen = Some(oldest_seen.map_or(d, |o: chrono::NaiveDate| o.min(d)));
        if d < cutoff {
            continue;
        }
        *counts.entry(d).or_insert(0) += 1;
    }

    // Emit EVERY day in the window, zero-filled — not just the days with
    // activity. The heatmap derives its grid from the min/max date it is
    // handed, so a sparse series makes the chart's span (and width) a
    // function of when work happened: it visibly resizes between refreshes,
    // and a quiet stretch at either end silently shortens the range. A dense
    // series pins the grid to the requested window. 120 days of {date,count}
    // is a few KB.
    let today = chrono::Utc::now().date_naive();
    let mut per_day: Vec<(String, u64)> = Vec::with_capacity(days as usize);
    let mut d = cutoff;
    while d <= today {
        per_day.push((
            d.format("%Y-%m-%d").to_string(),
            counts.get(&d).copied().unwrap_or(0),
        ));
        d += chrono::Duration::days(1);
    }

    // Truncated only if the walk was capped AND never reached back past the
    // cutoff — a capped walk that already covers the window is complete for
    // the purpose of this request.
    let truncated = scanned >= ACTIVITY_SCAN_LIMIT && oldest_seen.is_some_and(|o| o >= cutoff);

    let active_days = per_day.iter().filter(|(_, c)| *c > 0).count();
    let out: Vec<serde_json::Value> = per_day
        .into_iter()
        .map(|(date, count)| serde_json::json!({ "date": date, "count": count }))
        .collect();

    Ok(Json(serde_json::json!({
        "days": out,
        "requested_days": days,
        "active_days": active_days,
        "scanned": scanned,
        "truncated": truncated,
    })))
}

async fn get_log(
    s: HubState,
    ns: NamespaceId,
    Path(ref_name): Path<String>,
    Query(q): Query<LogQuery>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let limit = q.limit.unwrap_or(20);
    let commits = repo.log(&ref_name, limit).map_err(internal_error)?;

    let out: Vec<serde_json::Value> = commits
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "id": format!("{}", c.id.short()),
                "timestamp": c.timestamp.to_rfc3339(),
                "agent_id": c.agent_id,
                "device": c.device,
                "confidence": c.confidence,
                "intent": {
                    "category": format!("{:?}", c.intent.category),
                    "description": c.intent.description,
                    "tags": c.intent.tags,
                },
                "reasoning": c.reasoning,
            })
        })
        .collect();

    Ok(Json(out))
}

async fn blame(
    s: HubState,
    ns: NamespaceId,
    Path(ref_name): Path<String>,
    Query(q): Query<PathQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let path = q.path.unwrap_or_else(|| "/".to_string());
    let blame = repo.blame(&ref_name, &path).map_err(internal_error)?;
    Ok(Json(serde_json::to_value(&blame).unwrap_or_default()))
}

async fn list_branches(
    s: HubState,
    ns: NamespaceId,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let branches = repo.list_branches(None).map_err(internal_error)?;
    let out: Vec<serde_json::Value> = branches
        .into_iter()
        // Local-only refs (the turns ref) aren't branches anyone works on.
        .filter(|(name, _)| !crate::local_ref::is_local_ref(name))
        .map(|(name, id)| {
            // The head commit's timestamp is the branch's "last updated" — what
            // the dashboard's recently-updated panel sorts on. Best-effort: a
            // branch whose head commit can't be read still lists, just without
            // a timestamp.
            let updated_at = repo
                .get_commit(&id)
                .ok()
                .flatten()
                .map(|c| c.timestamp.to_rfc3339());
            serde_json::json!({
                "name": name,
                "id": format!("{}", id.short()),
                "updated_at": updated_at,
            })
        })
        .collect();
    Ok(Json(out))
}

#[derive(Deserialize)]
struct CreateBranchRequest {
    name: String,
    #[serde(default = "default_ref")]
    from: String,
    /// Idempotent mode: an already-existing branch is success, not 500.
    /// Branch mirroring re-ensures on every CLI invocation.
    #[serde(default)]
    if_missing: bool,
    /// Raw git branch this ASG branch mirrors, recorded as metadata
    /// (sanitization is lossy: `feature/x` → `feature-x`).
    git_branch: Option<String>,
}

async fn create_branch(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<CreateBranchRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    refuse_local_refs(&[&req.name, &req.from])?;
    let repo = s.repo_for(&ns)?;
    let created = match repo.branch(&req.name, &req.from) {
        Ok(id) => Some(id),
        Err(agentstategraph::RepoError::BranchAlreadyExists(_)) if req.if_missing => None,
        Err(e) => return Err(internal_error(e)),
    };
    // Record the mirrored git branch as namespace-global metadata on the
    // `from` ref. Written once, on actual creation.
    if let (Some(raw), Some(_)) = (&req.git_branch, &created) {
        let opts = agent_id.commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("branch {} mirrors git branch {}", req.name, raw),
        );
        let _ = repo.set_json(
            &req.from,
            &format!("/ctxone/branches/{}/git_branch", req.name),
            &serde_json::json!(raw),
            opts,
        );
    }
    let mut out = serde_json::json!({
        "status": "ok",
        "name": req.name,
        "from": req.from,
        "existed": created.is_none(),
    });
    if let Some(id) = created {
        out["commit_id"] = serde_json::json!(format!("{}", id.short()));
    }
    Ok(Json(out))
}

/// Refuse a request naming a local-only ref ([`crate::local_ref::LOCAL_REF_PREFIX`])
/// as a branch to create, delete, reset or merge: merging the turns ref into a
/// branch would put raw turns where they sync.
fn refuse_local_refs(names: &[&str]) -> Result<(), (StatusCode, String)> {
    match names
        .iter()
        .find(|name| crate::local_ref::is_local_ref(name))
    {
        Some(name) => Err((StatusCode::BAD_REQUEST, crate::local_ref::refused(name))),
        None => Ok(()),
    }
}

/// `DELETE /api/branches/{name}` — drop a branch ref from this workspace.
///
/// Refuses `main`: it is the workspace's trunk and every other ref forks from
/// it, so deleting it would strand the namespace. Content is content-addressed
/// and shared, so removing a ref frees no other branch's nodes — this only
/// forgets the label. `deleted:false` means the branch was already absent
/// (idempotent, so re-running a prune is safe).
async fn delete_branch(
    s: HubState,
    ns: NamespaceId,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if name == "main" {
        return Err((
            StatusCode::BAD_REQUEST,
            "refusing to delete 'main' — it is the workspace trunk".to_string(),
        ));
    }
    refuse_local_refs(&[&name])?;
    let repo = s.repo_for(&ns)?;
    let deleted = repo.delete_branch(&name).map_err(internal_error)?;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "name": name,
        "deleted": deleted,
    })))
}

#[derive(Deserialize)]
struct ResetBranchRequest {
    /// Branch whose ref is moved.
    name: String,
    /// Ref-spec to reset to (branch, tag, full commit id, or unique prefix).
    to: String,
    /// Retain the current target as a timestamped recovery ref first.
    #[serde(default)]
    backup: bool,
}

/// `POST /api/branches/reset` — move a branch ref to another ref, optionally
/// retaining the old target as a timestamped recovery ref so the reset is
/// auditable and reversible without direct storage surgery.
async fn reset_branch(
    s: HubState,
    ns: NamespaceId,
    Json(req): Json<ResetBranchRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    refuse_local_refs(&[&req.name, &req.to])?;
    let repo = s.repo_for(&ns)?;

    // Resolve the destination first (accepts commit ids/prefixes via head()).
    let to_commit = repo.head(&req.to).map_err(internal_error)?;

    // Back up the current target before moving it.
    let mut backup_ref = None;
    if req.backup {
        // Only if the target currently exists.
        if let Ok(_old) = repo.head(&req.name) {
            let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
            let name = format!("{}-recovery-{}", req.name, ts);
            repo.branch(&name, &req.name).map_err(internal_error)?;
            backup_ref = Some(name);
        }
    }

    repo.set_ref(&req.name, to_commit).map_err(internal_error)?;
    s.sessions.mark_all_dirty();

    let mut out = serde_json::json!({
        "status": "ok",
        "name": req.name,
        "to": req.to,
        "commit_id": format!("{}", to_commit.short()),
    });
    if let Some(b) = backup_ref {
        out["backup_ref"] = serde_json::json!(b);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct DiffQuery {
    /// First ref (usually the older / base).
    ref_a: String,
    /// Second ref (usually the newer / target).
    ref_b: String,
}

async fn diff_refs(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<DiffQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let ops = repo.diff(&q.ref_a, &q.ref_b).map_err(internal_error)?;
    let json_ops = serde_json::to_value(&ops).unwrap_or_default();
    Ok(Json(serde_json::json!({
        "ref_a": q.ref_a,
        "ref_b": q.ref_b,
        "ops": json_ops,
    })))
}

#[derive(Deserialize)]
struct MergeRequest {
    /// Branch with changes to merge from.
    source: String,
    /// Branch to merge into. Defaults to "main".
    #[serde(default = "default_ref")]
    target: String,
    /// Commit message describing the merge.
    #[serde(default = "default_merge_description")]
    description: String,
    /// Optional reasoning for the merge.
    reasoning: Option<String>,
    /// Preview the merge without advancing the target ref.
    #[serde(default)]
    dry_run: bool,
    /// Permit the merge to remove top-level entries (e.g. an entire /plans or
    /// /memory map). Without this, such a merge is refused.
    #[serde(default)]
    allow_deletions: bool,
    /// Permit the merge to move a completed (terminal) task back to a
    /// non-terminal state. Without this, such a regression is refused.
    #[serde(default)]
    allow_regressions: bool,
}

fn default_merge_description() -> String {
    "Merge".to_string()
}

#[instrument(skip_all, fields(source = %req.source, target = %req.target, agent = %agent_id.0))]
async fn merge_refs(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<MergeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    refuse_local_refs(&[&req.source, &req.target])?;
    let repo = s.repo_for(&ns)?;
    let guard = MergeGuard::acquire(&s.data.merges_in_flight, &ns.0, &req.target).ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            serde_json::json!({
                "status": "merge_in_progress",
                "target": req.target,
                "hint": "another merge into this ref is still running in this workspace; retry when it finishes",
            })
            .to_string(),
        )
    })?;
    let sessions = s.sessions.clone();
    let span = tracing::Span::current();
    // A merge is synchronous and can be heavy. Run it on the blocking pool so it
    // never pins an async worker thread; the guard moves with it, so it is held
    // for as long as the merge actually runs — not as long as the request lives.
    tokio::task::spawn_blocking(move || {
        let _in_flight = guard;
        let _span = span.entered();
        merge_refs_blocking(repo, sessions, agent_id, req)
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("merge task failed: {e}"),
        )
    })?
}

/// Marks a merge into one ref of one workspace as running, for as long as the
/// merge work itself runs.
///
/// Cancelling the HTTP request does not cancel the merge: axum drops the
/// handler's future when the client disconnects, but work on the blocking pool
/// carries on to completion, and cutting a real merge short midway would be
/// worse than letting it finish. So the marker lives inside the blocking task.
/// A retry while the first merge is still running gets 409 instead of stacking
/// a second one on top — which is how an abandoned dry-run and the real merge
/// once ran side by side for hours.
struct MergeGuard {
    in_flight: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    key: String,
}

impl MergeGuard {
    fn acquire(
        in_flight: &Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
        namespace: &str,
        target: &str,
    ) -> Option<Self> {
        let key = format!("{namespace}\u{0}{target}");
        let newly = in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key.clone());
        newly.then(|| Self {
            in_flight: in_flight.clone(),
            key,
        })
    }
}

impl Drop for MergeGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
    }
}

/// The merge itself, run off the async runtime by [`merge_refs`].
fn merge_refs_blocking(
    repo: Arc<Repository>,
    sessions: Arc<SessionRegistry>,
    agent_id: AgentId,
    req: MergeRequest,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let mut opts = agent_id.commit_options(IntentCategory::Merge, &req.description);
    if let Some(r) = req.reasoning {
        opts = opts.with_reasoning(r);
    }

    // Plans-domain guard: a task that is terminal on the target must not be
    // pulled back to a non-terminal state by the source.
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let regressions = plan_tools::detect_plan_regressions(&store, &req.source, &req.target);

    // Dry-run: report what the merge would do without touching the target ref.
    if req.dry_run {
        return match repo.preview_merge(&req.source, &req.target) {
            Ok(preview) => Ok(Json(serde_json::json!({
                "status": "dry_run",
                "source": req.source,
                "target": req.target,
                "fast_forward": preview.fast_forward,
                "added": preview.added,
                "changed": preview.changed,
                "removed": preview.removed,
                "would_delete": preview.has_deletions(),
                "regressions": serde_json::to_value(&regressions).unwrap_or_default(),
                "conflicts": serde_json::to_value(&preview.conflicts).unwrap_or_default(),
            }))),
            Err(e) => Err(internal_error(e)),
        };
    }

    // Terminal-state regressions are refused by default — un-settling a
    // completed task and dropping its proof is rarely intended — but the
    // caller can opt in with allow_regressions when it genuinely is.
    if !regressions.is_empty() && !req.allow_regressions {
        return Err((
            StatusCode::CONFLICT,
            serde_json::json!({
                "status": "regression",
                "source": req.source,
                "target": req.target,
                "regressions": serde_json::to_value(&regressions).unwrap_or_default(),
                "hint": "source would move a completed task back to a non-terminal state",
            })
            .to_string(),
        ));
    }

    match repo.merge_checked(&req.source, &req.target, opts, req.allow_deletions) {
        Ok(commit_id) => {
            // Restore the "plan completed iff all tasks terminal" invariant for
            // plans whose final task arrived via this merge.
            let promoted =
                plan_tools::promote_completed_plans(&store, &repo, &req.target, &agent_id.0);
            // Graph size may have changed — invalidate every session's cache.
            sessions.mark_all_dirty();
            Ok(Json(serde_json::json!({
                "status": "ok",
                "source": req.source,
                "target": req.target,
                "commit_id": format!("{}", commit_id.short()),
                "promoted_plans": promoted,
            })))
        }
        Err(agentstategraph::RepoError::MergeConflicts(conflicts)) => {
            // Conflicts are a domain-level result, not a 500. Return 409 with details.
            let conflict_json = serde_json::to_value(&conflicts).unwrap_or_default();
            Err((
                StatusCode::CONFLICT,
                serde_json::json!({
                    "status": "conflict",
                    "source": req.source,
                    "target": req.target,
                    "conflicts": conflict_json,
                })
                .to_string(),
            ))
        }
        Err(agentstategraph::RepoError::MergeWouldDelete(removed)) => {
            // Data-loss guard tripped. 409 with the entries that would vanish so
            // the caller can re-run with allow_deletions if intended.
            Err((
                StatusCode::CONFLICT,
                serde_json::json!({
                    "status": "would_delete",
                    "source": req.source,
                    "target": req.target,
                    "removed": removed,
                    "hint": "re-run with allow_deletions=true to proceed",
                })
                .to_string(),
            ))
        }
        Err(e) => Err(internal_error(e)),
    }
}

// -- Memory endpoints --

#[derive(Deserialize)]
struct RememberRequest {
    fact: String,
    #[serde(default = "default_importance")]
    importance: String,
    context: Option<String>,
    tags: Option<Vec<String>>,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

fn default_importance() -> String {
    "medium".to_string()
}

fn default_ref() -> String {
    "main".to_string()
}

#[instrument(
    skip_all,
    fields(
        context = req.context.as_deref().unwrap_or(""),
        importance = %req.importance,
        ref_name = %req.ref_name,
        fact_len = req.fact.len(),
        agent = %agent_id.0,
    )
)]
async fn remember(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    session_id: SessionId,
    Json(req): Json<RememberRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // What the MCP `remember` tool checks, checked here too (`ctx remember`
    // comes this way): `context` becomes a path segment, so a `/` would
    // write into another context's subtree; tags are bounded; the fact is
    // capped rather than stored at any size.
    crate::memory_tools::validate_remember_fields(req.context.as_deref(), req.tags.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    let fact = crate::memory_tools::truncate_utf8(&req.fact, crate::memory_tools::MAX_FACT_LEN);
    let was_truncated = fact.len() != req.fact.len();

    let repo = s.repo_for(&ns)?;
    let path = match &req.context {
        Some(ctx) => format!("/memory/{}/{}", ctx, timestamp_id()),
        None => format!("/memory/facts/{}", timestamp_id()),
    };

    let confidence = importance_to_confidence(&req.importance);
    let mut opts = agent_id.commit_options(
        IntentCategory::Custom("Observe".to_string()),
        crate::memory_tools::truncate_utf8(&fact, 512),
    );
    opts = opts.with_confidence(confidence);
    let mut tags = req.tags.unwrap_or_default();
    // Auto-tag with the originating session so Lens can group
    // memories per session without a separate index. Apply this
    // even on DEFAULT_SESSION_ID so the "default" bucket is
    // visible on the Sessions page (otherwise it's a black hole
    // for any caller that didn't set X-CtxOne-Session).
    let stag = format!("session:{}", session_id.0);
    if !tags.iter().any(|t| t == &stag) {
        tags.push(stag);
    }
    if !tags.is_empty() {
        opts = opts.with_tags(tags);
    }

    let value = serde_json::Value::String(fact);
    let commit_id =
        set_json_if_changed(&repo, &req.ref_name, &path, &value, opts).map_err(internal_error)?;

    s.sessions.mark_all_dirty();

    let mut out = serde_json::json!({
        "status": "ok",
        "ref": req.ref_name,
        "path": path,
        "commit_id": format!("{}", commit_id.short()),
    });
    if was_truncated && let Some(obj) = out.as_object_mut() {
        obj.insert("truncated".into(), serde_json::Value::Bool(true));
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct ForgetRequest {
    /// Exact path to forget (e.g., /memory/licensing/abc).
    path: String,
    /// Why this is being forgotten. Shows up in blame.
    #[serde(default = "default_forget_reason")]
    reason: String,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

fn default_forget_reason() -> String {
    "forgotten by user".to_string()
}

#[instrument(skip_all, fields(path = %req.path, ref_name = %req.ref_name, agent = %agent_id.0))]
async fn forget(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<ForgetRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let opts = agent_id.commit_options(IntentCategory::Rollback, &req.reason);

    let commit_id = repo
        .delete(&req.ref_name, &req.path, opts)
        .map_err(internal_error)?;

    s.sessions.mark_all_dirty();

    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": req.ref_name,
        "path": req.path,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

#[derive(Deserialize)]
struct RecallQuery {
    topic: String,
    budget: Option<usize>,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

#[instrument(skip_all, fields(ref_name = %q.ref_name, budget = q.budget.unwrap_or(1500), session = %session_id.0))]
async fn recall(
    s: HubState,
    ns: NamespaceId,
    session_id: SessionId,
    Query(q): Query<RecallQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let budget = q.budget.unwrap_or(1500);
    let session = s.session_for(&session_id);
    let result = run_recall(
        &repo,
        &session,
        &s.data.recall_cache,
        &q.topic,
        budget,
        &q.ref_name,
    );
    // Log savings inline — at info level this gives one line per recall
    // showing the topic and the ratio. Useful for seeing the memory layer
    // earning its keep in real time.
    let tokens_sent = result
        .get("ctx_tokens_sent")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let ratio = result
        .get("ctx_savings_ratio")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    info!(
        topic = %q.topic,
        tokens_sent,
        ratio = format!("{:.1}x", ratio),
        session_id = %session_id.0,
        "recall"
    );
    Ok(Json(result))
}

#[derive(Deserialize)]
struct ContextQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

async fn context(
    s: HubState,
    ns: NamespaceId,
    session_id: SessionId,
    Path(project): Path<String>,
    Query(q): Query<ContextQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let path = format!("/memory/projects/{}", project);
    match repo.get_json(&q.ref_name, &path) {
        Ok(value) => {
            let session = s.session_for(&session_id);
            ensure_flat_size(&repo, &session, &q.ref_name);
            let flat_size = session.total_graph_size_chars.load(Ordering::Relaxed) as usize;
            let sent = serde_json::to_string(&value).unwrap_or_default().len();
            session.record(sent, flat_size);
            Ok(Json(serde_json::json!({
                "project": project,
                "ref": q.ref_name,
                "context": value,
                "ctx_tokens_sent": sent / 4,
                "ctx_tokens_estimated_flat": flat_size / 4,
            })))
        }
        Err(_) => Ok(Json(serde_json::json!({
            "project": project,
            "context": null,
            "message": "No context found",
        }))),
    }
}

#[derive(Deserialize)]
struct SummarizeSessionRequest {
    session_id: String,
    key_points: Vec<String>,
    #[serde(default)]
    decisions: Vec<String>,
}

/// Writes `/sessions/{id}/{summary,decisions,details}` into the REQUEST's
/// namespace at ref `main` — the same place `ctx ingest-session` puts a
/// session's turns, title and meta.
///
/// Now that sessions live in per-project workspaces rather than all in
/// `default`, summarising a session while pointed at the wrong workspace
/// writes an orphan node that no session view will ever show. The namespace
/// is echoed in the response so a caller can catch that rather than have it
/// pass silently.
async fn summarize_session(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<SummarizeSessionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let summary = req.key_points.join(". ");
    let summary_opts = agent_id
        .commit_options(
            IntentCategory::Checkpoint,
            format!("Session {} summary", req.session_id),
        )
        .with_confidence(0.9);

    let summary_val = serde_json::Value::String(summary);
    set_json_if_changed(
        &repo,
        "main",
        &format!("/sessions/{}/summary", req.session_id),
        &summary_val,
        summary_opts,
    )
    .map_err(internal_error)?;

    if !req.decisions.is_empty() {
        let decisions_val = serde_json::json!(req.decisions);
        let decisions_opts = agent_id
            .commit_options(
                IntentCategory::Checkpoint,
                format!("Session {} decisions", req.session_id),
            )
            .with_confidence(0.95);

        set_json_if_changed(
            &repo,
            "main",
            &format!("/sessions/{}/decisions", req.session_id),
            &decisions_val,
            decisions_opts,
        )
        .map_err(internal_error)?;
    }

    Ok(Json(serde_json::json!({
        "status": "ok",
        "session_id": req.session_id,
        "key_points": req.key_points.len(),
        "decisions": req.decisions.len(),
        // Which workspace this landed in. Silent scope is what put 98
        // sessions in the wrong one.
        "namespace": ns.0,
    })))
}

#[derive(Deserialize)]
struct WhatChangedQuery {
    since: String,
}

async fn what_changed_since(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<WhatChangedQuery>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let commits = repo.log("main", 100).map_err(internal_error)?;
    let out: Vec<serde_json::Value> = commits
        .into_iter()
        .filter(|c| c.timestamp.to_rfc3339().as_str() >= q.since.as_str())
        .map(|c| {
            serde_json::json!({
                "timestamp": c.timestamp.to_rfc3339(),
                "category": format!("{:?}", c.intent.category),
                "description": c.intent.description,
                "confidence": c.confidence,
            })
        })
        .collect();
    Ok(Json(out))
}

#[derive(Deserialize)]
struct WhyDidWeQuery {
    decision: String,
}

async fn why_did_we(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<WhyDidWeQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    // Over-fetch, then drop session-transcript captures (full-turn / title /
    // meta nodes under /sessions/). Their raw text matches decision queries and
    // used to flood the results with an agent's own tool-call chatter, burying
    // the actual recorded rationale. See `is_session_capture_path`.
    let results = repo
        .search_values("main", &q.decision, Some(WHY_DID_WE_SCAN))
        .map_err(internal_error)?;

    let mut traces = Vec::new();
    for (path, _) in results.iter().filter(|(p, _)| !is_session_capture_path(p)) {
        if let Ok(blame_info) = repo.blame("main", path) {
            traces.push(serde_json::json!({
                "path": path,
                "blame": serde_json::to_value(&blame_info).unwrap_or_default(),
            }));
        }
        if traces.len() >= WHY_DID_WE_LIMIT {
            break;
        }
    }

    Ok(Json(serde_json::json!({
        "decision": q.decision,
        "traces": traces,
    })))
}

/// Rationale-search tuning shared by the HTTP and MCP `why_did_we`.
///
/// We scan more candidates than we return so that filtering out session
/// captures still leaves a full page of real decisions.
pub const WHY_DID_WE_LIMIT: usize = 5;
pub const WHY_DID_WE_SCAN: usize = 40;

/// True for paths that are session-transcript plumbing (full-turn captures,
/// session titles/meta), which live under `/sessions/` and are NOT decisions.
/// `why_did_we` excludes them so it returns rationale, not an agent's own
/// tool-call chatter. Mirrors the web `CAPTURE_KINDS` intent, but keyed on the
/// path (which the value search already returns) rather than commit tags.
pub fn is_session_capture_path(path: &str) -> bool {
    path.starts_with("/sessions/")
}

// -- Prime / pinned context --

#[derive(Deserialize)]
struct PrimeSection {
    title: String,
    body: String,
}

#[derive(Deserialize)]
struct PrimeRequest {
    /// Source name (e.g., "project", "onboarding"). Groups sections together.
    source: String,
    /// If true, store under /memory/pinned/ (always loaded by recall).
    /// Otherwise store under /memory/primed/ (searchable like normal facts).
    #[serde(default)]
    pinned: bool,
    /// Parsed markdown sections.
    sections: Vec<PrimeSection>,
    /// Branch to write to (default: "main").
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

#[instrument(
    skip_all,
    fields(
        source = %req.source,
        pinned = req.pinned,
        ref_name = %req.ref_name,
        sections = req.sections.len(),
    )
)]
async fn prime(
    s: HubState,
    ns: NamespaceId,
    session_id: SessionId,
    agent_id: AgentId,
    Json(req): Json<PrimeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let sections: Vec<(String, String)> = req
        .sections
        .into_iter()
        .map(|s| (s.title, s.body))
        .collect();
    debug!(count = sections.len(), agent = %agent_id.0, "priming sections");

    let session = s.session_for(&session_id);
    let result = run_prime(
        &repo,
        &session,
        &agent_id.caller(),
        &req.source,
        req.pinned,
        &sections,
        &req.ref_name,
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    // Priming changes the graph, so every session's cached
    // flat-size is now stale.
    s.sessions.mark_all_dirty();
    Ok(Json(result))
}

async fn list_pinned(
    s: HubState,
    ns: NamespaceId,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    // One read of the pinned subtree, flattened here: a read per pinned leaf
    // was a round trip each on a remote store. If /memory/pinned doesn't
    // exist yet, the list is empty instead of a 500.
    let mut out = Vec::new();
    if let Ok(pinned) = repo.get_json("main", "/memory/pinned") {
        pinned_leaves(&pinned, "/memory/pinned", 0, &mut out);
    }
    tag_namespace(&mut out, repo.namespace().as_str());
    // The personal namespace's pinned memory too, as recall sees it: what
    // the workspace doesn't hold itself (ctx-hub-sync t-003).
    if let Some(personal) = crate::personal::beside(&repo)
        && let Ok(pinned) = personal.get_json(crate::personal::PERSONAL_REF, "/memory/pinned")
    {
        let held: std::collections::HashSet<String> = out
            .iter()
            .filter_map(|leaf| leaf["path"].as_str().map(String::from))
            .collect();
        let mut theirs = Vec::new();
        pinned_leaves(&pinned, "/memory/pinned", 0, &mut theirs);
        theirs.retain(|leaf| leaf["path"].as_str().is_some_and(|p| !held.contains(p)));
        tag_namespace(&mut theirs, crate::personal::PERSONAL_NAMESPACE);
        out.extend(theirs);
    }
    Ok(Json(out))
}

/// Mark each `{path, value}` leaf with the namespace it came from.
fn tag_namespace(leaves: &mut [serde_json::Value], namespace: &str) {
    for leaf in leaves {
        if let Some(obj) = leaf.as_object_mut() {
            obj.insert("namespace".into(), namespace.into());
        }
    }
}

/// How deep [`list_pinned`] looks below `/memory/pinned`.
const PINNED_MAX_DEPTH: usize = 20;
/// The most pinned leaves listed, as `list_paths` caps its results.
const PINNED_MAX_RESULTS: usize = 10_000;

/// Every leaf of `value` as `{path, value}`, in `list_paths` order and by its
/// rules: atoms and empty maps are leaves, maps (by key) and lists (by index)
/// are walked, and nothing deeper than [`PINNED_MAX_DEPTH`] is listed.
fn pinned_leaves(
    value: &serde_json::Value,
    path: &str,
    depth: usize,
    out: &mut Vec<serde_json::Value>,
) {
    use serde_json::Value;
    if depth > PINNED_MAX_DEPTH || out.len() >= PINNED_MAX_RESULTS {
        return;
    }
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                pinned_leaves(child, &format!("{path}/{key}"), depth + 1, out);
            }
        }
        Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                pinned_leaves(child, &format!("{path}/{i}"), depth + 1, out);
            }
        }
        _ => out.push(serde_json::json!({"path": path, "value": value})),
    }
}

// -- Plan endpoints --------------------------------------------------
//
// Thin wrappers around `plan_tools::*` + `TaskStore` calls. Each
// endpoint honors `X-CTXone-Agent` for blame attribution and
// `X-CTXone-Session` for stats accounting.

#[derive(Deserialize)]
struct RefQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

/// Like `RefQuery` but the branch is optional, so the handler can tell
/// "caller omitted `?ref=`" from "caller asked for `main`" and fall back
/// to another source (e.g. a JSON body) before defaulting.
#[derive(Deserialize)]
struct OptionalRefQuery {
    #[serde(default, rename = "ref")]
    ref_name: Option<String>,
}

/// Optional JSON body for `archive_plan`. Older CLIs sent the branch here
/// (`{"ref": "..."}`) instead of as `?ref=`; accepting it as a fallback
/// keeps those clients working rather than silently archiving on `main`.
#[derive(Deserialize, Default)]
struct ArchiveBody {
    #[serde(default, rename = "ref")]
    ref_name: Option<String>,
}

#[derive(Deserialize)]
struct PlanListQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    #[serde(default)]
    status: Option<String>,
    /// List plans across every namespace (each result tagged with its
    /// `namespace`), instead of just the request's namespace.
    #[serde(default)]
    all_namespaces: bool,
}

#[derive(Deserialize)]
struct CreatePlanRequest {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

#[derive(Deserialize)]
struct CreateTaskRequest {
    title: String,
    /// The task's notes; may span lines, at most 16 KiB.
    #[serde(default)]
    notes: Option<String>,
    /// The old name for `notes`; pass one or the other.
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    assigned_to: Option<String>,
    #[serde(default)]
    blocked_by: Vec<String>,
    /// Bypass the "plan nearing completion" lock (see env var
    /// `CTXONE_PLAN_LOCK_RATIO`). When the env var is unset the lock
    /// is disabled and this flag is a no-op. Default: false.
    #[serde(default)]
    force: bool,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

#[derive(Deserialize)]
struct StartTaskRequest {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

#[derive(Deserialize)]
struct CompleteTaskRequest {
    proof: plan_tools::ProofParam,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

#[derive(Deserialize)]
struct AbandonTaskRequest {
    reason: String,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

/// `PATCH /api/plans/{name}/tasks/{task_id}`: the fields to change; see
/// `plan_tools::TaskEdit`.
#[derive(Deserialize)]
struct EditTaskRequest {
    title: Option<String>,
    /// New notes, or "" to clear them.
    notes: Option<String>,
    /// The old name for `notes`; pass one or the other.
    description: Option<String>,
    priority: Option<String>,
    blocked_by: Option<Vec<String>>,
    #[serde(default)]
    force: bool,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

#[derive(Deserialize)]
struct NextTaskQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    #[serde(default)]
    assigned_to: Option<String>,
    #[serde(default = "default_true")]
    include_unassigned: bool,
    #[serde(default)]
    assigned_only: bool,
    /// Pick order: `priority` (default — highest priority, id tiebreak) or
    /// `order` (first unstarted by task id, for sequential plans).
    #[serde(default)]
    mode: Option<String>,
}

fn default_true() -> bool {
    true
}

fn plan_error_to_response(err: plan_tools::PlanToolError) -> (StatusCode, String) {
    use agentstategraph_tasks::TaskStoreError as TE;
    let status = match &err {
        plan_tools::PlanToolError::Substrate(TE::PlanNotFound(_)) => StatusCode::NOT_FOUND,
        plan_tools::PlanToolError::Substrate(TE::TaskNotFound { .. }) => StatusCode::NOT_FOUND,
        plan_tools::PlanToolError::Substrate(TE::PlanAlreadyExists(_)) => StatusCode::CONFLICT,
        plan_tools::PlanToolError::Substrate(TE::Blocked { .. }) => StatusCode::CONFLICT,
        plan_tools::PlanToolError::Substrate(TE::BlockerNotFound { .. }) => StatusCode::CONFLICT,
        plan_tools::PlanToolError::Substrate(TE::InvalidTransition { .. }) => StatusCode::CONFLICT,
        plan_tools::PlanToolError::Substrate(TE::ProofRequired) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::Substrate(TE::ReasonRequired) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::Substrate(TE::ParentNotFound(_)) => StatusCode::NOT_FOUND,
        plan_tools::PlanToolError::Substrate(TE::ParentIsSubtask(_)) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::InvalidProof(_) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::InvalidPriority(_) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::Substrate(TE::InvalidBlockerId(_)) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::Substrate(TE::TitleRequired) => StatusCode::BAD_REQUEST,
        plan_tools::PlanToolError::Substrate(TE::BlockerCycle { .. }) => StatusCode::CONFLICT,
        plan_tools::PlanToolError::TaskFinished { .. } => StatusCode::CONFLICT,
        // 423 Locked — plan is nearing completion and the
        // `CTXONE_PLAN_LOCK_RATIO` guard is engaged. Caller can pass
        // `force=true` to bypass.
        plan_tools::PlanToolError::PlanLocked { .. } => StatusCode::LOCKED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, err.to_string())
}

fn substrate_error_to_response(err: agentstategraph_tasks::TaskStoreError) -> (StatusCode, String) {
    plan_error_to_response(plan_tools::PlanToolError::Substrate(err))
}

#[derive(Deserialize)]
struct StaleQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    #[serde(default = "default_stale_days")]
    days: i64,
    #[serde(default)]
    all_namespaces: bool,
}

fn default_stale_days() -> i64 {
    7
}

/// `GET /api/plans/stale?days=N` — in-progress tasks in active plans whose
/// `started_at` (fallback `created_at`) is older than N days. Surfaces stale
/// in-progress state so agents/humans notice work that stopped mid-flight.
async fn stale_plan_tasks(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<StaleQuery>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    use agentstategraph_tasks::TaskStatus;
    let now = chrono::Utc::now();
    let cutoff = now - chrono::Duration::days(q.days.max(0));

    let namespaces: Vec<String> = if q.all_namespaces {
        let mut names: Vec<String> = s
            .repo
            .list_namespaces()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .into_iter()
            .map(|n| n.to_string())
            .collect();
        let default = Namespace::DEFAULT.to_string();
        if !names.iter().any(|n| n == &default) {
            names.push(default);
        }
        names.sort();
        names.dedup();
        names
    } else {
        vec![ns.0.clone()]
    };

    let mut out = Vec::new();
    for ns_name in namespaces {
        let repo = s.repo_for(&NamespaceId(ns_name.clone()))?;
        let store = plan_tools::make_store(repo, &CallContext::new(DEFAULT_AGENT_ID));
        let plans = match store
            .list_plans_by_status(&q.ref_name, Some(agentstategraph_tasks::PlanStatus::Active))
        {
            Ok(p) => p,
            Err(_) if q.all_namespaces => continue,
            Err(e) => return Err(substrate_error_to_response(e)),
        };
        for plan in plans {
            let tasks = store
                .list_tasks(&q.ref_name, &plan.name)
                .unwrap_or_default();
            for t in tasks {
                if t.status != TaskStatus::InProgress {
                    continue;
                }
                let since = t.started_at.unwrap_or(t.created_at);
                if since < cutoff {
                    let mut entry = serde_json::json!({
                        "plan": plan.name,
                        "id": t.id.as_str(),
                        "title": t.title,
                        "started_at": since.to_rfc3339(),
                        "age_days": (now - since).num_days(),
                    });
                    if q.all_namespaces
                        && let Some(obj) = entry.as_object_mut()
                    {
                        obj.insert("namespace".to_string(), serde_json::json!(ns_name));
                    }
                    out.push(entry);
                }
            }
        }
    }
    // Most stale first.
    out.sort_by(|a, b| {
        b["age_days"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["age_days"].as_i64().unwrap_or(0))
    });
    Ok(Json(out))
}

/// `POST /api/plans/backfill_epochs` — one-time retroactive seal of a per-plan
/// epoch for every already-`Completed` plan in the workspace, so existing
/// workspaces show meaningful epoch counts without waiting to re-close plans.
///
/// Idempotent (reuses `seal_plan_epoch`, which skips plans already sealed), so
/// it's safe to re-run. Each seal walks reachable-from-`main` (~1–2s on a large
/// graph); a workspace has only a handful of plans, so this stays well under
/// the request timeout. Scoped to the request namespace (`X-CTXone-Namespace`).
async fn backfill_plan_epochs(
    s: HubState,
    ns: NamespaceId,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &CallContext::new(DEFAULT_AGENT_ID));
    let completed_filter = plan_tools::plan_status_from_str("completed");
    let plans = store
        .list_plans_by_status("main", completed_filter)
        .map_err(substrate_error_to_response)?;

    let (mut sealed, mut already, mut failed) = (0usize, 0usize, 0usize);
    for plan in plans {
        let summary = plan
            .summary
            .clone()
            .unwrap_or_else(|| format!("Plan {} completed", plan.name));
        match plan_tools::seal_plan_epoch(&repo, &ns.0, &plan.name, &plan.name, &summary, None) {
            Ok(true) => sealed += 1,
            Ok(false) => already += 1,
            Err(e) => {
                failed += 1;
                tracing::warn!(plan = %plan.name, error = ?e, "backfill epoch seal failed");
            }
        }
    }
    Ok(Json(serde_json::json!({
        "status": "ok",
        "namespace": ns.0,
        "sealed": sealed,
        "already_sealed": already,
        "failed": failed,
    })))
}

#[derive(Deserialize)]
struct EpochListQuery {
    /// List epochs across EVERY workspace (the hub-level view), each tagged
    /// with its namespace. Default: just the request namespace.
    #[serde(default)]
    all: bool,
}

/// `GET /api/epochs` — the sealed per-plan epoch checkpoints for this workspace
/// (or all workspaces with `?all=true`). Each entry is a viewable summary;
/// `GET /api/epochs/{id}/export` downloads the full audit bundle.
///
/// ASG epochs live in one global table, so we list once and attribute each to
/// its workspace by the `plan:<ns>:` id prefix (the same scheme the hub count
/// uses). Newest-sealed first.
async fn list_epochs(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<EpochListQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    // `list_epochs` is scoped to the active workspace (agentstategraph v1.1.0),
    // so the cross-workspace view must ask for it explicitly — otherwise
    // `?all=true` silently returns only this workspace's epochs.
    let all = if q.all {
        repo.list_all_epochs()
    } else {
        repo.list_epochs()
    }
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let namespaces: Vec<String> = if q.all {
        let mut n: Vec<String> = s
            .repo
            .list_namespaces()
            .map(|v| v.iter().map(|x| x.as_str().to_string()).collect())
            .unwrap_or_default();
        let default = Namespace::DEFAULT.to_string();
        if !n.iter().any(|x| x == &default) {
            n.push(default);
        }
        n
    } else {
        vec![ns.0.clone()]
    };
    let mut out = Vec::new();
    for e in &all {
        // Attribute by the epoch's own workspace. Schema migration 002 stamps
        // this on every pre-v1.1.0 epoch from its `plan:<ns>:` id, so the id
        // prefix is no longer the source of truth for ownership — only for
        // recovering the plan name below.
        let Some(ns_name) = e.namespace.clone() else {
            continue;
        };
        if namespaces.iter().any(|n| n == &ns_name) {
            let plan =
                e.id.strip_prefix(&plan_tools::epoch_id_prefix(&ns_name))
                    .unwrap_or(&e.id);
            // ASG's `EpochEntry.commit_count` (and the sqlite column) reflect the
            // empty `commits` field at create time, NOT the sealed set — seal
            // stores the real commits in `sealed_commits` and never updates the
            // count. Read the full epoch to report the true sealed-commit count.
            // (seal_hash is not persisted on sqlite at all, so it is omitted.)
            let sealed = repo
                .get_epoch(&e.id)
                .map(|full| full.sealed_commits.len())
                .unwrap_or(e.commit_count);
            out.push(serde_json::json!({
                "id": e.id,
                "namespace": ns_name,
                "plan": plan,
                "status": format!("{:?}", e.status),
                "created_at": e.created_at,
                "sealed_at": e.sealed_at,
                "commit_count": sealed,
            }));
        }
    }
    out.sort_by(|a, b| {
        b["sealed_at"]
            .as_str()
            .unwrap_or("")
            .cmp(a["sealed_at"].as_str().unwrap_or(""))
    });
    Ok(Json(serde_json::json!({ "epochs": out })))
}

/// `GET /api/epochs/{id}/export` — download one sealed epoch's self-contained,
/// independently-verifiable audit bundle (epoch metadata + full commit records)
/// as a JSON attachment.
async fn export_epoch(
    s: HubState,
    ns: NamespaceId,
    Path(id): Path<String>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    if !id.starts_with("plan:") {
        return Err((StatusCode::BAD_REQUEST, "not a plan epoch".to_string()));
    }
    let repo = s.repo_for(&ns)?;
    let bundle = repo
        .export_epoch(&id)
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;
    let body = serde_json::to_vec_pretty(&bundle)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let filename = format!("{}.json", id.replace(':', "_"));
    Ok((
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/json".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        body,
    )
        .into_response())
}

#[instrument(skip_all, fields(ref_name = %q.ref_name, status = q.status.as_deref().unwrap_or("")))]
async fn list_plans(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<PlanListQuery>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let filter = q
        .status
        .as_deref()
        .and_then(plan_tools::plan_status_from_str);

    // Which namespaces to scan: just the request's namespace (default), or
    // every namespace for a global inventory (--all-namespaces).
    let namespaces: Vec<String> = if q.all_namespaces {
        let mut names: Vec<String> = s
            .repo
            .list_namespaces()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .into_iter()
            .map(|n| n.to_string())
            .collect();
        // Ensure the default namespace is always covered.
        let default = Namespace::DEFAULT.to_string();
        if !names.iter().any(|n| n == &default) {
            names.push(default);
        }
        names.sort();
        names.dedup();
        names
    } else {
        vec![ns.0.clone()]
    };

    let mut out = Vec::new();
    for ns_name in namespaces {
        let repo = s.repo_for(&NamespaceId(ns_name.clone()))?;
        let store = plan_tools::make_store(repo, &CallContext::new(DEFAULT_AGENT_ID));
        // Every plan with its tasks from one read of the plans tree; a
        // `list_tasks` per plan was a round trip each on a remote store.
        let plans = match store.list_plans_with_tasks(&q.ref_name) {
            Ok(p) => p,
            // A namespace with no ref/data yet shouldn't abort the whole listing.
            Err(_) if q.all_namespaces => continue,
            Err(e) => return Err(substrate_error_to_response(e)),
        };
        for (plan, tasks) in plans {
            if filter.is_some_and(|status| plan.status != status) {
                continue;
            }
            let mut pj = plan_tools::plan_to_json(&plan, &tasks, false);
            if q.all_namespaces
                && let Some(obj) = pj.as_object_mut()
            {
                obj.insert("namespace".to_string(), serde_json::json!(ns_name));
            }
            out.push(pj);
        }
    }
    Ok(Json(out))
}

#[instrument(skip_all, fields(name = %req.name, ref_name = %req.ref_name, agent = %agent_id.0))]
async fn create_plan(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<CreatePlanRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let plan = plan_tools::create_plan(&store, &req.ref_name, &req.name, req.description)
        .map_err(plan_error_to_response)?;
    s.sessions.mark_all_dirty();
    let body = plan_tools::plan_to_json(&plan, &[], false);
    Ok((StatusCode::CREATED, Json(body)))
}

/// Graph path holding a task's cross-plan "satisfies" links. Stored outside the
/// substrate's task state machine (which only models within-plan `blocked_by`),
/// so a task in one plan can point at a task in another.
fn plan_link_path(plan: &str, task: &str) -> String {
    format!("/plan_links/{plan}/{task}")
}

/// Read the `plan/task` targets a task satisfies (empty if none/unset).
fn read_satisfies(repo: &Repository, ref_name: &str, plan: &str, task: &str) -> Vec<String> {
    satisfies_in(
        repo.get_json(ref_name, &plan_link_path(plan, task))
            .ok()
            .as_ref(),
    )
}

/// The `satisfies` targets in a task's `/plan_links/{plan}/{task}` value.
fn satisfies_in(link: Option<&serde_json::Value>) -> Vec<String> {
    link.and_then(|v| v.get("satisfies"))
        .and_then(|s| s.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct LinkRequest {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    /// Target this task satisfies, as `plan/task`.
    target: String,
}

/// `POST /api/plans/{name}/tasks/{id}/link` — record that this task, when done,
/// satisfies a task in another plan (a cross-plan dependency pointer).
async fn link_plan_task(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path((name, task_id)): Path<(String, String)>,
    Json(req): Json<LinkRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !req.target.contains('/') {
        return Err((
            StatusCode::BAD_REQUEST,
            "target must be 'plan/task' (e.g. other-plan/t-002)".to_string(),
        ));
    }
    plan_tools::validate_id_segment("plan", &name)
        .and_then(|()| plan_tools::validate_id_segment("task", &task_id))
        .map_err(plan_error_to_response)?;
    let repo = s.repo_for(&ns)?;
    let mut links = read_satisfies(&repo, &req.ref_name, &name, &task_id);
    if !links.contains(&req.target) {
        links.push(req.target.clone());
    }
    let opts = agent_id.commit_options(
        IntentCategory::Custom("Link".to_string()),
        format!("{name}/{task_id} satisfies {}", req.target),
    );
    set_json_if_changed(
        &repo,
        &req.ref_name,
        &plan_link_path(&name, &task_id),
        &serde_json::json!({ "satisfies": links }),
        opts,
    )
    .map_err(internal_error)?;
    Ok(Json(
        serde_json::json!({ "plan": name, "task": task_id, "satisfies": links }),
    ))
}

#[instrument(skip_all, fields(name = %name, ref_name = %q.ref_name))]
async fn get_plan(
    s: HubState,
    ns: NamespaceId,
    Path(name): Path<String>,
    Query(q): Query<RefQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &CallContext::new(DEFAULT_AGENT_ID));
    let plan = store
        .get_plan(&q.ref_name, &name)
        .map_err(substrate_error_to_response)?;
    let tasks = store.list_tasks(&q.ref_name, &name).unwrap_or_default();
    let mut out = plan_tools::plan_to_json(&plan, &tasks, true);
    // Attach cross-plan "satisfies" links to each task from the graph: the
    // plan's links in one read, not one per task.
    let plan_links = repo
        .get_json(&q.ref_name, &format!("/plan_links/{name}"))
        .unwrap_or(serde_json::Value::Null);
    if let Some(arr) = out["tasks"].as_array_mut() {
        for tj in arr.iter_mut() {
            if let Some(id) = tj["id"].as_str() {
                let links = satisfies_in(plan_links.get(id));
                if !links.is_empty()
                    && let Some(obj) = tj.as_object_mut()
                {
                    obj.insert("satisfies".to_string(), serde_json::json!(links));
                }
            }
        }
    }
    Ok(Json(out))
}

/// `GET /api/plans/{name}/provenance` — the per-feature trust artifact (t-004).
/// Stitches the existing signals into one "prove what and why" object: the plan
/// and its tasks WITH PROOFS (what was done), the sessions that worked it (who),
/// the decisions recorded under the plan (why), and the token cost (t-002).
/// "Not only see what the agent did, but prove it and prove why."
async fn plan_provenance(
    s: HubState,
    ns: NamespaceId,
    Path(name): Path<String>,
    Query(q): Query<RefQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &CallContext::new(DEFAULT_AGENT_ID));
    let plan = store
        .get_plan(&q.ref_name, &name)
        .map_err(substrate_error_to_response)?;
    let tasks = store.list_tasks(&q.ref_name, &name).unwrap_or_default();
    let plan_json = plan_tools::plan_to_json(&plan, &tasks, true);

    // Proof summary: how much of the plan is backed by evidence.
    let (mut total, mut done, mut commit_proofs) = (0u64, 0u64, 0u64);
    if let Some(arr) = plan_json["tasks"].as_array() {
        for t in arr {
            total += 1;
            if t["status"] == "done" {
                done += 1;
            }
            if t.get("proof")
                .and_then(|p| p.get("kind"))
                .and_then(|k| k.as_str())
                == Some("commit")
            {
                commit_proofs += 1;
            }
        }
    }

    // Sessions linked to the plan + their token usage; and the cost rollup
    // (reuses the t-002 join, keeping pricing read-time in Lens).
    let (snaps, plans_of) = linked_sessions_with_usage(&s, &repo, &q.ref_name);
    let mut sessions = Vec::new();
    for snap in &snaps {
        let linked = plans_of
            .get(&snap.session_id)
            .is_some_and(|ps| ps.iter().any(|p| p == &name));
        if linked {
            sessions.push(serde_json::json!({
                "session_id": snap.session_id,
                "name": snap.name,
                "llm_input_tokens": snap.llm_input_tokens,
                "llm_output_tokens": snap.llm_output_tokens,
                "last_model": snap.last_model,
                "cumulative_ratio": snap.cumulative_ratio,
            }));
        }
    }
    let cost = plan_cost_rollup(&name, &snaps, &plans_of);

    // Decisions/memories recorded under this plan's context (the "why").
    let decisions = repo
        .get_tree(&q.ref_name, &format!("/memory/{name}"))
        .unwrap_or(serde_json::Value::Null);

    Ok(Json(serde_json::json!({
        "plan": plan_json,
        "proof_summary": {
            "tasks_total": total,
            "tasks_done": done,
            "tasks_with_commit_proof": commit_proofs,
        },
        "sessions": sessions,
        "decisions": decisions,
        "cost": cost.get("totals").cloned().unwrap_or(serde_json::Value::Null),
    })))
}

#[instrument(skip_all, fields(name = %name, ref_name = %q.ref_name, agent = %agent_id.0))]
async fn delete_plan(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Query(q): Query<RefQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    store
        .delete_plan(&q.ref_name, &name)
        .map_err(substrate_error_to_response)?;
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "name": name,
        "ref": q.ref_name,
    })))
}

#[instrument(skip_all, fields(name = %name, ref_name = %q.ref_name))]
async fn list_plan_tasks(
    s: HubState,
    ns: NamespaceId,
    Path(name): Path<String>,
    Query(q): Query<RefQuery>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &CallContext::new(DEFAULT_AGENT_ID));
    let tasks = store
        .list_tasks(&q.ref_name, &name)
        .map_err(substrate_error_to_response)?;
    let out: Vec<serde_json::Value> = tasks.iter().map(plan_tools::task_to_json).collect();
    Ok(Json(out))
}

#[instrument(skip_all, fields(name = %name, title = %req.title, agent = %agent_id.0))]
async fn add_plan_task(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Json(req): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    // Enforce the "plan nearing completion" lock before mutating.
    // No-op unless `CTXONE_PLAN_LOCK_RATIO` is set; `force=true` bypasses.
    plan_tools::check_plan_lock(&store, &req.ref_name, &name, req.force)
        .map_err(plan_error_to_response)?;
    let notes = plan_tools::notes_param(req.notes.as_deref(), req.description.as_deref())
        .map_err(plan_error_to_response)?;
    let task = plan_tools::add_task(
        &store,
        &req.ref_name,
        &name,
        &req.title,
        notes,
        req.priority.as_deref(),
        req.parent_id.as_deref(),
        req.assigned_to.as_deref(),
        req.blocked_by,
    )
    .map_err(plan_error_to_response)?;
    s.sessions.mark_all_dirty();
    Ok((
        StatusCode::CREATED,
        Json(plan_tools::task_to_listing_json(&task)),
    ))
}

#[instrument(skip_all, fields(name = %name, task_id = %task_id, ref_name = %q.ref_name))]
async fn get_plan_task(
    s: HubState,
    ns: NamespaceId,
    Path((name, task_id)): Path<(String, String)>,
    Query(q): Query<RefQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    use agentstategraph_tasks::TaskId;
    let store = plan_tools::make_store(repo.clone(), &CallContext::new(DEFAULT_AGENT_ID));
    let task = store
        .get_task(&q.ref_name, &name, &TaskId(task_id))
        .map_err(substrate_error_to_response)?;
    Ok(Json(plan_tools::task_to_json(&task)))
}

#[instrument(skip_all, fields(name = %name, task_id = %task_id, agent = %agent_id.0))]
async fn start_plan_task(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path((name, task_id)): Path<(String, String)>,
    Json(req): Json<StartTaskRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    use agentstategraph_tasks::TaskId;
    let _ = req.reason; // reserved for future richer blame (annotation)
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let task = store
        .start_task(&req.ref_name, &name, &TaskId(task_id))
        .map_err(substrate_error_to_response)?;
    // Non-blocking warning if other tasks in this plan are already in progress.
    let warning = plan_tools::active_task_warning(&store, &req.ref_name, &name, &task.id);
    s.sessions.mark_all_dirty();
    Ok(Json(plan_tools::task_to_json_with_warning(&task, warning)))
}

#[instrument(skip_all, fields(name = %name, task_id = %task_id, agent = %agent_id.0))]
async fn complete_plan_task(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path((name, task_id)): Path<(String, String)>,
    Json(req): Json<CompleteTaskRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    use agentstategraph_tasks::TaskId;
    let _ = req.reason;
    let proof = plan_tools::parse_proof(&req.proof.kind, &req.proof.value, req.proof.note)
        .map_err(plan_error_to_response)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let task = store
        .complete_task(&req.ref_name, &name, &TaskId(task_id.clone()), proof)
        .map_err(substrate_error_to_response)?;
    s.sessions.mark_all_dirty();
    let mut out = plan_tools::task_to_listing_json(&task);
    // Remind the caller if finishing this task satisfies a task elsewhere.
    let links = read_satisfies(&repo, &req.ref_name, &name, &task_id);
    if !links.is_empty()
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("satisfies".to_string(), serde_json::json!(links));
    }
    Ok(Json(out))
}

#[instrument(skip_all, fields(name = %name, task_id = %task_id, agent = %agent_id.0))]
async fn abandon_plan_task(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path((name, task_id)): Path<(String, String)>,
    Json(req): Json<AbandonTaskRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    use agentstategraph_tasks::TaskId;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let task = store
        .abandon_task(&req.ref_name, &name, &TaskId(task_id), &req.reason)
        .map_err(substrate_error_to_response)?;
    s.sessions.mark_all_dirty();
    Ok(Json(plan_tools::task_to_listing_json(&task)))
}

#[instrument(skip_all, fields(name = %name, task_id = %task_id, agent = %agent_id.0))]
async fn edit_plan_task(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path((name, task_id)): Path<(String, String)>,
    Json(req): Json<EditTaskRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let notes = plan_tools::notes_param(req.notes.as_deref(), req.description.as_deref())
        .map_err(plan_error_to_response)?;
    let edit = plan_tools::TaskEdit {
        title: req.title.as_deref(),
        notes,
        priority: req.priority.as_deref(),
        blocked_by: req.blocked_by,
        force: req.force,
    };
    let edited = plan_tools::edit_task(&store, &req.ref_name, &name, &task_id, edit)
        .map_err(plan_error_to_response)?;
    if !edited.changed.is_empty() {
        s.sessions.mark_all_dirty();
    }
    Ok(Json(plan_tools::edited_task_to_json(&edited)))
}

#[derive(Deserialize)]
struct UnpackQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    /// Report what would move without writing anything.
    #[serde(default)]
    dry_run: bool,
}

/// `POST /api/plans/{name}/unpack[?dry_run=true]` — move the descriptions
/// that tasks added before notes existed packed into their titles (after
/// ` — `) into their notes. Safe to run again; see
/// `plan_tools::unpack_descriptions`. Behind `ctx plan unpack`.
#[instrument(skip_all, fields(name = %name, ref_name = %q.ref_name, agent = %agent_id.0))]
async fn unpack_plan_descriptions(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Query(q): Query<UnpackQuery>,
) -> Result<Json<plan_tools::UnpackReport>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let report = plan_tools::unpack_descriptions(&store, &q.ref_name, &name, q.dry_run)
        .map_err(plan_error_to_response)?;
    if !report.dry_run && !report.unpacked.is_empty() {
        s.sessions.mark_all_dirty();
    }
    Ok(Json(report))
}

#[instrument(skip_all, fields(name = %name, ref_name = %q.ref_name, assigned_to = q.assigned_to.as_deref().unwrap_or("")))]
async fn next_plan_task(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Query(q): Query<NextTaskQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &CallContext::new(DEFAULT_AGENT_ID));
    let assignee = match q.assigned_to.as_deref() {
        Some("me") => Some(agent_id.0.clone()),
        Some(x) if !x.is_empty() => Some(x.to_string()),
        _ => None,
    };
    // Substrate's next_task_for takes a single include_unassigned flag.
    // Preserve CTXone's historical semantics: assigned_only=true forces
    // unassigned tasks out regardless of include_unassigned.
    let include_unassigned = q.include_unassigned && !q.assigned_only;
    // `order` = first unstarted by id (sequential); default `priority`.
    let task = if q.mode.as_deref() == Some("order") {
        plan_tools::next_task_ordered(
            &store,
            &q.ref_name,
            &name,
            assignee.as_deref(),
            include_unassigned,
        )
        .map_err(substrate_error_to_response)?
    } else {
        store
            .next_task_for(&q.ref_name, &name, assignee.as_deref(), include_unassigned)
            .map_err(substrate_error_to_response)?
    };
    // Surface active work separately from the next unstarted task.
    let in_progress = plan_tools::in_progress_tasks(&store, &q.ref_name, &name)
        .map_err(substrate_error_to_response)?;
    let body = match task {
        None => serde_json::json!({ "task": null, "in_progress": in_progress }),
        Some(t) => {
            serde_json::json!({ "task": plan_tools::task_to_listing_json(&t), "in_progress": in_progress })
        }
    };
    Ok(Json(body))
}

#[instrument(skip_all, fields(name = %name, agent = %agent_id.0))]
async fn archive_plan(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Query(q): Query<OptionalRefQuery>,
    body: Option<Json<ArchiveBody>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Branch resolution precedence: explicit `?ref=` wins; then the JSON
    // body's `ref` (legacy CLIs); then the default branch. Resolving the
    // branch exactly like show/list/complete is the whole fix — reading it
    // only from the query with a silent "main" default made archives on any
    // other branch 404.
    let ref_name = q
        .ref_name
        .or_else(|| body.and_then(|Json(b)| b.ref_name))
        .unwrap_or_else(default_ref);
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let plan = store
        .archive_plan(&ref_name, &name)
        .map_err(substrate_error_to_response)?;
    s.sessions.mark_all_dirty();
    Ok(Json(plan_tools::plan_to_json(&plan, &[], false)))
}

#[derive(Deserialize)]
struct MovePlanBody {
    /// Branch the plan should be moved onto.
    target_ref: String,
    /// Replace a same-named plan on the target only if it is archived.
    #[serde(default)]
    replace_archived: bool,
}

#[instrument(skip_all, fields(name = %name, ref_name = %q.ref_name, agent = %agent_id.0))]
async fn move_plan_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Query(q): Query<RefQuery>,
    Json(body): Json<MovePlanBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let result = plan_tools::move_plan(
        &repo,
        &store,
        &q.ref_name,
        &body.target_ref,
        &name,
        body.replace_archived,
    )
    .map_err(plan_error_to_response)?;
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "plan": plan_tools::plan_to_json(&result.plan, &[], false),
        "source_ref": result.source_ref,
        "target_ref": result.target_ref,
        "task_count": result.task_count,
    })))
}

#[derive(Deserialize, Default)]
struct ForceCompleteBody {
    /// Required closing summary — what the plan achieved.
    #[serde(default)]
    summary: String,
    /// Reason recorded on every still-open task. Optional — falls
    /// back to the standard "Plan force-completed by user" string.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct ClosePlanBody {
    /// Required closing summary — what the plan achieved.
    #[serde(default)]
    summary: String,
}

/// `POST /api/plans/{name}/close` — the gated close: requires every task
/// terminal and a non-empty summary. Does not abandon open tasks.
async fn close_plan_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Query(q): Query<RefQuery>,
    body: Option<Json<ClosePlanBody>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let summary = body.map(|Json(b)| b.summary).unwrap_or_default();
    let plan = plan_tools::close_plan(&store, &q.ref_name, &name, &summary)
        .map_err(plan_error_to_response)?;
    let tasks = store.list_tasks(&q.ref_name, &name).unwrap_or_default();
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "plan": plan_tools::plan_to_json(&plan, &tasks, true),
        "reminder": plan_tools::CLOSE_REMINDER,
    })))
}

#[instrument(skip_all, fields(name = %name, ref_name = %q.ref_name, agent = %agent_id.0))]
async fn force_complete_plan(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(name): Path<String>,
    Query(q): Query<RefQuery>,
    body: Option<Json<ForceCompleteBody>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let (summary, reason) = body
        .map(|Json(b)| (b.summary, b.reason))
        .unwrap_or_default();
    let result = plan_tools::force_complete_plan(&store, &q.ref_name, &name, &summary, reason)
        .map_err(plan_error_to_response)?;
    let tasks = store.list_tasks(&q.ref_name, &name).unwrap_or_default();
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "plan": plan_tools::plan_to_json(&result.plan, &tasks, true),
        "abandoned_task_ids": result.abandoned_task_ids,
        "reminder": plan_tools::CLOSE_REMINDER,
    })))
}

// -- Taint endpoints --

#[derive(Deserialize)]
struct ListTaintsQuery {
    path_prefix: Option<String>,
    kind: Option<String>,
    #[serde(default)]
    include_resolved: bool,
}

#[derive(Serialize)]
struct ListTaintsResponse {
    taints: Vec<agentstategraph_taint::Taint>,
}

async fn list_taints_handler(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<ListTaintsQuery>,
) -> Result<Json<ListTaintsResponse>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let kind = parse_kind(q.kind.as_deref())?;
    let taints = repo
        .list_taints(q.path_prefix.as_deref(), kind, q.include_resolved)
        .map_err(internal_error)?;
    Ok(Json(ListTaintsResponse { taints }))
}

#[derive(Deserialize)]
struct CheckTaintQuery {
    path: String,
    agent_id: String,
    #[serde(default = "one")]
    confidence: f64,
}

fn one() -> f64 {
    1.0
}

#[derive(Serialize)]
struct CheckTaintResponse {
    can_write: bool,
    isolated: bool,
    required_confidence: f64,
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effect: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matching_taint_id: Option<String>,
}

async fn check_taint_handler(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<CheckTaintQuery>,
) -> Result<Json<CheckTaintResponse>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let check = repo
        .check_taint(&q.path, &q.agent_id, q.confidence)
        .map_err(internal_error)?;
    let warnings: Vec<String> = check
        .taints
        .iter()
        .filter(|t| {
            matches!(
                t.effect,
                agentstategraph_taint::TaintEffect::Warn
                    | agentstategraph_taint::TaintEffect::Isolate
            )
        })
        .map(|t| format!("{}: {}", t.name, t.reason))
        .collect();
    let blocking = check
        .quarantines
        .iter()
        .find(|q| !q.authorized_agents().iter().any(|a| a == &q.agent_id))
        .or_else(|| {
            check.taints.iter().find(|t| {
                matches!(
                    t.effect,
                    agentstategraph_taint::TaintEffect::Block
                        | agentstategraph_taint::TaintEffect::Review
                )
            })
        });
    let (effect, matching_taint_id) = match blocking {
        Some(t) => (
            Some(taint_effect_str(t.effect).to_string()),
            Some(t.id.clone()),
        ),
        None => (None, None),
    };
    Ok(Json(CheckTaintResponse {
        can_write: check.can_write,
        isolated: check.isolated,
        required_confidence: check.required_confidence,
        warnings,
        effect,
        matching_taint_id,
    }))
}

#[derive(Deserialize)]
struct ApplyTaintBody {
    path: String,
    name: String,
    kind: String,
    effect: String,
    #[serde(default)]
    severity: Option<String>,
    reason: String,
    agent_id: String,
    #[serde(default)]
    ref_name: Option<String>,
    #[serde(default)]
    authorized_agents: Option<Vec<String>>,
}

#[derive(Serialize)]
struct ApplyTaintResponse {
    taint_id: String,
    path: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

async fn apply_taint_handler(
    s: HubState,
    ns: NamespaceId,
    headers: axum::http::HeaderMap,
    Json(body): Json<ApplyTaintBody>,
) -> Result<Json<ApplyTaintResponse>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    use agentstategraph_taint::{QuarantineParams, TaintKind, TaintParams, WatchParams};
    let kind = parse_kind(Some(&body.kind))?
        .ok_or((StatusCode::BAD_REQUEST, "kind required".to_string()))?;
    let severity = parse_severity(body.severity.as_deref())?;
    let ref_name = body.ref_name.unwrap_or_else(|| "main".to_string());
    let now = chrono::Utc::now();
    // The body names the agent, as before; the commits also carry the
    // request's device (ctx-hub-sync t-016).
    let caller = crate::caller::caller(
        body.agent_id.clone(),
        crate::caller::device_from_headers(&headers),
    );

    let taint_id = match kind {
        TaintKind::Taint => {
            let effect = parse_effect(&body.effect)?;
            repo.taint_with_context(
                &ref_name,
                &body.path,
                TaintParams {
                    name: body.name,
                    effect,
                    reason: body.reason,
                    severity,
                    expires_at: None,
                    propagate: true,
                    metadata: Default::default(),
                    agent_id: body.agent_id,
                },
                &caller,
            )
        }
        TaintKind::Quarantine => repo.quarantine_with_context(
            &ref_name,
            &body.path,
            QuarantineParams {
                name: body.name,
                reason: body.reason,
                severity,
                authorized_agents: body.authorized_agents.unwrap_or_default(),
                expires_at: None,
                propagate: true,
                agent_id: body.agent_id,
            },
            &caller,
        ),
        TaintKind::Watch => repo.watch_path_with_context(
            &ref_name,
            &body.path,
            WatchParams {
                name: body.name,
                reason: body.reason,
                metric: None,
                threshold: None,
                direction: Default::default(),
                check_interval_secs: None,
                expires_at: None,
                severity,
                propagate: true,
                agent_id: body.agent_id,
            },
            &caller,
        ),
    }
    .map_err(internal_error)?;

    Ok(Json(ApplyTaintResponse {
        taint_id,
        path: body.path,
        created_at: now,
    }))
}

#[derive(Deserialize)]
struct RemoveTaintBody {
    reason: String,
    agent_id: String,
    #[serde(default)]
    ref_name: Option<String>,
}

#[derive(Serialize)]
struct RemoveTaintResponse {
    resolved_at: chrono::DateTime<chrono::Utc>,
}

async fn remove_taint_handler(
    s: HubState,
    ns: NamespaceId,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<RemoveTaintBody>,
) -> Result<Json<RemoveTaintResponse>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    use agentstategraph_taint::{TaintKind, UntaintParams, UnwatchParams};
    let taint = repo
        .get_taint(&id)
        .map_err(internal_error)?
        .ok_or((StatusCode::NOT_FOUND, format!("taint not found: {id}")))?;
    let ref_name = body.ref_name.unwrap_or_else(|| "main".to_string());
    let caller = crate::caller::caller(
        body.agent_id.clone(),
        crate::caller::device_from_headers(&headers),
    );

    match taint.kind {
        TaintKind::Taint => repo.untaint_with_context(
            &ref_name,
            &taint.path,
            &taint.name,
            UntaintParams {
                reason: body.reason,
                proof: None,
                agent_id: body.agent_id,
            },
            &caller,
        ),
        TaintKind::Quarantine => repo.unquarantine_with_context(
            &ref_name,
            &taint.path,
            &taint.name,
            UntaintParams {
                reason: body.reason,
                proof: None,
                agent_id: body.agent_id,
            },
            &caller,
        ),
        TaintKind::Watch => repo.unwatch_with_context(
            &ref_name,
            &taint.path,
            &taint.name,
            UnwatchParams {
                reason: Some(body.reason),
                agent_id: body.agent_id,
            },
            &caller,
        ),
    }
    .map_err(internal_error)?;

    Ok(Json(RemoveTaintResponse {
        resolved_at: chrono::Utc::now(),
    }))
}

fn parse_kind(
    s: Option<&str>,
) -> Result<Option<agentstategraph_taint::TaintKind>, (StatusCode, String)> {
    use agentstategraph_taint::TaintKind;
    match s {
        None | Some("") => Ok(None),
        Some("taint") => Ok(Some(TaintKind::Taint)),
        Some("quarantine") => Ok(Some(TaintKind::Quarantine)),
        Some("watch") => Ok(Some(TaintKind::Watch)),
        Some(other) => Err((StatusCode::BAD_REQUEST, format!("invalid kind: {other}"))),
    }
}

fn parse_effect(s: &str) -> Result<agentstategraph_taint::TaintEffect, (StatusCode, String)> {
    use agentstategraph_taint::TaintEffect;
    match s {
        "warn" => Ok(TaintEffect::Warn),
        "block" => Ok(TaintEffect::Block),
        "review" => Ok(TaintEffect::Review),
        "isolate" => Ok(TaintEffect::Isolate),
        "advisory" => Ok(TaintEffect::Advisory),
        other => Err((StatusCode::BAD_REQUEST, format!("invalid effect: {other}"))),
    }
}

fn parse_severity(
    s: Option<&str>,
) -> Result<agentstategraph_taint::TaintSeverity, (StatusCode, String)> {
    use agentstategraph_taint::TaintSeverity;
    match s {
        None | Some("") | Some("medium") => Ok(TaintSeverity::Medium),
        Some("low") => Ok(TaintSeverity::Low),
        Some("high") => Ok(TaintSeverity::High),
        Some("critical") => Ok(TaintSeverity::Critical),
        Some(other) => Err((
            StatusCode::BAD_REQUEST,
            format!("invalid severity: {other}"),
        )),
    }
}

fn taint_effect_str(e: agentstategraph_taint::TaintEffect) -> &'static str {
    use agentstategraph_taint::TaintEffect;
    match e {
        TaintEffect::Warn => "warn",
        TaintEffect::Block => "block",
        TaintEffect::Review => "review",
        TaintEffect::Isolate => "isolate",
        TaintEffect::Advisory => "advisory",
    }
}

// ── Session turn capture ────────────────────────────────────────────────────
//
// These endpoints persist the full per-turn payload (request + response +
// tool calls + token usage) at a deterministic path, so re-ingesting the same
// JSONL is idempotent. Turns live on the workspace's local-only turns ref
// (`crate::turns`), which never syncs; the session's envelope stays on the
// requested branch.

const SESSION_TURNS_MAX_BYTES: usize = 1 * 1024 * 1024; // 1 MiB

#[derive(Deserialize)]
struct SessionTurnQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
}

/// Max bytes for a whole-session bulk turn write. Generous — it is one
/// transcript — but bounded so a runaway payload can't exhaust memory.
const SESSION_TURNS_BULK_MAX_BYTES: usize = 128 * 1024 * 1024;

/// `PUT /api/sessions/{sid}/turns` — write ALL of a session's turns in ONE
/// commit, replacing the turns subtree.
///
/// The per-turn endpoint (`.../turns/{idx}`) is one graph commit per turn, so
/// a 900-turn session was 900 write-transactions against a large db — the
/// dominant cost of the multi-hour sync. This collapses them to one commit.
/// Body is the turns map `{ "t0000": {…}, "t0001": {…}, … }`.
///
/// A full replace is correct for how ingest uses it: a session is only
/// re-written when its transcript changed (the fingerprint skip), and then
/// every turn is re-derived, so there is nothing to preserve.
async fn put_session_turns_bulk(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(_q): Query<SessionTurnQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !body.is_object() {
        return Err((
            StatusCode::BAD_REQUEST,
            "bulk turns body must be a map { tNNNN: turn }".to_string(),
        ));
    }
    let bytes = serde_json::to_vec(&body).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if bytes.len() > SESSION_TURNS_BULK_MAX_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "bulk turns payload {} bytes exceeds {} byte cap",
                bytes.len(),
                SESSION_TURNS_BULK_MAX_BYTES
            ),
        ));
    }
    let repo = s.repo_for(&ns)?;
    let count = body.as_object().map(|m| m.len()).unwrap_or(0);
    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("capture session {} ({} turns)", sid, count),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:full-turn".to_string(),
        ]);
    // Turns go to the workspace's local-only turns ref, whatever branch the
    // request names (ctx-hub-sync t-002).
    let commit_id = crate::turns::write_all(&repo, &sid, &body, opts).map_err(internal_error)?;
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": crate::turns::TURNS_REF,
        "turns": count,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

async fn put_session_turn(
    s: HubState,
    ns: NamespaceId,
    Path((sid, idx)): Path<(String, u32)>,
    agent_id: AgentId,
    Query(_q): Query<SessionTurnQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let bytes = serde_json::to_vec(&body).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if bytes.len() > SESSION_TURNS_MAX_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "turn payload {} bytes exceeds {} byte cap",
                bytes.len(),
                SESSION_TURNS_MAX_BYTES
            ),
        ));
    }
    let path = crate::turns::turn_path(&sid, idx);
    let intent = format!("capture session {} turn {:04}", sid, idx);
    let opts = agent_id
        .commit_options(IntentCategory::Custom("Observe".to_string()), &intent)
        .with_tags(vec![
            format!("session:{}", sid),
            format!("turn:{}", idx),
            "kind:full-turn".to_string(),
        ]);
    let commit_id =
        crate::turns::write_turn(&repo, &sid, idx, &body, opts).map_err(internal_error)?;
    // Session writes change the graph, so cached flat sizes are stale. The
    // other write paths have always done this; these four did not, which left
    // token-savings figures computed against a tree that no longer existed.
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": crate::turns::TURNS_REF,
        "path": path,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

async fn get_session_turn(
    s: HubState,
    ns: NamespaceId,
    Path((sid, idx)): Path<(String, u32)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    crate::turns::read_turn(&repo, &sid, idx)
        .map(Json)
        .map_err(internal_error)
}

#[derive(Deserialize)]
struct ListTurnsQuery {
    /// Return the turns themselves, `{ tNNNN: turn }`, instead of their paths.
    #[serde(default)]
    tree: bool,
}

/// `GET /api/sessions/{sid}/turns` — the session's turns. Lists each turn's
/// path, `/sessions/{sid}/turns/tNNNN` as it was before turns moved to their
/// own ref; with `?tree=true`, every turn, as `{ tNNNN: turn }` (`null` when
/// the session has none). A `ref` is accepted and ignored: turns live on the
/// workspace's turns ref whatever branch a session ran on (ctx-hub-sync
/// t-002).
async fn list_session_turns(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    Query(q): Query<ListTurnsQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    if q.tree {
        return Ok(Json(
            crate::turns::read(&repo, &sid).unwrap_or(serde_json::Value::Null),
        ));
    }
    let paths: Vec<String> = crate::turns::keys(&repo, &sid)
        .into_iter()
        .map(|key| format!("/sessions/{sid}/turns/{key}"))
        .collect();
    Ok(Json(serde_json::json!(paths)))
}

#[derive(Deserialize)]
struct SegmentsQuery {
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    /// Idle-gap threshold in minutes that starts a new arc (0 disables).
    #[serde(default = "default_gap_minutes")]
    gap: i64,
}

fn default_gap_minutes() -> i64 {
    30
}

/// `GET /api/sessions/{sid}/segments?gap=<min>&ref=<b>` — split a session into
/// topic arcs (t-003). No LLM: arcs break on branch/cwd change or an idle gap.
/// The foundation for curated summaries — segment, then draft per arc.
async fn session_segments(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    Query(q): Query<SegmentsQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let tree = crate::turns::read(&repo, &sid).unwrap_or(serde_json::Value::Null);
    let segments = crate::segments::segments_from_tree(&tree, q.gap);
    Ok(Json(serde_json::json!({
        "session": sid,
        "gap_minutes": q.gap,
        "segment_count": segments.len(),
        "segments": segments,
    })))
}

/// `GET /api/sessions/{sid}/starter?ref=<b>` — generate a fresh-session seed
/// from the user's OWN words across this session (t-002). No LLM: pulls each
/// user utterance verbatim, de-noises it, and groups by topic arc. This is the
/// payload the "roll to a new session" nudge hands off when a session goes
/// burning — carrying what the user said, not what the agent surmised.
async fn session_starter(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    Query(q): Query<SegmentsQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let tree = crate::turns::read(&repo, &sid).unwrap_or(serde_json::Value::Null);
    let title = read_session_title(&repo, &q.ref_name, &sid);
    let starter = crate::starter::build_starter(&tree, title.as_deref());
    Ok(Json(serde_json::json!({
        "session": sid,
        "starter": starter,
    })))
}

/// `GET /api/sessions/{sid}/recall-log` — the in-memory audit of what memory
/// each recall injected into this session (t-004): topic, paths, tokens,
/// savings. "Prove what the agent was told." Lightweight and non-durable
/// (recall runs every prompt); empty for a session with no live recalls.
async fn session_recall_log(s: HubState, Path(sid): Path<String>) -> Json<serde_json::Value> {
    let session = s.sessions.get_or_create(&sid);
    Json(serde_json::json!({
        "session_id": sid,
        "recall_log": session.recall_log_snapshot(),
    }))
}

// -- Session title (t-016) ----------------------------------------------

/// Graph path holding a session's human-readable title.
fn session_title_path(sid: &str) -> String {
    format!("/sessions/{}/title", sid)
}

/// Read a session's title from the graph, best-effort. Returns `None` when
/// the node is absent, unreadable, or not a string. Used to populate
/// `SessionSnapshot::name` on the stats endpoints.
fn read_session_title(repo: &Repository, ref_name: &str, sid: &str) -> Option<String> {
    repo.get_json(ref_name, &session_title_path(sid))
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|s| !s.is_empty())
}

/// `PUT /api/sessions/{sid}/title` — set (or overwrite) a session's title.
///
/// Body is a bare JSON string, e.g. `"Fix the flush-on-exit bug"`. Idempotent:
/// re-ingesting a transcript overwrites the prior title. Written into the
/// request's namespace at `/sessions/{sid}/title`.
async fn put_session_title(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<SessionTurnQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Accept a bare string, or an object with a `title` field, so callers can
    // POST either shape. Anything else is a 400.
    let title = match &body {
        serde_json::Value::String(sv) => sv.clone(),
        serde_json::Value::Object(m) => m
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "title object must carry a string `title` field".to_string(),
                )
            })?,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "title body must be a JSON string or {\"title\": \"…\"}".to_string(),
            ));
        }
    };
    let repo = s.repo_for(&ns)?;
    let path = session_title_path(&sid);
    let intent = format!("name session {}", sid);
    let opts = agent_id
        .commit_options(IntentCategory::Custom("Observe".to_string()), &intent)
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-title".to_string(),
        ]);
    let commit_id = set_json_if_changed(&repo, &q.ref_name, &path, &serde_json::json!(title), opts)
        .map_err(internal_error)?;
    // Session writes change the graph, so cached flat sizes are stale. The
    // other write paths have always done this; these four did not, which left
    // token-savings figures computed against a tree that no longer existed.
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": q.ref_name,
        "path": path,
        "title": title,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

async fn get_session_title(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    Query(q): Query<SessionTurnQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let path = session_title_path(&sid);
    repo.get_json(&q.ref_name, &path)
        .map(Json)
        .map_err(internal_error)
}

// -- Session meta: source + timestamps (t-021) --------------------------

/// Graph path holding a session's meta object `{source, started_at, updated_at}`.
fn session_meta_path(sid: &str) -> String {
    format!("/sessions/{}/meta", sid)
}

fn session_provenance_path(sid: &str) -> String {
    format!("/sessions/{}/provenance", sid)
}

fn session_burn_path(sid: &str) -> String {
    format!("/sessions/{}/burn", sid)
}

fn session_analysis_path(sid: &str) -> String {
    format!("/sessions/{}/analysis", sid)
}

/// `GET /api/sessions/{sid}/analysis` — the stored analysis record, or `null`.
///
/// Record shape (written by ingest after extraction): `{ analyzed_through,
/// analyzed_at, provider, model, input_tokens, output_tokens, est_cost_usd }`.
/// Authoritative status for "has this session been analyzed, and how far" —
/// read by `ctx analyze` and the Lens analyze view, and by ingest to avoid
/// re-analyzing turns already done on another machine.
async fn get_session_analysis(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    Query(q): Query<SessionTurnQuery>,
) -> Json<serde_json::Value> {
    let Ok(repo) = s.repo_for(&ns) else {
        return Json(serde_json::Value::Null);
    };
    let val = repo
        .get_json(&q.ref_name, &session_analysis_path(&sid))
        .unwrap_or(serde_json::Value::Null);
    Json(val)
}

/// `PUT /api/sessions/{sid}/analysis` — store the session's analysis record.
async fn put_session_analysis(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<SessionTurnQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !body.is_object() {
        return Err((
            StatusCode::BAD_REQUEST,
            "analysis body must be a JSON object".to_string(),
        ));
    }
    let repo = s.repo_for(&ns)?;
    let path = session_analysis_path(&sid);
    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("session analysis {}", sid),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-analysis".to_string(),
        ]);
    let commit_id =
        set_json_if_changed(&repo, &q.ref_name, &path, &body, opts).map_err(internal_error)?;
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": q.ref_name,
        "path": path,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

/// `PUT /api/sessions/{sid}/burn` — store the session's efficiency score.
///
/// Written at ingest so the dashboard's burn board reads a number rather than
/// re-scanning every transcript. Stored verbatim like meta/provenance, so the
/// CLI can add fields without a lockstep hub rebuild.
async fn put_session_burn(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<SessionTurnQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !body.is_object() {
        return Err((
            StatusCode::BAD_REQUEST,
            "burn body must be a JSON object {level, ratio?, …}".to_string(),
        ));
    }
    let repo = s.repo_for(&ns)?;
    let path = session_burn_path(&sid);
    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("session burn {}", sid),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-burn".to_string(),
        ]);
    let commit_id =
        set_json_if_changed(&repo, &q.ref_name, &path, &body, opts).map_err(internal_error)?;
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": q.ref_name,
        "path": path,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

fn session_usage_path(sid: &str) -> String {
    format!("/sessions/{}/usage", sid)
}

/// The most models one usage rollup may name, and the longest model name.
/// A session uses a handful; these only stop a body growing without bound.
const SESSION_USAGE_MAX_MODELS: usize = 256;
const SESSION_USAGE_MAX_MODEL_LEN: usize = 200;

#[derive(Deserialize)]
struct SessionUsageBody {
    #[serde(default)]
    by_model: std::collections::BTreeMap<String, ModelUsage>,
    #[serde(default)]
    last_model: Option<String>,
}

/// `PUT /api/sessions/{sid}/usage` — the session's LLM usage by model
/// (ctx-hub-sync t-005).
///
/// `ctx` works it out from the whole transcript at ingest and sends only the
/// totals, `{by_model: {<model>: {input_tokens, output_tokens,
/// cache_read_tokens, cache_create_tokens, call_count}}, last_model}`, so a Hub
/// that gets no turns (a remote Hub, ctx-hub-sync t-013) still has per-model
/// usage. Like the backfill from stored turns, it replaces the session's
/// per-model split, so sending it again changes nothing; an empty split leaves
/// the session's as it is.
///
/// The Hub adds the session's recall counters and keeps the whole at
/// `/sessions/{sid}/usage` ([`SessionUsage`]), where it travels with the
/// session: plan cost and the session list read it for a session the Hub has
/// no statistics for. A rollup that hasn't changed writes no commit.
async fn put_session_usage(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<SessionTurnQuery>,
    Json(body): Json<SessionUsageBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let names_too_long = body
        .by_model
        .keys()
        .chain(body.last_model.as_ref())
        .any(|m| m.is_empty() || m.len() > SESSION_USAGE_MAX_MODEL_LEN);
    if body.by_model.len() > SESSION_USAGE_MAX_MODELS || names_too_long {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "usage names at most {SESSION_USAGE_MAX_MODELS} models, each 1 to \
                 {SESSION_USAGE_MAX_MODEL_LEN} bytes"
            ),
        ));
    }
    let repo = s.repo_for(&ns)?;
    let stats = s.sessions.get_or_create(&sid);
    if !body.by_model.is_empty() {
        stats.set_by_model(body.by_model);
    }
    stats.take_last_seen(body.last_model, None);
    if let Some(store) = &s.store {
        s.sessions.flush(store);
    }

    let snap = SessionSnapshot::from_session(&sid, &stats);
    let usage = SessionUsage {
        by_model: snap.llm_by_model,
        last_model: snap.last_model,
        tokens_sent: snap.session_tokens_used,
        tokens_saved: snap.session_tokens_saved,
    };
    let value = serde_json::to_value(&usage)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let path = session_usage_path(&sid);
    if repo.get_json(&q.ref_name, &path).ok().as_ref() == Some(&value) {
        return Ok(Json(serde_json::json!({
            "status": "unchanged",
            "ref": q.ref_name,
            "path": path,
        })));
    }
    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("session usage {}", sid),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-usage".to_string(),
        ]);
    let commit_id = repo
        .set_json(&q.ref_name, &path, &value, opts)
        .map_err(internal_error)?;
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": q.ref_name,
        "path": path,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

/// Fill in each listed session's usage from its rollup where the statistics
/// lack it, and list the sessions in `here` that have a rollup but no
/// statistics on this Hub, as after an import (ctx-hub-sync t-005). One
/// batched read covers every session.
fn add_usage_rollups(
    repo: &Repository,
    ref_name: &str,
    snaps: &mut Vec<SessionSnapshot>,
    here: &std::collections::HashSet<String>,
) {
    let known: std::collections::HashSet<String> =
        snaps.iter().map(|s| s.session_id.clone()).collect();
    let mut missing: Vec<&String> = here.iter().filter(|id| !known.contains(*id)).collect();
    missing.sort();
    let ids: Vec<&str> = snaps
        .iter()
        .map(|s| s.session_id.as_str())
        .chain(missing.iter().map(|id| id.as_str()))
        .collect();
    let paths: Vec<String> = ids.iter().map(|id| session_usage_path(id)).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let usages = repo
        .get_json_many(ref_name, &paths)
        .unwrap_or_else(|_| vec![None; paths.len()]);
    let usages: Vec<Option<SessionUsage>> = usages
        .into_iter()
        .map(|v| v.and_then(|v| serde_json::from_value(v).ok()))
        .collect();
    let (listed, extra) = usages.split_at(snaps.len());
    for (snap, usage) in snaps.iter_mut().zip(listed) {
        if let Some(u) = usage {
            snap.fill_from_usage(u);
        }
    }
    let added: Vec<SessionSnapshot> = missing
        .iter()
        .zip(extra)
        .filter_map(|(id, u)| u.as_ref().map(|u| SessionSnapshot::from_usage(id, u)))
        .collect();
    snaps.extend(added);
}

/// Where a deleted session is remembered as deleted.
///
/// A top-level prefix mirroring `/plan_links`, deliberately NOT under
/// `/_meta/` — that subtree is reserved for migrations and is skipped by
/// `/api/import`, so a tombstone placed there would not survive an
/// export/import round trip.
fn session_tombstone_path(sid: &str) -> String {
    format!("/session_tombstones/{}", sid)
}

#[derive(Deserialize, Default)]
struct DeleteSessionQuery {
    #[serde(default = "default_ref")]
    ref_name: String,
    /// Why it was deleted, kept on the tombstone for later readers.
    #[serde(default)]
    reason: Option<String>,
    /// Delete the data but allow a future sync to re-import it.
    #[serde(default)]
    no_tombstone: bool,
}

/// `DELETE /api/sessions/{sid}` — remove a session and remember the deletion.
///
/// Two things have to happen together, and doing either alone leaves the hub
/// in a worse state than before:
///
/// 1. **The graph subtree.** `/sessions/{sid}` and everything under it goes in
///    a single commit — the tree delete is recursive, so a 200-turn session
///    costs one commit rather than the 200+ `forget` calls this previously
///    required.
/// 2. **The session registry.** Token stats live outside the graph; leaving
///    them behind shows the session in `/api/stats/sessions` with totals and
///    no title.
///
/// A tombstone at `/session_tombstones/{sid}` stops the next
/// `ctx ingest-session` re-importing it from the transcript still sitting on
/// disk. Without it "delete" means "delete until the next sync", which is not
/// a deletion. Pass `no_tombstone=true` to deliberately allow re-import.
async fn delete_session(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<DeleteSessionQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let root = format!("/sessions/{}", sid);

    // Count what is there first, so the response can report what went — and
    // so a caller can tell "deleted 214 nodes" from "there was nothing here".
    let removed = repo
        .list_paths(&q.ref_name, &root, None)
        .map(|p| p.len())
        .unwrap_or(0);

    let opts = agent_id
        .commit_options(IntentCategory::Rollback, format!("delete session {}", sid))
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-delete".to_string(),
        ]);

    // A session with no nodes is not an error: the registry may still hold
    // stats for it, and the tombstone is still worth writing.
    let deleted = match repo.delete(&q.ref_name, &root, opts) {
        Ok(id) => Some(format!("{}", id.short())),
        Err(_) if removed == 0 => None,
        Err(e) => return Err(internal_error(e)),
    };

    // Its turns, from the workspace's turns ref, which holds one copy of a
    // session's turns whatever branch it ran on.
    let turn_opts = agent_id
        .commit_options(
            IntentCategory::Rollback,
            format!("delete session {}'s turns", sid),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-delete".to_string(),
        ]);
    let turns_removed = crate::turns::delete(&repo, &sid, turn_opts).map_err(internal_error)?;

    let tombstoned = if q.no_tombstone {
        false
    } else {
        let t = serde_json::json!({
            "deleted_at": chrono::Utc::now().to_rfc3339(),
            "deleted_by": agent_id.0,
            "reason": q.reason,
            "namespace": ns.0,
        });
        let t_opts = agent_id
            .commit_options(
                IntentCategory::Custom("Observe".to_string()),
                format!("tombstone session {}", sid),
            )
            .with_tags(vec![
                format!("session:{}", sid),
                "kind:session-tombstone".to_string(),
            ]);
        repo.set_json(&q.ref_name, &session_tombstone_path(&sid), &t, t_opts)
            .map_err(internal_error)?;
        true
    };

    let from_registry = s.sessions.remove(&sid, s.store.as_ref());
    // Cached flat sizes reference a tree that no longer has this session.
    s.sessions.mark_all_dirty();

    Ok(Json(serde_json::json!({
        "status": "ok",
        "session_id": sid,
        "namespace": ns.0,
        "ref": q.ref_name,
        "nodes_removed": removed + turns_removed,
        "turns_removed": turns_removed,
        "commit_id": deleted,
        "tombstoned": tombstoned,
        "removed_from_registry": from_registry,
    })))
}

fn session_links_path(sid: &str) -> String {
    format!("/session_links/{}", sid)
}

/// `GET /api/namespaces` — every workspace, with its session count.
///
/// Closes a real gap: namespaces could only be listed indirectly via
/// `/api/projects`, and there was no `ctx workspace` command at all. This is
/// the direct enumeration agents and the CLI need to answer "which workspaces
/// exist and how much is in each".
async fn list_namespaces(s: HubState) -> impl IntoResponse {
    let mut out = Vec::new();
    match s.repo.list_namespaces() {
        Ok(names) => {
            for name in names {
                let ns = name.as_str().to_string();
                let count = s
                    .repo_for(&NamespaceId(ns.clone()))
                    .map(|r| session_ids_with_nodes(&r).len())
                    .unwrap_or(0);
                out.push(serde_json::json!({ "namespace": ns, "sessions": count }));
            }
        }
        Err(e) => return internal_error(e).into_response(),
    }
    // `default` is always a workspace even if list_namespaces omits it (it is
    // the root, not a fork), so a caller always sees it.
    if !out.iter().any(|n| n["namespace"] == Namespace::DEFAULT) {
        let count = session_ids_with_nodes(&s.repo).len();
        out.insert(
            0,
            serde_json::json!({ "namespace": Namespace::DEFAULT, "sessions": count }),
        );
    }
    Json(serde_json::json!({ "namespaces": out })).into_response()
}

/// Per-workspace token totals, summed from the process-global session registry.
#[derive(Default)]
struct WorkspaceTokens {
    session_count: u64,
    used: u64,
    saved: u64,
    llm_input: u64,
    llm_output: u64,
    llm_cache_read: u64,
    llm_cache_create: u64,
    /// Per-model token split, summed across the workspace's sessions. Lets the
    /// Hub Home price each model at its own rate instead of applying a single
    /// representative model's price to the whole workspace (which mis-prices
    /// mixed-model workspaces — an opus-heavy workspace whose most-common model
    /// is a cheap Codex, say).
    by_model: std::collections::BTreeMap<String, crate::memory_tools::ModelUsage>,
}

/// Sum token counters across the snapshots belonging to one workspace. `ids` is
/// the placement set (session ids with nodes in the workspace); with
/// `complement` the workspace is everything NOT in `ids` — how `default` is
/// computed, mirroring `list_sessions`. Pure so it can be unit-tested.
fn sum_workspace_tokens(
    snaps: &[SessionSnapshot],
    ids: &std::collections::HashSet<String>,
    complement: bool,
) -> WorkspaceTokens {
    let mut t = WorkspaceTokens::default();
    for snap in snaps {
        let here = ids.contains(&snap.session_id);
        if here == !complement {
            t.session_count += 1;
            t.used += snap.session_tokens_used;
            t.saved += snap.session_tokens_saved;
            t.llm_input += snap.llm_input_tokens;
            t.llm_output += snap.llm_output_tokens;
            t.llm_cache_read += snap.llm_cache_read_tokens;
            t.llm_cache_create += snap.llm_cache_create_tokens;
            for (model, u) in &snap.llm_by_model {
                let e = t.by_model.entry(model.clone()).or_default();
                e.input_tokens += u.input_tokens;
                e.output_tokens += u.output_tokens;
                e.cache_read_tokens += u.cache_read_tokens;
                e.cache_create_tokens += u.cache_create_tokens;
                e.call_count += u.call_count;
            }
        }
    }
    t
}

/// Read-time savings reconciliation. A session whose recall savings accrued on
/// another session id (usage batch-ingested from a transcript, recall done live
/// under a different session) has `cumulative_ratio == 0` yet real LLM spend.
/// Rather than hide its savings, we lend it the workspace-aggregate ratio as a
/// clearly-estimated fallback so the UI can render "≈75% saved". Only applied
/// when the session actually spent tokens and the aggregate shows real savings
/// (> 1×); a session with its own ratio, or no usage, is left untouched.
fn apply_fallback_ratio(snap: &mut SessionSnapshot, aggregate_ratio: f64) {
    if snap.cumulative_ratio <= 0.0 && snap.llm_call_count > 0 && aggregate_ratio > 1.0 {
        snap.fallback_ratio = Some(aggregate_ratio);
    }
}

/// The most-common `last_model` among a workspace's sessions — a representative
/// model the Hub Home uses for a rough cost estimate. Workspaces often mix
/// models, so the frontend labels the figure "≈". Same matching semantics as
/// [`sum_workspace_tokens`].
fn representative_model(
    snaps: &[SessionSnapshot],
    ids: &std::collections::HashSet<String>,
    complement: bool,
) -> Option<String> {
    let mut counts: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    for snap in snaps {
        if ids.contains(&snap.session_id) != !complement {
            continue;
        }
        if let Some(m) = snap.last_model.as_deref() {
            *counts.entry(m).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|&(_, c)| c)
        .map(|(m, _)| m.to_string())
}

/// `GET /api/namespaces/summary` — per-workspace rollup of the tenant's
/// workspaces for the Hub Home. One call returns token + graph aggregates for
/// every workspace so the home page needs no N+1 fan-out. Purely namespace-derived; project metadata
/// (display_name / remote) is joined client-side from `/api/projects`.
///
/// The rollup is memoized for a few seconds, per tenant
/// (`TenantState::namespaces_summary`). Each miss fans `repo.stats("main")` out
/// across every namespace, and `stats()` walks up to 10k commits per namespace —
/// ~1.9s on a large db. The rollup is a dashboard aggregate with no per-request
/// inputs, so a few seconds of staleness is fine; this collapses a burst of Home
/// page loads to one computation.
const NAMESPACES_SUMMARY_TTL: std::time::Duration = std::time::Duration::from_secs(15);

async fn namespaces_summary(s: HubState) -> impl IntoResponse {
    // Serve a fresh-enough cached rollup if we have one.
    if let Ok(guard) = s.data.namespaces_summary.lock()
        && let Some((computed_at, payload)) = guard.as_ref()
        && computed_at.elapsed() < NAMESPACES_SUMMARY_TTL
    {
        return Json(payload.clone()).into_response();
    }

    let mut names: Vec<String> = match s.repo.list_namespaces() {
        Ok(ns) => ns.iter().map(|n| n.as_str().to_string()).collect(),
        Err(e) => return internal_error(e).into_response(),
    };
    if !names.iter().any(|n| n == Namespace::DEFAULT) {
        names.insert(0, Namespace::DEFAULT.to_string());
    }

    let snaps = s.sessions.snapshot_all();
    // Sessions placed in a named namespace; `default` is the complement.
    let mut placed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ids_by_ns: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    for name in &names {
        if name == Namespace::DEFAULT {
            continue;
        }
        if let Ok(repo) = s.repo_for(&NamespaceId(name.clone())) {
            let ids = session_ids_with_nodes(&repo);
            placed.extend(ids.iter().cloned());
            ids_by_ns.insert(name.clone(), ids);
        }
    }

    let empty = std::collections::HashSet::new();
    // ASG epochs are one global table, so list them ONCE and count per-workspace
    // by id prefix below — not once per namespace, which made the rollup crawl.
    // Cross-workspace by design: this rollup reports every workspace's count,
    // so it must not use the namespace-scoped `list_epochs`.
    let all_epoch_namespaces: Vec<Option<String>> = s
        .repo
        .list_all_epochs()
        .map(|es| es.into_iter().map(|e| e.namespace).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for name in &names {
        let Ok(repo) = s.repo_for(&NamespaceId(name.clone())) else {
            continue;
        };
        let is_default = name == Namespace::DEFAULT;
        let ids: &std::collections::HashSet<String> = if is_default {
            &placed
        } else {
            ids_by_ns.get(name).unwrap_or(&empty)
        };
        let tokens = sum_workspace_tokens(&snaps, ids, is_default);
        let model = representative_model(&snaps, ids, is_default);
        // Same graph counts the per-ns `stats` handler returns
        // (commit_count / path_count / branch_count / epoch_count).
        let mut graph = repo.stats("main").unwrap_or(serde_json::Value::Null);
        // ASG's `stats().epoch_count` is the hub-wide total — the same number on
        // every card — because epochs live in one global table. Override it with
        // THIS workspace's own count, taken from each epoch's namespace.
        if let Some(obj) = graph.as_object_mut() {
            let count = all_epoch_namespaces
                .iter()
                .filter(|owner| owner.as_deref() == Some(name.as_str()))
                .count();
            obj.insert("epoch_count".to_string(), serde_json::json!(count));
        }
        out.push(serde_json::json!({
            "namespace": name,
            "session_count": tokens.session_count,
            "representative_model": model,
            "tokens": {
                "used": tokens.used,
                "saved": tokens.saved,
                "llm_input": tokens.llm_input,
                "llm_output": tokens.llm_output,
                "llm_cache_read": tokens.llm_cache_read,
                "llm_cache_create": tokens.llm_cache_create,
                // Per-model split so the Hub Home prices each model at its own
                // rate; `representative_model` above is kept for the label.
                "by_model": tokens.by_model,
            },
            "graph": graph,
        }));
    }
    let payload = serde_json::json!({ "workspaces": out });
    if let Ok(mut guard) = s.data.namespaces_summary.lock() {
        *guard = Some((std::time::Instant::now(), payload.clone()));
    }
    Json(payload).into_response()
}

#[derive(Deserialize)]
struct AddSessionLinkRequest {
    plan: String,
    task: String,
    #[serde(default = "default_ref")]
    ref_name: String,
    /// Optional note recorded as the link's evidence.
    #[serde(default)]
    note: Option<String>,
}

/// `POST /api/sessions/{sid}/links` — manually associate a session with a task.
///
/// Complements `derive_links`: the derivation catches work a commit message
/// named, this catches work it did not (a refactor with no `(plan t-NNN)`
/// trailer, a session that discussed a task without committing). The task is
/// validated against this workspace and the link is merged into the same
/// `/session_links/{sid}` sidecar, so both sources read the same way.
async fn add_session_link(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Json(req): Json<AddSessionLinkRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;

    // Normalise the task ref the same way the derivation does, so a manual
    // `t-4` and a derived `t-004` are the same link.
    let task = normalize_task_ref(&req.task).ok_or((
        StatusCode::BAD_REQUEST,
        format!("task must look like 't-NNN', got '{}'", req.task),
    ))?;
    let plan = req.plan.trim().to_ascii_lowercase();

    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let validated = task
        .strip_prefix("t-")
        .and_then(|d| d.parse::<u32>().ok())
        .map(|n| {
            store
                .get_task(&req.ref_name, &plan, &agentstategraph_tasks::TaskId::new(n))
                .is_ok()
        })
        .unwrap_or(false);

    // Merge into the existing sidecar, deduped on (plan, task).
    let path = session_links_path(&sid);
    let mut node = repo
        .get_json(&req.ref_name, &path)
        .unwrap_or_else(|_| serde_json::json!({ "links": [] }));
    let links = node
        .get_mut("links")
        .and_then(|l| l.as_array_mut())
        .ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "corrupt links node".to_string(),
        ))?;

    let already = links.iter().any(|l| l["plan"] == plan && l["task"] == task);
    if !already {
        links.push(serde_json::json!({
            "plan": plan,
            "task": task,
            "evidence": req.note.clone().unwrap_or_else(|| "manually linked".to_string()),
            "turn_index": serde_json::Value::Null,
            "validated": validated,
            "manual": true,
        }));
    }
    node["generated_at"] = serde_json::json!(chrono::Utc::now().to_rfc3339());

    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Link".to_string()),
            format!("link session {} to {}/{}", sid, plan, task),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-links".to_string(),
        ]);
    set_json_if_changed(&repo, &req.ref_name, &path, &node, opts).map_err(internal_error)?;

    Ok(Json(serde_json::json!({
        "status": "ok",
        "session_id": sid,
        "plan": plan,
        "task": task,
        "validated": validated,
        "already_linked": already,
    })))
}

/// Public wrapper so the MCP tools share one task-ref normaliser with the
/// HTTP handlers rather than drifting a second copy.
pub fn normalize_task_ref_pub(raw: &str) -> Option<String> {
    normalize_task_ref(raw)
}

/// `t-4` / `T-004` / `t-004` → canonical `t-NNN`, or None if not a task ref.
fn normalize_task_ref(raw: &str) -> Option<String> {
    let num = raw
        .trim()
        .strip_prefix("t-")
        .or_else(|| raw.trim().strip_prefix("T-"))?;
    let n: u32 = num.parse().ok()?;
    Some(format!("t-{n:03}"))
}

/// `POST /api/sessions/{sid}/derive_links` — find the plan tasks this session
/// worked on and persist them at `/session_links/{sid}`.
///
/// Replaces the client-side regex (recomputed per render, persisted nowhere,
/// validated against nothing) with a whole-session server pass: it reads every
/// turn once, extracts commit task-refs, validates each against the plan/task
/// actually existing in this namespace, and writes a sidecar the whole system
/// can read. Re-runnable and idempotent — a re-derive overwrites the node.
async fn derive_session_links(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<SessionTurnQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;

    // The session's turns: { tNNNN: {tool_calls_raw…} }.
    let turns = crate::turns::read(&repo, &sid).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            format!("no turns for session {}", sid),
        )
    })?;

    // Flatten to (turn_index, command) candidates. A turn's index is parsed
    // from its `tNNNN` key so a link points back at the right turn.
    let mut commands: Vec<(usize, String)> = Vec::new();
    if let Some(map) = turns.as_object() {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for k in keys {
            let idx = k
                .trim_start_matches('t')
                .parse::<usize>()
                .unwrap_or(usize::MAX);
            if let Some(raw) = map[k].get("tool_calls_raw").and_then(|v| v.as_array()) {
                for call in raw {
                    if let Some(cmd) = call
                        .get("input")
                        .and_then(|i| i.get("command"))
                        .and_then(|c| c.as_str())
                    {
                        commands.push((idx, cmd.to_string()));
                    }
                }
            }
        }
    }
    let candidates: Vec<session_links::Candidate> = commands
        .iter()
        .map(|(i, c)| session_links::Candidate {
            turn_index: *i,
            command: c,
        })
        .collect();

    // Validation closure: a plan/task exists iff the task store resolves it in
    // this namespace. Built once and reused across every candidate.
    let store = plan_tools::make_store(repo.clone(), &agent_id.caller());
    let ref_name = q.ref_name.clone();
    let links = session_links::derive(&candidates, |plan, task| {
        // `task` is normalized `t-NNN`; the store keys on the numeric id.
        let Some(n) = task.strip_prefix("t-").and_then(|d| d.parse::<u32>().ok()) else {
            return false;
        };
        store
            .get_task(&ref_name, plan, &agentstategraph_tasks::TaskId::new(n))
            .is_ok()
    });

    let validated = links.iter().filter(|l| l.validated).count();
    let node = serde_json::json!({
        "links": links,
        "generated_at": chrono::Utc::now().to_rfc3339(),
    });

    // Nothing found is a valid, writeable result: it records that the session
    // was scanned and had no task refs, so a reader need not re-derive.
    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("session links {}", sid),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-links".to_string(),
        ]);
    set_json_if_changed(&repo, &q.ref_name, &session_links_path(&sid), &node, opts)
        .map_err(internal_error)?;

    Ok(Json(serde_json::json!({
        "status": "ok",
        "session_id": sid,
        "namespace": ns.0,
        "links": links.len(),
        "validated": validated,
    })))
}

/// Outcome of a guarded subtree move.
#[derive(Debug)]
struct MoveOutcome {
    src_leaves: usize,
    dst_leaves: usize,
    wrote_target: bool,
    deleted_source: bool,
}

/// Move a subtree from `src` to `dst` with a **write → verify → delete** guard.
///
/// This is the single choke point for every cross-namespace move (plans,
/// sessions, arbitrary paths). It exists because the old handlers deleted the
/// source *unconditionally* after a conditional write: if the source read came
/// back empty/corrupt (e.g. partial-tree corruption after many sequential
/// deletes on a branch) or the write was skipped, the source was still deleted
/// — silent data loss. Here the source delete is **gated on a fresh leaf count
/// of the target**, so a move that didn't actually transfer the data can never
/// destroy the source. Worst case is a harmless duplicate, never a loss.
///
/// `skip_write` lets a caller keep its own idempotency decision (target already
/// holds an equal/newer copy); the verify then only requires the target to hold
/// *some* content at `path` rather than a full leaf-count match.
#[allow(clippy::too_many_arguments)]
fn move_subtree_verified(
    src: &agentstategraph::Repository,
    dst: &agentstategraph::Repository,
    from_ref: &str,
    to_ref: &str,
    path: &str,
    caller: &CallContext,
    kind: &str,
    delete_source: bool,
    skip_write: bool,
) -> Result<MoveOutcome, (StatusCode, String)> {
    // 1. Read the source subtree and count its leaves. An empty/missing source
    //    is a hard stop: never delete on the strength of a zero-leaf read.
    let subtree = src
        .get_tree(from_ref, path)
        .map_err(|_| (StatusCode::NOT_FOUND, format!("nothing to move at {path}")))?;
    // A missing path lists as an error, not an empty vec — treat "no path" as
    // zero leaves rather than a hard failure, so the verify logic below governs.
    let src_leaves = src
        .list_paths(from_ref, path, None)
        .map(|v| v.len())
        .unwrap_or(0);
    if src_leaves == 0 {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "source subtree at {path} is empty — refusing to move (possible corruption); source left intact"
            ),
        ));
    }

    // 2. Write to the target unless the caller already decided it's current.
    let wrote_target = if skip_write {
        false
    } else {
        let opts = caller
            .commit_options(
                IntentCategory::Custom("Migrate".to_string()),
                format!("move {path} to {to_ref}"),
            )
            .with_tags(vec![format!("path:{path}"), format!("kind:{kind}")]);
        dst.set_json(to_ref, path, &subtree, opts)
            .map_err(internal_error)?;
        true
    };

    // 3. VERIFY the target actually holds the data before touching the source.
    //    A missing path on the target lists as an error → treat as zero leaves,
    //    which correctly fails the verification (rather than masking it).
    let dst_leaves = dst
        .list_paths(to_ref, path, None)
        .map(|v| v.len())
        .unwrap_or(0);
    let ok = if wrote_target {
        dst_leaves >= src_leaves
    } else {
        dst_leaves > 0
    };
    if !ok {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "move verification failed at {path}: target has {dst_leaves} leaf(s), source has {src_leaves}; source NOT deleted"
            ),
        ));
    }

    // 4. Only now is it safe to remove the source.
    let deleted_source = if delete_source {
        let del_opts = caller
            .commit_options(
                IntentCategory::Rollback,
                format!("remove {path} after move"),
            )
            .with_tags(vec![format!("path:{path}"), format!("kind:{kind}-cleanup")]);
        src.delete(from_ref, path, del_opts)
            .map_err(internal_error)?;
        true
    } else {
        false
    };

    Ok(MoveOutcome {
        src_leaves,
        dst_leaves,
        wrote_target,
        deleted_source,
    })
}

#[derive(Deserialize)]
struct MoveSubtreeRequest {
    /// Source namespace. Defaults to the request's `X-CTXone-Namespace`.
    #[serde(default)]
    from_namespace: Option<String>,
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    to_namespace: String,
    #[serde(default)]
    to_ref: Option<String>,
    /// Subtree to relocate, e.g. `/memory/<...>`, `/sessions/<id>`, `/plans/<slug>`.
    path: String,
    /// Move (default) vs copy: when false, the source is left in place.
    #[serde(default = "default_true")]
    delete_source: bool,
    /// Report counts without mutating anything.
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
struct MoveSessionRequest {
    to_namespace: String,
    #[serde(default = "default_ref")]
    ref_name: String,
}

#[derive(Deserialize)]
struct MovePlanRequest {
    to_namespace: String,
    /// Source ref to read the plan from. `rename = "ref"` so callers send the
    /// short `ref` key (matching every other endpoint).
    #[serde(default = "default_ref", rename = "ref")]
    ref_name: String,
    /// Destination ref in the target namespace. Defaults to the source ref; the
    /// plan migration passes "main" so plans land on each target workspace's
    /// trunk regardless of which feature branch they came from in `default`.
    #[serde(default)]
    to_ref: Option<String>,
}

/// `POST /api/plans/{name}/relocate` — move a plan to another workspace.
///
/// Plans collapsed into `default` for the same reason sessions did — created
/// before per-workspace routing — so this is the plan analogue of
/// `move_session`. Not named `/move`: `/api/plans/{name}/move` already exists
/// for reordering a task within a plan.
///
/// A plan is two subtrees, and both must travel together or the plan arrives
/// broken: `/plans/{name}` (the `_meta` + tasks the substrate owns) and
/// `/plan_links/{name}` (the cross-plan "satisfies" sidecars CTXone keeps
/// alongside). The original of each is deleted, so this is a move, not a copy.
///
/// Idempotent by the plan's `created_at`: a target that already holds an
/// equal-or-newer copy is left untouched, so a re-run cannot clobber a plan
/// that moved on in its new home.
async fn relocate_plan(
    s: HubState,
    ns: NamespaceId,
    Path(name): Path<String>,
    agent_id: AgentId,
    Json(req): Json<MovePlanRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if req.to_namespace == ns.0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "to_namespace is the current namespace; nothing to move".to_string(),
        ));
    }
    let src = s.repo_for(&ns)?;
    let dst = s.repo_for(&NamespaceId(req.to_namespace.clone()))?;
    let plan_root = format!("{}/{}", plan_tools::PLANS_PREFIX, name);

    // Destination ref — the source ref unless the caller consolidates onto a
    // different trunk (the migration passes "main").
    let dst_ref = req.to_ref.clone().unwrap_or_else(|| req.ref_name.clone());

    // Idempotency: if the target already holds a plan by this name, don't
    // overwrite it — but still verify + clean up the source (skip_write=true).
    let dst_has = dst.get_tree(&dst_ref, &plan_root).is_ok();

    // Guarded move: the source is deleted ONLY after the target is confirmed to
    // hold the plan's leaves. This is the fix for the silent-loss class where a
    // corrupt/empty read (or a skipped write) still triggered the source delete.
    let outcome = move_subtree_verified(
        &src,
        &dst,
        &req.ref_name,
        &dst_ref,
        &plan_root,
        &agent_id.caller(),
        "plan-move",
        true,
        dst_has,
    )?;

    // Cross-plan link sidecars, if any — same guard, best-effort (absence is
    // normal, and a link hiccup must not fail a move whose plan already landed).
    let links_root = format!("/plan_links/{}", name);
    if src.get_tree(&req.ref_name, &links_root).is_ok() {
        let _ = move_subtree_verified(
            &src,
            &dst,
            &req.ref_name,
            &dst_ref,
            &links_root,
            &agent_id.caller(),
            "plan-move",
            true,
            false,
        );
    }

    Ok(Json(serde_json::json!({
        "status": "ok",
        "plan": name,
        "from": ns.0,
        "to": req.to_namespace,
        "wrote_target": outcome.wrote_target,
        "target_already_had_it": dst_has,
        "src_leaves": outcome.src_leaves,
        "dst_leaves": outcome.dst_leaves,
        "deleted_source": outcome.deleted_source,
    })))
}

/// `POST /api/sessions/{sid}/move` — relocate a session to another workspace.
///
/// The migration for sessions that were all imported into `default` before
/// per-transcript routing existed. Reads the `/sessions/{sid}` subtree from
/// the request namespace, writes it whole into `to_namespace`, then deletes
/// the original — the delete is the point, since re-ingesting alone would
/// leave the stale copy behind and produce duplicates.
///
/// Idempotent by `updated_at`: if the target already holds a copy that is
/// equal or newer, the source is removed but the target is left untouched, so
/// a re-run cannot clobber a target that has moved on.
async fn move_session(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Json(req): Json<MoveSessionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if req.to_namespace == ns.0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "to_namespace is the current namespace; nothing to move".to_string(),
        ));
    }
    let src = s.repo_for(&ns)?;
    let dst = s.repo_for(&NamespaceId(req.to_namespace.clone()))?;
    let root = format!("/sessions/{}", sid);

    // The envelope to move, and the turns beside it on the turns ref. A
    // session with neither here is a 404 — moving nothing is a caller error
    // worth surfacing, not a silent success.
    let subtree = src.get_tree(&req.ref_name, &root).ok();
    let has_turns = !crate::turns::keys(&src, &sid).is_empty();
    if subtree.is_none() && !has_turns {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no session {} in {}", sid, ns.0),
        ));
    }
    let subtree = subtree.unwrap_or(serde_json::Value::Null);

    // Skip the write when the target already has an equal-or-newer copy, so a
    // re-run does not overwrite a session that was updated in its new home.
    let src_updated = subtree
        .get("meta")
        .and_then(|m| m.get("updated_at"))
        .and_then(|v| v.as_str());
    let dst_existing = dst.get_tree(&req.ref_name, &root).ok();
    let dst_updated = dst_existing
        .as_ref()
        .and_then(|t| t.get("meta"))
        .and_then(|m| m.get("updated_at"))
        .and_then(|v| v.as_str());
    let target_is_current = match (src_updated, dst_updated) {
        (Some(src_ts), Some(dst_ts)) => dst_ts >= src_ts,
        // Target has a copy but neither carries a timestamp: treat as current
        // rather than risk clobbering.
        (_, _) if dst_existing.is_some() => true,
        _ => false,
    };

    // Guarded move: the source is deleted only after the target is verified to
    // hold the session's leaves; the write is skipped when the target copy is
    // already current (idempotent re-run).
    let outcome = if subtree.is_null() {
        MoveOutcome {
            src_leaves: 0,
            dst_leaves: 0,
            wrote_target: false,
            deleted_source: false,
        }
    } else {
        move_subtree_verified(
            &src,
            &dst,
            &req.ref_name,
            &req.ref_name,
            &root,
            &agent_id.caller(),
            "session-move",
            true,
            target_is_current,
        )?
    };
    // The turns go with it, relinked rather than copied, under the same
    // rule: a target that's current keeps its own.
    let turns = crate::turns::move_session(&src, &dst, &sid, target_is_current, &agent_id.caller())
        .map_err(internal_error)?;

    s.sessions.mark_all_dirty();

    Ok(Json(serde_json::json!({
        "status": "ok",
        "session_id": sid,
        "from": ns.0,
        "to": req.to_namespace,
        "wrote_target": outcome.wrote_target,
        "target_was_current": target_is_current,
        "src_leaves": outcome.src_leaves,
        "dst_leaves": outcome.dst_leaves,
        "deleted_source": outcome.deleted_source,
        "turns_moved": turns.found,
    })))
}

/// `POST /api/move` — relocate an arbitrary subtree of graph paths to another
/// namespace (and/or ref) with the write→verify→delete guard.
///
/// The general primitive behind `ctx move`. `plan relocate` and session-move
/// are typed wrappers over the same guarded core (`move_subtree_verified`), so
/// every cross-namespace move shares the same no-data-loss guarantee.
async fn move_subtree(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<MoveSubtreeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let from_ns = req.from_namespace.clone().unwrap_or_else(|| ns.0.clone());
    let to_ref = req.to_ref.clone().unwrap_or_else(|| req.ref_name.clone());

    // Refuse whole-branch moves: that is `merge` territory, and set_json at "/"
    // would overwrite the target root.
    let path = req.path.trim_end_matches('/');
    if path.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "path must name a subtree, not the whole branch (\"/\")".to_string(),
        ));
    }
    if from_ns == req.to_namespace && req.ref_name == to_ref {
        return Err((
            StatusCode::BAD_REQUEST,
            "source and target are identical; nothing to move".to_string(),
        ));
    }

    let src = s.repo_for(&NamespaceId(from_ns.clone()))?;
    let dst = s.repo_for(&NamespaceId(req.to_namespace.clone()))?;

    if req.dry_run {
        let src_leaves = src
            .list_paths(&req.ref_name, path, None)
            .map_err(internal_error)?
            .len();
        let dst_has = dst.get_tree(&to_ref, path).is_ok();
        return Ok(Json(serde_json::json!({
            "status": "dry_run",
            "from": from_ns,
            "to": req.to_namespace,
            "path": path,
            "src_leaves": src_leaves,
            "target_has_path": dst_has,
            "would_delete_source": req.delete_source && src_leaves > 0,
        })));
    }

    let outcome = move_subtree_verified(
        &src,
        &dst,
        &req.ref_name,
        &to_ref,
        path,
        &agent_id.caller(),
        "subtree-move",
        req.delete_source,
        false,
    )?;
    s.sessions.mark_all_dirty();

    Ok(Json(serde_json::json!({
        "status": "ok",
        "from": from_ns,
        "to": req.to_namespace,
        "path": path,
        "wrote_target": outcome.wrote_target,
        "deleted_source": outcome.deleted_source,
        "src_leaves": outcome.src_leaves,
        "dst_leaves": outcome.dst_leaves,
    })))
}

/// `GET /api/session_tombstones` — session ids that must not be re-imported.
///
/// Read once per run by `ctx ingest-session`; returning the whole list beats
/// probing per session, since a machine-wide sync considers hundreds.
async fn list_session_tombstones(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<SessionTurnQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    // Absent prefix = nothing deleted yet, which is not an error.
    let paths = repo
        .list_paths(&q.ref_name, "/session_tombstones", None)
        .unwrap_or_default();
    let ids: Vec<String> = paths
        .iter()
        .filter_map(|p| p.strip_prefix("/session_tombstones/"))
        // list_paths returns leaves, so a tombstone's fields appear as
        // `/session_tombstones/<sid>/deleted_at`; keep the id segment only.
        .filter_map(|rest| rest.split('/').next())
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(Json(serde_json::json!({ "sessions": ids })))
}

/// Read a session's meta (source / started_at / updated_at) from the graph,
/// best-effort. Any missing piece is `None`. Populates the matching
/// `SessionSnapshot` fields so the Lens can filter by agent and sort by date.
struct SessionMeta {
    source: Option<String>,
    started_at: Option<String>,
    updated_at: Option<String>,
    models_used: Vec<String>,
}

fn read_session_meta(repo: &Repository, ref_name: &str, sid: &str) -> SessionMeta {
    session_meta_from(
        repo.get_json(ref_name, &session_meta_path(sid))
            .ok()
            .as_ref(),
    )
}

/// A session's meta from the value at `/sessions/{id}/meta`, if any.
fn session_meta_from(v: Option<&serde_json::Value>) -> SessionMeta {
    let Some(v) = v else {
        return SessionMeta {
            source: None,
            started_at: None,
            updated_at: None,
            models_used: Vec::new(),
        };
    };
    let str_field = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    };
    let models_used = v
        .get("models_used")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    SessionMeta {
        source: str_field("source"),
        started_at: str_field("started_at"),
        updated_at: str_field("updated_at"),
        models_used,
    }
}

/// `PUT /api/sessions/{sid}/provenance` — where a session ran.
///
/// Body is `{cwds?, branches?, namespace?, project_id?, source_file?,
/// archived?}` where `branches` is every branch the session touched, with
/// per-branch turn counts. Deliberately a separate node from `meta`: `meta`
/// has a fixed shape the Lens filters consume and a different writer.
///
/// Stored verbatim, like `meta`, so a newer CLI can add fields without
/// needing the hub rebuilt in lockstep.
async fn put_session_provenance(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<SessionTurnQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !body.is_object() {
        return Err((
            StatusCode::BAD_REQUEST,
            "provenance body must be a JSON object {cwds?, branches?, …}".to_string(),
        ));
    }
    let repo = s.repo_for(&ns)?;
    let path = session_provenance_path(&sid);
    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("session provenance {}", sid),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-provenance".to_string(),
        ]);
    let commit_id =
        set_json_if_changed(&repo, &q.ref_name, &path, &body, opts).map_err(internal_error)?;
    // Session writes change the graph, so cached flat sizes are stale. The
    // other write paths have always done this; these four did not, which left
    // token-savings figures computed against a tree that no longer existed.
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": q.ref_name,
        "path": path,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

/// `PUT /api/sessions/{sid}/meta` — set a session's meta object. Body is
/// `{source?, started_at?, updated_at?}`. Idempotent; written into the
/// request namespace at `/sessions/{sid}/meta`. Written by `ctx
/// ingest-session` alongside the title.
async fn put_session_meta(
    s: HubState,
    ns: NamespaceId,
    Path(sid): Path<String>,
    agent_id: AgentId,
    Query(q): Query<SessionTurnQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !body.is_object() {
        return Err((
            StatusCode::BAD_REQUEST,
            "meta body must be a JSON object {source?, started_at?, updated_at?}".to_string(),
        ));
    }
    let repo = s.repo_for(&ns)?;
    let path = session_meta_path(&sid);
    let opts = agent_id
        .commit_options(
            IntentCategory::Custom("Observe".to_string()),
            format!("session meta {}", sid),
        )
        .with_tags(vec![
            format!("session:{}", sid),
            "kind:session-meta".to_string(),
        ]);
    let commit_id =
        set_json_if_changed(&repo, &q.ref_name, &path, &body, opts).map_err(internal_error)?;
    // Session writes change the graph, so cached flat sizes are stale. The
    // other write paths have always done this; these four did not, which left
    // token-savings figures computed against a tree that no longer existed.
    s.sessions.mark_all_dirty();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "ref": q.ref_name,
        "path": path,
        "commit_id": format!("{}", commit_id.short()),
    })))
}

// -- Session sync (t-019) ----------------------------------------------

/// Per-chunk wall-clock cap: the sweep runs one bounded ingest subprocess PER
/// SOURCE, so a large history for one agent can't time out the whole sweep.
/// Env-tunable via `CTXONE_SESSION_SYNC_TIMEOUT_SECS` (default 300).
fn session_sync_timeout() -> std::time::Duration {
    let secs = std::env::var("CTXONE_SESSION_SYNC_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(300);
    std::time::Duration::from_secs(secs)
}

/// The agent sources the sweep chunks over, one bounded subprocess each. Kept
/// in step with the CLI's `all_sources()`; an absent source ingests as a clean
/// no-op, so listing one that isn't installed is harmless.
const SYNC_SOURCES: &[&str] = &["claude", "codex", "cursor", "gemini"];

/// `POST /api/sessions/sync` — re-pull ALL local Claude Code transcripts into
/// this hub so the Sessions view reflects the latest turns, titles, and token
/// metrics.
///
/// **Local-only.** This spawns the co-located `ctx` CLI
/// (`ctx ingest-session --all --full-turn --server <self> --namespace <ns>`),
/// which reads `~/.claude/projects/*` on the *hub's* machine and POSTs the
/// parsed turns back into this hub. It is only meaningful when the transcripts
/// live on the same box as the hub; there is no remote-transcript path. When
/// `~/.claude/projects` is empty the CLI no-ops cleanly and this returns zeros.
///
/// The CLI's final stdout line is a JSON object
/// `{"sessions":N,"turns":M,"tokens":T}` which we parse and echo back along
/// with `elapsed_ms`. Timeout → 504; missing `ctx` binary → 400 (set
/// `--ctx-binary`); non-zero CLI exit → 500 with the stderr tail.
/// Run one whole-machine, all-sources session ingest by spawning the co-located
/// `ctx` CLI, and return `(sessions, turns, tokens, elapsed_ms)`.
///
/// Shared by the on-demand `POST /api/sessions/sync` endpoint and the hub's
/// background session-sweep interval (see `main.rs`), so both drive capture the
/// exact same way — the hub *pulls* transcripts on a schedule instead of each
/// agent tool *pushing* them via a per-tool Stop hook (no per-tool config, no
/// hook-trust gates, resilient to harness changes). Ingest is incremental
/// (fingerprint-skip), so repeated sweeps only touch new/changed sessions.
/// Run one bounded ingest for a SINGLE source (`claude`, `codex`, …), the
/// per-chunk unit of [`run_session_sync`]. Returns `(sessions, turns, tokens)`.
async fn run_ingest_for_source(
    ctx_bin: &str,
    base_url: &str,
    source: &str,
    token: Option<&str>,
) -> Result<(u64, u64, u64), (StatusCode, String)> {
    let mut cmd = tokio::process::Command::new(ctx_bin);
    if let Some(t) = token {
        cmd.env("CTX_TOKEN", t);
    }
    cmd.arg("ingest-session")
        .arg("--all")
        .arg("--full-turn")
        // One source per chunk (see SYNC_SOURCES) so a large history for one
        // agent can't time out the whole sweep.
        .arg("--source")
        .arg(source)
        .arg("--server")
        .arg(base_url)
        // NOT this request's namespace. `--all` walks every project on the
        // machine, so pinning one namespace for the whole run is what
        // collapsed transcripts from N repos into a single workspace. The CLI
        // now routes each transcript by its own recorded `cwd`.
        //
        // `default` is still passed explicitly, for two reasons: it stops the
        // CLI re-detecting a project from the *hub daemon's* cwd (which has
        // nothing to do with the transcripts being imported), and it pins
        // where unroutable sessions land — otherwise they would drift into
        // whichever workspace the user happened to be viewing when they hit
        // sync.
        .arg("--namespace")
        .arg("default")
        // Pin the ref to `main`. Session titles/turns are read from `main`
        // (see `read_session_title` / `default_ref`), and an EXPLICIT --branch
        // also suppresses the CLI's git-branch mirroring — which would
        // otherwise divert these writes onto the hub's current git branch when
        // a namespace is set, leaving the Sessions view with null names.
        .arg("--branch")
        .arg("main")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    // The ingest subprocess resolves its own extraction provider + key (env,
    // `~/.ctxone/keys/<provider>`, or `~/.ctxone/extraction.toml`) and inherits
    // the hub's env, so the sweep runs memory extraction when configured and
    // otherwise just captures turns + tokens. No key handling needed here.
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "ctx binary not found ('{ctx_bin}'); set --ctx-binary. Session sync runs \
                     the local CLI and requires a co-located hub."
                ),
            ));
        }
        Err(e) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to spawn ctx: {e}"),
            ));
        }
    };

    let timeout = session_sync_timeout();
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("ctx ingest-session ({source}) failed: {e}"),
            ));
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                format!(
                    "session sync for source '{source}' timed out after {}s",
                    timeout.as_secs()
                ),
            ));
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.lines().rev().take(5).collect::<Vec<_>>().join(" | ");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "ctx ingest-session exited {}: {}",
                output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                tail
            ),
        ));
    }

    // The CLI prints a machine-readable JSON object as its final stdout line
    // under --all. Scan from the bottom for the first line that parses as an
    // object carrying `sessions` (prose lines above won't match).
    let summary = stdout.lines().rev().find_map(|line| {
        serde_json::from_str::<serde_json::Value>(line.trim())
            .ok()
            .filter(|v| v.get("sessions").is_some())
    });

    let (sessions, turns, tokens) = match summary {
        Some(v) => (
            v.get("sessions").and_then(|x| x.as_u64()).unwrap_or(0),
            v.get("turns").and_then(|x| x.as_u64()).unwrap_or(0),
            v.get("tokens").and_then(|x| x.as_u64()).unwrap_or(0),
        ),
        None => (0, 0, 0),
    };

    Ok((sessions, turns, tokens))
}

/// Whole-machine session sweep, CHUNKED per source. Runs one bounded
/// `ctx ingest-session` per [`SYNC_SOURCES`] entry and sums the results, so a
/// large history for one agent can't time out the entire sweep. A missing `ctx`
/// binary is fatal (surfaced once); any other per-source failure (a timeout, an
/// unavailable source) is logged and skipped so the rest still runs. Returns
/// `(sessions, turns, tokens, elapsed_ms)`.
///
/// `token` is handed to each `ctx` as `CTX_TOKEN`, so the import gets through
/// the hub's auth when loopback isn't exempt.
pub async fn run_session_sync(
    ctx_bin: &str,
    base_url: &str,
    token: Option<&str>,
) -> Result<(u64, u64, u64, u64), (StatusCode, String)> {
    let start = std::time::Instant::now();
    let (mut sessions, mut turns, mut tokens) = (0u64, 0u64, 0u64);
    let mut fatal: Option<(StatusCode, String)> = None;
    let mut any_ok = false;

    for source in SYNC_SOURCES {
        match run_ingest_for_source(ctx_bin, base_url, source, token).await {
            Ok((s, t, k)) => {
                sessions += s;
                turns += t;
                tokens += k;
                any_ok = true;
            }
            // A missing ctx binary fails identically for every source — stop and
            // surface it once rather than repeating the same error four times.
            Err((code, msg)) if code == StatusCode::BAD_REQUEST => {
                fatal = Some((code, msg));
                break;
            }
            Err((code, msg)) => {
                warn!(source = %source, %code, error = %msg, "session sweep: source chunk failed (continuing)");
            }
        }
    }

    if !any_ok && let Some(err) = fatal {
        return Err(err);
    }
    Ok((sessions, turns, tokens, start.elapsed().as_millis() as u64))
}

async fn sync_sessions(
    s: HubState,
    // Deliberately not used to target the import: sync is machine-wide and
    // each transcript routes to its own workspace. Kept so the extractor still
    // validates the header and the handler signature documents the choice.
    _ns: NamespaceId,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let ctx_bin = s
        .hub
        .ctx_binary
        .clone()
        .unwrap_or_else(|| "ctx".to_string());
    // Fall back to the conventional default port if the binary wasn't built
    // with a self URL (library/test callers). The Hub binary always sets this.
    let base_url = s
        .hub
        .self_base_url
        .clone()
        .unwrap_or_else(|| "http://127.0.0.1:3001".to_string());

    let child_token = s.hub.ctx_auth.for_children();
    let (sessions, turns, tokens, elapsed_ms) =
        run_session_sync(&ctx_bin, &base_url, child_token.as_deref()).await?;
    info!(
        sessions,
        turns,
        tokens,
        elapsed_ms,
        // The namespace the request arrived on, for correlation only — the
        // import itself routes per transcript and may write many workspaces.
        requested_namespace = %_ns.0,
        "session sync complete"
    );

    Ok(Json(serde_json::json!({
        "status": "ok",
        "sessions": sessions,
        "turns": turns,
        "tokens": tokens,
        "elapsed_ms": elapsed_ms,
    })))
}

// -- Graphical session import (Lens) ------------------------------------
//
// These endpoints back the Lens import panel. They shell the co-located `ctx`
// binary — the same trust model as `sync_sessions` — because discovery is a
// filesystem walk the CLI already implements (`ctx session list`), and reusing
// it keeps one source of truth for what "importable" means. The hub never
// parses transcripts itself.

/// Run `ctx <args>` to completion with the sweep timeout, returning stdout.
/// Centralises the spawn / not-found / timeout / non-zero-exit handling shared
/// by discover/import/ignore so each handler is just its argument list.
async fn run_ctx(
    ctx_bin: &str,
    args: &[String],
    token: Option<&str>,
) -> Result<String, (StatusCode, String)> {
    let mut cmd = tokio::process::Command::new(ctx_bin);
    if let Some(t) = token {
        cmd.env("CTX_TOKEN", t);
    }
    cmd.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "ctx binary not found ('{ctx_bin}'); set --ctx-binary. Session import runs \
                     the local CLI and requires a co-located hub."
                ),
            ));
        }
        Err(e) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to spawn ctx: {e}"),
            ));
        }
    };
    let timeout = session_sync_timeout();
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("ctx failed: {e}"),
            ));
        }
        Err(_) => {
            return Err((
                StatusCode::GATEWAY_TIMEOUT,
                format!("ctx timed out after {}s", timeout.as_secs()),
            ));
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.lines().rev().take(5).collect::<Vec<_>>().join(" | ");
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "ctx exited {}: {}",
                output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                tail
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn ctx_bin_and_base(s: &HubState) -> (String, String) {
    let ctx_bin = s
        .hub
        .ctx_binary
        .clone()
        .unwrap_or_else(|| "ctx".to_string());
    let base_url = s
        .hub
        .self_base_url
        .clone()
        .unwrap_or_else(|| "http://127.0.0.1:3001".to_string());
    (ctx_bin, base_url)
}

/// `GET /api/sessions/discoverable` — every importable transcript on this
/// machine, with its already-imported / privacy-skip status. Shells
/// `ctx session list --json`; the CLI is the single source of truth for
/// discovery, so the Lens panel and the terminal agree on what exists.
async fn discoverable_sessions(
    s: HubState,
    _ns: NamespaceId,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (ctx_bin, base_url) = ctx_bin_and_base(&s);
    let args = vec![
        "session".into(),
        "list".into(),
        "--json".into(),
        "--server".into(),
        base_url,
    ];
    let stdout = run_ctx(&ctx_bin, &args, s.hub.ctx_auth.for_children().as_deref()).await?;
    // The list is the last JSON array line (a "no sessions" run prints prose).
    let items: serde_json::Value = stdout
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
        .filter(|v| v.is_array())
        .unwrap_or_else(|| serde_json::json!([]));
    Ok(Json(items))
}

#[derive(serde::Deserialize)]
struct SessionIdsBody {
    /// Namespaced session ids (as returned by `discoverable`).
    ids: Vec<String>,
    /// Import even ids on the privacy skip-list. Ignored by ignore/unignore.
    #[serde(default)]
    include_ignored: bool,
    /// Assign every imported session to this existing workspace, overriding cwd
    /// routing. The Lens calls import once per distinct target group. Ignored by
    /// ignore/unignore.
    #[serde(default)]
    to: Option<String>,
}

/// `POST /api/sessions/import` — import a chosen set of sessions by id. Shells
/// `ctx session import <ids…>`, which routes each to the workspace of the repo
/// it ran in. Per-session workspace reassignment is the caller's job (the Lens
/// follows up with `POST /api/sessions/{id}/move`), keeping this endpoint a thin
/// pass-through to the engine.
async fn import_sessions(
    s: HubState,
    _ns: NamespaceId,
    Json(body): Json<SessionIdsBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if body.ids.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "no session ids given".to_string()));
    }
    let (ctx_bin, base_url) = ctx_bin_and_base(&s);
    let mut args: Vec<String> = vec!["session".into(), "import".into()];
    args.extend(body.ids.iter().cloned());
    if body.include_ignored {
        args.push("--include-ignored".into());
    }
    if let Some(ns) = body.to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--to".into());
        args.push(ns.to_string());
    }
    args.push("--quiet".into()); // suppress the extraction notice prose
    // Same ref pinning as the sweep: read/write session nodes on `main`, and an
    // explicit --branch suppresses git-branch mirroring of these writes.
    args.push("--server".into());
    args.push(base_url);
    args.push("--branch".into());
    args.push("main".into());
    let stdout = run_ctx(&ctx_bin, &args, s.hub.ctx_auth.for_children().as_deref()).await?;
    // `session import` fans out with --all semantics, so its final stdout line is
    // the machine-readable `{sessions,turns,tokens}` object.
    let summary = stdout
        .lines()
        .rev()
        .find_map(|l| {
            serde_json::from_str::<serde_json::Value>(l.trim())
                .ok()
                .filter(|v| v.get("sessions").is_some())
        })
        .unwrap_or_else(|| serde_json::json!({ "sessions": 0, "turns": 0, "tokens": 0 }));
    Ok(Json(serde_json::json!({
        "status": "ok",
        "requested": body.ids.len(),
        "sessions": summary.get("sessions").and_then(|v| v.as_u64()).unwrap_or(0),
        "turns": summary.get("turns").and_then(|v| v.as_u64()).unwrap_or(0),
        "tokens": summary.get("tokens").and_then(|v| v.as_u64()).unwrap_or(0),
    })))
}

/// `POST /api/sessions/ignore` — add ids to the privacy skip-list so neither a
/// manual import nor the background sweep will ingest them.
async fn ignore_sessions(
    s: HubState,
    _ns: NamespaceId,
    Json(body): Json<SessionIdsBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    session_skiplist_edit(&s, "ignore", &body.ids).await
}

/// `POST /api/sessions/unignore` — remove ids from the privacy skip-list.
async fn unignore_sessions(
    s: HubState,
    _ns: NamespaceId,
    Json(body): Json<SessionIdsBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    session_skiplist_edit(&s, "unignore", &body.ids).await
}

async fn session_skiplist_edit(
    s: &HubState,
    verb: &str,
    ids: &[String],
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if ids.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "no session ids given".to_string()));
    }
    let (ctx_bin, _base) = ctx_bin_and_base(s);
    let mut args: Vec<String> = vec!["session".into(), verb.into()];
    args.extend(ids.iter().cloned());
    let stdout = run_ctx(&ctx_bin, &args, s.hub.ctx_auth.for_children().as_deref()).await?;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "verb": verb,
        "count": ids.len(),
        "detail": stdout.trim(),
    })))
}

/// `GET /api/sessions/autosync` — current background-sweep state.
async fn get_autosync(s: HubState) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "enabled": s.hub.autosync.enabled(),
        "interval_secs": s.hub.autosync.interval_secs(),
    }))
}

#[derive(serde::Deserialize)]
struct AutosyncBody {
    enabled: bool,
    /// Sweep cadence when enabled. Clamped to a sane floor; omitted keeps the
    /// current value.
    interval_secs: Option<u64>,
}

/// `POST /api/sessions/autosync` — enable/disable the background sweep and set
/// its cadence at runtime. Persisted (survives restart) and honoured by the
/// running sweep loop without a bounce.
async fn set_autosync(
    s: HubState,
    _ns: NamespaceId,
    Json(body): Json<AutosyncBody>,
) -> Json<serde_json::Value> {
    if let Some(secs) = body.interval_secs {
        s.hub.autosync.set_interval_secs(secs);
    }
    s.hub.autosync.set_enabled(body.enabled);
    s.hub.autosync.persist();
    Json(serde_json::json!({
        "status": "ok",
        "enabled": s.hub.autosync.enabled(),
        "interval_secs": s.hub.autosync.interval_secs(),
    }))
}

// -- Sync with a remote Hub (ctx-hub-sync t-006) -------------------------

fn sync_failure(e: crate::sync_client::SyncFailure) -> (StatusCode, String) {
    let status = match e.code {
        "no_such_remote" | "not_mapped" => StatusCode::NOT_FOUND,
        "remote_in_use" | "one_space_only" | "bad_namespace" | "no_token" => {
            StatusCode::BAD_REQUEST
        }
        _ => StatusCode::BAD_GATEWAY,
    };
    (status, e.to_json().to_string())
}

/// Run sync work on the blocking pool: it reads the store and calls the
/// remote with a blocking client.
async fn sync_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, crate::sync_client::SyncFailure> + Send + 'static,
) -> Result<T, (StatusCode, String)> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("the sync stopped: {e}"),
            )
        })?
        .map_err(sync_failure)
}

/// `GET /api/sync/remotes` — every remote, whether it has a token here, and
/// which workspaces sync with which.
async fn sync_list_remotes(s: HubState) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (repo, home) = (s.repo.clone(), s.hub.sync_home.clone());
    sync_blocking(move || crate::sync_client::list(&repo, home.as_deref()))
        .await
        .map(Json)
}

#[derive(Deserialize)]
struct SyncAddRemote {
    name: String,
    url: String,
    #[serde(default)]
    store: Option<String>,
    #[serde(default)]
    token_env: Option<String>,
}

/// `POST /api/sync/remotes` — add a remote, or change where it is. The token
/// never comes this way: it's in the environment variable `token_env`
/// names, or in this machine's token file.
async fn sync_add_remote(
    s: HubState,
    Json(req): Json<SyncAddRemote>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo.clone();
    sync_blocking(move || {
        crate::sync_client::add_remote(
            &repo,
            &req.name,
            &req.url,
            req.store.as_deref(),
            req.token_env.as_deref(),
        )?;
        Ok(serde_json::json!({ "status": "ok", "name": req.name }))
    })
    .await
    .map(Json)
}

/// `DELETE /api/sync/remotes/{name}`.
async fn sync_remove_remote(
    s: HubState,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo.clone();
    sync_blocking(move || {
        let removed = crate::sync_client::remove_remote(&repo, &name)?;
        Ok(serde_json::json!({ "name": name, "removed": removed }))
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
struct SyncMapBody {
    remote: String,
}

/// `PUT /api/sync/namespaces/{ns}` — sync workspace `ns` with a remote.
async fn sync_map_namespace(
    s: HubState,
    Path(ns): Path<String>,
    Json(body): Json<SyncMapBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo.clone();
    sync_blocking(move || crate::sync_client::map_namespace(&repo, &ns, &body.remote))
        .await
        .map(Json)
}

/// `DELETE /api/sync/namespaces/{ns}` — stop syncing workspace `ns`.
async fn sync_unmap_namespace(
    s: HubState,
    Path(ns): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo.clone();
    sync_blocking(move || {
        let unmapped = crate::sync_client::unmap_namespace(&repo, &ns)?;
        Ok(serde_json::json!({ "namespace": ns, "unmapped": unmapped }))
    })
    .await
    .map(Json)
}

/// `GET /api/sync/status` — where each mapped workspace's branches stand,
/// as the last sync left them.
async fn sync_status(s: HubState) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo.clone();
    sync_blocking(move || crate::sync_client::status(&repo))
        .await
        .map(Json)
}

#[derive(Deserialize, Default)]
struct SyncRunBody {
    /// `pull`, `push` or `both` (the default).
    #[serde(default)]
    mode: Option<String>,
    /// One workspace; every mapped one when absent.
    #[serde(default)]
    namespace: Option<String>,
    /// Push filter findings to let through, each with a reason.
    #[serde(default)]
    overrides: Vec<agentstategraph::sync::PushOverride>,
}

/// `POST /api/sync/run` — pull, push, or both, for every mapped workspace
/// or one. A blocked push reports its findings: path, rule, and the record
/// to forget, never the value.
async fn sync_run(
    s: HubState,
    body: Option<Json<SyncRunBody>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let body = body.map(|b| b.0).unwrap_or_default();
    let mode = match body.mode.as_deref() {
        None | Some("both") => crate::sync_client::Mode::Both,
        Some("pull") => crate::sync_client::Mode::Pull,
        Some("push") => crate::sync_client::Mode::Push,
        Some(other) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("mode {other:?} isn't pull, push or both"),
            ));
        }
    };
    let _one = s.hub.sync_lock.clone().lock_owned().await;
    let (repo, home) = (s.repo.clone(), s.hub.sync_home.clone());
    let out = sync_blocking(move || {
        crate::sync_client::sync(
            &repo,
            home.as_deref(),
            body.namespace.as_deref(),
            mode,
            &body.overrides,
        )
    })
    .await?;
    s.sessions.mark_all_dirty();
    Ok(Json(out))
}

// -- Reminder endpoints -------------------------------------------------

fn reminder_error_to_response(e: reminder_tools::ReminderToolError) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, e.to_string())
}

async fn list_reminders_handler(
    s: HubState,
    ns: NamespaceId,
    Query(q): Query<reminder_tools::ReminderListParams>,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let mgr = reminder_tools::make_manager(repo.clone());
    let reminders = reminder_tools::list_reminders(&mgr, q).map_err(reminder_error_to_response)?;
    Ok(Json(reminder_tools::reminders_json_here(&repo, &reminders)))
}

async fn create_reminder_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Json(req): Json<reminder_tools::ReminderCreateParams>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    // Committed as the caller, with its device (ctx-hub-sync t-016).
    let caller = agent_id.caller();
    let mgr = reminder_tools::manager_for(repo.clone(), caller.clone());
    let r = reminder_tools::create_here(&mgr, &repo, req, &caller)
        .map_err(reminder_error_to_response)?;
    Ok((
        StatusCode::CREATED,
        Json(reminder_tools::one_json_here(&repo, &r)),
    ))
}

async fn remind_me_handler(
    s: HubState,
    ns: NamespaceId,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let mgr = reminder_tools::make_manager(repo.clone());
    let reminders = mgr
        .remind_me()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // `trusted_here` is the tick's third gate: only a reminder made or
    // approved through this Hub runs its commands here (ctx-hub-sync t-008).
    Ok(Json(reminder_tools::reminders_json_here(&repo, &reminders)))
}

async fn get_reminder_handler(
    s: HubState,
    ns: NamespaceId,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let mgr = reminder_tools::make_manager(repo.clone());
    match mgr.get(&id) {
        Ok(r) => Ok(Json(reminder_tools::one_json_here(&repo, &r))),
        Err(agentstategraph_reminders::ReminderError::NotFound(_)) => Err((
            StatusCode::NOT_FOUND,
            format!("reminder '{}' not found", id),
        )),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

#[derive(Deserialize)]
struct SnoozeBody {
    until: String,
}

async fn snooze_reminder_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(id): Path<String>,
    Json(body): Json<SnoozeBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let mgr = reminder_tools::manager_for(repo.clone(), agent_id.caller());
    let until = reminder_tools::parse_datetime(&body.until).map_err(reminder_error_to_response)?;
    let r = mgr
        .snooze(&id, until)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(reminder_tools::reminder_to_json(&r)))
}

#[derive(Deserialize)]
struct ApproveBody {
    approved_by: Option<String>,
}

async fn approve_reminder_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(id): Path<String>,
    body: Option<Json<ApproveBody>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let approver = body
        .and_then(|b| b.0.approved_by)
        .unwrap_or_else(|| agent_id.0.clone());
    let approver = crate::caller::caller(approver, agent_id.device().map(str::to_string));
    let mgr = reminder_tools::manager_for(repo.clone(), approver.clone());
    let r = reminder_tools::approve_here(&mgr, &repo, &id, &approver)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(reminder_tools::one_json_here(&repo, &r)))
}

async fn cancel_reminder_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let mgr = reminder_tools::manager_for(repo.clone(), agent_id.caller());
    let r = mgr
        .cancel(&id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(reminder_tools::reminder_to_json(&r)))
}

#[derive(Deserialize)]
struct StartBody {
    agent_id: Option<String>,
}

async fn start_reminder_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(id): Path<String>,
    body: Option<Json<StartBody>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    let acting_agent = body
        .and_then(|b| b.0.agent_id)
        .unwrap_or_else(|| agent_id.0.clone());
    let mgr = reminder_tools::manager_for(
        repo.clone(),
        crate::caller::caller(acting_agent.clone(), agent_id.device().map(str::to_string)),
    );
    let r = mgr
        .start(&id, &acting_agent)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(reminder_tools::reminder_to_json(&r)))
}

async fn record_reminder_handler(
    s: HubState,
    ns: NamespaceId,
    agent_id: AgentId,
    Path(path_id): Path<String>,
    Json(mut req): Json<reminder_tools::ReminderRecordParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let repo = s.repo_for(&ns)?;
    // Path parameter is authoritative; body id is optional/overridden.
    req.id = path_id;
    let acting_agent = req.agent_id.clone().unwrap_or_else(|| agent_id.0.clone());
    req.agent_id = Some(acting_agent.clone());
    let mgr = reminder_tools::manager_for(
        repo.clone(),
        crate::caller::caller(acting_agent, agent_id.device().map(str::to_string)),
    );
    let r = reminder_tools::record_execution(&mgr, req, DEFAULT_AGENT_ID)
        .map_err(reminder_error_to_response)?;
    Ok(Json(reminder_tools::reminder_to_json(&r)))
}

// -- Admin endpoints --

#[derive(Deserialize, Default)]
struct AdminBackupRequest {
    /// Optional: override the snapshot suffix. Default =
    /// `manual-<current UTC>`.
    suffix: Option<String>,
}

/// `POST /api/admin/backup` — VACUUM INTO `<db>.bak.manual-<utc>`, or
/// `<db>.bak.<suffix>`. Returns the snapshot path. The rolling prune
/// leaves it alone: only the hub's own automatic snapshots are pruned
/// (`backup::prune`), so this one stays until someone deletes it.
/// Errors with 400 if storage isn't sqlite (no path to back up), or if
/// `suffix` is shaped like an automatic snapshot's name or holds a path
/// separator. Used by `ctx db backup` and `ctx db upgrade`.
#[instrument(skip_all)]
async fn admin_backup(
    s: HubState,
    body: Option<Json<AdminBackupRequest>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let db_path = s.hub.db_path.as_deref().ok_or((
        StatusCode::BAD_REQUEST,
        "backup requires sqlite storage (db_path is unset)".to_string(),
    ))?;
    let suffix = match body.and_then(|b| b.0.suffix) {
        Some(suffix) => {
            if let Some(why) = crate::backup::manual_suffix_error(&suffix) {
                return Err((StatusCode::BAD_REQUEST, why));
            }
            suffix
        }
        None => crate::backup::manual_suffix(),
    };
    // VACUUM INTO can take a moment on a large db — run on a blocking
    // thread so we don't park the async runtime.
    let db_path_owned = db_path.to_string();
    let result =
        tokio::task::spawn_blocking(move || crate::backup::snapshot_now(&db_path_owned, &suffix))
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("join: {}", e)))?;

    let path = result.map_err(|msg| (StatusCode::INTERNAL_SERVER_ERROR, msg))?;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "path": path.to_string_lossy(),
        // The rolling prune never removes it. Older hubs leave this out,
        // and they do prune it.
        "kept_until_deleted": true,
    })))
}

// -- Projects (namespace registry) --

/// The project registry lives in the Hub's own tables: in its sqlite file, or
/// in its Postgres database. The memory backend has none — those requests get
/// a 400, mirroring `/api/admin/backup`.
fn registry(s: &HubState) -> Result<crate::hub_store::HubStore, (StatusCode, String)> {
    s.store.clone().ok_or((
        StatusCode::BAD_REQUEST,
        "project registry requires sqlite or postgres storage".to_string(),
    ))
}

/// A registry error as an HTTP error: a duplicate id or remote is the
/// client's (409), anything else the hub's (500).
fn registry_error(e: crate::project::RegistryError) -> (StatusCode, String) {
    match e {
        crate::project::RegistryError::Duplicate(msg) => (StatusCode::CONFLICT, msg),
        crate::project::RegistryError::Other(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

/// Serialize a project, annotating the pool-managed ASD repos whose db
/// files live under one of the project's local paths. The binding is
/// derived, not stored — registering an ASD repo under a project's path
/// is what binds it.
async fn project_to_json(s: &HubState, p: crate::project::Project) -> serde_json::Value {
    let mut asd_repos: Vec<String> = Vec::new();
    if let Some(pool) = &s.hub.asd_pool {
        for (name, db_path) in pool.repo_paths().await {
            if p.local_paths.iter().any(|lp| db_path.starts_with(lp)) {
                asd_repos.push(name);
            }
        }
    }
    serde_json::json!({
        "id": p.id,
        "remote_url": p.remote_url,
        "namespace": p.namespace_id,
        "display_name": p.display_name,
        "created_at": p.created_at,
        "local_paths": p.local_paths,
        "asd_repos": asd_repos,
    })
}

#[derive(Deserialize)]
struct RegisterProjectRequest {
    /// Project id (kebab-case). Doubles as the namespace name unless
    /// `namespace` is given explicitly.
    id: String,
    remote_url: Option<String>,
    namespace: Option<String>,
    display_name: Option<String>,
    local_path: Option<String>,
}

#[instrument(skip_all, fields(id = %req.id))]
async fn register_project_handler(
    s: HubState,
    Json(req): Json<RegisterProjectRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let db = registry(&s)?;
    let namespace = req.namespace.clone().unwrap_or_else(|| req.id.clone());
    if crate::personal::is_reserved(&req.id) || crate::personal::is_reserved(&namespace) {
        return Err((
            StatusCode::BAD_REQUEST,
            "project ids and namespaces beginning with `_` are reserved for CTXone".to_string(),
        ));
    }

    // Create the ASG namespace first — Namespace::new validates the name
    // (ASCII alnum/-/_, 1..=64 bytes), and init() creates the namespace row
    // plus an initialized `main` branch so ref operations work immediately.
    // Both are idempotent on re-register.
    let ns =
        Namespace::new(namespace.as_str()).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    s.repo.fork_namespace(ns).init().map_err(internal_error)?;

    let remote = req
        .remote_url
        .as_deref()
        .map(crate::project::normalize_remote_url);
    // A duplicate id / remote_url is a client error (409), not a 500.
    db.register_project(
        &req.id,
        remote.as_deref(),
        &namespace,
        req.display_name.as_deref(),
        req.local_path.as_deref(),
    )
    .map_err(registry_error)?;

    info!(id = %req.id, namespace = %namespace, "project registered");
    let p = db.resolve_by_id(&req.id).map_err(registry_error)?.ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "project vanished after insert".to_string(),
    ))?;
    // The registry follows the person in their personal namespace
    // (ctx-hub-sync t-003). The row is in already; a record that can't be
    // written now is written when the Hub next starts.
    if let Err(e) = crate::project::record_in_personal(&s.repo, &p) {
        warn!(project = %p.id, error = %e, "couldn't record the project in the personal namespace");
    }
    Ok(Json(project_to_json(&s, p).await))
}

async fn list_projects_handler(
    s: HubState,
) -> Result<Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let db = registry(&s)?;
    let projects = db.list_projects().map_err(registry_error)?;
    let mut out = Vec::with_capacity(projects.len());
    for p in projects {
        out.push(project_to_json(&s, p).await);
    }
    Ok(Json(out))
}

async fn get_project_handler(
    s: HubState,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let db = registry(&s)?;
    match db.resolve_by_id(&id) {
        Ok(Some(p)) => Ok(Json(project_to_json(&s, p).await)),
        Ok(None) => Err((StatusCode::NOT_FOUND, format!("project not found: {id}"))),
        Err(e) => Err(registry_error(e)),
    }
}

#[derive(Deserialize)]
struct AddProjectPathRequest {
    local_path: String,
}

async fn add_project_path_handler(
    s: HubState,
    Path(id): Path<String>,
    Json(req): Json<AddProjectPathRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let db = registry(&s)?;
    // sqlite doesn't enforce the FK by default — check existence explicitly
    // so a typo'd id is a 404, not a silent orphan row.
    if db.resolve_by_id(&id).map_err(registry_error)?.is_none() {
        return Err((StatusCode::NOT_FOUND, format!("project not found: {id}")));
    }
    db.add_local_path(&id, &req.local_path)
        .map_err(registry_error)?;
    let p = db
        .resolve_by_id(&id)
        .map_err(registry_error)?
        .ok_or((StatusCode::NOT_FOUND, format!("project not found: {id}")))?;
    Ok(Json(project_to_json(&s, p).await))
}

#[derive(Deserialize)]
struct DetectQuery {
    cwd: String,
    /// The caller read `cwd` itself and sends what it found in the fields
    /// below, so the hub reads nothing on its own filesystem. `ctx` always
    /// does this; without it (older clients) the hub reads `cwd` itself, which
    /// only works when the caller is on this machine, and a multi-tenant hub
    /// refuses.
    #[serde(default)]
    client_read: bool,
    /// The id in the nearest `.ctxproject`.
    ctxproject: Option<String>,
    /// Why the nearest `.ctxproject` couldn't be read.
    ctxproject_error: Option<String>,
    /// The git remote `origin`.
    remote_url: Option<String>,
}

/// How long `GET /api/projects/detect` waits for the detection chain.
///
/// Detection normally answers in tens of milliseconds, but it reads files under
/// the caller's cwd and runs git there. On macOS the first such access to
/// `~/Documents`, `~/Desktop` or `~/Downloads` by a newly installed hub binary
/// blocks inside `open()` until the user answers a privacy prompt — possibly
/// never. Kept below the CLI's own detect timeout (5 s) so the CLI gets this
/// handler's explanation instead of a bare client timeout.
const DETECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Detections allowed on the blocking pool at once.
///
/// A timeout abandons the blocking thread; it cannot cancel it, because a
/// thread parked in `open()` is not interruptible. While a prompt sits
/// unanswered every `ctx` command would strand one more thread, so past this
/// many the handler refuses up front instead of piling them up. That refusal
/// covers every directory, not just the stuck one, until the stuck threads
/// return — by then the fix (answer the prompt) is the same for all of them,
/// and failing in microseconds beats making each caller wait out the
/// timeout. Normal detections finish in milliseconds and never come near it.
const MAX_DETECTS_IN_FLIGHT: usize = 16;

/// Outcome of [`run_detect_bounded`].
#[derive(Debug)]
enum DetectRun {
    Done(crate::project::DetectResult),
    /// Still running when the timeout fired; the thread is left to finish.
    TimedOut,
    /// Too many detections already stuck; this one was never started.
    Saturated,
}

/// Run `detect` on the blocking pool, giving up after `timeout` and refusing
/// outright once `max` are already running.
///
/// The in-flight count is released by a guard owned by the blocking closure,
/// not by this future: an abandoned detection still holds its thread, so it
/// must keep counting until the thread actually returns.
async fn run_detect_bounded<F>(
    detect: F,
    timeout: std::time::Duration,
    in_flight: &Arc<std::sync::atomic::AtomicUsize>,
    max: usize,
) -> DetectRun
where
    F: FnOnce() -> crate::project::DetectResult + Send + 'static,
{
    struct Release(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    if in_flight.fetch_add(1, Ordering::SeqCst) >= max {
        in_flight.fetch_sub(1, Ordering::SeqCst);
        return DetectRun::Saturated;
    }
    let release = Release(in_flight.clone());
    let task = tokio::task::spawn_blocking(move || {
        let _release = release;
        detect()
    });
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(result)) => DetectRun::Done(result),
        Ok(Err(e)) => DetectRun::Done(crate::project::DetectResult::Failed(format!(
            "detection task failed: {e}"
        ))),
        Err(_) => DetectRun::TimedOut,
    }
}

/// `GET /api/projects/detect?cwd=/abs/path` — run the detection chain
/// (`.ctxproject` walk-up, then git remote lookup) and report which
/// namespace a session started in that directory would land in.
///
/// With `client_read=true` the caller has read the directory and sends its
/// [`Clues`](crate::project::Clues); the hub only resolves them against the
/// registry, so this works for a caller on another machine.
///
/// `200` with `status` `found` / `not_found` / `registry_unavailable` is an
/// answer. Anything else means detection did not finish — `500` `error`,
/// `503` `busy`, `504` `timeout` — and the body's `error` says why. Callers
/// must not treat those as "no project": the directory may well have one.
/// A multi-tenant Hub reads no directory of its own, so there a request
/// without `client_read` is a `400` `error`.
async fn detect_project_handler(
    s: HubState,
    Query(q): Query<DetectQuery>,
) -> (StatusCode, Json<serde_json::Value>) {
    use crate::project::DetectResult;
    if !q.client_read && !s.hub.machine_local {
        return detect_failure(
            StatusCode::BAD_REQUEST,
            "error",
            "this Hub serves many tenants and reads no directory of its own: read the \
             directory where it is and send what you found, with client_read=true (ctx does)"
                .to_string(),
        );
    }
    let store = s.store.clone();
    let cwd = q.cwd.clone();
    let clues = q.client_read.then(|| crate::project::Clues {
        ctxproject: q.ctxproject.clone().filter(|id| !id.trim().is_empty()),
        ctxproject_error: q.ctxproject_error.clone(),
        remote_url: q.remote_url.clone().filter(|url| !url.trim().is_empty()),
    });
    // Detection shells out to git — keep it off the async runtime.
    let run = run_detect_bounded(
        move || {
            let cwd = std::path::Path::new(&cwd);
            match clues {
                Some(clues) => crate::project::resolve_clues(cwd, store.as_ref(), &clues),
                None => crate::project::detect_project(cwd, store.as_ref()),
            }
        },
        DETECT_TIMEOUT,
        &s.hub.detects_in_flight,
        MAX_DETECTS_IN_FLIGHT,
    )
    .await;
    let result = match run {
        DetectRun::Done(result) => result,
        DetectRun::TimedOut => {
            warn!(cwd = %q.cwd, "project detection timed out");
            return detect_failure(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                format!(
                    "project detection did not finish within {}s{}",
                    DETECT_TIMEOUT.as_secs(),
                    blocked_file_access_hint()
                ),
            );
        }
        DetectRun::Saturated => {
            warn!(cwd = %q.cwd, "project detection refused: earlier detections still blocked");
            return detect_failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                format!(
                    "{MAX_DETECTS_IN_FLIGHT} earlier project detections are still blocked{}",
                    blocked_file_access_hint()
                ),
            );
        }
    };

    let json = match result {
        DetectResult::FoundByFile {
            project_id,
            namespace_id,
        } => serde_json::json!({
            "status": "found", "via": "ctxproject",
            "project_id": project_id, "namespace": namespace_id,
        }),
        DetectResult::FoundByRemote {
            project_id,
            namespace_id,
            remote_url,
        } => serde_json::json!({
            "status": "found", "via": "remote",
            "project_id": project_id, "namespace": namespace_id,
            "remote_url": remote_url,
        }),
        DetectResult::FoundByPath {
            project_id,
            namespace_id,
            local_path,
        } => serde_json::json!({
            "status": "found", "via": "local_path",
            "project_id": project_id, "namespace": namespace_id,
            "local_path": local_path,
        }),
        DetectResult::NotFound => serde_json::json!({
            "status": "not_found", "namespace": "default",
        }),
        DetectResult::RegistryUnavailable => serde_json::json!({
            "status": "registry_unavailable", "namespace": "default",
        }),
        DetectResult::Failed(msg) => {
            warn!(cwd = %q.cwd, error = %msg, "project detection failed");
            return detect_failure(StatusCode::INTERNAL_SERVER_ERROR, "error", msg);
        }
    };
    (StatusCode::OK, Json(json))
}

fn detect_failure(
    code: StatusCode,
    status: &str,
    error: String,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        code,
        Json(serde_json::json!({ "status": status, "error": error })),
    )
}

/// What usually blocks detection, for the error a stuck detection returns.
fn blocked_file_access_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        " — the hub is probably waiting on file access; if macOS is showing a \
         privacy prompt for ctxone-hub (common right after an upgrade), answer it"
    } else {
        " — the hub is probably blocked reading files or running git in that directory"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentstategraph_storage::SqliteStorage;

    // ── Batched reads match the per-item reads they replaced ─────────────────

    fn repo_with(state: serde_json::Value) -> Repository {
        let repo = Repository::new(Box::new(SqliteStorage::in_memory().unwrap()));
        repo.init().unwrap();
        repo.set_json(
            "main",
            "/",
            &state,
            CommitOptions::new("test", IntentCategory::Custom("Seed".into()), "seed"),
        )
        .unwrap();
        repo
    }

    /// The `list_paths` walk at depth 2 that session discovery used to be.
    fn sessions_by_list_paths(repo: &Repository) -> std::collections::HashSet<String> {
        let prefix = format!("{SESSION_NODE_ROOT}/");
        repo.list_paths("main", SESSION_NODE_ROOT, Some(SESSION_DISCOVERY_MAX_DEPTH))
            .unwrap_or_default()
            .iter()
            .filter_map(|p| p.strip_prefix(prefix.as_str()))
            .filter_map(|rest| rest.split('/').next())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn session_discovery_keeps_the_list_paths_rule() {
        let repo = repo_with(serde_json::json!({
            "sessions": {
                "titled": {"title": "x", "meta": {"source": "claude"}, "turns": {"t0001": {"text": "hi"}}},
                "turns-only": {"turns": {"t0001": {"text": "hi"}}},
                "meta-only": {"meta": {"source": "codex"}},
                "empty-child": {"links": {}},
                "atom": "a string",
                "empty": {},
                "list": ["a"],
                "list-of-maps": [{"a": 1}],
                "empty-list": [],
            }
        }));
        let new = session_ids_with_nodes(&repo);
        assert_eq!(new, sessions_by_list_paths(&repo));
        let mut ids: Vec<_> = new.into_iter().collect();
        ids.sort();
        assert_eq!(ids, ["atom", "empty", "empty-child", "list", "titled"]);
        // No sessions at all.
        let bare = repo_with(serde_json::json!({"memory": {}}));
        assert!(session_ids_with_nodes(&bare).is_empty());
    }

    #[test]
    fn pinned_leaves_match_list_paths_then_get_json() {
        let repo = repo_with(serde_json::json!({
            "memory": {"pinned": {
                "rules": {"title": "Be brief", "body": "Short answers.", "weight": 3},
                "flags": {"on": true, "off": false, "unset": null},
                "steps": ["one", {"two": 2}, [], {}],
                "empty": {},
                "deep": {"a": {"b": {"c": "d"}}},
            }}
        }));
        let old: Vec<serde_json::Value> = repo
            .list_paths("main", "/memory/pinned", Some(PINNED_MAX_DEPTH))
            .unwrap()
            .iter()
            .map(|p| serde_json::json!({"path": p, "value": repo.get_json("main", p).unwrap()}))
            .collect();
        let mut new = Vec::new();
        pinned_leaves(
            &repo.get_json("main", "/memory/pinned").unwrap(),
            "/memory/pinned",
            0,
            &mut new,
        );
        assert_eq!(new, old);
        assert_eq!(new.len(), 11);
    }

    // ── MergeGuard: one merge at a time per (workspace, target) ──────────────

    /// A second merge into the same ref of the same workspace is refused while
    /// the first holds the guard; other targets and other workspaces are not
    /// affected; and the slot frees the moment the guard drops — which is when
    /// the merge work finishes, not when the client disconnects.
    #[test]
    fn merge_guard_admits_one_merge_per_target_until_dropped() {
        let in_flight = Arc::default();
        let first = MergeGuard::acquire(&in_flight, "sessiondrift", "main").expect("first merge");
        assert!(
            MergeGuard::acquire(&in_flight, "sessiondrift", "main").is_none(),
            "a concurrent merge into the same target must be refused"
        );
        let other_target =
            MergeGuard::acquire(&in_flight, "sessiondrift", "release").expect("different target");
        let other_ns =
            MergeGuard::acquire(&in_flight, "ctxone", "main").expect("different workspace");

        drop(first);
        assert!(
            MergeGuard::acquire(&in_flight, "sessiondrift", "main").is_some(),
            "the slot frees when the merge finishes"
        );
        drop((other_target, other_ns));
        assert!(in_flight.lock().unwrap().is_empty());
    }

    /// Names are joined with a separator no ref or workspace can contain, so
    /// ("a", "b/c") and ("a/b", "c") can never share a slot.
    #[test]
    fn merge_guard_keys_cannot_collide_across_the_boundary() {
        let in_flight = Arc::default();
        let _a = MergeGuard::acquire(&in_flight, "a", "b/c").unwrap();
        assert!(MergeGuard::acquire(&in_flight, "a/b", "c").is_some());
    }

    // ── run_detect_bounded: detection must time out, not hang ───────────────

    /// A detection stuck past the timeout returns `TimedOut` promptly, and its
    /// thread keeps counting as in flight until it really returns — the case a
    /// macOS privacy prompt produces by parking the thread inside `open()`.
    #[tokio::test]
    async fn detect_times_out_and_counts_the_stranded_thread() {
        let in_flight = Arc::default();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let run = run_detect_bounded(
            move || {
                let _ = release_rx.recv();
                crate::project::DetectResult::NotFound
            },
            std::time::Duration::from_millis(50),
            &in_flight,
            4,
        )
        .await;
        assert!(matches!(run, DetectRun::TimedOut), "got {run:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            1,
            "stranded thread still counts"
        );

        release_tx.send(()).unwrap();
        for _ in 0..200 {
            if in_flight.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("in-flight count never released after the thread returned");
    }

    /// Once `max` detections are stuck, the next is refused without spawning,
    /// so an unanswered prompt cannot drain the blocking pool.
    #[tokio::test]
    async fn detect_refuses_once_max_are_stuck() {
        let in_flight = Arc::default();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let stuck = run_detect_bounded(
            move || {
                let _ = release_rx.recv();
                crate::project::DetectResult::NotFound
            },
            std::time::Duration::from_millis(20),
            &in_flight,
            1,
        )
        .await;
        assert!(matches!(stuck, DetectRun::TimedOut));

        let refused = run_detect_bounded(
            || panic!("a saturated detect must not run"),
            std::time::Duration::from_secs(5),
            &in_flight,
            1,
        )
        .await;
        assert!(matches!(refused, DetectRun::Saturated), "got {refused:?}");
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            1,
            "a refusal takes no slot"
        );
        drop(release_tx);
    }

    #[tokio::test]
    async fn detect_that_finishes_in_time_returns_its_result() {
        let in_flight = Arc::default();
        let run = run_detect_bounded(
            || crate::project::DetectResult::NotFound,
            std::time::Duration::from_secs(5),
            &in_flight,
            4,
        )
        .await;
        assert!(matches!(
            run,
            DetectRun::Done(crate::project::DetectResult::NotFound)
        ));
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);
    }

    // ── move_subtree_verified: the write→verify→delete guard ────────────────
    fn move_test_repo() -> Arc<Repository> {
        let r = Arc::new(Repository::new(Box::new(
            SqliteStorage::in_memory().expect("in-memory sqlite"),
        )));
        r.init().expect("repo init");
        r
    }
    fn move_test_ns(base: &Arc<Repository>, name: &str) -> Repository {
        let r = base.fork_namespace(Namespace::new(name).expect("ns name"));
        r.init().expect("ns init");
        r
    }
    fn seed(repo: &Repository, path: &str, v: &str) {
        repo.set_json(
            "main",
            path,
            &serde_json::json!(v),
            CommitOptions::new("t", IntentCategory::Custom("test".to_string()), "seed"),
        )
        .expect("seed");
    }
    fn leaves(repo: &Repository, path: &str) -> usize {
        repo.list_paths("main", path, None)
            .map(|v| v.len())
            .unwrap_or(0)
    }

    // ── backfill_by_model pagination: a big namespace can't time out ────────
    /// Seed a session's turns the way ingest stores them: one
    /// object keyed by zero-padded index, each value a turn with `model` and
    /// `tokens`. `turns` is `(model, input_tokens)` pairs.
    fn seed_turns(repo: &Repository, sid: &str, turns: &[(&str, u64)]) {
        let mut obj = serde_json::Map::new();
        for (i, (model, input)) in turns.iter().enumerate() {
            obj.insert(
                format!("{i:04}"),
                serde_json::json!({ "model": model, "tokens": { "input": input } }),
            );
        }
        crate::turns::write_all(
            repo,
            sid,
            &serde_json::Value::Object(obj),
            CommitOptions::new(
                "t",
                IntentCategory::Custom("test".to_string()),
                "seed-turns",
            ),
        )
        .expect("seed turns");
        // A shallow leaf so `session_ids_with_nodes` (depth-2 scan) enumerates
        // the session, exactly as real sessions carry `name`/`started_at`.
        repo.set_json(
            "main",
            &format!("/sessions/{sid}/name"),
            &serde_json::json!(sid),
            CommitOptions::new("t", IntentCategory::Custom("test".to_string()), "seed-name"),
        )
        .expect("seed name");
    }

    /// Seed one turn carrying input + cache_read for a specific model, to
    /// exercise the OpenAI cached-token normalization.
    fn seed_turn_full(repo: &Repository, sid: &str, model: &str, input: u64, cache_read: u64) {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "0000".to_string(),
            serde_json::json!({
                "model": model,
                "tokens": { "input": input, "output": 10, "cache_read": cache_read }
            }),
        );
        crate::turns::write_all(
            repo,
            sid,
            &serde_json::Value::Object(obj),
            CommitOptions::new("t", IntentCategory::Custom("test".to_string()), "seed"),
        )
        .expect("seed turns");
        repo.set_json(
            "main",
            &format!("/sessions/{sid}/name"),
            &serde_json::json!(sid),
            CommitOptions::new("t", IntentCategory::Custom("test".to_string()), "seed-name"),
        )
        .expect("seed name");
    }

    #[test]
    fn is_openai_family_matches_gpt_codex_and_o_series_only() {
        for m in [
            "gpt-5.4",
            "gpt-5-codex",
            "codex-auto-review",
            "o1-preview",
            "o3",
            "O4-MINI",
        ] {
            assert!(is_openai_family(m), "{m} should be OpenAI family");
        }
        for m in [
            "claude-opus-4-8",
            "claude-sonnet-4-6",
            "gemini-3-flash",
            "unknown",
        ] {
            assert!(!is_openai_family(m), "{m} should NOT be OpenAI family");
        }
    }

    #[test]
    fn backfill_subtracts_cached_from_input_for_openai_only() {
        let repo = move_test_repo();
        let sessions = crate::memory_tools::SessionRegistry::new();
        // OpenAI: input_tokens (1000) INCLUDES the cached 900 → fresh input 100.
        seed_turn_full(&repo, "gpt", "gpt-5.4", 1000, 900);
        // Anthropic: input (1000) is disjoint from cache_read (900) → unchanged.
        seed_turn_full(&repo, "cla", "claude-opus-4-8", 1000, 900);

        let mut models = std::collections::BTreeSet::new();
        backfill_one_session(&repo, &sessions, "gpt", &mut models);
        backfill_one_session(&repo, &sessions, "cla", &mut models);

        let g = sessions.snapshot("gpt").expect("gpt snap");
        assert_eq!(g.llm_input_tokens, 100, "openai input = 1000 - 900 cached");
        assert_eq!(g.llm_cache_read_tokens, 900);
        // Total is now input_full + output (matches the provider's total_tokens).
        assert_eq!(g.llm_input_tokens + g.llm_cache_read_tokens, 1000);

        let c = sessions.snapshot("cla").expect("cla snap");
        assert_eq!(c.llm_input_tokens, 1000, "anthropic input untouched");
        assert_eq!(c.llm_cache_read_tokens, 900);

        // Idempotent: a second backfill (turns unchanged) yields the same split.
        backfill_one_session(&repo, &sessions, "gpt", &mut models);
        assert_eq!(sessions.snapshot("gpt").unwrap().llm_input_tokens, 100);
    }

    #[test]
    fn backfill_one_session_recomputes_and_reports_turnless() {
        let repo = move_test_repo();
        let sessions = crate::memory_tools::SessionRegistry::new();
        seed_turns(
            &repo,
            "s1",
            &[("claude-opus-4-8", 100), ("claude-opus-4-8", 50)],
        );

        let mut models = std::collections::BTreeSet::new();
        let (updated, turns) = backfill_one_session(&repo, &sessions, "s1", &mut models);
        assert!(updated, "session with turns is updated");
        assert_eq!(turns, 2);
        assert!(models.contains("claude-opus-4-8"));
        let snap = sessions.snapshot("s1").expect("snapshot");
        assert_eq!(snap.llm_input_tokens, 150, "derives from stored turns");

        // A session with no /turns subtree is left untouched (caller must delete
        // it to zero the counters — this is why the residual sweep deletes).
        let (updated2, turns2) = backfill_one_session(&repo, &sessions, "missing", &mut models);
        assert!(!updated2);
        assert_eq!(turns2, 0);
    }

    #[test]
    fn namespace_backfill_pages_through_all_sessions_via_cursor() {
        let repo = move_test_repo();
        let sessions = crate::memory_tools::SessionRegistry::new();
        for i in 0..5 {
            seed_turns(&repo, &format!("s{i}"), &[("claude-opus-4-8", 10)]);
        }
        // Generous time budget so only the `limit` bounds each page: proves the
        // cursor mechanics independent of wall-clock timing.
        let budget = std::time::Duration::from_secs(3600);

        // Page 1: two sessions, resume at offset 2.
        let p1 = run_namespace_backfill(&repo, &sessions, 0, Some(2), budget);
        assert_eq!(p1.total, 5);
        assert_eq!(p1.processed, 2);
        assert_eq!(p1.next_offset, Some(2));

        // Page 2.
        let p2 = run_namespace_backfill(&repo, &sessions, 2, Some(2), budget);
        assert_eq!(p2.processed, 2);
        assert_eq!(p2.next_offset, Some(4));

        // Final page: one session left, cursor clears.
        let p3 = run_namespace_backfill(&repo, &sessions, 4, Some(2), budget);
        assert_eq!(p3.processed, 1);
        assert_eq!(p3.next_offset, None, "done once every session is processed");

        // Offset past the end is a clean no-op, not a panic.
        let past = run_namespace_backfill(&repo, &sessions, 99, Some(2), budget);
        assert_eq!(past.processed, 0);
        assert_eq!(past.next_offset, None);
    }

    #[test]
    fn namespace_backfill_zero_budget_still_advances_one_session() {
        // A zero/expired budget must not livelock: at least one session per
        // request guarantees forward progress and eventual completion.
        let repo = move_test_repo();
        let sessions = crate::memory_tools::SessionRegistry::new();
        for i in 0..3 {
            seed_turns(&repo, &format!("s{i}"), &[("claude-opus-4-8", 10)]);
        }
        let p =
            run_namespace_backfill(&repo, &sessions, 0, None, std::time::Duration::from_secs(0));
        assert_eq!(
            p.processed, 1,
            "one session of progress even under a spent budget"
        );
        assert_eq!(p.next_offset, Some(1));
    }

    #[test]
    fn move_subtree_relocates_and_deletes_source() {
        let base = move_test_repo();
        let dst = move_test_ns(&base, "target");
        seed(&base, "/plans/p1/_meta/name", "p1");
        seed(&base, "/plans/p1/t-001/title", "task one");

        let out = move_subtree_verified(
            &base,
            &dst,
            "main",
            "main",
            "/plans/p1",
            &CallContext::new("t"),
            "plan-move",
            true,
            false,
        )
        .expect("move ok");
        assert!(out.wrote_target && out.deleted_source);
        assert_eq!(out.src_leaves, 2);
        assert!(out.dst_leaves >= 2);
        assert_eq!(leaves(&base, "/plans/p1"), 0, "source removed");
        assert!(leaves(&dst, "/plans/p1") >= 2, "landed on target");
    }

    #[test]
    fn move_subtree_preserves_prefix_sibling() {
        // Regression for the silent loss: moving `foo` must never disturb `foo2`,
        // whose path is a string-prefix extension of `foo`.
        let base = move_test_repo();
        let dst = move_test_ns(&base, "target");
        seed(&base, "/plans/foo/_meta/name", "foo");
        seed(&base, "/plans/foo/t-001/title", "a");
        seed(&base, "/plans/foo2/_meta/name", "foo2");
        seed(&base, "/plans/foo2/t-001/title", "b");
        let foo2_before = leaves(&base, "/plans/foo2");

        move_subtree_verified(
            &base,
            &dst,
            "main",
            "main",
            "/plans/foo",
            &CallContext::new("t"),
            "plan-move",
            true,
            false,
        )
        .expect("move foo");
        assert_eq!(leaves(&base, "/plans/foo"), 0, "foo moved out");
        assert_eq!(
            leaves(&base, "/plans/foo2"),
            foo2_before,
            "prefix sibling foo2 untouched"
        );
    }

    #[test]
    fn move_subtree_skip_write_with_empty_target_refuses_delete() {
        // THE data-loss regression: a caller that (wrongly) believes the target
        // already holds the subtree passes skip_write=true. If the target is in
        // fact empty, the guard must FAIL and leave the source intact — this is
        // exactly the condition that silently ate a plan before the guard.
        let base = move_test_repo();
        let dst = move_test_ns(&base, "target"); // target has nothing at /plans/p
        seed(&base, "/plans/orphan/_meta/name", "orphan");
        seed(&base, "/plans/orphan/t-001/title", "task");
        assert_eq!(leaves(&base, "/plans/orphan"), 2, "seed landed");

        let err = move_subtree_verified(
            &base,
            &dst,
            "main",
            "main",
            "/plans/orphan",
            &CallContext::new("t"),
            "plan-move",
            true,
            /*skip_write=*/ true,
        )
        .expect_err("verification must fail");
        assert_eq!(
            err.0,
            StatusCode::INTERNAL_SERVER_ERROR,
            "expected verify-failure (500), got: {}",
            err.1
        );
        assert!(
            leaves(&base, "/plans/orphan") > 0,
            "source MUST be preserved when the target didn't receive the data"
        );
    }

    #[test]
    fn move_subtree_refuses_missing_source() {
        let base = move_test_repo();
        let dst = move_test_ns(&base, "target");
        let err = move_subtree_verified(
            &base,
            &dst,
            "main",
            "main",
            "/plans/nope",
            &CallContext::new("t"),
            "x",
            true,
            false,
        )
        .expect_err("missing source");
        assert_eq!(err.0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn move_subtree_no_delete_keeps_source() {
        let base = move_test_repo();
        let dst = move_test_ns(&base, "target");
        seed(&base, "/memory/m/body", "hello");

        let out = move_subtree_verified(
            &base,
            &dst,
            "main",
            "main",
            "/memory/m",
            &CallContext::new("t"),
            "subtree-move",
            false,
            false,
        )
        .expect("copy ok");
        assert!(out.wrote_target && !out.deleted_source);
        assert!(leaves(&base, "/memory/m") > 0, "source kept (copy)");
        assert!(leaves(&dst, "/memory/m") > 0, "target populated");
    }

    #[test]
    fn fallback_ratio_lent_only_to_spending_sessions_without_own_ratio() {
        // Session with usage but no recall ratio → gets the aggregate estimate.
        let mut ingested = SessionSnapshot {
            cumulative_ratio: 0.0,
            llm_call_count: 5,
            ..Default::default()
        };
        apply_fallback_ratio(&mut ingested, 4.0);
        assert_eq!(ingested.fallback_ratio, Some(4.0));

        // Session with its own ratio → left untouched (no double-labelling).
        let mut own = SessionSnapshot {
            cumulative_ratio: 3.2,
            llm_call_count: 5,
            ..Default::default()
        };
        apply_fallback_ratio(&mut own, 4.0);
        assert_eq!(own.fallback_ratio, None);

        // Session with no usage → nothing to estimate savings against.
        let mut idle = SessionSnapshot {
            cumulative_ratio: 0.0,
            llm_call_count: 0,
            ..Default::default()
        };
        apply_fallback_ratio(&mut idle, 4.0);
        assert_eq!(idle.fallback_ratio, None);

        // Aggregate shows no real savings (≤ 1×) → don't fabricate a figure.
        let mut no_agg = SessionSnapshot {
            cumulative_ratio: 0.0,
            llm_call_count: 5,
            ..Default::default()
        };
        apply_fallback_ratio(&mut no_agg, 1.0);
        assert_eq!(no_agg.fallback_ratio, None);
    }

    #[test]
    fn sum_workspace_tokens_named_and_default_complement() {
        let snap = |id: &str, used: u64, saved: u64, li: u64, lo: u64| SessionSnapshot {
            session_id: id.to_string(),
            session_tokens_used: used,
            session_tokens_saved: saved,
            llm_input_tokens: li,
            llm_output_tokens: lo,
            ..Default::default()
        };
        let snaps = vec![
            snap("a", 100, 10, 5, 1),
            snap("b", 200, 20, 7, 2),
            snap("ghost", 1, 0, 0, 0), // registry-only, no node anywhere
        ];
        let placed: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();

        // Named workspace "feat" owns {a} -> only a is summed.
        let feat_ids: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
        let named = sum_workspace_tokens(&snaps, &feat_ids, false);
        assert_eq!(named.session_count, 1);
        assert_eq!(named.used, 100);
        assert_eq!(named.saved, 10);
        assert_eq!(named.llm_input, 5);
        assert_eq!(named.llm_output, 1);

        // default = complement of placed -> only the ghost (not placed anywhere).
        let def = sum_workspace_tokens(&snaps, &placed, true);
        assert_eq!(def.session_count, 1);
        assert_eq!(def.used, 1);
    }

    #[test]
    fn sum_workspace_tokens_aggregates_by_model_across_sessions() {
        use crate::memory_tools::ModelUsage;
        let mu = |i: u64, cr: u64, calls: u64| ModelUsage {
            input_tokens: i,
            cache_read_tokens: cr,
            call_count: calls,
            ..Default::default()
        };
        let with_models = |id: &str, models: &[(&str, ModelUsage)]| -> SessionSnapshot {
            SessionSnapshot {
                session_id: id.to_string(),
                llm_by_model: models
                    .iter()
                    .map(|(m, u)| (m.to_string(), u.clone()))
                    .collect(),
                ..Default::default()
            }
        };
        // Two sessions in the workspace, each mixing models; opus appears in both.
        let snaps = vec![
            with_models(
                "a",
                &[
                    ("claude-opus-4-8", mu(100, 900, 3)),
                    ("gpt-5.5", mu(10, 5, 1)),
                ],
            ),
            with_models("b", &[("claude-opus-4-8", mu(50, 400, 2))]),
        ];
        let ids: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();
        let t = sum_workspace_tokens(&snaps, &ids, false);

        // opus summed across a+b; gpt-5.5 only from a.
        let opus = t.by_model.get("claude-opus-4-8").expect("opus present");
        assert_eq!(opus.input_tokens, 150);
        assert_eq!(opus.cache_read_tokens, 1300);
        assert_eq!(opus.call_count, 5);
        let gpt = t.by_model.get("gpt-5.5").expect("gpt present");
        assert_eq!(gpt.input_tokens, 10);
        assert_eq!(gpt.call_count, 1);
        assert_eq!(t.by_model.len(), 2);
    }

    #[test]
    fn plan_cost_rollup_sums_only_linked_sessions() {
        let snap = |id: &str, input: u64, output: u64, saved: u64, model: &str| SessionSnapshot {
            session_id: id.to_string(),
            llm_input_tokens: input,
            llm_output_tokens: output,
            session_tokens_saved: saved,
            last_model: Some(model.to_string()),
            ..Default::default()
        };
        let snaps = vec![
            snap("s1", 100, 40, 1000, "claude-opus-4-8"),
            snap("s2", 200, 60, 3000, "claude-opus-4-8"),
            snap("s3", 999, 999, 999, "other"), // not linked to the plan
        ];
        let mut plans_of = std::collections::HashMap::new();
        plans_of.insert("s1".to_string(), vec!["feat-x".to_string()]);
        plans_of.insert(
            "s2".to_string(),
            vec!["feat-x".to_string(), "feat-y".to_string()],
        );
        plans_of.insert("s3".to_string(), vec!["feat-y".to_string()]);

        let out = plan_cost_rollup("feat-x", &snaps, &plans_of);
        assert_eq!(out["session_count"], 2);
        assert_eq!(out["totals"]["llm_input_tokens"], 300);
        assert_eq!(out["totals"]["llm_output_tokens"], 100);
        assert_eq!(out["totals"]["ctx_tokens_saved"], 4000);
        // s3 (only linked to feat-y) is excluded.
        let sessions = out["sessions"].as_array().unwrap();
        assert!(sessions.iter().all(|s| s["session_id"] != "s3"));
    }

    #[test]
    fn plan_cost_rollup_empty_when_no_links() {
        let snaps = vec![SessionSnapshot {
            session_id: "s1".to_string(),
            llm_input_tokens: 100,
            ..Default::default()
        }];
        let out = plan_cost_rollup("nope", &snaps, &std::collections::HashMap::new());
        assert_eq!(out["session_count"], 0);
        assert_eq!(out["totals"]["llm_input_tokens"], 0);
    }

    /// Resolve a namespace the way a real request would.
    async fn extract_ns(uri: &str, header: Option<&str>) -> String {
        use axum::extract::FromRequestParts;
        let mut req = axum::http::Request::builder().uri(uri);
        if let Some(h) = header {
            req = req.header("X-CTXone-Namespace", h);
        }
        let (mut parts, _) = req.body(()).unwrap().into_parts();
        NamespaceId::from_request_parts(&mut parts, &())
            .await
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn namespace_query_param_beats_the_header() {
        // Load-bearing: session ingest retargets per request via the query
        // string while its client carries a fixed header, so the query must
        // win or every routed write would land in the client's namespace.
        assert_eq!(
            extract_ns("/api/state/main?namespace=ctxone", Some("default")).await,
            "ctxone"
        );
    }

    #[tokio::test]
    async fn namespace_falls_back_to_header_then_default() {
        assert_eq!(
            extract_ns("/api/state/main", Some("ctxone")).await,
            "ctxone"
        );
        assert_eq!(extract_ns("/api/state/main", None).await, "default");
        // An empty value is not a namespace; it must not become one.
        assert_eq!(extract_ns("/api/state/main", Some("   ")).await, "default");
        assert_eq!(
            extract_ns("/api/state/main?namespace=", Some("ctxone")).await,
            "ctxone"
        );
    }

    #[test]
    fn implicit_namespace_warning_is_deduped_per_route() {
        // First hit for a route warns, later ones stay quiet — a polling client
        // must not bury the log.
        assert!(first_time_for_route("/api/test/dedupe/a"));
        assert!(!first_time_for_route("/api/test/dedupe/a"));
        assert!(first_time_for_route("/api/test/dedupe/b"));
    }

    #[tokio::test]
    async fn the_namespace_warning_keeps_routes_not_the_ids_in_paths() {
        use tower::ServiceExt;
        let app: Router = Router::new().route(
            "/api/test/plans/{name}",
            get(|ns: NamespaceId| async move { ns.0 }),
        );
        for name in ["alpha", "beta"] {
            let req = axum::http::Request::get(format!("/api/test/plans/{name}"))
                .body(axum::body::Body::empty())
                .unwrap();
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::OK
            );
        }
        // The route was seen; the paths, which carry names clients choose,
        // weren't kept.
        assert!(!first_time_for_route("/api/test/plans/{name}"));
        assert!(first_time_for_route("/api/test/plans/alpha"));
    }

    #[test]
    fn llm_usage_accepts_cache_creation_alias() {
        // The `ctx` CLI ingest path posts `cache_creation_tokens`; the serde
        // alias must map it onto `cache_create_tokens` so session-sync doesn't
        // silently drop cache-creation tokens.
        let req: LlmUsageRequest = serde_json::from_str(
            r#"{"input_tokens":1,"output_tokens":2,"cache_read_tokens":3,"cache_creation_tokens":42}"#,
        )
        .expect("deserialize with cache_creation_tokens alias");
        assert_eq!(req.cache_create_tokens, 42);
        assert_eq!(req.cache_read_tokens, 3);
    }

    #[test]
    fn llm_usage_accepts_native_cache_create_name() {
        let req: LlmUsageRequest =
            serde_json::from_str(r#"{"input_tokens":1,"output_tokens":2,"cache_create_tokens":7}"#)
                .expect("deserialize with cache_create_tokens");
        assert_eq!(req.cache_create_tokens, 7);
    }

    #[test]
    fn importance_high_maps_to_high_confidence() {
        assert_eq!(importance_to_confidence("high"), 0.95);
    }

    #[test]
    fn importance_medium_maps_to_default_confidence() {
        assert_eq!(importance_to_confidence("medium"), 0.7);
    }

    #[test]
    fn importance_low_maps_to_low_confidence() {
        assert_eq!(importance_to_confidence("low"), 0.4);
    }

    #[test]
    fn importance_unknown_falls_back_to_medium() {
        // An unrecognized importance should not panic or return zero —
        // it defaults to the "medium" confidence so callers can pass
        // any string safely.
        assert_eq!(importance_to_confidence("super-critical"), 0.7);
        assert_eq!(importance_to_confidence(""), 0.7);
    }

    #[test]
    fn timestamp_id_is_nonempty_hex() {
        let id = timestamp_id();
        assert!(!id.is_empty());
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit()),
            "timestamp_id should be hex, got: {}",
            id
        );
    }

    #[test]
    fn timestamp_id_is_unique_across_calls() {
        // Back-to-back calls should not collide at nanosecond resolution.
        // (If two calls land on the same nanosecond we'd be in trouble —
        // the whole point of this ID is uniqueness.)
        let a = timestamp_id();
        // Tiny spin to guarantee clock advances on coarse-clock platforms
        for _ in 0..1000 {
            std::hint::black_box(());
        }
        let b = timestamp_id();
        assert_ne!(a, b, "two calls produced the same id: {}", a);
    }

    #[test]
    fn default_ref_is_main() {
        assert_eq!(default_ref(), "main");
    }

    #[test]
    fn default_merge_description_is_stable() {
        assert_eq!(default_merge_description(), "Merge");
    }

    #[test]
    fn default_forget_reason_is_human_readable() {
        // Not matching exact text — just checking we produce something
        // non-empty that a user would understand in a blame view.
        let r = default_forget_reason();
        assert!(!r.is_empty());
        assert!(r.contains("forgotten") || r.contains("forget"));
    }
}
