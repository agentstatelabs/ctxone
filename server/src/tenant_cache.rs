//! Each tenant's data on a multi-tenant Hub (docs/design/MULTI_TENANT_HUB.md,
//! "Per-tenant state").
//!
//! A [`TenantState`] holds one tenant's data: its repository, its hub tables,
//! its session statistics and its MCP services. A single-tenant Hub has one,
//! made at startup. A multi-tenant Hub keeps a [`TenantCache`]: a tenant opens
//! on its first request, through a [`TenantOpener`], and closes when
//! [`TenantCache::evict_idle`] finds it idle or [`TenantCache::close_refused`]
//! finds its tokens refused. [`TenantCache::spawn_upkeep`] does both, and
//! flushes the open tenants' session statistics, in the background.
//!
//! Handlers reach data only through the request's `TenantState` (`HubState` in
//! [`crate::http`] is built from it), so on a multi-tenant Hub every path to a
//! repository goes through the tenant the auth layer attached to the request.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use agentstategraph::Repository;
use agentstategraph_storage::{
    MemoryStorage, PostgresStorage, RowSecurity, StorageError, TenantPool,
};
use axum::http::{Extensions, StatusCode};
use tracing::{info, warn};

use crate::hub_store::{HubStore, PgStore, pg_error};
use crate::memory_tools::{RecallCache, SessionRegistry};
use crate::tenant::{Tenant, TenantResolver};

/// One tenant's data, and what the Hub keeps for it.
pub struct TenantState {
    pub repo: Arc<Repository>,
    pub sessions: Arc<SessionRegistry>,
    /// Where `sessions` and the project registry are kept. `None` keeps
    /// session statistics in memory and has no project registry.
    pub store: Option<HubStore>,
    /// Merges running in this tenant, keyed by (namespace, target ref).
    pub(crate) merges_in_flight: Arc<Mutex<HashSet<String>>>,
    /// The tenant's MCP services, one per (namespace, session).
    pub(crate) mcp: crate::mcp_http::McpServices,
    /// The last `GET /api/namespaces/summary`, reused for a few seconds.
    pub(crate) namespaces_summary: Mutex<Option<(Instant, serde_json::Value)>>,
    /// The tenant's recall results, for REST and MCP alike.
    pub recall_cache: Arc<RecallCache>,
    /// The tenant's ASD judgment store, opened by its first ASD sync request
    /// ([`crate::asd_sync`]).
    pub(crate) asd: tokio::sync::OnceCell<Arc<Repository>>,
    /// Requests that have reached the tenant, so eviction can tell whether
    /// one arrived while it flushed.
    uses: AtomicU64,
    last_used: Mutex<Instant>,
}

impl TenantState {
    pub fn new(
        repo: Arc<Repository>,
        sessions: Arc<SessionRegistry>,
        store: Option<HubStore>,
    ) -> Self {
        Self {
            repo,
            sessions,
            store,
            merges_in_flight: Arc::default(),
            mcp: Default::default(),
            namespaces_summary: Mutex::new(None),
            recall_cache: Arc::default(),
            asd: tokio::sync::OnceCell::new(),
            uses: AtomicU64::new(0),
            last_used: Mutex::new(Instant::now()),
        }
    }

    /// Write the session statistics to the tenant's store, if it has one.
    /// Blocking.
    pub fn flush(&self) {
        if let Some(store) = &self.store {
            self.sessions.flush(store);
        }
    }

    fn touch(&self) {
        self.uses.fetch_add(1, Ordering::Relaxed);
        *self
            .last_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed()
    }
}

impl std::fmt::Debug for TenantState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantState")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

/// A tenant's data as a [`TenantOpener`] opens it. The cache loads its session
/// statistics from `store`.
pub struct OpenedTenant {
    pub repo: Arc<Repository>,
    pub store: Option<HubStore>,
}

/// Opens tenants' data for a multi-tenant Hub: creates a tenant's data the
/// first time and brings its schema up to date.
pub trait TenantOpener: Send + Sync + std::fmt::Debug {
    /// Open `tenant`. Blocking: [`TenantCache`] calls it off the async
    /// runtime, for one tenant at a time.
    fn open(&self, tenant: &Tenant) -> Result<OpenedTenant, String>;
}

/// The open tenants of a multi-tenant Hub. Cheap to clone; clones share the
/// cache.
#[derive(Clone, Debug)]
pub struct TenantCache {
    inner: Arc<CacheInner>,
}

#[derive(Debug)]
struct CacheInner {
    opener: Arc<dyn TenantOpener>,
    open: RwLock<HashMap<Tenant, Arc<TenantState>>>,
    /// Tenants open one at a time, so requests arriving together for a new
    /// tenant open it once, and [`PostgresTenants`] holds at most one lock
    /// connection beside its pool.
    opening: tokio::sync::Mutex<()>,
}

impl TenantCache {
    pub fn new(opener: Arc<dyn TenantOpener>) -> Self {
        Self {
            inner: Arc::new(CacheInner {
                opener,
                open: RwLock::new(HashMap::new()),
                opening: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// `tenant`'s data, opening it if it isn't open. An error is the
    /// opener's; the next request tries again.
    pub async fn get(&self, tenant: &Tenant) -> Result<Arc<TenantState>, String> {
        if let Some(state) = self.cached(tenant) {
            return Ok(state);
        }
        let _opening = self.inner.opening.lock().await;
        if let Some(state) = self.cached(tenant) {
            return Ok(state);
        }
        let started = Instant::now();
        let opener = self.inner.opener.clone();
        let name = tenant.clone();
        let state = tokio::task::spawn_blocking(move || {
            let opened = opener.open(&name)?;
            let sessions = match &opened.store {
                Some(store) => SessionRegistry::load(store),
                None => SessionRegistry::new(),
            };
            Ok::<_, String>(TenantState::new(
                opened.repo,
                Arc::new(sessions),
                opened.store,
            ))
        })
        .await
        .map_err(|e| format!("opening the tenant failed: {e}"))??;
        let state = Arc::new(state);
        state.touch();
        self.inner
            .open
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(tenant.clone(), state.clone());
        info!(
            tenant = %tenant,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "tenant opened"
        );
        Ok(state)
    }

    fn cached(&self, tenant: &Tenant) -> Option<Arc<TenantState>> {
        let state = self
            .inner
            .open
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(tenant)
            .cloned()?;
        state.touch();
        Some(state)
    }

    /// The tenants open now, sorted.
    pub fn open_tenants(&self) -> Vec<Tenant> {
        let mut tenants: Vec<Tenant> = self
            .inner
            .open
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        tenants.sort();
        tenants
    }

    /// Write every open tenant's session statistics to its store. Blocking.
    pub fn flush_all(&self) {
        let open: Vec<Arc<TenantState>> = self
            .inner
            .open
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for state in open {
            state.flush();
        }
    }

    /// Close the tenants no request has reached for `idle`, after flushing
    /// their session statistics, and return them, sorted. A tenant a request is using
    /// stays open, and so does one a request reached while it flushed.
    /// Blocking: flushing writes to the tenants' stores.
    pub fn evict_idle(&self, idle: Duration) -> Vec<Tenant> {
        self.close_where(|_, state| state.idle_for() >= idle, "idle")
    }

    /// Close the tenants `resolver` no longer admits, after flushing their
    /// session statistics, and return them, sorted. A disabled or deleted
    /// tenant can make no more requests, so this is the last write the Hub
    /// makes for it, and `ctxone-hub tenant purge` waits for it. A request
    /// that got in before keeps its tenant open until the next pass.
    /// Blocking, like [`evict_idle`](Self::evict_idle).
    pub fn close_refused(&self, resolver: &dyn TenantResolver) -> Vec<Tenant> {
        self.close_where(
            |tenant, _| !resolver.admits(tenant),
            "its tokens are refused",
        )
    }

    /// Close the open tenants `close` picks that no request is using.
    fn close_where(
        &self,
        close: impl Fn(&Tenant, &TenantState) -> bool,
        why: &'static str,
    ) -> Vec<Tenant> {
        let open: Vec<(Tenant, Arc<TenantState>, u64)> = self
            .inner
            .open
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(tenant, state)| {
                let uses = state.uses.load(Ordering::Relaxed);
                (tenant.clone(), state.clone(), uses)
            })
            .collect();
        // `close` runs without the lock, so a resolver that takes its time
        // doesn't hold up tenants opening meanwhile. Held only by the cache
        // and `open`, a tenant has no request using it.
        let candidates: Vec<(Tenant, Arc<TenantState>, u64)> = open
            .into_iter()
            .filter(|(tenant, state, _)| Arc::strong_count(state) == 2 && close(tenant, state))
            .collect();
        let mut evicted = Vec::new();
        for (tenant, state, uses) in candidates {
            state.flush();
            let mut open = self
                .inner
                .open
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            // Still the same state, held only by the cache and `state`, and
            // no request since the flush began.
            let untouched = open.get(&tenant).is_some_and(|current| {
                Arc::ptr_eq(current, &state)
                    && Arc::strong_count(&state) == 2
                    && state.uses.load(Ordering::Relaxed) == uses
            });
            if untouched {
                open.remove(&tenant);
                info!(tenant = %tenant, why, "tenant closed");
                evicted.push(tenant);
            }
        }
        evicted.sort();
        evicted
    }

    /// Every `every`, close the tenants `resolver` no longer admits and those
    /// idle for `idle`, and flush the session statistics of the rest, on a
    /// blocking thread. Runs until the runtime stops; flushing when the Hub
    /// stops is the caller's.
    pub fn spawn_upkeep(
        &self,
        every: Duration,
        idle: Duration,
        resolver: Arc<dyn TenantResolver>,
    ) -> tokio::task::JoinHandle<()> {
        let cache = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(every);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await; // the first tick is immediate
            loop {
                interval.tick().await;
                let cache = cache.clone();
                let resolver = resolver.clone();
                // Closing a tenant flushes it, so flush what's still open after.
                let pass = tokio::task::spawn_blocking(move || {
                    cache.close_refused(resolver.as_ref());
                    cache.evict_idle(idle);
                    cache.flush_all();
                });
                if let Err(e) = pass.await {
                    warn!(error = %e, "tenant upkeep failed");
                }
            }
        })
    }
}

/// How often a multi-tenant Hub flushes its open tenants' session statistics
/// and looks for idle ones.
pub const UPKEEP_EVERY: Duration = Duration::from_secs(30);

/// How long a tenant stays open after its last request.
pub const IDLE_AFTER: Duration = Duration::from_secs(30 * 60);

/// Where a request's data comes from.
#[derive(Clone, Debug)]
pub(crate) enum Tenancy {
    /// A single-tenant Hub: every request reaches this one tenant.
    One(Arc<TenantState>),
    /// A multi-tenant Hub: each request reaches its own tenant.
    Many(TenantCache),
}

impl Tenancy {
    /// Whether requests may reach what acts on the Hub machine itself: its
    /// disk, its transcripts and the programs it runs. Only on a single-tenant
    /// Hub, whose user is that machine's; a multi-tenant Hub's requests come
    /// from elsewhere (docs/design/MULTI_TENANT_HUB.md, "What multi-tenant mode
    /// turns off").
    pub(crate) fn machine_local(&self) -> bool {
        matches!(self, Self::One(_))
    }

    /// The tenant of a request the auth layer let through, and its data. A
    /// single-tenant Hub has no tenant to report.
    pub(crate) async fn state_for(
        &self,
        extensions: &Extensions,
    ) -> Result<(Option<Tenant>, Arc<TenantState>), (StatusCode, &'static str)> {
        let cache = match self {
            Self::One(state) => return Ok((None, state.clone())),
            Self::Many(cache) => cache,
        };
        let Some(tenant) = extensions.get::<Tenant>() else {
            // The auth layer gives every request it lets through a tenant, so
            // this request came by a route outside it.
            tracing::error!("a request without a tenant reached tenant data");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "this request has no tenant",
            ));
        };
        match cache.get(tenant).await {
            Ok(state) => Ok((Some(tenant.clone()), state)),
            Err(e) => {
                warn!(tenant = %tenant, error = %e, "couldn't open the tenant");
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "can't open this tenant's data right now; try again",
                ))
            }
        }
    }
}

/// Make a tenant's repository ready to serve: its `main` branch, then the
/// AgentStateGraph and CTXone schemas.
fn prepare(repo: &Repository) -> Result<(), String> {
    repo.init().map_err(|e| format!("init: {e}"))?;
    crate::migrations::migrate_asg(repo).map_err(|e| e.to_string())?;
    crate::migrations::run_migrations(repo).map_err(|e| e.to_string())
}

/// Advisory-lock class for opening a tenant ("ctxt" as bytes): a Hub opening
/// a tenant holds `pg_advisory_lock(OPEN_LOCK_CLASS, hashtext(<tenant>))`.
pub const OPEN_LOCK_CLASS: i32 = 0x6374_7874;

/// How long opening a tenant waits for another Hub that's opening it.
const OPEN_LOCK_TIMEOUT: &str = "30s";

/// The tenant of the storage [`PostgresTenants::connect`] connects with. It
/// isn't a valid tenant name, so no tenant's data is kept under it: it holds
/// only the `default` namespace that connecting creates.
pub const ROOT_TENANT: &str = "_hub";

/// Tenants on one Postgres pool: each gets AgentStateGraph's `for_tenant`
/// storage and [`PgStore::for_tenant`] hub tables, every row carrying its
/// tenant.
pub struct PostgresTenants {
    root: PostgresStorage,
    tables: PgStore,
}

impl std::fmt::Debug for PostgresTenants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresTenants")
            .field("tables", &self.tables)
            .finish_non_exhaustive()
    }
}

impl PostgresTenants {
    /// Tenants on `root`'s pool. Creates the hub tables if they're missing.
    /// `root`'s own tenant serves no data.
    pub fn new(root: PostgresStorage) -> Result<Self, String> {
        let tables = PgStore::new(&root)?;
        Ok(Self { root, tables })
    }

    /// Tenants of the database at `url`, on one pool of at most `pool_size`
    /// connections, connected as [`ROOT_TENANT`].
    pub async fn connect(url: &str, pool_size: usize) -> Result<Self, String> {
        let root = PostgresStorage::connect_tenant_with_pool_size(url, ROOT_TENANT, pool_size)
            .await
            .map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || Self::new(root))
            .await
            .map_err(|e| e.to_string())?
    }

    /// Where this Hub keeps its tenants' ASD judgment stores: AgentStateGraph
    /// tenant `<tenant>.asd` on the same pool ([`crate::asd_sync`]). Blocking.
    pub fn asd_stores(&self) -> Result<crate::asd_sync::AsdStores, String> {
        let root = self
            .root
            .for_tenant(ROOT_TENANT)
            .map_err(|e| e.to_string())?;
        Ok(crate::asd_sync::AsdStores::Postgres {
            root: Arc::new(root),
            fixed: None,
        })
    }

    /// Where row-level security stands on the tenants' database, as this
    /// Hub's role sees it.
    pub fn row_security(&self) -> Result<RowSecurity, StorageError> {
        self.root.row_security()
    }

    /// Wait until no other Hub is opening `tenant`, and keep it that way
    /// while the guard lives.
    fn lock(&self, tenant: &Tenant) -> Result<OpenLock, String> {
        hold_open_lock(&self.root.tenant_pool(), tenant)
    }
}

/// Wait until no Hub is opening `tenant`, on a connection of `pool`'s, and
/// keep any from opening it while the guard lives: what a Hub holds while it
/// opens a tenant, and `ctxone-hub tenant import` while it loads one.
pub(crate) fn hold_open_lock(pool: &TenantPool, tenant: &Tenant) -> Result<OpenLock, String> {
    let pool = pool.clone();
    let name = tenant.as_str().to_owned();
    PostgresStorage::run(async move {
        let pooled = pool.get().await.map_err(|e| e.to_string())?.into_inner();
        // Taken out of the pool, which frees its place there for the
        // migrations. Dropping the guard closes the connection, and
        // closing it releases the lock however the open ended.
        let client = deadpool_postgres::Object::take(pooled);
        client
            .batch_execute(&format!("SET lock_timeout = '{OPEN_LOCK_TIMEOUT}'"))
            .await
            .map_err(|e| pg_error(&e))?;
        client
            .execute(
                "SELECT pg_advisory_lock($1, hashtext($2))",
                &[&OPEN_LOCK_CLASS, &name],
            )
            .await
            .map_err(|e| pg_error(&e))?;
        Ok(OpenLock(client))
    })
}

/// A tenant held for opening: see [`hold_open_lock`].
pub(crate) struct OpenLock(#[allow(dead_code)] deadpool_postgres::ClientWrapper);

impl TenantOpener for PostgresTenants {
    fn open(&self, tenant: &Tenant) -> Result<OpenedTenant, String> {
        let _lock = self
            .lock(tenant)
            .map_err(|e| format!("lock the tenant for opening: {e}"))?;
        let storage = self
            .root
            .for_tenant(tenant.as_str())
            .map_err(|e| e.to_string())?;
        let repo = Repository::new(Box::new(storage));
        prepare(&repo)?;
        let store = HubStore::Postgres(self.tables.for_tenant(tenant.as_str()));
        // Under the open lock, like the migrations (ctx-hub-sync t-001), and
        // then the registry's copy in the personal namespace (t-003).
        crate::project::log_remote_migration(store.canonicalize_remotes());
        crate::project::log_registry_sync(crate::project::sync_personal_registry(&store, &repo));
        Ok(OpenedTenant {
            repo: Arc::new(repo),
            store: Some(store),
        })
    }
}

/// Tenants in memory, for tests and for trying multi-tenant mode out. A
/// tenant's data lasts as long as the process, closed or not. With no store,
/// its session statistics start over when it reopens.
#[derive(Default)]
pub struct MemoryTenants {
    repos: Mutex<HashMap<Tenant, Arc<Repository>>>,
}

impl std::fmt::Debug for MemoryTenants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryTenants").finish_non_exhaustive()
    }
}

impl TenantOpener for MemoryTenants {
    fn open(&self, tenant: &Tenant) -> Result<OpenedTenant, String> {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let repo = match repos.get(tenant) {
            Some(repo) => repo.clone(),
            None => {
                let repo = Repository::new(Box::new(MemoryStorage::new()));
                prepare(&repo)?;
                let repo = Arc::new(repo);
                repos.insert(tenant.clone(), repo.clone());
                repo
            }
        };
        Ok(OpenedTenant { repo, store: None })
    }
}
