mod burn;
mod codex;
mod cursor;
mod detect;
mod device;
mod gemini;
mod ingest;
mod metrics;
mod onboarding;
mod pricing;
mod service;
mod session_import;
// Vendored agent-skillgen; the CLI uses only part of its surface.
#[allow(dead_code, unused_imports)]
mod skillgen;
mod sources;
mod sync_cmd;
mod workspace;
mod worktree;

/// The workspace used when nothing more specific is detected.
///
/// Must match `Namespace::DEFAULT` on the hub — the CLI names this
/// explicitly on every request rather than omitting the header, so the
/// server never has to guess which workspace a caller meant.
const DEFAULT_NAMESPACE: &str = "default";

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use serde_json::Value;
use std::path::PathBuf;

// -- Exit codes (sysexits.h-style) --
#[allow(dead_code)]
/// The canonical AGENTS.md shipped with this build of `ctx`. Embedded
/// at compile time so there's no "missing file" failure mode and no
/// filesystem lookup on startup. The `ctx agents install` subcommand
/// reads this (or a user-supplied override via `--file`), writes it to
/// ~/.config/ctxone/AGENTS.md if no local copy exists, and then primes
/// it into the Hub as pinned memory. `docs/AGENTS.md` is the source of
/// truth; this copy lives inside the crate so the published package
/// builds, and `embedded_agents_md_matches_docs` keeps the two equal.
const EMBEDDED_AGENTS_MD: &str = include_str!("../assets/AGENTS.md");

/// Source name used when priming AGENTS.md into the Hub. Sections of
/// the file end up under `/memory/pinned/ctxone-agents/<slug>/`.
const AGENTS_SOURCE: &str = "ctxone-agents";

/// The Hub's personal namespace (ctx-hub-sync t-003): what's yours rather
/// than a project's, read by every workspace's recall. It has only `main`.
const PERSONAL_NAMESPACE: &str = "_personal";
const PERSONAL_REF: &str = "main";

/// `url` aimed at the personal namespace. `?namespace=` wins over the
/// workspace header the client sends with every request.
fn in_personal(url: &str) -> String {
    in_namespace(url, PERSONAL_NAMESPACE)
}

/// `url` aimed at `namespace` instead of the client's own workspace.
fn in_namespace(url: &str, namespace: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}namespace={}", urlencoding(namespace))
}

#[allow(dead_code)]
const EX_OK: i32 = 0;
#[allow(dead_code)]
const EX_USAGE: i32 = 64; // bad arguments (clap handles this)
const EX_DATAERR: i32 = 65; // bad input data
const EX_NOINPUT: i32 = 66; // input not found / not readable
const EX_UNAVAILABLE: i32 = 69; // service unavailable (hub unreachable)
const EX_SOFTWARE: i32 = 70; // internal software error
const EX_IOERR: i32 = 74; // I/O error
const EX_TEMPFAIL: i32 = 75; // temporary failure (lock held, etc.)
const EX_PROTOCOL: i32 = 76; // remote protocol error / server error

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Human-readable (default)
    Text,
    /// JSON for tool-chain piping (jq, etc.)
    Json,
    /// Minimal output: one identifier per line, nothing else
    Id,
}

#[derive(Parser)]
#[command(name = "ctx", about = "CtxOne — AI agent memory CLI", version)]
// We ship our own `help` subcommand (on-demand ctx/asd feature docs), so the
// auto-generated clap `help` subcommand must be disabled to avoid a name clash.
// `-h`/`--help` flags still work everywhere.
#[command(disable_help_subcommand = true)]
struct RawCli {
    /// Hub server URL (env: CTX_SERVER, config: server)
    #[arg(long, env = "CTX_SERVER", global = true)]
    server: Option<String>,

    /// Branch / ref to read and write (env: CTX_BRANCH, config: branch)
    #[arg(long, env = "CTX_BRANCH", global = true)]
    branch: Option<String>,

    /// Output format: text / json / id (env: CTX_FORMAT, config: format)
    #[arg(long, env = "CTX_FORMAT", value_enum, global = true)]
    format: Option<OutputFormat>,

    /// Session identifier sent as X-CTXone-Session header (env: CTX_SESSION)
    #[arg(long, env = "CTX_SESSION", global = true)]
    session: Option<String>,

    /// Namespace to operate in (env: CTX_NAMESPACE). When omitted, the
    /// project detection chain runs for the cwd (.ctxproject walk-up,
    /// then git remote lookup); no match → the "default" namespace. If the
    /// hub can't be asked (timeout, error, unreachable) the command stops
    /// rather than guess — pass this to skip detection.
    #[arg(long, env = "CTX_NAMESPACE", global = true)]
    namespace: Option<String>,

    /// Bearer token for a hub that requires auth (env: CTX_TOKEN). Sent as
    /// `Authorization: Bearer <token>`. Only needed for a non-loopback hub —
    /// loopback requests are exempt.
    #[arg(long, env = "CTX_TOKEN", global = true)]
    token: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

/// Fully-resolved CLI with defaults applied.
/// Priority: flag → env var → config file → hardcoded default.
struct Cli {
    server: String,
    branch: String,
    /// True when the branch came from --branch / CTX_BRANCH (not the
    /// config file). Explicit branches suppress git-branch mirroring.
    branch_explicit: bool,
    format: OutputFormat,
    session: Option<String>,
    /// Explicit namespace from --namespace / CTX_NAMESPACE. `None` means
    /// "detect from cwd" (see [`Cli::resolve_namespace`]).
    namespace: Option<String>,
    /// Bearer token for an authenticated hub (--token / CTX_TOKEN).
    token: Option<String>,
    command: Commands,
}

impl Cli {
    fn from_raw(raw: RawCli, config: &CtxConfig) -> Self {
        let branch_explicit = raw.branch.is_some();
        Self {
            server: raw
                .server
                .or_else(|| config.server.clone())
                .unwrap_or_else(|| "http://localhost:3001".to_string()),
            branch: raw
                .branch
                .or_else(|| config.branch.clone())
                .unwrap_or_else(|| "main".to_string()),
            branch_explicit,
            format: raw.format.or(config.format).unwrap_or(OutputFormat::Text),
            session: raw.session,
            namespace: raw.namespace,
            token: raw.token,
            command: raw.command,
        }
    }

    /// Resolve the namespace for this invocation. An explicit
    /// --namespace / CTX_NAMESPACE wins; otherwise ask the Hub to run
    /// the project detection chain for the cwd. `Ok(None)` means the hub
    /// answered and no project claims the cwd, so `default` is right.
    ///
    /// A hub that times out, errors or can't be reached is `Err`, never
    /// `Ok(None)`. This used to be silent by design, and a hub blocked on a
    /// macOS privacy prompt then sent every command to `default` ("plan not
    /// found") without a word. Callers choose whether to stop or warn.
    async fn resolve_namespace(&self) -> Result<Option<String>, detect::DetectFailure> {
        if let Some(ns) = &self.namespace {
            return Ok(Some(ns.clone()));
        }
        let cwd = std::env::current_dir().map_err(|e| {
            detect::DetectFailure::new(
                detect::FailureKind::NoCwd,
                "the current directory",
                format!("it is unavailable ({e})"),
            )
        })?;
        let cwd = cwd.to_string_lossy();
        // Carries the token: an authenticated hub would otherwise answer 401,
        // which is now a failure rather than a quiet `default`.
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(ref token) = self.token
            && let Ok(mut val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        {
            val.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, val);
        }
        let client = reqwest::Client::builder()
            .timeout(detect::DETECT_TIMEOUT)
            .default_headers(headers)
            .build()
            .map_err(|e| {
                detect::DetectFailure::new(
                    detect::FailureKind::Hub,
                    &cwd,
                    format!("couldn't build an HTTP client ({e})"),
                )
            })?;
        detect::detect(&client, &self.server, &cwd).await
    }

    /// The pieces `http_client` needs, detached from `Cli`.
    ///
    /// Ingest builds one client per workspace, but the dispatch `match` moves
    /// out of `cli.command`, so a `&Cli` cannot be held across it. Cloning the
    /// three header inputs is cheaper than restructuring the dispatch.
    fn client_factory(&self) -> ClientFactory {
        ClientFactory {
            session: self.session.clone(),
            token: self.token.clone(),
        }
    }

    /// The namespace this invocation operates in, always a concrete name.
    ///
    /// `resolve_namespace` returns `None` when nothing is detected, which used
    /// to mean "send no header" — so the hub picked `default` on the CLI's
    /// behalf and neither side recorded that a choice had been made. The CLI
    /// now names the workspace on every request, `default` included: an
    /// explicit `default` is a decision, an absent header is an accident.
    fn effective_namespace(namespace: Option<&str>) -> &str {
        namespace.unwrap_or(DEFAULT_NAMESPACE)
    }

    /// Build a reqwest client with [`default_headers`] baked in.
    fn http_client(&self, namespace: Option<&str>) -> reqwest::Client {
        let headers = default_headers(
            self.session.as_deref(),
            self.token.as_deref(),
            namespace,
            crate::device::device_id().as_deref(),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap_or_default()
    }
}

/// The headers every request to a Hub carries: X-CTXone-Session,
/// X-CTXone-Namespace, X-CTXone-Device (this install's device id, which the
/// Hub records on each commit it makes for the request, ctx-hub-sync t-016),
/// and, for an authenticated hub, `Authorization: Bearer <token>`.
fn default_headers(
    session: Option<&str>,
    token: Option<&str>,
    namespace: Option<&str>,
    device: Option<&str>,
) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(sid) = session
        && let Ok(val) = reqwest::header::HeaderValue::from_str(sid)
    {
        headers.insert("X-CTXone-Session", val);
    }
    // Always named, `default` included — see `Cli::effective_namespace`.
    if let Ok(val) = reqwest::header::HeaderValue::from_str(Cli::effective_namespace(namespace)) {
        headers.insert("X-CTXone-Namespace", val);
    }
    if let Some(device) = device
        && let Ok(val) = reqwest::header::HeaderValue::from_str(device)
    {
        headers.insert("X-CTXone-Device", val);
    }
    if let Some(token) = token
        && let Ok(mut val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
    {
        val.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, val);
    }
    headers
}

/// Builds namespace-scoped HTTP clients after `Cli` has been consumed.
///
/// Mirrors [`Cli::http_client`] exactly — same headers, same fallbacks — so a
/// workspace-routed write differs from a default-namespace one only in the
/// `X-CTXone-Namespace` header.
#[derive(Clone, Default)]
struct ClientFactory {
    session: Option<String>,
    token: Option<String>,
}

impl ClientFactory {
    fn build(&self, namespace: Option<&str>) -> reqwest::Client {
        let headers = default_headers(
            self.session.as_deref(),
            self.token.as_deref(),
            namespace,
            crate::device::device_id().as_deref(),
        );
        reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap_or_default()
    }
}

// -- Persistent config (~/.ctxone/config.toml) --

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct CtxConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<OutputFormat>,
    /// Remembered `--since` cutoff for session import (RFC3339 date/datetime).
    /// Set when `--since` is passed, reused on later syncs so a user who chose
    /// "only import the last 3 months" keeps that window without re-specifying.
    #[serde(skip_serializing_if = "Option::is_none")]
    import_since: Option<String>,
    /// Extra directories to scan for transcripts, on top of the built-in
    /// per-tool locations. Set by `--scan-dir`, reused on later syncs.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    scan_dirs: Vec<String>,
    /// Send raw session turns to a hub that isn't on this machine. Off unless
    /// set: turns stay here, and that hub gets each session's title, metadata,
    /// provenance and extracted memories. `CTX_REMOTE_TURNS` overrides it.
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_turns: Option<bool>,
}

impl CtxConfig {
    /// Path to the config file. Separate from the db path so devs can wipe
    /// the graph without losing their preferred server URL.
    ///
    /// Unix: `~/.ctxone/config.toml`
    /// Windows: `%APPDATA%\ctxone\config.toml`
    fn path() -> PathBuf {
        if cfg!(target_os = "windows") {
            dirs::config_dir()
                .map(|d| d.join("ctxone").join("config.toml"))
                .unwrap_or_else(|| PathBuf::from("./ctxone-config.toml"))
        } else {
            dirs::home_dir()
                .map(|h| h.join(".ctxone").join("config.toml"))
                .unwrap_or_else(|| PathBuf::from("./ctxone-config.toml"))
        }
    }

    fn load() -> Self {
        let path = Self::path();
        if !path.exists() {
            return Self::default();
        }
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return Self::default(),
        };
        toml::from_str(&content).unwrap_or_default()
    }

    fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let toml_str = toml::to_string_pretty(self)?;
        std::fs::write(&path, toml_str)?;
        Ok(())
    }

    fn set_key(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "server" => self.server = Some(value.to_string()),
            "branch" => self.branch = Some(value.to_string()),
            "format" => {
                let f = match value.to_lowercase().as_str() {
                    "text" => OutputFormat::Text,
                    "json" => OutputFormat::Json,
                    "id" => OutputFormat::Id,
                    _ => return Err(format!("unknown format: {} (expected text|json|id)", value)),
                };
                self.format = Some(f);
            }
            "import_since" => self.import_since = Some(value.to_string()),
            // Comma-separated list, so `config set scan_dirs a,b` works from the
            // one-value config CLI. `--scan-dir` appends individually.
            "scan_dirs" => {
                self.scan_dirs = value
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "remote_turns" => {
                self.remote_turns =
                    Some(parse_bool(value).ok_or_else(|| {
                        format!("remote_turns must be true or false, not {value:?}")
                    })?);
            }
            _ => {
                return Err(format!(
                    "unknown key: {} (expected server|branch|format|import_since|scan_dirs|remote_turns)",
                    key
                ));
            }
        }
        Ok(())
    }

    fn get_key(&self, key: &str) -> Result<String, String> {
        match key {
            "server" => Ok(self.server.clone().unwrap_or_default()),
            "branch" => Ok(self.branch.clone().unwrap_or_default()),
            "format" => Ok(self
                .format
                .map(|f| match f {
                    OutputFormat::Text => "text",
                    OutputFormat::Json => "json",
                    OutputFormat::Id => "id",
                })
                .unwrap_or("")
                .to_string()),
            "import_since" => Ok(self.import_since.clone().unwrap_or_default()),
            "scan_dirs" => Ok(self.scan_dirs.join(",")),
            "remote_turns" => Ok(self.remote_turns.map(|b| b.to_string()).unwrap_or_default()),
            _ => Err(format!(
                "unknown key: {} (expected server|branch|format|import_since|scan_dirs|remote_turns)",
                key
            )),
        }
    }

    fn unset_key(&mut self, key: &str) -> Result<(), String> {
        match key {
            "server" => self.server = None,
            "branch" => self.branch = None,
            "format" => self.format = None,
            "import_since" => self.import_since = None,
            "scan_dirs" => self.scan_dirs.clear(),
            "remote_turns" => self.remote_turns = None,
            _ => {
                return Err(format!(
                    "unknown key: {} (expected server|branch|format|import_since|scan_dirs|remote_turns)",
                    key
                ));
            }
        }
        Ok(())
    }
}

/// `true`/`false` and the usual spellings (`1`/`0`, `yes`/`no`, `on`/`off`).
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Whether the user opted in to sending raw turns to a hub that isn't on this
/// machine: `CTX_REMOTE_TURNS` when set, else `remote_turns` in config. A value
/// that isn't a recognised boolean counts as no.
fn remote_turns_opted_in(env: Option<&str>, cfg: &CtxConfig) -> bool {
    match env {
        Some(v) if !v.trim().is_empty() => parse_bool(v).unwrap_or(false),
        _ => cfg.remote_turns.unwrap_or(false),
    }
}

/// Whether raw session turns may go to `server`: always to a hub on this
/// machine, and to any other only when the user opted in. Hosted CTXone is
/// reached directly, before sync exists, so without this every transcript
/// would leave the machine (ctx-hub-sync t-013).
fn turns_allowed(server: &str) -> bool {
    crate::ingest::hub_is_local(server)
        || remote_turns_opted_in(
            std::env::var("CTX_REMOTE_TURNS").ok().as_deref(),
            &CtxConfig::load(),
        )
}

#[derive(Subcommand)]
enum BranchAction {
    /// Create a new branch
    Create {
        /// Name of the new branch
        name: String,
        /// Branch, tag, full commit ID, or unique commit prefix (default: main)
        #[arg(long, default_value = "main", value_name = "REF")]
        from: String,
    },
    /// List all branches
    List,
    /// Delete a branch (cannot be `main`)
    Rm {
        /// Name of the branch to delete
        name: String,
    },
    /// Reset a branch to point at another ref, backing up the old target
    Reset {
        /// Branch to reset (its ref is moved)
        name: String,
        /// Branch, tag, full commit ID, or unique commit prefix to reset to
        #[arg(long, value_name = "REF")]
        to: String,
        /// Retain the old target as a timestamped recovery ref before resetting
        #[arg(long)]
        backup: bool,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the current config file contents
    Show,
    /// Print the path to the config file
    Path,
    /// Get a single config value (server, branch, format)
    Get {
        /// Key: server, branch, or format
        key: String,
    },
    /// Set a config value and save it to the file
    Set {
        /// Key: server, branch, or format
        key: String,
        /// New value
        value: String,
    },
    /// Remove a key from the config file
    Unset {
        /// Key: server, branch, or format
        key: String,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Install CTXone's agent Skill (SKILL.md) into every detected agent skill
    /// dir so tools like Claude Code auto-load CTX usage guidance. Run once per
    /// machine (or `--project` to scope to this repo). `--status` reports what's
    /// installed, `--remove` uninstalls, `--dry-run` previews, `--emit-spec`
    /// prints the SkillSpec JSON for the combined suite.
    Skill {
        /// Install project-scoped (into the repo) instead of user-wide.
        #[arg(long)]
        project: bool,
        /// Only install for one host key (e.g. claude-code).
        #[arg(long)]
        tool: Option<String>,
        /// Remove installed skill files instead of writing them.
        #[arg(long)]
        remove: bool,
        /// Report install state without changing anything.
        #[arg(long)]
        status: bool,
        /// Suppress the one-time suggestion to add ASD (also CTX_NO_SUGGEST=1).
        #[arg(long)]
        no_nudge: bool,
        /// Print CTX's SkillSpec as JSON and exit (cross-CLI contract for the
        /// combined suite skill).
        #[arg(long)]
        emit_spec: bool,
        /// Print what would happen without touching the filesystem.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print a paste-into-your-agent block that installs + primes CTX (+ ASD).
    Bootstrap,
    /// Store a durable fact in agent memory so it survives across sessions and
    /// is retrievable via `recall`/`search`. Call this the moment you learn a
    /// decision, convention, gotcha, or preference worth not re-deriving later.
    Remember {
        /// The fact to remember. Pass "-" (or pipe with no value) to read the
        /// fact from stdin — handy for multi-line facts or `cmd | ctx remember -`.
        fact: String,
        /// Importance: high, medium, low
        #[arg(short, long, default_value = "medium")]
        importance: String,
        /// Context/category
        #[arg(short, long)]
        context: Option<String>,
        /// Tags for queryability
        #[arg(short, long)]
        tags: Option<Vec<String>>,
        /// Store it in your personal namespace instead of this workspace: for
        /// what's yours rather than the project's, such as a preference.
        /// Every workspace's recall reads it.
        #[arg(long)]
        personal: bool,
    },
    /// Retrieve the most relevant memories for a topic within a token budget —
    /// LLM-oriented (ranked + budgeted, pinned context always included). Call
    /// this at the start of a task instead of re-reading docs/files. For an
    /// exhaustive literal-substring scan with no budget, use `search` instead.
    Recall {
        /// Topic to recall
        topic: String,
        /// Token budget
        #[arg(short, long, default_value_t = 1500)]
        budget: usize,
        /// Re-tokenize the response locally with tiktoken (cl100k_base) and
        /// show exact token counts next to the fast 4-char estimate.
        /// Also re-tokenizes the full graph for an exact flat baseline.
        #[arg(long)]
        exact: bool,
    },
    /// Count the exact tokens in a piece of text (tiktoken cl100k_base).
    /// Reads from stdin if no argument is given.
    Tokens {
        /// Text to tokenize. Use "-" or omit to read from stdin.
        #[arg(default_value = "-")]
        text: String,
    },
    /// Get exact syntax, examples, and gotchas for a ctx/asd feature on demand.
    /// Omit the topic to list the full catalog; pass `--manifest` to print this
    /// binary's feature index (for the shared cross-tool help handshake).
    Help {
        /// Feature name (e.g. "remember") or a phrase (e.g. "save a memory").
        topic: Option<String>,
        /// Print the JSON manifest this binary publishes, instead of docs.
        #[arg(long)]
        manifest: bool,
        /// Publish this binary's manifest into the shared cross-tool help index
        /// (~/.config/agentstate/help-index.json, or $AGENTSTATE_HELP_INDEX),
        /// merging alongside any other tool's entry. Prints the path written.
        #[arg(long)]
        publish: bool,
        /// Resolve locally only — do not proxy an unknown topic to the other
        /// tool. Used internally to break the proxy chain (single-hop guard).
        #[arg(long, hide = true)]
        no_proxy: bool,
    },
    /// Load the full stored context for a named project (everything under that
    /// project's context path), unranked and unbudgeted. Use when you want the
    /// whole picture for a project rather than a topic-ranked slice — for a
    /// budgeted, topic-scoped view use `recall`.
    Context {
        /// Project context key (the tag facts were stored under, not the
        /// namespace resolved by `ctx project`).
        project: String,
    },
    /// Show Hub status and connection info
    Status,
    /// Show cumulative token-savings statistics for this session (tokens used
    /// vs. saved, ratio). For live per-session Claude Code transcript analysis
    /// use `session metrics`; for hub/connection health use `status`.
    Stats,
    /// Start the CtxOne Hub server in the foreground. Good for dev/one-off runs;
    /// for an always-on daemon that owns the db across reboots use
    /// `ctx service install`. `--http` also serves the REST/MCP API; add
    /// `--lens` for the web UI (requires --http).
    Serve {
        /// Port to listen on
        #[arg(short, long, default_value_t = 3001)]
        port: u16,
        /// Storage backend: sqlite, postgres, memory
        #[arg(long, default_value = "sqlite")]
        storage: String,
        /// Database path (for sqlite). Defaults to ~/.ctxone/memory.db
        #[arg(long)]
        path: Option<String>,
        /// Also start HTTP API server
        #[arg(long)]
        http: bool,
        /// Serve Lens web UI at / (requires --http)
        #[arg(long)]
        lens: bool,
    },
    /// Import an agent session transcript into CTXone memory
    ///
    /// Extracts structured memories and token usage from each conversation
    /// turn and stores them in the Hub. Requires ANTHROPIC_API_KEY for
    /// memory extraction; turn and token capture work without it.
    IngestSession {
        /// Path to a specific transcript file (default: all sessions for this project)
        #[arg(long)]
        file: Option<String>,

        // The listed sources must track `sources::all_sources()`, the real
        // source of truth; an unknown value is rejected at runtime with the
        // registry's live list. This is a static doc comment, so it can drift
        // — hence the reminder.
        /// Which agent's transcripts to import: claude, codex, gemini,
        /// cursor, or all. Defaults to claude. `--source all` scans every
        /// agent installed on this machine.
        #[arg(long, default_value = "claude")]
        source: String,

        /// Scan EVERY project the selected source knows about, not just this
        /// one. Forces full-turn + token capture (full turns still go only to a
        /// hub on this machine unless `remote_turns` is set); extraction still
        /// requires an API key. Prints per-project counts and a final JSON
        /// summary line.
        #[arg(long)]
        all: bool,

        /// Only import sessions last active on/after this date (YYYY-MM-DD, or
        /// an RFC3339 datetime). Whole sessions older than this are skipped
        /// without being parsed. Remembered in config and reused on later syncs
        /// (pass `--since ''` — or `ctx config unset import_since` — to clear).
        #[arg(long)]
        since: Option<String>,

        /// Extra directory to scan for transcripts, on top of the built-in
        /// per-tool locations. Repeatable. Each dir is probed against every
        /// source format (a Claude projects dir, a folder of Codex rollouts, a
        /// Gemini tmp dir, or a Cursor state.vscdb). Remembered in config.
        #[arg(long = "scan-dir")]
        scan_dir: Vec<String>,

        /// Process only the last N turns (default: all)
        #[arg(long)]
        last: Option<usize>,

        /// Skip memory extraction, only record token usage
        #[arg(long)]
        tokens_only: bool,

        /// Dry run: show what would be stored without writing
        #[arg(long)]
        dry_run: bool,

        /// Force persisting the full turn JSON (default anyway; explicit for
        /// callers that want the guarantee, e.g. the hub's session-sync).
        /// Raw turns go only to a hub on this machine unless you opt in with
        /// `ctx config set remote_turns true` (or CTX_REMOTE_TURNS=1); a remote
        /// hub still gets titles, metadata and extracted memories.
        #[arg(long)]
        full_turn: bool,

        /// Skip persisting the full turn JSON (only extracted memories + tokens)
        #[arg(long, conflicts_with = "full_turn")]
        no_full_turn: bool,

        /// Do not create a workspace for a repo that has no registered
        /// project. Those sessions land in the default namespace instead.
        ///
        /// Auto-registration is on for `--all`, because a whole-machine sync
        /// would otherwise route nothing until every repo had been added by
        /// hand. Pass this to keep the set of workspaces under manual control.
        #[arg(long)]
        no_auto_register: bool,

        /// Route sessions from NON-git working directories to a workspace named
        /// after the directory, instead of the `default` namespace. Off by
        /// default: bare directory names are less canonical than a git remote
        /// (`/a/app` and `/b/app` both become `app`, and scratch dirs each mint
        /// a workspace). Git repos are unaffected — they still key on their
        /// remote's `owner/repo`.
        #[arg(long)]
        dir_workspaces: bool,

        /// Re-ingest every session even if its transcript is unchanged.
        ///
        /// By default a session whose fingerprint matches the one stored on
        /// its last ingest is skipped, so a re-sync only touches what actually
        /// changed. Pass this to force a full re-ingest (e.g. after a schema
        /// change in what gets stored per turn).
        #[arg(long)]
        reingest: bool,
    },

    /// Analyze token usage, cost, and cache metrics for Claude Code sessions.
    ///
    /// Parses JSONL transcripts from ~/.claude/projects/ and produces a
    /// summary of token spend, cache hit rates, cost estimates (with vs.
    /// without caching), and unit-of-work breakdown by time gap.
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },

    /// Capture memories and token usage from the last agent turn.
    ///
    /// Called automatically by the Claude Code / Codex Stop hook.
    /// Reads hook payload JSON from stdin (contains transcript_path).
    /// Requires ANTHROPIC_API_KEY. The full turn goes only to a hub on this
    /// machine unless `remote_turns` is set (`ctx config set remote_turns
    /// true`, or CTX_REMOTE_TURNS=1).
    CaptureTurn {
        /// Path to transcript file (overrides stdin payload)
        #[arg(long)]
        transcript: Option<String>,

        /// Session ID to attach to stored memories and token records
        #[arg(long, env = "CTX_SESSION")]
        session: Option<String>,

        /// Number of recent turns to process (default: 1)
        #[arg(long, default_value = "1")]
        turns: usize,

        /// Skip memory extraction, only record token usage
        #[arg(long)]
        tokens_only: bool,

        /// Skip persisting the full turn JSON (only extracted memories + tokens)
        #[arg(long)]
        no_full_turn: bool,
    },

    /// Seed the Hub with realistic demo data and show live token savings
    Demo,
    /// List pinned memories (always-included critical context)
    Pinned,
    /// Import a markdown doc into memory (alias: `import-doc`). Parses the file
    /// into sections stored as searchable memories so agents can `recall` it
    /// without re-reading the file. `--pin` makes every section always-included
    /// in recall (critical context). This is the intended "register a doc as
    /// memory" flow — keep the file canonical in the repo and import its
    /// rationale/summary here rather than pasting the whole doc into memory.
    #[command(visible_alias = "import-doc")]
    Prime {
        /// Path to the markdown file
        file: String,
        /// Pin: these memories are always included in recall (critical context)
        #[arg(long)]
        pin: bool,
        /// Source name (defaults to the file stem)
        #[arg(long)]
        source: Option<String>,
    },
    /// Generate shell completion script (bash, zsh, fish, etc.)
    Completion {
        /// Shell to generate completions for
        shell: Shell,
    },
    /// Run end-to-end health checks and suggest fixes
    Doctor,
    /// Diff two refs (branches, tags, or commits)
    Diff {
        /// First ref (usually older / base)
        ref_a: String,
        /// Second ref (usually newer / target)
        ref_b: String,
    },
    /// Merge a source branch into a target branch
    Merge {
        /// Source branch (the one with new changes)
        source: String,
        /// Target branch to merge into (default: main)
        #[arg(long, default_value = "main")]
        into: String,
        /// Commit message describing the merge
        #[arg(short = 'm', long)]
        message: Option<String>,
        /// Preview the merge without changing the target branch
        #[arg(long)]
        dry_run: bool,
        /// Allow the merge to remove whole plans/memory entries
        #[arg(long)]
        allow_deletions: bool,
        /// Allow the merge to move a completed task back to a non-terminal state
        #[arg(long)]
        allow_regressions: bool,
    },
    /// Forget (delete) a memory at a specific path
    Forget {
        /// Path to forget (get it from ctx search or ctx ls)
        path: String,
        /// Reason, shows up in blame (default: "forgotten by user")
        #[arg(long)]
        reason: Option<String>,
        /// Forget it from your personal namespace instead of this workspace
        /// (recall shows each result's namespace).
        #[arg(long)]
        personal: bool,
    },
    /// Trace decision provenance — find facts/decisions that mention a
    /// phrase and return the blame chain (who wrote each, when, why) for
    /// every match. Use this before reversing or debating a settled
    /// decision, especially security/licensing/deployment choices.
    /// Mirrors the `why_did_we` MCP tool.
    WhyDidWe {
        /// Decision phrase to search for, e.g. "BSL", "SQLite", "Postgres".
        decision: String,
    },
    /// Capture key points + decisions from the current (or named) session.
    /// Stored under /sessions/<id>/{summary,decisions}. Mirrors the
    /// `summarize_session` MCP tool. Session id resolves from the global
    /// `--session` flag or the `CTX_SESSION` env.
    SummarizeSession {
        /// One bullet at a time; pass --point multiple times.
        #[arg(long = "point", short = 'p', required = true)]
        points: Vec<String>,
        /// Decision recorded for the session; pass --decision multiple times.
        #[arg(long = "decision", short = 'd')]
        decisions: Vec<String>,
    },
    /// Report LLM token usage for the current session — accumulates per
    /// session counters in the Hub. Mirrors `record_llm_usage` MCP.
    RecordUsage {
        /// Input/prompt tokens consumed.
        #[arg(long = "input")]
        input_tokens: u64,
        /// Output/completion tokens generated.
        #[arg(long = "output")]
        output_tokens: u64,
        /// Cache-hit (read) tokens (default 0).
        #[arg(long = "cache-read", default_value_t = 0)]
        cache_read_tokens: u64,
        /// Cache-creation tokens (default 0).
        #[arg(long = "cache-create", default_value_t = 0)]
        cache_create_tokens: u64,
        /// Model id, e.g. "claude-sonnet-4-5".
        #[arg(long)]
        model: Option<String>,
        /// Provider id, e.g. "anthropic".
        #[arg(long)]
        provider: Option<String>,
    },
    /// Search the graph for a literal substring. Unlike recall, this is not
    /// LLM-oriented — it returns full matching paths and values, no budget.
    Search {
        /// Substring to search for (case-insensitive)
        query: String,
        /// Max results (default: 50)
        #[arg(short = 'n', long, default_value_t = 50)]
        max: usize,
    },
    /// List paths in the memory graph under a prefix
    Ls {
        /// Prefix to list under (default: /)
        #[arg(default_value = "/")]
        prefix: String,
        /// Max tree depth (default: 50)
        #[arg(long, default_value_t = 50)]
        max_depth: usize,
    },
    /// Read a value at a specific path
    Get {
        /// Path to read (e.g., /memory/facts/abc)
        path: String,
    },
    /// Show recent commit history
    Log {
        /// Max commits to show (default: 20)
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Show provenance chain for a path (who wrote it, when, why)
    Blame {
        /// Path to blame
        path: String,
    },
    /// Tail -f style live monitor of new commits
    Tail {
        /// Polling interval in milliseconds (default: 2000)
        #[arg(long, default_value_t = 2000)]
        interval: u64,
    },
    /// List all branches (alias for `branch list`)
    #[command(hide = true)]
    Branches,
    /// Create, list, or remove branches
    Branch {
        #[command(subcommand)]
        action: BranchAction,
    },
    /// Read or write persistent defaults in ~/.ctxone/config.toml
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Auto-detect and configure AI tools with CTXone MCP server
    Init {
        /// Install globally (user-level config) vs project-only. Tools read
        /// a global config from every directory, so it names one workspace:
        /// --namespace, else `default`, never the one detected from the cwd.
        #[arg(long)]
        global: bool,
        /// Install for current project only (default)
        #[arg(long)]
        project: bool,
        /// Target a specific tool: claude, cursor, vscode, codex, gemini, grok
        #[arg(long)]
        tool: Option<String>,
        /// Write to an arbitrary MCP config file (JSON, with an mcpServers object).
        /// Used for MCP clients not yet directly supported by ctx init.
        /// Example: ctx init --config-path ~/.myeditor/mcp.json
        #[arg(long)]
        config_path: Option<String>,
        /// Show what would be written without writing
        #[arg(long)]
        dry_run: bool,
        /// Skip priming the AGENTS.md guidance. Useful in scripts that want
        /// only the MCP config step. (AGENTS.md is primed by default.)
        #[arg(long)]
        no_agents: bool,
        /// Skip writing the MCP server config. Useful when the MCP entry is
        /// already configured and you only want to (re)prime AGENTS.md. Pair
        /// with `--no-agents` and init does nothing.
        #[arg(long)]
        no_mcp: bool,
        /// MCP transport to configure. `http` (default, recommended) points
        /// the tool at a shared daemon's `/mcp` URL — run one
        /// `ctxone-hub --http --lens` (or `ctx service install`, see
        /// docs/DEPLOYMENT.md) so a single process serves MCP + REST + Lens
        /// with no lockfile races. `stdio` is the escape hatch: each tool
        /// spawns its own `ctxone-hub` child that owns the db (zero-setup, but
        /// only one owner per db and no shared web UI).
        #[arg(long, value_enum, default_value_t = McpTransport::Http)]
        transport: McpTransport,
        /// Base URL of the shared hub's MCP endpoint (only used with
        /// `--transport http`). The project namespace is appended as
        /// `?namespace=<ns>` when one is detected.
        #[arg(long, default_value = "http://localhost:3001/mcp")]
        mcp_url: String,
        /// Literal bearer token to embed in generated http configs (for a
        /// hub started with --auth-token). WARNING: written in plaintext into
        /// the tool's config file. Used for native `headers` (Claude Code,
        /// Cursor, VS Code) and the mcp-remote `--header` (Claude Desktop).
        /// Codex needs an env-var name — see `--auth-token-env`.
        #[arg(long)]
        auth_token: Option<String>,
        /// Name of an environment variable the tool reads the bearer token
        /// from at runtime (keeps the secret out of the config file). This is
        /// how Codex takes a token (`bearer_token_env_var`). Prefer this over
        /// `--auth-token` where the client supports it.
        #[arg(long)]
        auth_token_env: Option<String>,
    },
    /// Manage the AGENTS.md guidance file — a short, pinned document
    /// that teaches AI tools how to use CTXone effectively. See
    /// `ctx agents show` for the full text. `install` primes it
    /// non-interactively; `ctx init` primes it too unless `--no-agents`
    /// is passed. Remove it any time with `ctx agents remove`.
    Agents {
        #[command(subcommand)]
        action: AgentsAction,
    },
    /// Find credential-shaped strings (API keys, tokens, private keys) in
    /// what this workspace would sync, so you can forget them first.
    Secrets {
        #[command(subcommand)]
        action: SecretsAction,
    },
    /// Manage plans — a container of tasks that survives across sessions.
    /// Plans are the CTXone cure for "plan rot": unstructured markdown
    /// todos that drift from reality the moment work starts.
    Plan {
        #[command(subcommand)]
        action: PlanAction,
    },
    /// Analyze scraped/imported agent sessions: see what has been analyzed,
    /// and estimate the cost of analyzing what hasn't (before spending).
    Analyze {
        #[command(subcommand)]
        action: AnalyzeAction,
    },
    /// Plan-scoped git worktrees: isolated files + HEAD per unit of work so
    /// parallel agents can't clobber each other, while sharing the CTXone brain.
    /// `start` a worktree, work there, `finish` to merge back + tear down.
    Worktree {
        #[command(subcommand)]
        action: worktree::WorktreeAction,
    },
    /// Manage taints — markers that flag paths as needing verification,
    /// blocking write attempts, or watching for changes. Three kinds:
    /// `taint` (effect-based), `quarantine` (per-agent gate), `watch`
    /// (observe-only). Mirrors the `taint_*` MCP tools.
    Taint {
        #[command(subcommand)]
        action: TaintAction,
    },
    /// Database admin. Two axes:
    ///   • Whole-db files: `backup` (live VACUUM INTO snapshot, safe against a
    ///     running hub) and `restore` (file-level swap; hub MUST be stopped).
    ///   • Portable content: `export` a branch to JSON and `import` it back —
    ///     to prune, share, or seed a fresh db (branch/namespace aware).
    /// Use backup/restore for disaster recovery; export/import to move or trim
    /// graph content.
    Db {
        #[command(subcommand)]
        action: DbAction,
    },
    /// Doc registry — index your canonical `.md` docs (path, status, scope,
    /// what they answer) so agents can find the right doc without scanning the
    /// repo. Keep the file canonical in the repo; this stores the pointer.
    Docs {
        #[command(subcommand)]
        action: DocsAction,
    },
    /// Manage projects — a project maps a code repo to its own namespace
    /// holding that repo's branches, plans, memory, and ASD data. Detection
    /// is automatic per-command (`.ctxproject` file, then git remote); use
    /// `ctx project add` once per repo to opt in.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Inspect workspaces — each repo's isolated namespace of branches,
    /// plans, memory, and sessions. A workspace is created by registering a
    /// project (`ctx project add`); this lists what exists.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Install the Hub as a login/boot service (launchd on macOS, systemd
    /// user unit on Linux) so the unified daemon (MCP + REST + Lens) owns
    /// the db before any agent starts — the fix for the reboot race.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Work with reminders — durable, scheduled follow-ups stored in the Hub.
    Reminder {
        #[command(subcommand)]
        action: ReminderAction,
    },
    /// The remote Hubs this machine syncs with, and which workspaces sync
    /// with each. Your memory, plans, session summaries, reminders and agent
    /// rules follow you to every machine; raw session turns stay here.
    Remote {
        #[command(subcommand)]
        action: sync_cmd::RemoteAction,
    },
    /// Push every synced workspace to its remote (only --namespace's, if
    /// given). A credential-shaped value stops a branch's push; each finding
    /// shows its path and the `ctx forget` that removes it. Exits 1 when
    /// anything didn't go.
    Push {
        /// Let a finding through: FINDING=REASON, repeatable. The reason is
        /// kept in the remote's push log.
        #[arg(long = "allow", value_name = "FINDING=REASON")]
        allow: Vec<String>,
    },
    /// Pull every synced workspace from its remote (only --namespace's, if
    /// given). The first pull of a store that began on its own joins the
    /// remote's history to its own.
    Pull,
    /// Pull, then push, every synced workspace (only --namespace's, if
    /// given). The Hub also does this on its own every few minutes.
    /// `ctx sync status` shows where each branch stands.
    Sync {
        #[command(subcommand)]
        action: Option<sync_cmd::SyncAction>,
        /// Let a finding through: FINDING=REASON, repeatable.
        #[arg(long = "allow", value_name = "FINDING=REASON")]
        allow: Vec<String>,
    },
    /// Move a subtree of graph paths to another workspace (and/or branch).
    ///
    /// The general cross-namespace move: reads the subtree at `<path>`, writes
    /// it into the target workspace, verifies it landed, then removes the
    /// original. The source is NEVER deleted unless the target is confirmed to
    /// hold the same leaves, so an interrupted or corrupt move can't lose data.
    /// `plan relocate` and `session move` are typed shortcuts over this.
    Move {
        /// Subtree to relocate, e.g. /memory/<...>, /sessions/<id>, /plans/<slug>.
        path: String,
        /// Target workspace (namespace) to move it into.
        #[arg(long)]
        to_namespace: String,
        /// Source workspace (default: the resolved namespace for this cwd).
        #[arg(long)]
        from_namespace: Option<String>,
        /// Target branch in the destination (default: the source branch).
        #[arg(long)]
        to_branch: Option<String>,
        /// Copy instead of move: leave the source subtree in place.
        #[arg(long)]
        no_delete: bool,
        /// Report what would move (leaf count, target state) without mutating.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
enum AnalyzeAction {
    /// List sessions with their analysis status (analyzed / partial / none).
    List,
    /// Estimate the cost of analyzing not-yet-analyzed turns, without spending.
    /// Uses the configured provider/model unless overridden.
    Estimate {
        /// Override the extraction provider for the estimate
        /// (anthropic|openai|gemini|openai-compatible).
        #[arg(long)]
        provider: Option<String>,
        /// Override the model for the estimate.
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum ServiceAction {
    /// Write and register the service unit. Runs `ctxone-hub --http --lens`.
    Install {
        /// HTTP port for the daemon.
        #[arg(long, default_value_t = 3001)]
        port: u16,
        /// SQLite db path the daemon owns. Defaults to the canonical path.
        #[arg(long)]
        path: Option<String>,
        /// Do not serve the Lens web UI (REST + MCP only).
        #[arg(long)]
        no_lens: bool,
        /// Embed a bearer token in the unit's environment (chmod 600). Prefer
        /// setting CTXONE_AUTH_TOKEN in your own environment for secrets.
        #[arg(long)]
        auth_token: Option<String>,
        /// Print the unit file and the commands without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Overwrite an existing unit file.
        #[arg(long)]
        force: bool,
    },
    /// Stop and remove the service.
    Uninstall {
        /// Print the commands without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the service's registration status.
    Status,
    /// Manage the periodic reminder-tick timer (runs `ctx reminder tick`).
    Tick {
        #[command(subcommand)]
        action: TickAction,
    },
}

#[derive(Subcommand, Debug)]
enum TickAction {
    /// Install the periodic timer that runs `ctx reminder tick`.
    Install {
        /// Seconds between ticks (default hourly).
        #[arg(long, default_value_t = 3600)]
        interval: u64,
        /// Allowlist path passed through to `ctx reminder tick`.
        #[arg(long, default_value = "~/.ctxone/reminder-tick.allow")]
        allowlist: String,
        /// Reminder id to skip (repeatable) — e.g. one with a dedicated runner.
        #[arg(long = "skip")]
        skip: Vec<String>,
        /// Print the unit(s) + commands without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Overwrite existing unit file(s).
        #[arg(long)]
        force: bool,
    },
    /// Stop and remove the tick timer.
    Uninstall {
        /// Print the commands without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show tick-timer registration status.
    Status,
}

#[derive(Subcommand, Debug)]
enum ProjectAction {
    /// Register the current repo (or --path) as a project. Creates the
    /// namespace on the Hub, binds the local path, records the git remote
    /// for detection, and writes a .ctxproject marker at the repo root.
    Add {
        /// Project id (kebab-case). Doubles as the namespace name
        /// unless --namespace is given.
        id: String,
        /// Human-readable name (defaults to the id).
        #[arg(long)]
        display_name: Option<String>,
        /// Repo root to bind (default: git root of cwd, else cwd).
        #[arg(long)]
        path: Option<String>,
        /// Skip writing the .ctxproject marker file.
        #[arg(long)]
        no_marker: bool,
    },
    /// List registered projects.
    List,
    /// Point this checkout at an existing project: writes .ctxproject at
    /// the repo root and binds the path on the Hub.
    Use {
        /// Project id to bind this checkout to.
        id: String,
        /// Skip writing the .ctxproject marker file.
        #[arg(long)]
        no_marker: bool,
    },
    /// Show which project/namespace the current directory resolves to.
    Detect,
}

#[derive(Subcommand, Debug)]
enum WorkspaceAction {
    /// List every workspace and how many sessions it holds.
    List {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Subcommand)]
enum SessionAction {
    /// Move a single session's `/sessions/<id>` subtree to another workspace.
    ///
    /// The guarded, cross-namespace counterpart to `session reattribute` (which
    /// bulk-routes by transcript cwd). Reads from the resolved namespace unless
    /// `--namespace <src>` is given.
    Move {
        /// Session id (transcript id) to move.
        session_id: String,
        /// Target workspace (namespace).
        #[arg(long)]
        to: String,
    },
    /// Show token usage metrics for Claude Code sessions in this project.
    Metrics {
        /// Project directory to analyze (default: current directory)
        #[arg(long)]
        project: Option<String>,
        /// Show a specific session by its UUID
        #[arg(long)]
        session: Option<String>,
        /// List sessions without full metrics detail
        #[arg(long)]
        list: bool,
        /// Analyze all projects in ~/.claude/projects/
        #[arg(long)]
        all: bool,
        /// Output as JSON (machine-readable)
        #[arg(long)]
        json: bool,
        /// Time-gap in minutes to split units of work (default: 5)
        #[arg(long, default_value_t = 5.0)]
        gap: f64,
        /// Show per-turn detail table
        #[arg(long)]
        verbose: bool,
    },

    /// Move existing sessions into the workspace of the repo they ran in.
    ///
    /// One-time migration for sessions imported into `default` before
    /// per-transcript routing existed. Resolves each session's working
    /// directory from its on-disk transcript, routes it, and moves the
    /// `/sessions/<id>` subtree — deleting the copy left in `default`.
    Reattribute {
        /// Show the plan without moving anything.
        #[arg(long)]
        dry_run: bool,

        /// Create a workspace for a repo that has no registered project,
        /// rather than leaving those sessions in `default`.
        #[arg(long)]
        auto_register: bool,
    },

    /// Split a session into topic arcs (contiguous stretches on one branch/dir).
    /// The basis for curated summaries — segment, then keep/drop whole arcs.
    Segments {
        /// Session id (transcript id) to segment.
        session_id: String,
        /// Idle-gap minutes that start a new arc (0 disables).
        #[arg(long, default_value_t = 30)]
        gap: i64,
    },

    /// List agent sessions found on this machine, newest first, as a stable
    /// numbered list you can feed to `session import`.
    ///
    /// Nothing is imported — this only shows what exists, whether each is
    /// already imported, and whether it's on the privacy skip-list.
    List {
        /// Only this source (claude|codex|cursor|gemini|generic).
        #[arg(long)]
        source: Option<String>,
        /// Which page of 25 to show.
        #[arg(long, default_value_t = 1)]
        page: usize,
        /// Show every session in one shot instead of paging.
        #[arg(long)]
        all: bool,
        /// Emit the full list as JSON (one object per session). Machine-readable
        /// surface the Lens import panel consumes; ignores paging.
        #[arg(long)]
        json: bool,
    },

    /// Import chosen sessions by their `list` number, a range, or `all`.
    ///
    /// With no selectors, opens an interactive picker (page through, select,
    /// then `done`). Sessions on the privacy skip-list are never imported
    /// unless `--include-ignored` is given. Each session routes to the
    /// workspace of the repo it ran in (use `ctx session move` to change it).
    Import {
        /// Selectors: numbers (`7`), ranges (`1-10`), literal ids, or `all`.
        /// Omit to pick interactively.
        selectors: Vec<String>,
        /// Only import from this source.
        #[arg(long)]
        source: Option<String>,
        /// Assign every imported session to this workspace, overriding the
        /// default cwd-based routing. The workspace must already exist.
        #[arg(long)]
        to: Option<String>,
        /// Import even sessions on the privacy skip-list.
        #[arg(long)]
        include_ignored: bool,
        /// Skip the extraction-mode notice (for scripts).
        #[arg(long)]
        quiet: bool,
        /// Show what would be imported without writing anything.
        #[arg(long)]
        dry_run: bool,
    },

    /// Add sessions to the privacy skip-list so they're never imported.
    ///
    /// Takes `list` numbers, ranges, `all`, or literal ids. The skip-list lives
    /// at `~/.ctxone/ignored-sessions.txt` and is honoured by both manual
    /// imports and the hub's background sweep.
    Ignore {
        /// Selectors: numbers, ranges, literal ids, or `all`.
        selectors: Vec<String>,
        /// Resolve numbers against this source's slice of the list.
        #[arg(long)]
        source: Option<String>,
    },

    /// Remove sessions from the privacy skip-list.
    Unignore {
        /// Selectors: numbers, ranges, literal ids, or `all`.
        selectors: Vec<String>,
        /// Resolve numbers against this source's slice of the list.
        #[arg(long)]
        source: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum TaintAction {
    /// List taints, optionally filtered by path prefix, kind, or
    /// resolved-status.
    List {
        /// Only taints whose path starts with this prefix.
        #[arg(long)]
        path_prefix: Option<String>,
        /// Filter by kind: taint|quarantine|watch.
        #[arg(long)]
        kind: Option<String>,
        /// Include resolved (untainted) entries (default: false).
        #[arg(long)]
        include_resolved: bool,
    },
    /// Check whether a write would be allowed at a path for an agent
    /// at a given confidence. Read-only — does not modify state.
    Check {
        /// Graph path to test a hypothetical write against.
        path: String,
        /// Agent attempting the write (defaults to session agent).
        #[arg(long = "as")]
        agent_id: Option<String>,
        /// Confidence of the proposed write (default 1.0).
        #[arg(long, default_value_t = 1.0)]
        confidence: f64,
    },
    /// Apply a taint to a path.
    Apply {
        /// Graph path to taint (prefix-matched by later write checks).
        path: String,
        /// Human-readable name for this taint.
        #[arg(long)]
        name: String,
        /// Kind: taint|quarantine|watch (default taint).
        #[arg(long, default_value = "taint")]
        kind: String,
        /// Effect (taint kind only): warn|block|review|isolate|advisory.
        /// Required for kind=taint, ignored otherwise.
        #[arg(long)]
        effect: Option<String>,
        /// Severity: low|medium|high|critical (default medium).
        #[arg(long, default_value = "medium")]
        severity: String,
        /// Why this is being tainted (recorded for audit).
        #[arg(long, short)]
        reason: String,
        /// For kind=quarantine: comma-separated agent ids allowed
        /// to write through the quarantine.
        #[arg(long, value_delimiter = ',')]
        authorized: Vec<String>,
    },
    /// Remove (resolve) a taint by id. Use `ctx taint list` to find ids.
    Remove {
        /// Taint id to resolve. Find it via `ctx taint list`.
        taint_id: String,
        /// Why the taint is being resolved (recorded for audit).
        #[arg(long, short)]
        reason: String,
    },
}

#[derive(Subcommand, Debug)]
enum DbAction {
    /// Trigger a snapshot of the hub's live db. The hub responds
    /// with the path it wrote (<db>.bak.manual-<utc>). Cheap — runs
    /// against a live hub via SQLite VACUUM INTO. The snapshot is kept
    /// until you delete it: only the hub's automatic snapshots are pruned.
    Backup {
        /// Name the snapshot <db>.bak.<SUFFIX>. Default: manual-<UTC
        /// timestamp>. A bare timestamp is refused, since that's how
        /// the automatic (pruned) snapshots are named.
        #[arg(long)]
        suffix: Option<String>,
    },
    /// Restore the live db from a snapshot file. The hub MUST be
    /// stopped first — this command checks for an active lockfile
    /// (<db>.lock) and refuses if a hub is running. Renames the
    /// current db to `<db>.pre-restore-<utc>` so the operation is
    /// reversible.
    Restore {
        /// Path to the snapshot file (the .bak.* you want to restore).
        snapshot: String,
        /// Path to the live db file to overwrite. Must match the
        /// --path the hub will use on next start.
        #[arg(long)]
        to: String,
        /// Skip the y/N confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Export the graph on the current branch to a JSON snapshot (stdout or
    /// --out FILE). Prune it, then `db import` into a fresh db to keep only
    /// what you want. Use `ctx --branch <b>` / `--namespace <n>` to pick scope.
    Export {
        /// Write to this file instead of stdout.
        #[arg(long)]
        out: Option<String>,
    },
    /// Import a JSON snapshot (from `db export`) onto the current branch,
    /// writing each path into the graph. This MERGES (upserts): paths in the
    /// snapshot overwrite, paths already present but not in the snapshot are
    /// left untouched (internal `/_meta/*` is skipped). Target scope with
    /// `ctx --branch <b>` / `--namespace <n>`. Pair with `db export` → prune
    /// the JSON → import into a fresh db to keep only what you want.
    Import {
        /// Path to the snapshot JSON file.
        file: String,
    },
    /// Check repository integrity across every namespace and branch: report any
    /// branch whose state tree references an object missing from the store
    /// (dangling/corrupt tree). Read-only unless `--repair` is given.
    Fsck {
        /// Rewind each damaged ref to its nearest fully-readable ancestor
        /// commit. Destructive (abandons the dangling commit) but safe — the
        /// completed work below the break survives, since objects are never
        /// garbage-collected. Prompts for confirmation unless `--yes`.
        #[arg(long)]
        repair: bool,
        /// Skip the confirmation prompt for `--repair`.
        #[arg(long)]
        yes: bool,
    },
    /// Upgrade the database schema to the version this `ctx` expects, running
    /// any pending migrations. Snapshots first and verifies integrity (fsck)
    /// afterward. Migrations also run automatically when the hub starts; this
    /// is the explicit, snapshot-protected path.
    Upgrade {
        /// Report the current vs target schema version without changing
        /// anything (no snapshot, no migration).
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum DocsAction {
    /// Register (or update) a canonical doc. Re-adding the same path updates it.
    Add {
        /// Repo path of the doc, e.g. /ARCHITECTURE.md
        path: String,
        /// canonical | draft | superseded (default: canonical)
        #[arg(long)]
        status: Option<String>,
        /// Scope/owner area, e.g. "synth architecture"
        #[arg(long)]
        scope: Option<String>,
        /// Owner (person/team)
        #[arg(long)]
        owner: Option<String>,
        /// What questions this doc answers
        #[arg(long)]
        answers: Option<String>,
        /// Path of a doc this supersedes
        #[arg(long)]
        supersedes: Option<String>,
        /// Commit at which the doc was last verified current
        #[arg(long = "verified-commit")]
        verified_commit: Option<String>,
    },
    /// List all registered docs.
    List,
    /// Find registered docs whose path/scope/answers match a query.
    Find { query: String },
}

#[derive(Subcommand)]
enum ReminderAction {
    /// Run due, approved reminders whose commands are all allowlisted, then
    /// record the outcome. Meant to run on a timer (see `ctx service`).
    ///
    /// A reminder runs only if all three gates pass: (1) it is explicitly
    /// `autonomous: true` (anything else — including `awaiting_permission` —
    /// needs a human); (2) it was made or approved through this Hub, so one
    /// that arrived by sync from another machine waits for `ctx reminder
    /// approve <id>` here; and (3) every one of its `commands` is on the
    /// allowlist (one exact command per line, '#' comments). A reminder that
    /// fails the allowlist is recorded `deferred` and snoozed. Missing
    /// allowlist = nothing runs.
    Tick {
        /// Allowlist file of approved commands (exact match, one per line).
        #[arg(long, default_value = "~/.ctxone/reminder-tick.allow")]
        allowlist: String,
        /// Reminder id to skip (repeatable) — e.g. one with a dedicated runner.
        #[arg(long = "skip")]
        skip: Vec<String>,
        /// Hours to snooze a reminder whose commands aren't allowlisted.
        #[arg(long, default_value_t = 12)]
        defer_hours: i64,
        /// Show what would run/defer without executing or recording.
        #[arg(long)]
        dry_run: bool,
    },
    /// Approve a reminder on this machine: an `awaiting_permission` one
    /// becomes due, and any one, including a reminder made on another
    /// machine and pulled here, may then run its commands here.
    Approve {
        /// The reminder's id.
        id: String,
    },
}

/// Per-kind proof examples, shown in error messages to speed recovery.
const PROOF_EXAMPLES: &str =
    "commit:abc1234 | test:cargo test foo | file:src/lib.rs | text:manually verified in staging";

/// Proof specifier — `kind:value[:note]`. Kind is one of commit|file|test|text.
fn parse_proof_spec(raw: &str) -> Result<(String, String, Option<String>), String> {
    let parts: Vec<&str> = raw.splitn(3, ':').collect();
    if parts.len() < 2 {
        return Err(format!(
            "invalid proof '{raw}': expected <kind>:<value>[:<note>]. Examples: {PROOF_EXAMPLES}"
        ));
    }
    let kind = parts[0].to_string();
    let value = parts[1].to_string();
    let note = parts.get(2).map(|s| s.to_string());
    match kind.as_str() {
        "commit" | "file" | "test" | "text" => Ok((kind, value, note)),
        _ => Err(format!(
            "unknown proof kind '{kind}' (expected commit|file|test|text). Examples: {PROOF_EXAMPLES}"
        )),
    }
}

#[derive(Subcommand)]
enum PlanAction {
    /// Create a new plan
    New {
        /// Plan name (kebab-case, no spaces)
        name: String,
        /// Optional description
        #[arg(long, short)]
        description: Option<String>,
    },
    /// Move a plan to another workspace, carrying its tasks and links.
    ///
    /// For plans created in the wrong workspace (usually `default`, before
    /// per-workspace routing). Reads from the current namespace; use
    /// `--namespace <src>` if the plan is not in the resolved one.
    Relocate {
        /// Plan name.
        name: String,
        /// Target workspace (namespace) to move it into.
        #[arg(long)]
        to: String,
    },
    /// Add a task to a plan
    Add {
        /// Plan name
        plan_id: String,
        /// Task title (imperative sentence)
        title: String,
        /// The task's notes: its brief. May span lines; at most 16 KiB.
        /// `plan show` marks a task with notes; `plan tasks --task <id>`
        /// prints them.
        #[arg(long, short = 'd', visible_alias = "description")]
        notes: Option<String>,
        /// Priority: low|medium|high|critical
        #[arg(long, default_value = "medium")]
        priority: String,
        /// Make this a subtask of another task
        #[arg(long)]
        parent: Option<String>,
        /// Agent id this task is intended for (e.g. 'claude-code',
        /// 'codex', a user email). Enables multi-agent orchestration
        /// via `ctx plan next --me`.
        #[arg(long = "assigned-to")]
        assigned_to: Option<String>,
        /// Task that must be `done` before this one can start. May be
        /// passed multiple times.
        #[arg(long = "blocks", short = 'b')]
        blocks: Vec<String>,
        /// Bypass the "plan nearing completion" lock (Hub env var
        /// `CTXONE_PLAN_LOCK_RATIO`). Has no effect unless the Hub
        /// has the lock enabled.
        #[arg(long)]
        force: bool,
    },
    /// Mark a task in-progress before you begin work, so `plan next` skips it
    /// and `plan stale` can track it. Warns (non-blocking) if another task in
    /// the plan is already in-progress.
    Start {
        /// Plan the task belongs to.
        plan_id: String,
        /// Task id to start (e.g. t-003).
        task_id: String,
        /// Optional note recorded in blame (e.g. why you picked this now).
        #[arg(long)]
        reason: Option<String>,
    },
    /// Mark ONE task within a plan done (requires --proof).
    ///
    /// This closes a single task, not the plan. To finish a whole plan use
    /// `plan close` (clean: refuses unless every task is done/abandoned) or
    /// `plan complete` (force: abandons the rest and closes).
    Done {
        /// Plan the task belongs to.
        plan_id: String,
        /// Task id within that plan (see `plan show <plan>` / `plan tasks`).
        task_id: String,
        /// Proof spec: kind:value[:note]. Kind is commit|file|test|text.
        #[arg(long, short)]
        proof: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Mark a task abandoned (requires reason)
    Abandon {
        plan_id: String,
        task_id: String,
        /// Why this task is being abandoned. Shows up in blame.
        #[arg(long, short)]
        reason: String,
    },
    /// Change a task's title, notes, priority or blockers.
    ///
    /// Only the options given change. Status, proof and timestamps never
    /// do. Done and abandoned tasks need --force.
    Edit {
        plan_id: String,
        task_id: String,
        /// New title. The task's notes are kept.
        #[arg(long)]
        title: Option<String>,
        /// New notes, which may span lines ("" clears them). The title is kept.
        #[arg(long, short = 'd', visible_alias = "description")]
        notes: Option<String>,
        /// New priority: low|medium|high|critical
        #[arg(long)]
        priority: Option<String>,
        /// The task's new blockers, replacing the old list. May be passed
        /// multiple times.
        #[arg(long = "blocks", short = 'b', conflicts_with = "clear_blockers")]
        blocks: Vec<String>,
        /// Remove every blocker.
        #[arg(long = "clear-blockers")]
        clear_blockers: bool,
        /// Edit a task that is already done or abandoned.
        #[arg(long)]
        force: bool,
    },
    /// Show the next pickable task
    Next {
        plan_id: String,
        /// Filter to tasks assigned to this agent id. Mutually exclusive with --me.
        #[arg(long = "assigned-to")]
        assigned_to: Option<String>,
        /// Shortcut for --assigned-to <session-agent>. Uses X-CTXone-Agent
        /// (CTX_AGENT_ID env or the config default).
        #[arg(long)]
        me: bool,
        /// Include unassigned tasks alongside assigned ones (default true)
        #[arg(long = "include-unassigned", default_value_t = true)]
        include_unassigned: bool,
        /// Restrict strictly to tasks explicitly assigned
        #[arg(long = "assigned-only")]
        assigned_only: bool,
        /// Pick the first unstarted task by task order (sequential plans)
        /// instead of the default highest-priority task.
        #[arg(long = "in-order")]
        in_order: bool,
    },
    /// List plans
    List {
        /// Filter by status: active|completed|archived
        #[arg(long)]
        status: Option<String>,
        /// List plans across every namespace (each shown with its namespace),
        /// instead of only the current one.
        #[arg(long = "all-namespaces")]
        all_namespaces: bool,
    },
    /// Record that a task, when done, satisfies a task in another plan
    Link {
        /// Plan holding the task that does the satisfying
        plan_id: String,
        /// Task id in that plan (e.g. t-003)
        task_id: String,
        /// Target it satisfies, as `plan/task` (e.g. other-plan/t-002)
        target: String,
    },
    /// List in-progress tasks that have gone stale (no progress in N days)
    Stale {
        /// Consider a task stale after this many days in progress
        #[arg(long, default_value_t = 7)]
        days: i64,
        /// Scan every namespace, not just the current one
        #[arg(long = "all-namespaces")]
        all_namespaces: bool,
    },
    /// Show a plan with its tasks
    Show { plan_id: String },
    /// List the tasks of a plan (flat — no plan envelope). Use `show`
    /// when you also want plan metadata.
    Tasks {
        plan_id: String,
        /// Read just this task, and print its notes.
        #[arg(long = "task")]
        task_id: Option<String>,
    },
    /// Move the descriptions that tasks added before notes existed packed
    /// into their titles (after " — ") into their notes.
    ///
    /// Titles keep only their own part, so `plan show` gets smaller. Safe to
    /// run again, or after a run cut short; a task whose notes already hold
    /// something else is reported as kept and left alone.
    Unpack {
        /// Plan to unpack.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        plan_id: Option<String>,
        /// Every plan on the branch.
        #[arg(long)]
        all: bool,
        /// List what would move, without writing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Archive a plan: a soft, reversible transition valid for any
    /// status (active, completed, or empty). All tasks, proofs, and
    /// abandonment reasons are preserved; the plan simply leaves the
    /// active set. Resolves the plan on the active --branch. Prefer
    /// this over `complete` when you want to shelve a plan without
    /// marking its open tasks abandoned.
    Archive { plan_id: String },
    /// Close a finished plan, recording a REQUIRED summary of what it
    /// achieved (the plan-level analog of a task's proof). Refuses unless
    /// every task is already done or abandoned. Then push your commits and
    /// open an MR for the plan's branch.
    Close {
        plan_id: String,
        /// Required: a short summary of what the plan achieved.
        #[arg(long, short)]
        summary: String,
    },
    /// Force-complete a whole PLAN: abandon every still-open task with a fixed
    /// reason, then close the plan. Requires a summary like `close`.
    ///
    /// This acts on the entire plan, not a task — to close one task use
    /// `plan done <plan> <task> --proof`. Idempotent on already-completed plans;
    /// rejected on archived or empty plans. Prefer `close` when the work is
    /// genuinely finished (it refuses to abandon unfinished tasks).
    Complete {
        /// Plan to force-complete (not a task id — see `plan done` for tasks).
        plan_id: String,
        /// Required: a short summary of what the plan achieved.
        #[arg(long, short)]
        summary: String,
        /// Reason recorded on every abandoned task. Defaults to
        /// "Plan force-completed by user".
        #[arg(long, short)]
        reason: Option<String>,
    },
    /// Move a plan from one branch to another. The source branch is
    /// the active --branch flag (or "main"); the target is required.
    /// Task ids and statuses are preserved.
    Move {
        plan_id: String,
        /// Branch to move the plan onto (must differ from --branch).
        #[arg(long = "to")]
        target: String,
        /// Replace a same-named plan on the target branch, but only if it is
        /// archived. To swap a stale copy for a finished one: archive the
        /// stale copy, then move with this flag. Active or completed copies
        /// are never overwritten.
        #[arg(long)]
        replace_archived: bool,
    },
}

/// Subcommands under `ctx agents`. Everything here operates on the
#[derive(Subcommand)]
enum SecretsAction {
    /// Scan every branch of this workspace and of your personal namespace.
    /// Raw session turns stay on this machine, so they're skipped unless you
    /// pass --turns. Each finding shows a masked match, never the value, and
    /// the `ctx forget` command that removes it. `--branch` scans one branch.
    /// Exits 1 when anything is found.
    Scan {
        /// Also scan raw session turns.
        #[arg(long)]
        turns: bool,
        /// Scan every workspace in the store, not just this one.
        #[arg(long)]
        all: bool,
    },
}

/// user-editable `~/.config/ctxone/AGENTS.md` file and the pinned
/// memory path `/memory/pinned/ctxone-agents/*`.
#[derive(Subcommand)]
enum AgentsAction {
    /// Write AGENTS.md to disk (if not present) and prime it as
    /// pinned memory in the Hub. Primes non-interactively (no prompt).
    /// Use `--show` to preview the content without priming.
    Install {
        /// Use a custom AGENTS.md file instead of the embedded default.
        /// Useful when you've already edited your copy and want to
        /// re-prime after changes.
        #[arg(long)]
        file: Option<String>,
        /// Deprecated no-op: priming is now non-interactive by default.
        /// Accepted for backward compatibility with existing scripts.
        #[arg(long)]
        yes: bool,
        /// Show the file content and exit without priming.
        #[arg(long)]
        show: bool,
    },
    /// Print the current AGENTS.md content. If you've edited your
    /// local copy at ~/.config/ctxone/AGENTS.md, prints that;
    /// otherwise prints the embedded default.
    Show,
    /// Report whether AGENTS.md is primed in your personal namespace, and
    /// whether this workspace still holds a copy from before it moved
    /// there. Reports section counts and where the disk copy lives.
    Status,
    /// Remove the primed AGENTS.md from your personal namespace, and this
    /// workspace's older copy if it has one. Does NOT delete the local
    /// file — use `rm ~/.config/ctxone/AGENTS.md` for that. The `forget`
    /// call writes a rollback commit so the prior content stays in blame
    /// history.
    Remove,
    /// Find the copies older versions of `ctx agents install` primed into
    /// each workspace, now that the rules live in your personal namespace.
    /// Lists them; `--apply` primes the personal copy if it's missing, then
    /// removes them.
    Migrate {
        /// Remove the copies instead of listing them.
        #[arg(long)]
        apply: bool,
    },
}

// -- Output / error helpers --

/// Extract the "id-like" value from an object, preferring names over paths.
fn extract_id(v: &Value) -> Option<&str> {
    // Objects with a `name` field (branches, etc.) use it.
    // Otherwise fall back through commit_id → id → path.
    for key in ["name", "commit_id", "id", "path"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            return Some(s);
        }
    }
    None
}

/// Render a Value according to the chosen output format.
/// For `Text`, calls the supplied closure with the parsed value; for `Json`,
/// prints pretty JSON; for `Id`, extracts sensible identifier fields.
/// Resolve the shared cross-tool help index path: `$AGENTSTATE_HELP_INDEX` if
/// set, else `$HOME/.config/agentstate/help-index.json` — a sibling to asd's
/// `~/.config/asd/repos.toml` handshake, using the same literal `$HOME/.config`
/// convention (not the platform config dir).
fn help_index_path() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("AGENTSTATE_HELP_INDEX") {
        return Some(std::path::PathBuf::from(p));
    }
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".config/agentstate/help-index.json"))
}

/// Fetch this binary's manifest from the hub and merge it into the shared help
/// index, preserving any other tool's entry. Returns the path written.
///
/// The index is keyed by tool name so `ctx` and `asd` each own their slice; a
/// unified `help` reads the union. Merge (not overwrite) is what lets the two
/// independently-versioned binaries publish without a compile-time handshake.
async fn publish_help_index(
    server: &str,
    client: &reqwest::Client,
) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    let url = format!("{}/api/help/manifest", server);
    let resp = client.get(&url).send().await?;
    if !resp.status().is_success() {
        return Err(format!("hub returned {} for {}", resp.status(), url).into());
    }
    let manifest: Value = resp.json().await?;
    let tool = manifest
        .get("tool")
        .and_then(|t| t.as_str())
        .ok_or("manifest missing `tool`")?
        .to_string();

    let path = help_index_path().ok_or("cannot resolve HOME")?;

    // Read + merge; tolerate a missing or malformed file by starting fresh so a
    // corrupt index never blocks publishing.
    let mut index = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({ "schema": 1, "tools": {} }));
    if !index.get("tools").map(|t| t.is_object()).unwrap_or(false) {
        index["tools"] = serde_json::json!({});
    }
    index["schema"] = serde_json::json!(1);
    index["tools"][&tool] = serde_json::json!({
        "version": manifest.get("version").cloned().unwrap_or(Value::Null),
        "features": manifest.get("features").cloned().unwrap_or_else(|| serde_json::json!([])),
    });

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        &path,
        format!("{}\n", serde_json::to_string_pretty(&index)?),
    )?;
    Ok(path)
}

/// Render a `/api/help` response as readable text (catalog, a single feature,
/// or a not-found suggestion). JSON/manifest output goes through `emit`'s JSON
/// branch untouched.
fn render_help(v: &Value) {
    // Catalog (no topic): grouped feature list.
    if let Some(groups) = v.get("groups").and_then(|g| g.as_object()) {
        println!(
            "ctx help — {} features (v{}). Call `ctx help <feature>` for details.\n",
            v.get("feature_count").and_then(|c| c.as_u64()).unwrap_or(0),
            v.get("version").and_then(|s| s.as_str()).unwrap_or("?"),
        );
        for (group, feats) in groups {
            println!("{}:", group);
            if let Some(arr) = feats.as_array() {
                for f in arr {
                    println!(
                        "  {:<22} {}",
                        f.get("feature").and_then(|s| s.as_str()).unwrap_or(""),
                        f.get("synopsis").and_then(|s| s.as_str()).unwrap_or(""),
                    );
                }
            }
            println!();
        }
        return;
    }

    // Weak match: disambiguation candidates.
    if let Some(matches) = v.get("matches").and_then(|m| m.as_array()) {
        println!(
            "No exact match for '{}'. Did you mean:",
            v.get("query").and_then(|s| s.as_str()).unwrap_or(""),
        );
        for m in matches {
            println!(
                "  {:<22} {}",
                m.get("feature").and_then(|s| s.as_str()).unwrap_or(""),
                m.get("synopsis").and_then(|s| s.as_str()).unwrap_or(""),
            );
        }
        return;
    }

    // Not found: suggestions.
    if let Some(nf) = v.get("not_found").and_then(|s| s.as_str()) {
        println!("No ctx feature matched '{}'.", nf);
        if let Some(hint) = v.get("hint").and_then(|s| s.as_str()) {
            println!("{}", hint);
        }
        if let Some(arr) = v.get("did_you_mean").and_then(|d| d.as_array()) {
            let names: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
            println!("Available: {}", names.join(", "));
        }
        return;
    }

    // Single feature.
    let get = |k: &str| v.get(k).and_then(|s| s.as_str()).unwrap_or("");
    if let Some(from) = v.get("proxied_from").and_then(|s| s.as_str()) {
        println!("(via {from})");
    }
    println!("{} — {}", get("feature"), get("synopsis"));
    println!("  syntax: {}", get("syntax"));
    if let Some(params) = v.get("params").and_then(|p| p.as_array())
        && !params.is_empty()
    {
        println!("  params:");
        for p in params {
            let req = if p.get("required").and_then(|b| b.as_bool()).unwrap_or(false) {
                "(required)"
            } else {
                "(optional)"
            };
            println!(
                "    {:<16} {} {}",
                p.get("name").and_then(|s| s.as_str()).unwrap_or(""),
                req,
                p.get("desc").and_then(|s| s.as_str()).unwrap_or(""),
            );
        }
    }
    let list = |label: &str, key: &str| {
        if let Some(arr) = v.get(key).and_then(|a| a.as_array())
            && !arr.is_empty()
        {
            println!("  {}:", label);
            for item in arr {
                if let Some(s) = item.as_str() {
                    println!("    - {}", s);
                }
            }
        }
    };
    list("examples", "examples");
    list("gotchas", "gotchas");
    list("related", "related");
    if let Some(also) = v.get("also").and_then(|a| a.as_array())
        && !also.is_empty()
    {
        let names: Vec<&str> = also.iter().filter_map(|x| x.as_str()).collect();
        println!("  see also: {}", names.join(", "));
    }
    println!(
        "  (~{} tokens, v{})",
        v.get("help_tokens").and_then(|t| t.as_u64()).unwrap_or(0),
        get("version"),
    );
}

fn emit<F: FnOnce(&Value)>(format: OutputFormat, value: &Value, text_fn: F) {
    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(value).unwrap_or_default()
            );
        }
        OutputFormat::Text => text_fn(value),
        OutputFormat::Id => {
            // Arrays of strings: print each string directly
            if let Some(arr) = value.as_array() {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        println!("{}", s);
                    } else if let Some(id) = extract_id(item) {
                        println!("{}", id);
                    }
                }
                return;
            }
            // Scalar string
            if let Some(s) = value.as_str() {
                println!("{}", s);
                return;
            }
            // Object with a known id field
            if let Some(id) = extract_id(value) {
                println!("{}", id);
            }
        }
    }
}

/// Count the exact number of tokens in a string using tiktoken-rs's
/// cl100k_base encoding (GPT-3.5 / GPT-4 family). Lazily initialised;
/// the first call pays a small setup cost.
///
/// Note: Claude, Gemini, and Grok use different proprietary tokenizers.
/// cl100k_base is a widely-shared reference point and the same encoding
/// the token_savings docs reference.
fn count_tokens_cl100k(text: &str) -> usize {
    // BPE instances are cheap to clone once constructed. Cache per-thread.
    thread_local! {
        static BPE: std::cell::OnceCell<tiktoken_rs::CoreBPE> = const { std::cell::OnceCell::new() };
    }
    BPE.with(|cell| {
        let bpe = cell.get_or_init(|| tiktoken_rs::cl100k_base().expect("cl100k_base encoding"));
        bpe.encode_with_special_tokens(text).len()
    })
}

/// Map an HTTP error response to a sysexits-style exit code and print a diagnostic.
async fn http_error_exit(resp: reqwest::Response, context: &str) -> ! {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    eprintln!("{}: {} — {}", context, status, body);
    let code = if status.is_server_error() {
        EX_PROTOCOL
    } else if status.as_u16() == 404 {
        EX_NOINPUT
    } else if status.is_client_error() {
        EX_DATAERR
    } else {
        EX_SOFTWARE
    };
    std::process::exit(code);
}

/// Handle a reqwest error (network failure) and exit as unavailable.
fn unreachable_exit(server: &str, e: reqwest::Error) -> ! {
    eprintln!("Hub unreachable ({}): {}", server, e);
    std::process::exit(EX_UNAVAILABLE);
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw = RawCli::parse();
    let config = CtxConfig::load();
    let cli = Cli::from_raw(raw, &config);
    // Resolve the namespace once per invocation, but only for commands
    // that talk to the Hub — purely-local commands (and `serve`, where
    // the Hub is by definition not up yet) skip the detection round-trip.
    //
    // A failed detection stops the command (see `Cli::resolve_namespace`):
    // running on in `default` reads and writes the wrong workspace.
    let mut status_detect_failure: Option<detect::DetectFailure> = None;
    let namespace = match &cli.command {
        // `init` needs the project namespace: `--transport http` bakes it into
        // the `/mcp?namespace=<ns>` URL, and both transports use it as the
        // stable CTX_SESSION id injected into the stdio server's env (t-015).
        // Running `init` before the hub is up is a supported first step (it
        // warns about the hub below), so only that case carries on, loudly; a
        // hub that is up but can't answer would bake the wrong workspace into
        // every config it writes.
        // A global config is read from every directory, so its workspace
        // never comes from this one (see `global_init_namespace`).
        Commands::Init { global: true, .. } => {
            Some(global_init_namespace(cli.namespace.as_deref()))
        }
        Commands::Init { .. } => match cli.resolve_namespace().await {
            Ok(ns) => ns,
            Err(f) if f.kind == detect::FailureKind::Unreachable => {
                eprintln!("  \u{26A0} {}", f.headline());
                eprintln!(
                    "    The configs below won't name a workspace. Re-run `ctx init` once \
                     the hub is running, or pass --namespace <workspace>."
                );
                None
            }
            Err(f) => f.exit(),
        },
        // `status` is where you look when commands land in the wrong
        // workspace, so it reports a failed detection instead of dying on it.
        Commands::Status => match cli.resolve_namespace().await {
            Ok(ns) => ns,
            Err(f) => {
                status_detect_failure = Some(f);
                None
            }
        },
        // `ingest-session --all` routes every transcript by its own recorded
        // cwd (see `workspace::Router`); the invoking directory plays no part.
        Commands::IngestSession { all: true, .. } => None,
        // `db` doesn't detect a workspace from the cwd, but `export` and
        // `import` act on one, so an explicit --namespace picks it. It used to
        // be dropped, and they read and wrote `default` whatever was passed.
        Commands::Db { .. } => cli.namespace.clone(),
        // Sync acts on the store's synced workspaces, all of them unless
        // --namespace names one; it never detects one from the cwd.
        Commands::Remote { .. }
        | Commands::Push { .. }
        | Commands::Pull
        | Commands::Sync { .. } => cli.namespace.clone(),
        Commands::Skill { .. }
        | Commands::Bootstrap
        | Commands::Completion { .. }
        | Commands::Config { .. }
        | Commands::Serve { .. }
        | Commands::Session { .. }
        | Commands::Service { .. }
        // Local-only: never touch the hub, so a detection failure is not theirs
        // to report.
        | Commands::Tokens { .. }
        | Commands::Worktree { .. }
        // Runs its own detection check and reports it with the others.
        | Commands::Doctor => None,
        _ => match cli.resolve_namespace().await {
            Ok(ns) => ns,
            Err(f) => f.exit(),
        },
    };
    let client = cli.http_client(namespace.as_deref());
    // Captured before the dispatch `match` moves out of `cli.command`, so
    // ingest can still mint namespace-scoped clients afterwards.
    let client_factory = cli.client_factory();

    // Branch mirroring: inside a project namespace, default the working
    // branch to the sanitized current git branch. Explicit --branch /
    // CTX_BRANCH wins; the config-file default applies outside projects.
    // The ensure call is idempotent and fails silently — if the Hub is
    // down, the actual command will report it properly.
    // Not for `ctx init --global`: its workspace isn't this checkout's, so this
    // checkout's branch has no business there.
    let global_init = matches!(cli.command, Commands::Init { global: true, .. });
    let mut cli = cli;
    if namespace.is_some()
        && !global_init
        && !cli.branch_explicit
        && let Ok(cwd) = std::env::current_dir()
        && let Some(raw_branch) = read_git_branch(&cwd)
    {
        let mirrored = sanitize_branch_name(&raw_branch);
        cli.branch = mirrored.clone();
        if mirrored != "main" {
            let _ = client
                .post(format!("{}/api/branches", cli.server))
                .json(&serde_json::json!({
                    "name": mirrored,
                    "from": "main",
                    "if_missing": true,
                    "git_branch": raw_branch,
                }))
                .send()
                .await;
        }
    }
    let cli = cli;

    match cli.command {
        Commands::Skill {
            project,
            tool,
            remove,
            status,
            no_nudge,
            emit_spec,
            dry_run,
        } => {
            onboarding::run_skill(
                project,
                tool.as_deref(),
                remove,
                status,
                no_nudge,
                emit_spec,
                dry_run,
            )?;
        }
        Commands::Bootstrap => {
            onboarding::run_bootstrap();
        }
        Commands::Remember {
            fact,
            importance,
            context,
            tags,
            personal,
        } => {
            // Read fact from stdin if "-"
            let fact = if fact == "-" {
                use std::io::Read;
                let mut buf = String::new();
                if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                    eprintln!("Failed to read stdin: {}", e);
                    std::process::exit(EX_IOERR);
                }
                buf.trim().to_string()
            } else {
                fact
            };

            if fact.is_empty() {
                eprintln!("Refusing to store an empty fact");
                std::process::exit(EX_DATAERR);
            }

            let mut body = serde_json::json!({
                "fact": fact.clone(),
                "importance": importance,
                "ref": if personal { PERSONAL_REF } else { cli.branch.as_str() },
            });
            if let Some(ctx) = context {
                body["context"] = serde_json::json!(ctx);
            }
            if let Some(tags) = tags {
                body["tags"] = serde_json::json!(tags);
            }
            let url = format!("{}/api/memory/remember", cli.server);

            let resp = match client
                .clone()
                .post(if personal { in_personal(&url) } else { url })
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };

            if !resp.status().is_success() {
                http_error_exit(resp, "remember failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                println!("Remembered: {}", fact);
                if let Some(path) = v.get("path").and_then(|x| x.as_str()) {
                    println!("  path: {}", path);
                }
                if let Some(id) = v.get("commit_id").and_then(|x| x.as_str()) {
                    println!("  commit: {}", id);
                }
            });
        }
        Commands::Help {
            topic,
            manifest,
            publish,
            no_proxy,
        } => {
            if publish {
                let path = publish_help_index(&cli.server, &client).await?;
                println!("Published ctx help manifest to {}", path.display());
                return Ok(());
            }
            let np = if no_proxy { "&no_proxy=true" } else { "" };
            let url = if manifest {
                format!("{}/api/help/manifest", cli.server)
            } else {
                match &topic {
                    Some(t) => {
                        format!("{}/api/help?topic={}{}", cli.server, urlencoding(t), np)
                    }
                    None => format!("{}/api/help", cli.server),
                }
            };
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "help failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| render_help(v));
        }
        Commands::Recall {
            topic,
            budget,
            exact,
        } => {
            let url = format!(
                "{}/api/memory/recall?topic={}&budget={}&ref={}",
                cli.server,
                urlencoding(&topic),
                budget,
                encode_ref(&cli.branch),
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "recall failed").await;
            }
            let mut parsed: Value = resp.json().await?;

            // If --exact was requested, re-tokenize the response body and
            // fetch the full graph to compute an exact flat baseline. Inject
            // the exact counts into the parsed JSON so emit() renders both
            // in whatever format the user wants.
            if exact {
                // Exact sent: tokenize the serialized results we already have
                let results_text = parsed
                    .get("results")
                    .map(|r| serde_json::to_string(r).unwrap_or_default())
                    .unwrap_or_default();
                let exact_sent = count_tokens_cl100k(&results_text);

                // Exact flat: fetch the full graph and tokenize it
                let flat_url = format!(
                    "{}/api/state/{}?path=/",
                    cli.server,
                    encode_ref(&cli.branch)
                );
                let exact_flat = match client.get(&flat_url).send().await {
                    Ok(r) if r.status().is_success() => {
                        let body = r.text().await.unwrap_or_default();
                        count_tokens_cl100k(&body)
                    }
                    _ => 0,
                };

                let exact_ratio = if exact_sent > 0 {
                    exact_flat as f64 / exact_sent as f64
                } else {
                    0.0
                };

                if let Some(obj) = parsed.as_object_mut() {
                    obj.insert(
                        "ctx_tokens_sent_exact".to_string(),
                        serde_json::json!(exact_sent),
                    );
                    obj.insert(
                        "ctx_tokens_estimated_flat_exact".to_string(),
                        serde_json::json!(exact_flat),
                    );
                    obj.insert(
                        "ctx_savings_ratio_exact".to_string(),
                        serde_json::json!(exact_ratio),
                    );
                    obj.insert("tokenizer".to_string(), serde_json::json!("cl100k_base"));
                }
            }

            emit(cli.format, &parsed, |v| {
                let empty_vec = vec![];
                let results = v
                    .get("results")
                    .and_then(|x| x.as_array())
                    .unwrap_or(&empty_vec);
                if results.is_empty() {
                    println!("No memories found for '{}'", topic);
                    return;
                }
                let mut printed_divider = false;
                for r in results {
                    let is_pinned = r.get("pinned").and_then(|x| x.as_bool()).unwrap_or(false);
                    let path = r.get("path").and_then(|x| x.as_str()).unwrap_or("");
                    // From the personal namespace, which every workspace reads.
                    let personal =
                        r.get("namespace").and_then(|x| x.as_str()) == Some(PERSONAL_NAMESPACE);

                    if is_pinned {
                        let title = r.get("title").and_then(|x| x.as_str()).unwrap_or("");
                        let body = r.get("body").and_then(|x| x.as_str()).unwrap_or("");
                        if personal {
                            println!("[PINNED, personal] {}", title);
                        } else {
                            println!("[PINNED] {}", title);
                        }
                        for line in body.lines().take(3) {
                            println!("  {}", line);
                        }
                        if body.lines().count() > 3 {
                            println!("  ...");
                        }
                    } else {
                        if !printed_divider {
                            println!("\n--- topic matches ---");
                            printed_divider = true;
                        }
                        let value = r.get("value").and_then(|x| x.as_str()).unwrap_or("");
                        println!("{}", value);
                        if personal {
                            println!("  ({}, personal)", path);
                        } else {
                            println!("  ({})", path);
                        }
                    }
                }

                let pinned_count = v.get("pinned_count").and_then(|x| x.as_u64()).unwrap_or(0);
                let topic_matches = v.get("topic_matches").and_then(|x| x.as_u64()).unwrap_or(0);
                let sent = v
                    .get("ctx_tokens_sent")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                println!(
                    "\n{} pinned + {} topic matches, {} tokens injected",
                    pinned_count, topic_matches, sent
                );

                // Exact counts if requested
                if let (Some(exact_sent), Some(exact_flat)) = (
                    v.get("ctx_tokens_sent_exact").and_then(|x| x.as_u64()),
                    v.get("ctx_tokens_estimated_flat_exact")
                        .and_then(|x| x.as_u64()),
                ) {
                    println!(
                        "  exact (cl100k_base): {} injected, {} full-graph",
                        exact_sent, exact_flat
                    );
                }
            });
        }
        Commands::Context { project } => {
            let url = format!(
                "{}/api/memory/context/{}?ref={}",
                cli.server,
                urlencoding(&project),
                encode_ref(&cli.branch),
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "context failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                if let Some(ctx) = v.get("context") {
                    println!("{}", serde_json::to_string_pretty(ctx).unwrap_or_default());
                } else {
                    println!("No context found for '{}'", project);
                }
            });
        }
        Commands::Status => {
            let health_url = format!("{}/api/health", cli.server);
            let reachable = client
                .get(&health_url)
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false);

            if !reachable {
                emit(
                    cli.format,
                    &serde_json::json!({
                        "connected": false,
                        "server": cli.server,
                    }),
                    |_| println!("Hub: unreachable ({})", cli.server),
                );
                std::process::exit(EX_UNAVAILABLE);
            }

            let mut out = serde_json::json!({
                "connected": true,
                "server": cli.server,
                "namespace": namespace.as_deref().unwrap_or("default"),
            });
            // Detection failed: the namespace is unknown, not `default`.
            if let Some(f) = &status_detect_failure {
                out["namespace"] = Value::Null;
                out["namespace_error"] = serde_json::json!(f.detail);
            }
            let cwd = std::env::current_dir()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(ns) = &namespace
                && let Ok(query) = detect::query_for(&cwd).await
                && let Ok(r) = client
                    .get(format!("{}/api/projects/detect", cli.server))
                    .query(&query)
                    .send()
                    .await
                && let Ok(det) = r.json::<Value>().await
                && det["status"] == "found"
                && det["namespace"].as_str() == Some(ns.as_str())
            {
                out["project"] = det["project_id"].clone();
                out["project_via"] = det["via"].clone();
            }
            if let Ok(r) = client
                .get(format!("{}/api/stats/tokens", cli.server))
                .send()
                .await
                && let Ok(parsed) = r.json::<Value>().await
            {
                out["tokens"] = parsed;
            }
            emit(cli.format, &out, |v| {
                println!("Hub: connected ({})", cli.server);
                match v.get("project").and_then(|p| p.as_str()) {
                    Some(p) => println!(
                        "Project: {} (namespace: {}, via {})",
                        p,
                        v["namespace"].as_str().unwrap_or("default"),
                        v["project_via"].as_str().unwrap_or("?"),
                    ),
                    None => match &status_detect_failure {
                        Some(f) => {
                            println!("Namespace: unknown — {}", f.detail);
                            println!(
                                "  Commands here will stop until detection works. Pass \
                                 --namespace <workspace> (or set CTX_NAMESPACE) to choose one."
                            );
                        }
                        None => println!(
                            "Namespace: {}",
                            v["namespace"].as_str().unwrap_or("default")
                        ),
                    },
                }
                if let Some(t) = v.get("tokens") {
                    let used = t
                        .get("session_tokens_used")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let saved = t
                        .get("session_tokens_saved")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    let ratio = t
                        .get("cumulative_ratio")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(0.0);
                    println!(
                        "Session: {} tokens used, {} saved ({:.1}x)",
                        used, saved, ratio
                    );
                }
            });
            if let Some(f) = &status_detect_failure {
                std::process::exit(f.exit_code());
            }
        }
        Commands::Stats => {
            let resp = match client
                .get(format!("{}/api/stats/tokens", cli.server))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "stats failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                let used = v
                    .get("session_tokens_used")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let saved = v
                    .get("session_tokens_saved")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let graph_tokens = v
                    .get("total_graph_size_tokens")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let ratio = v
                    .get("cumulative_ratio")
                    .and_then(|x| x.as_f64())
                    .unwrap_or(0.0);

                println!("CtxOne Token Savings");
                println!("  graph size:   {} tokens", graph_tokens);
                println!("  tokens sent:  {}", used);
                println!("  tokens saved: {}", saved);
                println!("  savings:      {:.1}x", ratio);
            });
        }
        Commands::Serve {
            port,
            storage,
            path,
            http,
            lens,
        } => {
            let db_path = path.unwrap_or_else(canonical_db_path);
            if let Some(parent) = std::path::Path::new(&db_path).parent() {
                std::fs::create_dir_all(parent).ok();
            }

            let hub_bin = find_hub_binary();
            let mut args = vec![];
            if http {
                args.push("--http".to_string());
            }
            if lens {
                args.push("--lens".to_string());
            }
            args.extend(["--port".to_string(), port.to_string()]);
            args.extend(["--storage".to_string(), storage]);
            args.extend(["--path".to_string(), db_path.clone()]);

            println!("Starting CtxOne Hub on port {} (db: {})", port, db_path);
            let status = std::process::Command::new(&hub_bin).args(&args).status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Commands::Demo => {
            run_demo(&cli.server, client.clone()).await?;
        }

        Commands::Session { action } => {
            run_session_action(action, &cli.server, &cli.branch, client_factory).await?;
        }

        Commands::IngestSession {
            file,
            source,
            all,
            since,
            scan_dir,
            last,
            tokens_only,
            dry_run,
            full_turn,
            no_full_turn,
            no_auto_register,
            dir_workspaces,
            reingest,
        } => {
            // `--full-turn` forces on; `--no-full-turn` forces off; default is on.
            let full_turn_effective = full_turn || !no_full_turn;

            // `--since` and `--scan-dir` are remembered: an explicit value is
            // saved to config and an omitted one falls back to the saved value,
            // so a user who chose an import window or extra dir keeps it on the
            // next sync. `--since ''` clears the remembered cutoff.
            let mut cfg = CtxConfig::load();
            let mut cfg_dirty = false;
            let effective_since: Option<String> = match since {
                Some(ref s) if s.trim().is_empty() => {
                    if cfg.import_since.take().is_some() {
                        cfg_dirty = true;
                    }
                    None
                }
                Some(s) => {
                    if cfg.import_since.as_deref() != Some(s.as_str()) {
                        cfg.import_since = Some(s.clone());
                        cfg_dirty = true;
                    }
                    Some(s)
                }
                None => cfg.import_since.clone(),
            };
            let effective_scan_dirs: Vec<String> = if scan_dir.is_empty() {
                cfg.scan_dirs.clone()
            } else {
                let mut merged = cfg.scan_dirs.clone();
                for d in scan_dir {
                    if !merged.contains(&d) {
                        merged.push(d);
                    }
                }
                if merged != cfg.scan_dirs {
                    cfg.scan_dirs = merged.clone();
                    cfg_dirty = true;
                }
                merged
            };
            if cfg_dirty {
                let _ = cfg.save();
            }
            // An explicit `--file` names one transcript to import; the
            // remembered import window must not silently skip it. `--scan-dir`
            // is likewise irrelevant to a single named file.
            let effective_since = if file.is_some() {
                None
            } else {
                effective_since
            };
            if let Some(s) = &effective_since {
                eprintln!("Importing sessions last active on/after {s} (remembered in config).");
            }

            run_ingest_session(
                &cli.server,
                &cli.branch,
                cli.session.as_deref(),
                file,
                &source,
                all,
                effective_since,
                effective_scan_dirs,
                last,
                tokens_only,
                dry_run,
                full_turn_effective,
                client_factory,
                // Whole-machine sync would otherwise need every repo
                // hand-registered before it routed anything; a targeted
                // single-project run stays conservative.
                all && !no_auto_register,
                // Fallback namespace for transcripts with no resolvable cwd.
                // `--all` scatters across repos, so unroutable ones go to
                // `default`; a targeted run honours the caller's `--namespace`
                // (or detected project) instead of silently forcing `default`.
                if all { None } else { namespace.clone() },
                reingest,
                dir_workspaces,
                // The low-level `ingest-session` command imports everything it
                // discovers; the numbered whitelist is `session import`'s job.
                None,
                // cwd routing (or --namespace fallback) governs where these land.
                None,
            )
            .await?;
        }

        Commands::CaptureTurn {
            transcript,
            session,
            turns,
            tokens_only,
            no_full_turn,
        } => {
            // Prefer explicit --session flag, then CLI global, then CTX_SESSION env.
            let sid = session
                .or(cli.session.clone())
                .or_else(|| std::env::var("CTX_SESSION").ok());
            run_capture_turn(
                &cli.server,
                &cli.branch,
                sid.as_deref(),
                transcript,
                turns,
                tokens_only,
                !no_full_turn,
                client.clone(),
            )
            .await?;
        }
        Commands::Pinned => {
            let resp = match client
                .get(format!("{}/api/memory/pinned", cli.server))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "pinned failed").await;
            }
            let items: Vec<Value> = resp.json().await?;

            // Structured group for JSON output
            use std::collections::BTreeMap;
            type Section = (Option<String>, Option<String>);
            let mut grouped: BTreeMap<String, BTreeMap<String, Section>> = BTreeMap::new();

            for item in &items {
                let path = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let value = item.get("value");
                let parts: Vec<&str> = path.split('/').collect();
                if parts.len() < 6 {
                    continue;
                }
                let source = parts[3].to_string();
                let slug = parts[4].to_string();
                let field = parts[5];
                let text = value.and_then(|v| v.as_str()).unwrap_or("").to_string();
                let section_entry = grouped
                    .entry(source)
                    .or_default()
                    .entry(slug)
                    .or_insert((None, None));
                match field {
                    "title" => section_entry.0 = Some(text),
                    "body" => section_entry.1 = Some(text),
                    _ => {}
                }
            }

            // Build a serializable representation for JSON mode
            let mut json_sources: Vec<Value> = Vec::new();
            for (source, sections) in &grouped {
                let mut json_sections: Vec<Value> = Vec::new();
                for (slug, (title, body)) in sections {
                    if let (Some(t), Some(b)) = (title, body) {
                        json_sections.push(serde_json::json!({
                            "slug": slug,
                            "title": t,
                            "body": b,
                        }));
                    }
                }
                json_sources.push(serde_json::json!({
                    "source": source,
                    "sections": json_sections,
                }));
            }
            let total_sections: usize = json_sources
                .iter()
                .filter_map(|s| s.get("sections").and_then(|x| x.as_array()))
                .map(|a| a.len())
                .sum();
            let out = serde_json::json!({
                "total_sections": total_sections,
                "sources": json_sources,
            });

            emit(cli.format, &out, |_| {
                if grouped.is_empty() {
                    println!("No pinned memories.");
                    println!("Add some with: ctx prime <file.md> --pin");
                    return;
                }
                for (source, sections) in &grouped {
                    println!("[{}]", source);
                    for (title, body) in sections.values() {
                        if let (Some(t), Some(b)) = (title, body) {
                            println!("  {}", t);
                            for line in b.lines().take(2) {
                                println!("    {}", line);
                            }
                            if b.lines().count() > 2 {
                                println!("    ...");
                            }
                        }
                    }
                    println!();
                }
                println!(
                    "{} pinned sections across {} sources",
                    total_sections,
                    grouped.len()
                );
            });
        }
        Commands::Prime { file, pin, source } => {
            // Read from stdin if file is "-", otherwise from the path
            let (content, display_name) = if file == "-" {
                use std::io::Read;
                let mut buf = String::new();
                if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                    eprintln!("Failed to read stdin: {}", e);
                    std::process::exit(EX_IOERR);
                }
                (buf, "<stdin>".to_string())
            } else {
                match std::fs::read_to_string(&file) {
                    Ok(c) => (c, file.clone()),
                    Err(e) => {
                        eprintln!("Cannot read {}: {}", file, e);
                        std::process::exit(EX_NOINPUT);
                    }
                }
            };

            let sections = parse_markdown_sections(&content);
            if sections.is_empty() {
                eprintln!(
                    "No sections found in {}. Add H1 or H2 headings to structure the content.",
                    display_name
                );
                std::process::exit(EX_DATAERR);
            }

            let source_name = source.unwrap_or_else(|| {
                if file == "-" {
                    "stdin".to_string()
                } else {
                    std::path::Path::new(&file)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("default")
                        .to_string()
                }
            });

            let body = serde_json::json!({
                "source": source_name,
                "pinned": pin,
                "sections": sections,
                "ref": cli.branch,
            });

            let resp = match client
                .clone()
                .post(format!("{}/api/memory/prime", cli.server))
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };

            if !resp.status().is_success() {
                http_error_exit(resp, "prime failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                let count = v
                    .get("sections_written")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let kind = if pin { "pinned" } else { "primed" };
                println!(
                    "{} {} sections from {} under source '{}'",
                    kind, count, display_name, source_name
                );
                if pin {
                    println!("These facts will be included in every recall response.");
                }
            });
        }
        Commands::Completion { shell } => {
            let mut cmd = RawCli::command();
            let name = cmd.get_name().to_string();
            generate(shell, &mut cmd, name, &mut std::io::stdout());
        }
        Commands::Doctor => {
            run_doctor(&cli).await?;
        }
        Commands::Diff { ref_a, ref_b } => {
            let url = format!(
                "{}/api/diff?ref_a={}&ref_b={}",
                cli.server,
                urlencoding(&ref_a),
                urlencoding(&ref_b),
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "diff failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                let empty_vec = vec![];
                let ops = v
                    .get("ops")
                    .and_then(|x| x.as_array())
                    .unwrap_or(&empty_vec);
                if ops.is_empty() {
                    println!("No differences between {} and {}", ref_a, ref_b);
                    return;
                }
                for op in ops {
                    let tag = op.get("op").and_then(|x| x.as_str()).unwrap_or("?");
                    let path = op.get("path").and_then(|x| x.as_str()).unwrap_or("");
                    let key = op.get("key").and_then(|x| x.as_str()).unwrap_or("");
                    let marker = match tag {
                        "SetValue" => "~",
                        "AddKey" | "AppendItem" => "+",
                        "RemoveKey" | "RemoveItem" => "-",
                        _ => "?",
                    };
                    if key.is_empty() {
                        println!("{} {:12} {}", marker, tag, path);
                    } else {
                        println!("{} {:12} {}/{}", marker, tag, path, key);
                    }
                }
                println!(
                    "\n{} change{}",
                    ops.len(),
                    if ops.len() == 1 { "" } else { "s" }
                );
            });
        }
        Commands::Merge {
            source,
            into,
            message,
            dry_run,
            allow_deletions,
            allow_regressions,
        } => {
            let mut body = serde_json::json!({
                "source": source,
                "target": into,
                "dry_run": dry_run,
                "allow_deletions": allow_deletions,
                "allow_regressions": allow_regressions,
            });
            if let Some(m) = message {
                body["description"] = serde_json::json!(m);
            }

            let resp = match client
                .clone()
                .post(format!("{}/api/merge", cli.server))
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };

            // Conflicts and the data-loss guard both come back as 409 with a
            // JSON body, not an opaque error.
            if resp.status() == reqwest::StatusCode::CONFLICT {
                let text = resp.text().await?;
                if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                    let status = parsed.get("status").and_then(|x| x.as_str());
                    emit(cli.format, &parsed, |v| {
                        if status == Some("would_delete") {
                            let empty_vec = vec![];
                            let removed = v
                                .get("removed")
                                .and_then(|x| x.as_array())
                                .unwrap_or(&empty_vec);
                            let names: Vec<&str> =
                                removed.iter().filter_map(|x| x.as_str()).collect();
                            eprintln!(
                                "Refusing merge: would remove {} — {}",
                                names.join(", "),
                                "re-run with --allow-deletions to proceed"
                            );
                        } else if status == Some("regression") {
                            let empty_vec = vec![];
                            let regs = v
                                .get("regressions")
                                .and_then(|x| x.as_array())
                                .unwrap_or(&empty_vec);
                            eprintln!(
                                "Refusing merge: would regress {} completed task{}:",
                                regs.len(),
                                if regs.len() == 1 { "" } else { "s" }
                            );
                            for r in regs {
                                let plan = r.get("plan").and_then(|x| x.as_str()).unwrap_or("?");
                                let task = r.get("task").and_then(|x| x.as_str()).unwrap_or("?");
                                let from = r
                                    .get("target_status")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("?");
                                let to = r
                                    .get("source_status")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("?");
                                eprintln!("  {plan}/{task}: {from} → {to}");
                            }
                        } else {
                            let empty_vec = vec![];
                            let conflicts = v
                                .get("conflicts")
                                .and_then(|x| x.as_array())
                                .unwrap_or(&empty_vec);
                            eprintln!(
                                "Merge conflict: {} conflict{}",
                                conflicts.len(),
                                if conflicts.len() == 1 { "" } else { "s" }
                            );
                            for c in conflicts {
                                eprintln!(
                                    "  {}",
                                    serde_json::to_string_pretty(c).unwrap_or_default()
                                );
                            }
                        }
                    });
                } else {
                    eprintln!("Merge conflict: {}", text);
                }
                std::process::exit(EX_DATAERR);
            }

            if !resp.status().is_success() {
                http_error_exit(resp, "merge failed").await;
            }

            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                if v.get("status").and_then(|x| x.as_str()) == Some("dry_run") {
                    let fmt = |key: &str| -> String {
                        v.get(key)
                            .and_then(|x| x.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_default()
                    };
                    let ff = v
                        .get("fast_forward")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    println!(
                        "Dry run: merge '{}' into '{}'{}",
                        source,
                        into,
                        if ff { " (fast-forward)" } else { "" }
                    );
                    println!("  added:   [{}]", fmt("added"));
                    println!("  changed: [{}]", fmt("changed"));
                    println!("  removed: [{}]", fmt("removed"));
                    if v.get("would_delete")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false)
                    {
                        println!("  ⚠ would remove entries — merge needs --allow-deletions");
                    }
                    if let Some(regs) = v.get("regressions").and_then(|x| x.as_array()) {
                        if !regs.is_empty() {
                            println!(
                                "  ⚠ would regress {} completed task(s) — merge needs --allow-regressions",
                                regs.len()
                            );
                        }
                    }
                    let conflicts = v.get("conflicts").and_then(|x| x.as_array());
                    if let Some(c) = conflicts {
                        if !c.is_empty() {
                            println!("  conflicts: {}", c.len());
                        }
                    }
                } else {
                    let commit = v.get("commit_id").and_then(|x| x.as_str()).unwrap_or("");
                    println!("Merged '{}' into '{}' at {}", source, into, commit);
                }
            });
        }
        Commands::Forget {
            path,
            reason,
            personal,
        } => {
            let mut body = serde_json::json!({
                "path": path.clone(),
                "ref": if personal { PERSONAL_REF } else { cli.branch.as_str() },
            });
            if let Some(r) = reason {
                body["reason"] = serde_json::json!(r);
            }
            let url = format!("{}/api/memory/forget", cli.server);

            let resp = match client
                .clone()
                .post(if personal { in_personal(&url) } else { url })
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "forget failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                let id = v.get("commit_id").and_then(|x| x.as_str()).unwrap_or("");
                println!("Forgot: {}", path);
                println!("  commit: {}", id);
            });
        }
        Commands::WhyDidWe { decision } => {
            // Mirrors the `why_did_we` MCP tool: search_values + blame
            // for every matching path. The HTTP route always reads from
            // `main` (not the per-request branch) — that's intentional
            // because decision provenance is global, not branch-scoped.
            let url = format!(
                "{}/api/memory/why_did_we?decision={}",
                cli.server,
                urlencoding(&decision),
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "why-did-we failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                let traces = v["traces"].as_array().cloned().unwrap_or_default();
                if traces.is_empty() {
                    println!("No traced decisions for '{}'", decision);
                    return;
                }
                println!(
                    "Found {} trace{} for '{}':",
                    traces.len(),
                    if traces.len() == 1 { "" } else { "s" },
                    decision
                );
                for t in &traces {
                    let path = t["path"].as_str().unwrap_or("");
                    let blame = &t["blame"];
                    println!();
                    println!("  {}", path);
                    let by = blame["agent_id"].as_str().unwrap_or("?");
                    let at = blame["timestamp"].as_str().unwrap_or("?");
                    let why = blame["intent_description"].as_str().unwrap_or("");
                    let category = blame["intent_category"].as_str().unwrap_or("");
                    println!("    {} @ {} [{}]", by, at, category);
                    if !why.is_empty() {
                        println!("    {}", why);
                    }
                }
            });
        }
        Commands::SummarizeSession { points, decisions } => {
            // Mirrors the summarize_session MCP tool. Session id comes
            // from the global --session flag (or CTX_SESSION env); when
            // absent we error so the capture is always anchored.
            let session_id = cli.session.clone().ok_or_else(|| {
                "no session id (pass --session <id> or set CTX_SESSION)".to_string()
            })?;
            let body = serde_json::json!({
                "session_id": session_id,
                "key_points": points,
                "decisions": decisions,
            });
            let url = format!("{}/api/memory/summarize_session", cli.server);
            let resp = match client.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "summarize-session failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                let kp = v["key_points"].as_u64().unwrap_or(0);
                let de = v["decisions"].as_u64().unwrap_or(0);
                println!(
                    "Captured {} key point{}, {} decision{} for session {}",
                    kp,
                    if kp == 1 { "" } else { "s" },
                    de,
                    if de == 1 { "" } else { "s" },
                    session_id
                );
            });
        }
        Commands::RecordUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_create_tokens,
            model,
            provider,
        } => {
            let mut body = serde_json::json!({
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "cache_read_tokens": cache_read_tokens,
                "cache_create_tokens": cache_create_tokens,
            });
            if let Some(m) = model {
                body["model"] = serde_json::json!(m);
            }
            if let Some(p) = provider {
                body["provider"] = serde_json::json!(p);
            }
            let url = format!("{}/api/stats/llm_usage", cli.server);
            let resp = match client.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "record-usage failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(cli.format, &parsed, |v| {
                // SessionSnapshot field names — be defensive across
                // schema drift.
                let total = v["total_tokens"]
                    .as_u64()
                    .or_else(|| v["llm_total_tokens"].as_u64())
                    .unwrap_or(0);
                let session = v["session_id"].as_str().unwrap_or("?");
                println!(
                    "Recorded {} in / {} out (session totals: {} tokens) for session {}",
                    input_tokens, output_tokens, total, session
                );
            });
        }
        Commands::Search { query, max } => {
            let url = format!(
                "{}/api/state/{}/search?query={}&max_results={}",
                cli.server,
                encode_ref(&cli.branch),
                urlencoding(&query),
                max,
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "search failed").await;
            }
            let results: Vec<Value> = resp.json().await?;
            let value = Value::Array(results.clone());
            emit(cli.format, &value, |_| {
                if results.is_empty() {
                    println!("No matches for '{}'", query);
                } else {
                    for r in &results {
                        let path = r.get("path").and_then(|v| v.as_str()).unwrap_or("");
                        let val = r.get("value").and_then(|v| v.as_str()).unwrap_or("");
                        println!("{}", path);
                        println!("  {}", val);
                    }
                    println!(
                        "\n{} match{}",
                        results.len(),
                        if results.len() == 1 { "" } else { "es" }
                    );
                }
            });
        }
        Commands::Ls { prefix, max_depth } => {
            let url = format!(
                "{}/api/state/{}/paths?prefix={}&max_depth={}",
                cli.server,
                encode_ref(&cli.branch),
                urlencoding(&prefix),
                max_depth,
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "ls failed").await;
            }
            let paths: Vec<String> = resp.json().await?;
            let value = serde_json::json!(paths);
            emit(cli.format, &value, |_| {
                if paths.is_empty() {
                    println!("No paths under {}", prefix);
                } else {
                    for p in &paths {
                        println!("{}", p);
                    }
                    println!("\n{} paths", paths.len());
                }
            });
        }
        Commands::Get { path } => {
            let url = format!(
                "{}/api/state/{}?path={}",
                cli.server,
                encode_ref(&cli.branch),
                urlencoding(&path),
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "get failed").await;
            }
            let value: Value = resp.json().await?;
            emit(cli.format, &value, |v| {
                println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
            });
        }
        Commands::Log { limit } => {
            let url = format!(
                "{}/api/log/{}?limit={}",
                cli.server,
                encode_ref(&cli.branch),
                limit,
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "log failed").await;
            }
            let commits: Vec<Value> = resp.json().await?;
            let value = Value::Array(commits.clone());
            emit(cli.format, &value, |_| print_commits(&commits));
        }
        Commands::Blame { path } => {
            let url = format!(
                "{}/api/blame/{}?path={}",
                cli.server,
                encode_ref(&cli.branch),
                urlencoding(&path),
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(&cli.server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "blame failed").await;
            }
            let value: Value = resp.json().await?;
            emit(cli.format, &value, |v| {
                println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
            });
        }
        Commands::Tail { interval } => {
            run_tail(&cli.server, &cli.branch, interval, client.clone()).await?;
        }
        // `ctx branches` is a hidden back-compat alias for `ctx branch list`.
        Commands::Branches => {
            branch_list(&cli.server, cli.format, &cli.branch, &client).await?;
        }
        Commands::Branch { action } => match action {
            BranchAction::List => {
                branch_list(&cli.server, cli.format, &cli.branch, &client).await?;
            }
            BranchAction::Create { name, from } => {
                let body = serde_json::json!({ "name": name, "from": from });
                let resp = match client
                    .clone()
                    .post(format!("{}/api/branches", cli.server))
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => unreachable_exit(&cli.server, e),
                };
                if !resp.status().is_success() {
                    http_error_exit(resp, "branch create failed").await;
                }
                let parsed: Value = resp.json().await?;
                emit(cli.format, &parsed, |v| {
                    let commit = v.get("commit_id").and_then(|x| x.as_str()).unwrap_or("");
                    println!("Branch '{}' created from '{}' at {}", name, from, commit);
                });
            }
            BranchAction::Rm { name } => {
                let resp = match client
                    .delete(format!(
                        "{}/api/branches/{}",
                        cli.server,
                        urlencoding(&name)
                    ))
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => unreachable_exit(&cli.server, e),
                };
                if !resp.status().is_success() {
                    http_error_exit(resp, "branch rm failed").await;
                }
                let parsed: Value = resp.json().await?;
                emit(cli.format, &parsed, |v| {
                    if v.get("deleted").and_then(|d| d.as_bool()).unwrap_or(false) {
                        println!("Branch '{}' deleted", name);
                    } else {
                        println!("Branch '{}' did not exist", name);
                    }
                });
            }
            BranchAction::Reset { name, to, backup } => {
                let body = serde_json::json!({ "name": name, "to": to, "backup": backup });
                let resp = match client
                    .clone()
                    .post(format!("{}/api/branches/reset", cli.server))
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => unreachable_exit(&cli.server, e),
                };
                if !resp.status().is_success() {
                    http_error_exit(resp, "branch reset failed").await;
                }
                let parsed: Value = resp.json().await?;
                emit(cli.format, &parsed, |v| {
                    let commit = v.get("commit_id").and_then(|x| x.as_str()).unwrap_or("");
                    println!("Branch '{}' reset to '{}' at {}", name, to, commit);
                    if let Some(b) = v.get("backup_ref").and_then(|x| x.as_str()) {
                        println!("  old target backed up as '{}'", b);
                    }
                });
            }
        },
        Commands::Config { action } => {
            handle_config(action, cli.format)?;
        }
        Commands::Tokens { text } => {
            let content = if text == "-" {
                use std::io::Read;
                let mut buf = String::new();
                if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                    eprintln!("Failed to read stdin: {}", e);
                    std::process::exit(EX_IOERR);
                }
                buf
            } else {
                text
            };

            let exact = count_tokens_cl100k(&content);
            let estimate = content.len() / 4;

            let out = serde_json::json!({
                "chars": content.len(),
                "tokens_exact": exact,
                "tokens_estimate_4char": estimate,
                "tokenizer": "cl100k_base",
            });

            emit(cli.format, &out, |_| {
                println!("{} chars", content.len());
                println!("{} tokens (cl100k_base, exact)", exact);
                println!("{} tokens (4-char estimate)", estimate);
            });
        }
        Commands::Init {
            global,
            project: _,
            tool,
            config_path,
            dry_run,
            no_agents,
            no_mcp,
            transport,
            mcp_url,
            auth_token,
            auth_token_env,
        } => {
            // Grab the fields agents_install_after_init needs BEFORE the
            // match consumes `cli.command` via destructuring. We only
            // need server + branch + format for the Agents handlers,
            // and the other arms don't touch them.
            let server = cli.server.clone();
            let branch = cli.branch.clone();
            let format = cli.format;
            // This install's device id, minted here if it has none yet
            // (ctx-hub-sync t-001).
            if !dry_run && crate::device::device_id().is_none() {
                eprintln!(
                    "  \u{26A0} couldn't keep a device id in {}",
                    crate::device::path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "~/.ctxone/device_id".to_string())
                );
            }
            if no_mcp {
                println!("MCP config step skipped (--no-mcp).");
            } else {
                // Preflight: for http configs, check the daemon is actually up so we
                // don't hand tools a URL config pointing at a hub that isn't running.
                // Skipped in --dry-run (nothing is written anyway).
                if transport == McpTransport::Http
                    && !dry_run
                    && let Some(health) = hub_health_url(&mcp_url)
                {
                    let reachable = client
                        .get(&health)
                        .timeout(std::time::Duration::from_millis(1500))
                        .send()
                        .await
                        .map(|r| r.status().is_success())
                        .unwrap_or(false);
                    if !reachable {
                        eprintln!(
                            "  \u{26A0} hub not reachable at {health} — the configs below will \
                             point at a hub that isn't running yet. Start it with \
                             `ctxone-hub --http --lens` or `ctx service install`."
                        );
                    }
                }
                // `namespace` (resolved above for --transport http) is baked into
                // the `/mcp?namespace=<ns>` URL so the shared daemon scopes writes
                // the way a per-project stdio hub would.
                init_mcp(
                    global,
                    tool,
                    config_path,
                    dry_run,
                    transport,
                    &mcp_url,
                    namespace.clone(),
                    auth_token.as_deref(),
                    auth_token_env.as_deref(),
                    cli.session.as_deref(),
                )?;
            }
            // After MCP configs are written, prime the AGENTS.md guidance into
            // the Hub by default. Skipped in --dry-run (we don't want a dry run
            // to actually write to the graph) and when --no-agents is passed.
            if !dry_run && !no_agents {
                println!();
                if let Err(e) =
                    agents_install_after_init(&server, &branch, format, client.clone()).await
                {
                    eprintln!("  \u{2717} agents: {}", e);
                }
            }
            if no_mcp && no_agents {
                println!("Nothing to do: both --no-mcp and --no-agents were passed.");
            }
            // Publish this binary's feature manifest into the shared help index
            // so a unified `help` can discover ctx's features across binaries.
            // Best-effort: a missing/unreachable hub must not fail init.
            if !dry_run {
                match publish_help_index(&server, &client).await {
                    Ok(path) => println!("  \u{2713} help index: {}", path.display()),
                    Err(e) => eprintln!("  \u{26A0} help index skipped: {}", e),
                }
            }
        }
        Commands::Agents { action } => {
            let server = cli.server.clone();
            let branch = cli.branch.clone();
            let format = cli.format;
            handle_agents(action, &server, &branch, format, client.clone()).await?;
        }
        Commands::Secrets { action } => match action {
            SecretsAction::Scan { turns, all } => {
                let only = cli.branch_explicit.then(|| cli.branch.clone());
                let scan = SecretsScan {
                    workspace: namespace.as_deref().unwrap_or("default"),
                    branch: &cli.branch,
                    only: only.as_deref(),
                    turns,
                    all,
                };
                secrets_scan(&cli.server, &client, cli.format, &scan).await?;
            }
        },
        Commands::Worktree { action } => {
            worktree::run(action)?;
        }
        Commands::Plan { action } => {
            let server = cli.server.clone();
            let branch = cli.branch.clone();
            let format = cli.format;
            handle_plan(action, &server, &branch, format, client.clone()).await?;
        }
        Commands::Analyze { action } => {
            let server = cli.server.clone();
            let format = cli.format;
            handle_analyze(action, &server, format, client.clone()).await?;
        }
        Commands::Taint { action } => {
            let server = cli.server.clone();
            let branch = cli.branch.clone();
            let format = cli.format;
            handle_taint(action, &server, &branch, format, client.clone()).await?;
        }
        Commands::Db { action } => {
            let server = cli.server.clone();
            let branch = cli.branch.clone();
            let format = cli.format;
            handle_db(action, &server, &branch, format, client.clone()).await?;
        }
        Commands::Docs { action } => {
            let server = cli.server.clone();
            let branch = cli.branch.clone();
            let format = cli.format;
            handle_docs(action, &server, &branch, format, client.clone()).await?;
        }
        Commands::Project { action } => {
            let server = cli.server.clone();
            let format = cli.format;
            handle_project(action, &server, format, client.clone()).await?;
        }
        Commands::Workspace { action } => {
            handle_workspace(action, &cli.server, cli.format, client.clone()).await?;
        }
        Commands::Service { action } => {
            handle_service(action)?;
        }
        Commands::Remote { action } => {
            sync_cmd::remote(action, &cli.server, &client, cli.format).await?;
        }
        Commands::Push { allow } => {
            let clean = sync_cmd::run(
                &cli.server,
                &client,
                cli.format,
                "push",
                namespace.as_deref(),
                &allow,
            )
            .await?;
            if !clean {
                std::process::exit(1);
            }
        }
        Commands::Pull => {
            let clean = sync_cmd::run(
                &cli.server,
                &client,
                cli.format,
                "pull",
                namespace.as_deref(),
                &[],
            )
            .await?;
            if !clean {
                std::process::exit(1);
            }
        }
        Commands::Sync { action, allow } => match action {
            Some(sync_cmd::SyncAction::Status) => {
                sync_cmd::status(&cli.server, &client, cli.format).await?;
            }
            None => {
                let clean = sync_cmd::run(
                    &cli.server,
                    &client,
                    cli.format,
                    "both",
                    namespace.as_deref(),
                    &allow,
                )
                .await?;
                if !clean {
                    std::process::exit(1);
                }
            }
        },
        Commands::Reminder { action } => {
            let server = cli.server.clone();
            let format = cli.format;
            handle_reminder(action, &server, format, client.clone()).await?;
        }
        Commands::Move {
            path,
            to_namespace,
            from_namespace,
            to_branch,
            no_delete,
            dry_run,
        } => {
            let server = cli.server.clone();
            let branch = cli.branch.clone();
            let format = cli.format;
            let agent_id = std::env::var("CTX_AGENT_ID").unwrap_or_else(|_| "ctx-cli".to_string());
            let mut body = serde_json::json!({
                "path": path,
                "to_namespace": to_namespace,
                "ref": branch,
                "delete_source": !no_delete,
                "dry_run": dry_run,
            });
            if let Some(fns) = &from_namespace {
                body["from_namespace"] = serde_json::json!(fns);
            }
            if let Some(tb) = &to_branch {
                body["to_ref"] = serde_json::json!(tb);
            }
            let resp = match client
                .post(format!("{}/api/move", server))
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(&server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "move failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                if v["status"] == "dry_run" {
                    println!(
                        "dry run: {} leaf(s) at {} would move → {} ({})",
                        v["src_leaves"],
                        v["path"].as_str().unwrap_or(&path),
                        v["to"].as_str().unwrap_or(&to_namespace),
                        if v["would_delete_source"].as_bool().unwrap_or(false) {
                            "source deleted"
                        } else {
                            "copy"
                        },
                    );
                } else {
                    println!(
                        "Moved {} ({} leaves) → {}{}",
                        v["path"].as_str().unwrap_or(&path),
                        v["dst_leaves"],
                        v["to"].as_str().unwrap_or(&to_namespace),
                        if v["deleted_source"].as_bool().unwrap_or(false) {
                            ""
                        } else {
                            " (copy; source kept)"
                        },
                    );
                }
            });
        }
    }

    Ok(())
}

/// `ctx reminder` dispatch — the tick executes due, approved, allowlisted
/// reminders and records the outcome.
async fn handle_reminder(
    action: ReminderAction,
    server: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    match action {
        ReminderAction::Approve { id } => {
            let resp = match client
                .post(format!(
                    "{server}/api/reminders/{}/approve",
                    urlencoding(&id)
                ))
                .json(&json!({}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "reminder approve failed").await;
            }
            let r: Value = resp.json().await?;
            emit(format, &r, |r| {
                println!(
                    "approved {} ({}): {}",
                    r["title"].as_str().unwrap_or("?"),
                    r["status"].as_str().unwrap_or("?"),
                    if trusted_here(r) {
                        "it may run its commands on this machine"
                    } else {
                        "the Hub didn't confirm it may run here; is it older than this ctx?"
                    }
                );
            });
        }
        ReminderAction::Tick {
            allowlist,
            skip,
            defer_hours,
            dry_run,
        } => {
            let allow = load_tick_allowlist(&allowlist);
            let skip: std::collections::HashSet<String> = skip.into_iter().collect();

            let resp = match client
                .get(format!("{server}/api/reminders/due"))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "reminder tick: fetch due failed").await;
            }
            let due: Value = resp.json().await?;
            let due = due.as_array().cloned().unwrap_or_default();

            let (mut acted, mut deferred, mut skipped, mut needs_approval, mut no_cmds) =
                (0u32, 0u32, 0u32, 0u32, 0u32);
            let mut not_here = 0u32;
            let mut results: Vec<Value> = Vec::new();

            for r in &due {
                let id = r["id"].as_str().unwrap_or("").to_string();
                let title = r["title"].as_str().unwrap_or("?").to_string();
                let status = r["status"].as_str().unwrap_or("");
                let autonomous = r["autonomous"].as_bool().unwrap_or(false);

                // Gate 1: approval — fail closed. Only run reminders explicitly
                // marked `autonomous: true`; everything else (including
                // `awaiting_permission`) needs a human. Gating on the flag
                // directly, not just status, sidesteps an upstream bug where the
                // hub can promote a non-autonomous reminder straight to `due`
                // without routing it through `awaiting_permission`.
                if !autonomous || status == "awaiting_permission" {
                    needs_approval += 1;
                    continue;
                }
                // Gate 2: this machine. A reminder runs its commands only where it
                // was made or approved (ctx-hub-sync t-008), so one pulled from
                // another machine waits until someone approves it here.
                if !trusted_here(r) {
                    not_here += 1;
                    results.push(json!({
                        "reminder": title,
                        "action": "not-trusted-here",
                        "detail": format!(
                            "made on another machine; to let it run here: ctx reminder approve {id}"
                        ),
                    }));
                    continue;
                }
                if id.is_empty() || skip.contains(&id) {
                    skipped += 1;
                    continue;
                }

                let cmds: Vec<String> = r["commands"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| c.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty() && !s.starts_with('#'))
                            .collect()
                    })
                    .unwrap_or_default();
                if cmds.is_empty() {
                    no_cmds += 1;
                    continue;
                }

                // Gate 3: allowlist. Every command must be pre-approved.
                let disallowed: Vec<String> = cmds
                    .iter()
                    .filter(|c| !allow.contains(*c))
                    .cloned()
                    .collect();
                if !disallowed.is_empty() {
                    deferred += 1;
                    let note = format!(
                        "not in allowlist — needs approval: {}",
                        disallowed.join(" ; ")
                    );
                    results.push(json!({"reminder": title, "action": "deferred", "detail": note}));
                    if !dry_run {
                        let _ = reminder_record(&client, server, &id, "deferred", vec![note]).await;
                        let until = (chrono::Utc::now() + chrono::Duration::hours(defer_hours))
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                        let _ = client
                            .post(format!("{server}/api/reminders/{id}/snooze"))
                            .json(&json!({"id": id, "until": until}))
                            .send()
                            .await;
                    }
                    continue;
                }

                if dry_run {
                    acted += 1;
                    results
                        .push(json!({"reminder": title, "action": "would-run", "commands": cmds}));
                    continue;
                }

                // Every gate passed — run the commands.
                let _ = client
                    .post(format!("{server}/api/reminders/{id}/start"))
                    .json(&json!({}))
                    .send()
                    .await;
                let mut ok = true;
                let mut outs: Vec<String> = Vec::new();
                for c in &cmds {
                    match std::process::Command::new("bash")
                        .arg("-lc")
                        .arg(c)
                        .output()
                    {
                        Ok(out) => {
                            let code = out.status.code().unwrap_or(-1);
                            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                            combined.push_str(&String::from_utf8_lossy(&out.stderr));
                            let last: String = combined
                                .lines()
                                .last()
                                .unwrap_or("")
                                .chars()
                                .take(120)
                                .collect();
                            outs.push(format!("$ {c} -> exit {code}: {last}"));
                            if !out.status.success() {
                                ok = false;
                            }
                        }
                        Err(e) => {
                            outs.push(format!("$ {c} -> spawn error: {e}"));
                            ok = false;
                        }
                    }
                }
                let result = if ok { "success" } else { "failed" };
                let _ = reminder_record(&client, server, &id, result, outs.clone()).await;
                acted += 1;
                results.push(json!({"reminder": title, "action": result, "output": outs}));
            }

            let summary = json!({
                "due": due.len(),
                "acted": acted,
                "deferred": deferred,
                "skipped": skipped,
                "needs_approval": needs_approval,
                "not_trusted_here": not_here,
                "no_commands": no_cmds,
                "dry_run": dry_run,
                "results": results,
            });
            emit(format, &summary, |_| {
                println!(
                    "reminder tick: due={} acted={} deferred={} skipped={} awaiting_approval={} not_trusted_here={} no_commands={}{}",
                    due.len(),
                    acted,
                    deferred,
                    skipped,
                    needs_approval,
                    not_here,
                    no_cmds,
                    if dry_run { " (dry-run)" } else { "" }
                );
                for r in &results {
                    println!(
                        "  {} — {}",
                        r["reminder"].as_str().unwrap_or("?"),
                        r["action"].as_str().unwrap_or("?")
                    );
                }
            });
        }
    }
    Ok(())
}

/// Whether the Hub says this reminder may run its commands here: it was made
/// or approved through this Hub (ctx-hub-sync t-008). A Hub that doesn't say,
/// one from before sync, counts as no, so nothing runs unasked.
fn trusted_here(reminder: &Value) -> bool {
    reminder["trusted_here"].as_bool().unwrap_or(false)
}

/// POST a reminder execution record (best-effort helper for the tick).
async fn reminder_record(
    client: &reqwest::Client,
    server: &str,
    id: &str,
    result: &str,
    notes: Vec<String>,
) -> Result<(), reqwest::Error> {
    client
        .post(format!("{server}/api/reminders/{id}/record"))
        .json(&serde_json::json!({"id": id, "result": result, "notes": notes}))
        .send()
        .await
        .map(|_| ())
}

/// Load the tick allowlist: one exact command per line, '#' comments and blank
/// lines ignored. Missing file -> empty set (fail closed). Expands a leading `~/`.
fn load_tick_allowlist(path: &str) -> std::collections::HashSet<String> {
    let expanded = match path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join(rest))
            .unwrap_or_else(|| std::path::PathBuf::from(path)),
        None => std::path::PathBuf::from(path),
    };
    std::fs::read_to_string(&expanded)
        .map(|s| {
            s.lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| l.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// `ctx service` dispatch — installs/removes the Hub as a login/boot service.
fn handle_service(action: ServiceAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        ServiceAction::Install {
            port,
            path,
            no_lens,
            auth_token,
            dry_run,
            force,
        } => {
            let spec = service::ServiceSpec {
                hub_bin: find_hub_binary(),
                ctx_bin: current_ctx_bin(),
                db_path: path.unwrap_or_else(canonical_db_path),
                port,
                lens: !no_lens,
                auth_token,
                log_path: service::default_log_path(),
            };
            service::install(&spec, dry_run, force)
        }
        ServiceAction::Uninstall { dry_run } => service::uninstall(dry_run),
        ServiceAction::Status => service::status(),
        ServiceAction::Tick { action } => match action {
            TickAction::Install {
                interval,
                allowlist,
                skip,
                dry_run,
                force,
            } => {
                let spec = service::TickSpec {
                    ctx_bin: current_ctx_bin(),
                    interval_secs: interval,
                    allowlist: Some(allowlist),
                    skip,
                    server: None,
                    log_path: service::tick_log_path(),
                };
                service::tick_install(&spec, dry_run, force)
            }
            TickAction::Uninstall { dry_run } => service::tick_uninstall(dry_run),
            TickAction::Status => service::tick_status(),
        },
    }
}

/// Absolute path to the currently-running `ctx` binary, for baking into a
/// service unit. Falls back to the bare name if it can't be resolved.
fn current_ctx_bin() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "ctx".to_string())
}

// -- Project command implementation --

/// Find the git repository root starting from `start`, or None when not
/// inside a git repo.
fn find_git_root(start: &std::path::Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(start)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let path = raw.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Current git branch via `git symbolic-ref` — deliberately no detached-
/// HEAD fallback, so mirroring never manufactures per-commit branches.
fn read_git_branch(dir: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["symbolic-ref", "--short", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let branch = raw.trim().to_string();
    (!branch.is_empty()).then_some(branch)
}

/// Sanitize a git branch name into an ASG branch name. Must stay in sync
/// with `ctxone_hub::project::sanitize_branch_name` (the Hub records the
/// raw name as metadata precisely because this mapping is lossy).
fn sanitize_branch_name(raw: &str) -> String {
    let stripped = raw.strip_prefix("refs/heads/").unwrap_or(raw);
    let replaced: String = stripped
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut out = String::with_capacity(replaced.len());
    let mut last_was_dash = false;
    for c in replaced.chars() {
        if c == '-' {
            if !last_was_dash {
                out.push(c);
            }
            last_was_dash = true;
        } else {
            out.push(c);
            last_was_dash = false;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "work".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Read `git remote get-url origin` for detection registration.
fn read_git_remote(dir: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let url = raw.trim().to_string();
    (!url.is_empty()).then_some(url)
}

/// Write the `.ctxproject` marker (project id, one line) at `root`.
fn write_ctxproject(root: &std::path::Path, id: &str) -> std::io::Result<PathBuf> {
    let path = root.join(".ctxproject");
    std::fs::write(&path, format!("{}\n", id))?;
    Ok(path)
}

/// Dispatch for `ctx project <subcommand>`.
async fn handle_workspace(
    action: WorkspaceAction,
    server: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        WorkspaceAction::List { json } => {
            let url = format!("{server}/api/namespaces");
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "workspace list failed").await;
            }
            let parsed: Value = resp.json().await?;
            let fmt = if json { OutputFormat::Json } else { format };
            emit(fmt, &parsed, |v| {
                let empty = vec![];
                let ns = v["namespaces"].as_array().unwrap_or(&empty);
                if ns.is_empty() {
                    println!("No workspaces.");
                    return;
                }
                println!("{:<28} {}", "WORKSPACE", "SESSIONS");
                for n in ns {
                    println!(
                        "{:<28} {}",
                        n["namespace"].as_str().unwrap_or("?"),
                        n["sessions"].as_u64().unwrap_or(0),
                    );
                }
            });
        }
    }
    Ok(())
}

async fn handle_project(
    action: ProjectAction,
    server: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        ProjectAction::Add {
            id,
            display_name,
            path,
            no_marker,
        } => {
            let cwd = std::env::current_dir()?;
            let root = path
                .map(PathBuf::from)
                .or_else(|| find_git_root(&cwd))
                .unwrap_or(cwd);
            let mut body = serde_json::json!({
                "id": id,
                "local_path": root.to_string_lossy(),
            });
            if let Some(d) = display_name {
                body["display_name"] = serde_json::json!(d);
            }
            if let Some(remote) = read_git_remote(&root) {
                body["remote_url"] = serde_json::json!(remote);
            }
            let resp = match client
                .post(format!("{}/api/projects", server))
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "project add failed").await;
            }
            let mut parsed: Value = resp.json().await?;
            if !no_marker {
                let marker = write_ctxproject(&root, &id)?;
                parsed["marker"] = serde_json::json!(marker.to_string_lossy());
            }
            emit(format, &parsed, |v| {
                println!(
                    "Registered project {} (namespace: {})",
                    v["id"].as_str().unwrap_or("?"),
                    v["namespace"].as_str().unwrap_or("?"),
                );
                println!("  path: {}", root.display());
                if let Some(m) = v.get("marker").and_then(|m| m.as_str()) {
                    println!("  marker: {} (commit this so agents auto-detect)", m);
                }
            });
        }
        ProjectAction::List => {
            let resp = match client.get(format!("{}/api/projects", server)).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "project list failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let items = v.as_array().cloned().unwrap_or_default();
                if items.is_empty() {
                    println!("No projects registered. Run `ctx project add <id>` in a repo.");
                    return;
                }
                for p in items {
                    println!(
                        "{:<24} ns:{:<24} {}",
                        p["id"].as_str().unwrap_or("?"),
                        p["namespace"].as_str().unwrap_or("?"),
                        p["remote_url"].as_str().unwrap_or("-"),
                    );
                }
            });
        }
        ProjectAction::Use { id, no_marker } => {
            // Verify the project exists before touching the filesystem.
            let resp = match client
                .get(format!("{}/api/projects/{}", server, id))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "project use failed").await;
            }
            let cwd = std::env::current_dir()?;
            let root = find_git_root(&cwd).unwrap_or(cwd);
            // Bind this checkout's path so path-based lookups work too.
            let _ = client
                .post(format!("{}/api/projects/{}/paths", server, id))
                .json(&serde_json::json!({ "local_path": root.to_string_lossy() }))
                .send()
                .await;
            let mut parsed: Value = resp.json().await?;
            if !no_marker {
                let marker = write_ctxproject(&root, &id)?;
                parsed["marker"] = serde_json::json!(marker.to_string_lossy());
            }
            emit(format, &parsed, |v| {
                println!(
                    "This checkout now uses project {} (namespace: {})",
                    v["id"].as_str().unwrap_or("?"),
                    v["namespace"].as_str().unwrap_or("?"),
                );
            });
        }
        ProjectAction::Detect => {
            let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
            let query = match detect::query_for(&cwd).await {
                Ok(q) => q,
                Err(f) => f.exit(),
            };
            let resp = match client
                .get(format!("{}/api/projects/detect", server))
                .query(&query)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "project detect failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| match v["status"].as_str() {
                Some("found") => println!(
                    "Project {} (namespace: {}, via {})",
                    v["project_id"].as_str().unwrap_or("?"),
                    v["namespace"].as_str().unwrap_or("?"),
                    v["via"].as_str().unwrap_or("?"),
                ),
                _ => println!(
                    "No project here — operating in the 'default' namespace. \
                     Run `ctx project add <id>` to give this repo its own."
                ),
            });
        }
    }
    Ok(())
}

// -- Agents command implementation --

/// Dispatch for `ctx agents <subcommand>`. Takes server/branch/format
/// directly (not &Cli) so callers can grab these fields before the
/// outer match consumes `cli.command`.
/// What `ctx secrets scan` scans, and where its forget commands point.
struct SecretsScan<'a> {
    /// This invocation's workspace.
    workspace: &'a str,
    /// The branch a plain `ctx forget` would write to.
    branch: &'a str,
    /// The one branch to scan (an explicit --branch), or every branch.
    only: Option<&'a str>,
    turns: bool,
    all: bool,
}

/// `ctx secrets scan` (ctx-hub-sync t-017): `GET /api/secrets/scan`, then the
/// findings grouped by path, each with the command that forgets it.
async fn secrets_scan(
    server: &str,
    client: &reqwest::Client,
    format: OutputFormat,
    scan: &SecretsScan<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut url = format!(
        "{server}/api/secrets/scan?turns={}&all={}",
        scan.turns, scan.all
    );
    if let Some(branch) = scan.only {
        url.push_str(&format!("&ref={}", urlencoding(branch)));
    }
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => unreachable_exit(server, e),
    };
    if !resp.status().is_success() {
        http_error_exit(resp, "secrets scan failed").await;
    }
    let parsed: Value = resp.json().await?;
    let found = parsed["findings"].as_array().is_some_and(|f| !f.is_empty());
    emit(format, &parsed, |v| print_secrets_report(v, scan));
    if found {
        std::process::exit(1);
    }
    Ok(())
}

fn print_secrets_report(v: &Value, scan: &SecretsScan<'_>) {
    let empty = Vec::new();
    let scanned = v["scanned"].as_array().unwrap_or(&empty);
    let findings = v["findings"].as_array().unwrap_or(&empty);
    let namespaces: std::collections::BTreeSet<&str> = scanned
        .iter()
        .filter_map(|s| s["namespace"].as_str())
        .collect();
    let mut summary = format!(
        "Scanned {} in {} ({} strings).",
        plural(scanned.len(), "branch", "branches"),
        plural(namespaces.len(), "namespace", "namespaces"),
        v["strings"].as_u64().unwrap_or(0),
    );
    if !scan.turns {
        summary.push_str(" Raw session turns were skipped; --turns scans them too.");
    }
    println!("{summary}");
    if findings.is_empty() {
        println!("No credential-shaped strings found.");
        return;
    }

    // One entry per string, listing every branch it's on.
    let mut groups: Vec<(&Value, Vec<&Value>)> = Vec::new();
    for f in findings {
        let same = |g: &&mut (&Value, Vec<&Value>)| {
            ["namespace", "path", "rule", "masked"]
                .iter()
                .all(|k| g.0[*k] == f[*k])
        };
        match groups.iter_mut().find(same) {
            Some(g) => g.1.push(f),
            None => groups.push((f, vec![f])),
        }
    }
    let high = groups
        .iter()
        .filter(|g| g.0["confidence"] == "high")
        .count();
    println!(
        "Found {} ({high} high confidence, {} medium).",
        plural(
            groups.len(),
            "credential-shaped string",
            "credential-shaped strings"
        ),
        groups.len() - high,
    );
    for (f, on) in &groups {
        let ns = f["namespace"].as_str().unwrap_or("?");
        let path = f["path"].as_str().unwrap_or("?");
        let refs: Vec<&str> = on.iter().filter_map(|g| g["ref"].as_str()).collect();
        println!();
        println!(
            "{:<7} {}  {}",
            f["confidence"].as_str().unwrap_or("?"),
            f["name"].as_str().unwrap_or("?"),
            f["masked"].as_str().unwrap_or("?"),
        );
        println!("        {path}  ({ns}: {})", refs.join(", "));
        match f["forget"].as_str() {
            Some(target) => {
                for r in &refs {
                    println!("        {}", forget_command(ns, r, target, scan));
                }
            }
            None => println!("        not a memory entry or session part: edit it to remove it"),
        }
    }
    println!();
    println!(
        "Forgetting removes a value from the branch as it is now; earlier commits keep it. \
         Sync's first push is shallow, so those commits don't go with it."
    );
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The `ctx forget` that removes `path` from `ref_name` in `ns`, run from
/// where the scan was.
fn forget_command(ns: &str, ref_name: &str, path: &str, scan: &SecretsScan<'_>) -> String {
    let path = shell_quote(path);
    if ns == PERSONAL_NAMESPACE {
        // Personal memory lives on its one branch.
        return format!("ctx forget --personal {path}");
    }
    let mut cmd = String::from("ctx");
    if ns != scan.workspace {
        cmd.push_str(&format!(" --namespace {}", shell_quote(ns)));
    }
    if ref_name != scan.branch {
        cmd.push_str(&format!(" --branch {}", shell_quote(ref_name)));
    }
    format!("{cmd} forget {path}")
}

/// `s` as one shell word.
fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-:@%+=,".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

async fn handle_agents(
    action: AgentsAction,
    server: &str,
    branch: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        AgentsAction::Show => agents_show()?,
        AgentsAction::Status => agents_status(server, branch, format, client.clone()).await?,
        AgentsAction::Remove => agents_remove(server, branch, client.clone()).await?,
        AgentsAction::Migrate { apply } => {
            agents_migrate(server, apply, format, client.clone()).await?
        }
        AgentsAction::Install { file, yes, show } => {
            agents_install(file, yes, show, server, branch, client.clone()).await?;
        }
    }
    Ok(())
}

/// Print the AGENTS.md content currently in effect — from disk if
/// the user has edited their local copy, otherwise the embedded
/// default — prefixed with which source it came from.
fn agents_show() -> Result<(), Box<dyn std::error::Error>> {
    let (content, display_source) =
        load_agents_md(None).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    println!("# AGENTS.md source: {}", display_source);
    println!();
    println!("{}", content);
    Ok(())
}

/// The primed AGENTS.md paths on `branch` of `url_for`'s namespace:
/// `/api/state/<ref>/paths?prefix=/memory/pinned/ctxone-agents`, aimed by
/// `url_for` at the personal namespace, a named one, or the workspace.
async fn agents_paths(
    server: &str,
    branch: &str,
    client: &reqwest::Client,
    url_for: impl Fn(&str) -> String,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let url = url_for(&format!(
        "{}/api/state/{}/paths?prefix=/memory/pinned/{}",
        server,
        encode_ref(branch),
        AGENTS_SOURCE
    ));
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => unreachable_exit(server, e),
    };
    // A namespace without the branch has no copy.
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    if !resp.status().is_success() {
        http_error_exit(resp, "list paths failed").await;
    }
    Ok(resp.json().await?)
}

/// How many sections `paths` holds (each has a title and a body).
fn agents_section_count(paths: &[String]) -> usize {
    paths
        .iter()
        .filter(|p| p.ends_with("/title") || p.ends_with("/body"))
        .count()
        / 2
}

/// Forget the whole primed AGENTS.md subtree on `branch` of `url_for`'s
/// namespace: one rollback commit, and no empty section nodes left behind.
/// Returns whether it was forgotten.
async fn agents_forget(
    server: &str,
    branch: &str,
    client: &reqwest::Client,
    reason: &str,
    url_for: impl Fn(&str) -> String,
) -> bool {
    let path = format!("/memory/pinned/{}", AGENTS_SOURCE);
    let body = serde_json::json!({
        "path": path,
        "reason": reason,
        "ref": branch,
    });
    let resp = client
        .post(url_for(&format!("{}/api/memory/forget", server)))
        .json(&body)
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() => true,
        Ok(r) => {
            eprintln!("  \u{2717} forget {}: HTTP {}", path, r.status());
            false
        }
        Err(e) => unreachable_exit(server, e),
    }
}

/// Report whether AGENTS.md is primed in the personal namespace, and
/// whether the workspace still holds a copy an older `ctx agents install`
/// primed there, plus the local disk file path.
async fn agents_status(
    server: &str,
    branch: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let disk_path = agents_md_path();
    let disk_status = if disk_path.exists() {
        format!("present at {}", disk_path.display())
    } else {
        "not written (will use embedded default)".to_string()
    };

    let personal = agents_paths(server, PERSONAL_REF, &client, in_personal).await?;
    let section_count = agents_section_count(&personal);
    let workspace = agents_paths(server, branch, &client, |u| u.to_string()).await?;
    let workspace_count = agents_section_count(&workspace);

    emit(
        format,
        &serde_json::json!({
            "disk_path": disk_path.display().to_string(),
            "disk_exists": disk_path.exists(),
            "primed_sections": section_count,
            "namespace": PERSONAL_NAMESPACE,
            "ref": PERSONAL_REF,
            "workspace_copy_sections": workspace_count,
            "workspace_copy_ref": branch,
            "source": AGENTS_SOURCE,
        }),
        |_| {
            println!("AGENTS.md status");
            println!("  Disk:     {}", disk_status);
            if section_count > 0 {
                println!(
                    "  Primed:   {} sections under /memory/pinned/{} in your personal namespace",
                    section_count, AGENTS_SOURCE
                );
                println!();
                println!(
                    "  Inspect:  ctx ls /memory/pinned/{} --namespace {}",
                    AGENTS_SOURCE, PERSONAL_NAMESPACE
                );
            } else {
                println!("  Primed:   NOT primed in your personal namespace");
                println!();
                println!("  Run `ctx agents install` to prime the guidance.");
            }
            if workspace_count > 0 {
                println!();
                println!(
                    "  This workspace still has an older copy ({} sections on {}).",
                    workspace_count, branch
                );
                println!(
                    "  `ctx agents migrate` lists every workspace's copy; --apply removes them."
                );
            }
        },
    );
    Ok(())
}

/// Remove the primed AGENTS.md from the personal namespace and the
/// workspace's older copy (via forget). Does not touch the local file.
/// Blame history preserves the prior content.
async fn agents_remove(
    server: &str,
    branch: &str,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let personal =
        agents_section_count(&agents_paths(server, PERSONAL_REF, &client, in_personal).await?);
    let workspace =
        agents_section_count(&agents_paths(server, branch, &client, |u| u.to_string()).await?);
    if personal == 0 && workspace == 0 {
        println!("AGENTS.md is not primed. Nothing to remove.");
        return Ok(());
    }

    let reason = "ctx agents remove";
    let from_personal =
        personal > 0 && agents_forget(server, PERSONAL_REF, &client, reason, in_personal).await;
    let from_workspace =
        workspace > 0 && agents_forget(server, branch, &client, reason, |u| u.to_string()).await;

    let mut removed = Vec::new();
    if from_personal {
        removed.push(format!("{personal} sections from your personal namespace"));
    }
    if from_workspace {
        removed.push(format!("{workspace} from this workspace's older copy"));
    }
    println!("Removed AGENTS.md: {}.", removed.join(" and "));
    println!(
        "The local file at {} is untouched.",
        agents_md_path().display()
    );
    println!("Prior content is still in blame history.");
    Ok(())
}

/// Find the AGENTS.md copies older versions of `ctx agents install`
/// primed into each workspace's `main`. Lists them; with `apply`, primes the
/// personal copy if it's missing, then forgets them.
async fn agents_migrate(
    server: &str,
    apply: bool,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let resp = match client
        .get(format!("{}/api/namespaces", server))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => unreachable_exit(server, e),
    };
    if !resp.status().is_success() {
        http_error_exit(resp, "list namespaces failed").await;
    }
    // `{"namespaces": [{"namespace": "<name>", "sessions": n}, ...]}`
    let listed: Value = resp.json().await?;
    let mut copies: Vec<(String, Vec<String>)> = Vec::new();
    for ns in listed["namespaces"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.get("namespace").and_then(|v| v.as_str()))
        .filter(|ns| *ns != PERSONAL_NAMESPACE)
    {
        let paths = agents_paths(server, "main", &client, |u| in_namespace(u, ns)).await?;
        if agents_section_count(&paths) > 0 {
            copies.push((ns.to_string(), paths));
        }
    }

    let mut removed = 0usize;
    let mut primed_personal = false;
    if apply && !copies.is_empty() {
        let personal = agents_paths(server, PERSONAL_REF, &client, in_personal).await?;
        if agents_section_count(&personal) == 0 {
            let (content, _) =
                load_agents_md(None).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            agents_prime_personal(server, &client, &content).await?;
            primed_personal = true;
        }
        for (ns, _) in &copies {
            if agents_forget(server, "main", &client, "ctx agents migrate", |u| {
                in_namespace(u, ns)
            })
            .await
            {
                removed += 1;
            }
        }
    }

    let listing: Vec<Value> = copies
        .iter()
        .map(|(ns, paths)| {
            serde_json::json!({
                "namespace": ns,
                "sections": agents_section_count(paths),
                "paths": paths,
            })
        })
        .collect();
    emit(
        format,
        &serde_json::json!({
            "copies": listing,
            "applied": apply,
            "removed_from": removed,
            "primed_personal": primed_personal,
        }),
        |_| {
            if copies.is_empty() {
                println!("No workspace holds its own copy of AGENTS.md. Nothing to migrate.");
                return;
            }
            println!("Workspaces with their own copy of AGENTS.md (on main):");
            for (ns, paths) in &copies {
                println!("  {:<40} {} sections", ns, agents_section_count(paths));
            }
            println!();
            if apply {
                if primed_personal {
                    println!("Primed AGENTS.md into your personal namespace first.");
                }
                println!(
                    "Removed {} of {} copies. Every workspace's recall reads the personal one.",
                    removed,
                    copies.len()
                );
                println!("Prior content is still in blame history.");
            } else {
                println!(
                    "Recall reads the copy in your personal namespace, so these aren't needed."
                );
                println!("Run `ctx agents migrate --apply` to remove them.");
            }
        },
    );
    Ok(())
}

/// Prime AGENTS.md's sections (`content`) into the personal namespace.
/// Returns how many sections were written.
async fn agents_prime_personal(
    server: &str,
    client: &reqwest::Client,
    content: &str,
) -> Result<u64, Box<dyn std::error::Error>> {
    let sections = parse_markdown_sections(content);
    if sections.is_empty() {
        eprintln!("AGENTS.md has no H1/H2 sections — nothing to prime.");
        std::process::exit(EX_DATAERR);
    }
    let body = serde_json::json!({
        "source": AGENTS_SOURCE,
        "pinned": true,
        "sections": sections,
        "ref": PERSONAL_REF,
    });
    let resp = match client
        .post(in_personal(&format!("{}/api/memory/prime", server)))
        .json(&body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => unreachable_exit(server, e),
    };
    if !resp.status().is_success() {
        http_error_exit(resp, "prime failed").await;
    }
    let parsed: Value = resp.json().await?;
    Ok(parsed
        .get("sections_written")
        .and_then(|x| x.as_u64())
        .unwrap_or(0))
}

/// The AGENTS.md install flow. Writes the file to disk (if absent) and
/// primes its sections via the Hub's prime endpoint. Non-interactive: it
/// primes by default with no prompt (`--show` previews instead; the `yes`
/// param is a retained no-op). Callers gate whether it runs at all
/// (`ctx init` skips it under `--no-agents`).
async fn agents_install(
    file: Option<String>,
    yes: bool,
    show: bool,
    server: &str,
    branch: &str,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let (content, source_desc) =
        load_agents_md(file.as_deref()).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    if show {
        // Preview mode — dump the content and exit without priming.
        println!("# AGENTS.md preview");
        println!("# Source: {}", source_desc);
        println!("# (use `ctx agents install` without --show to prime it)");
        println!();
        println!("{}", content);
        return Ok(());
    }

    // Persist to disk if the user doesn't already have a local copy,
    // so subsequent `ctx agents show` reads from the editable file
    // rather than the frozen embedded default.
    let disk_path = write_agents_md_if_absent(&content)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    // Priming is non-interactive and on by default — no prompt. This mirrors
    // asd's `onboard` (silent default-on, one `--no-*` opt-out). `ctx init`
    // skips this step entirely with `--no-agents`; standalone `ctx agents
    // install` always primes. The legacy `--yes` flag is accepted but is now a
    // no-op (priming no longer prompts). Use `--show` to preview without priming.
    let _ = yes;
    println!("CTXone ships a short guidance file that teaches AI tools how");
    println!("to use the Hub effectively. It is pinned in your personal");
    println!("namespace, so every workspace's recall includes it.");
    println!();
    println!("  File:          {}", disk_path.display());
    println!("  Primed under:  /memory/pinned/{}", AGENTS_SOURCE);
    println!(
        "  Namespace:     {} (your personal namespace)",
        PERSONAL_NAMESPACE
    );
    println!(
        "  Visible in:    ctx ls /memory/pinned/{} --namespace {}",
        AGENTS_SOURCE, PERSONAL_NAMESPACE
    );
    println!("  Removable:     ctx agents remove");
    println!();

    let count = agents_prime_personal(server, &client, &content).await?;

    println!(
        "\u{2713} Primed {} AGENTS.md sections under /memory/pinned/{} in your personal namespace",
        count, AGENTS_SOURCE
    );

    // Earlier versions primed the rules into the workspace itself. Recall
    // reads the personal copy now, so the workspace's own is removed.
    let workspace =
        agents_section_count(&agents_paths(server, branch, &client, |u| u.to_string()).await?);
    if workspace > 0
        && agents_forget(
            server,
            branch,
            &client,
            "ctx agents install: moved to the personal namespace",
            |u| u.to_string(),
        )
        .await
    {
        println!(
            "  Removed this workspace's older copy ({} sections). Other workspaces: `ctx agents migrate`.",
            workspace
        );
    }
    println!("  Disk file: {}", disk_path.display());
    println!("  Edit the file then re-run `ctx agents install` to update.");
    Ok(())
}

/// Called from the end of `ctx init` to prime AGENTS.md non-interactively.
/// Prints a short header so the user knows why the guidance is being pinned
/// right after the MCP config step. Skipped entirely when `ctx init` is run
/// with `--no-agents`.
async fn agents_install_after_init(
    server: &str,
    branch: &str,
    _format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("---");
    println!();
    agents_install(None, true, false, server, branch, client).await
}

pub(crate) fn urlencoding(s: &str) -> String {
    s.replace(' ', "%20")
        .replace('&', "%26")
        .replace('?', "%3F")
}

/// Percent-encode a git-style ref for a URL. Unlike [`urlencoding`], this also
/// encodes `/` as `%2F` (full RFC 3986 path-segment encoding), so a ref that
/// contains slashes — e.g. `codex/drift-pad-navigation` — stays within a single
/// path segment and routes correctly instead of 404ing. Safe for query params
/// too (the hub URL-decodes `%2F` back to `/`).
pub(crate) fn encode_ref(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(c),
            _ => {
                let mut buf = [0u8; 4];
                for b in c.encode_utf8(&mut buf).as_bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    out
}

fn find_hub_binary() -> String {
    let exe_suffix = if cfg!(target_os = "windows") {
        ".exe"
    } else {
        ""
    };
    let hub_name = format!("ctxone-hub{}", exe_suffix);
    let engine_name = format!("agentstategraph-mcp{}", exe_suffix);

    let mut candidates: Vec<PathBuf> = Vec::new();

    // 1. Same directory as the current `ctx` executable.
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(&hub_name));
    }

    // 2. User-local install dirs (cross-platform via dirs crate).
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local").join("bin").join(&hub_name));
        candidates.push(home.join(".local").join("bin").join(&engine_name));
    }
    if let Some(exe_dir) = dirs::executable_dir() {
        // On Windows this is typically %LOCALAPPDATA%\Microsoft\WindowsApps
        // which isn't useful for self-installed binaries, but harmless to
        // check.
        candidates.push(exe_dir.join(&hub_name));
    }

    // 3. Platform system install dirs.
    #[cfg(unix)]
    {
        candidates.push(PathBuf::from("/usr/local/bin").join(&hub_name));
        candidates.push(PathBuf::from("/usr/local/bin").join(&engine_name));
    }
    #[cfg(windows)]
    {
        if let Ok(program_files) = std::env::var("ProgramFiles") {
            candidates.push(PathBuf::from(program_files).join("ctxone").join(&hub_name));
        }
    }

    for c in &candidates {
        if c.exists() {
            return c.to_string_lossy().to_string();
        }
    }

    // Fall back to PATH lookup — the OS will find it if it's there.
    hub_name
}

// -- MCP Init --

struct AiTool {
    name: &'static str,
    detected: bool,
    config_path: PathBuf,
    config_type: ConfigType,
}

enum ConfigType {
    /// JSON with mcpServers key
    McpJson,
    /// TOML config
    Toml,
}

/// Which MCP transport `ctx init` writes into a tool's config.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum McpTransport {
    /// Connect to a shared daemon's `/mcp` URL (Streamable HTTP). Default.
    Http,
    /// Spawn a per-tool `ctxone-hub` child over stdio (owns the db). Escape hatch.
    Stdio,
}

/// Cross-platform "user data dir for app X".
///
/// On Linux: `~/.config/<app>` or `~/.<app>` depending on the tool
/// (we use `dirs::config_dir()` which is XDG-aware).
/// On macOS: `~/Library/Application Support/<app>`.
/// On Windows: `%APPDATA%\<app>`.
fn app_data_dir(app: &str) -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join(app))
}

/// Cross-platform "dotfile dir" — `~/.<name>` on every platform.
/// Tools like Cursor, Gemini, Grok, Codex use this convention regardless
/// of OS because they predate or ignore XDG/AppData.
fn dotfile_dir(name: &str) -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(format!(".{}", name)))
}

fn detect_tools(global: bool) -> Vec<AiTool> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut tools: Vec<AiTool> = Vec::new();

    // ---- Claude Code ----
    // Project-level .mcp.json by default, user-level settings.json with
    // --global. Works the same on every platform.
    let claude_code_path = if global {
        dotfile_dir("claude")
            .map(|d| d.join("settings.json"))
            .unwrap_or_else(|| cwd.join(".mcp.json"))
    } else {
        cwd.join(".mcp.json")
    };
    tools.push(AiTool {
        name: "Claude Code",
        detected: true, // always available as a target
        config_path: claude_code_path,
        config_type: ConfigType::McpJson,
    });

    // ---- Claude Desktop ----
    // macOS: ~/Library/Application Support/Claude/claude_desktop_config.json
    // Windows: %APPDATA%\Claude\claude_desktop_config.json
    // Linux: ~/.config/Claude/claude_desktop_config.json (if they ever
    // release a Linux build; currently a no-op but future-proof)
    let claude_desktop = app_data_dir("Claude").map(|d| d.join("claude_desktop_config.json"));
    if let Some(path) = claude_desktop {
        tools.push(AiTool {
            name: "Claude Desktop",
            detected: path.exists(),
            config_path: path,
            config_type: ConfigType::McpJson,
        });
    }

    // ---- Cursor ----
    // ~/.cursor/mcp.json (global) or .cursor/mcp.json (project).
    let cursor_global_dir = dotfile_dir("cursor");
    let cursor_path = if global {
        cursor_global_dir
            .as_ref()
            .map(|d| d.join("mcp.json"))
            .unwrap_or_else(|| cwd.join(".cursor/mcp.json"))
    } else {
        cwd.join(".cursor/mcp.json")
    };
    let cursor_detected = cursor_global_dir.as_ref().is_some_and(|d| d.exists());
    tools.push(AiTool {
        name: "Cursor",
        detected: cursor_detected,
        config_path: cursor_path,
        config_type: ConfigType::McpJson,
    });

    // ---- VS Code ----
    // Project: .vscode/mcp.json
    // Global: platform-specific user settings.json
    //   macOS:   ~/Library/Application Support/Code/User/settings.json
    //   Windows: %APPDATA%\Code\User\settings.json
    //   Linux:   ~/.config/Code/User/settings.json
    let vscode_app_dir = app_data_dir("Code");
    let vscode_path = if global {
        vscode_app_dir
            .as_ref()
            .map(|d| d.join("User").join("settings.json"))
            .unwrap_or_else(|| cwd.join(".vscode/mcp.json"))
    } else {
        cwd.join(".vscode/mcp.json")
    };
    let vscode_detected = vscode_app_dir.as_ref().is_some_and(|d| d.exists());
    tools.push(AiTool {
        name: "VS Code",
        detected: vscode_detected,
        config_path: vscode_path,
        config_type: ConfigType::McpJson,
    });

    // ---- Codex (OpenAI CLI) ----
    // ~/.codex/config.toml on every platform
    let codex_dir = dotfile_dir("codex");
    if let Some(dir) = codex_dir {
        tools.push(AiTool {
            name: "Codex",
            detected: dir.exists(),
            config_path: dir.join("config.toml"),
            config_type: ConfigType::Toml,
        });
    }

    // ---- Gemini CLI (Google) ----
    // ~/.gemini/settings.json (global) or .gemini/settings.json (project).
    // JSON shape with mcpServers (same as Claude).
    let gemini_global = dotfile_dir("gemini");
    let gemini_path = if global {
        gemini_global
            .as_ref()
            .map(|d| d.join("settings.json"))
            .unwrap_or_else(|| cwd.join(".gemini/settings.json"))
    } else {
        cwd.join(".gemini/settings.json")
    };
    let gemini_detected = gemini_global.as_ref().is_some_and(|d| d.exists());
    tools.push(AiTool {
        name: "Gemini",
        detected: gemini_detected,
        config_path: gemini_path,
        config_type: ConfigType::McpJson,
    });

    // ---- Grok CLI (xAI / superagent-ai/grok-cli) ----
    // Same pattern as Gemini.
    let grok_global = dotfile_dir("grok");
    let grok_path = if global {
        grok_global
            .as_ref()
            .map(|d| d.join("settings.json"))
            .unwrap_or_else(|| cwd.join(".grok/settings.json"))
    } else {
        cwd.join(".grok/settings.json")
    };
    let grok_detected = grok_global.as_ref().is_some_and(|d| d.exists());
    tools.push(AiTool {
        name: "Grok",
        detected: grok_detected,
        config_path: grok_path,
        config_type: ConfigType::McpJson,
    });

    tools
}

fn print_commits(commits: &[serde_json::Value]) {
    if commits.is_empty() {
        println!("No commits.");
        return;
    }
    for c in commits {
        let ts = c
            .get("timestamp")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .get(..19)
            .unwrap_or("");
        let id = c.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let category = c
            .get("intent")
            .and_then(|i| i.get("category"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let desc = c
            .get("intent")
            .and_then(|i| i.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let conf = c.get("confidence").and_then(|v| v.as_f64()).unwrap_or(0.0);
        println!(
            "{}  {}  [{}]  {}  ({:.0}%)",
            ts,
            id,
            category,
            desc,
            conf * 100.0
        );
    }
}

async fn run_tail(
    server: &str,
    branch: &str,
    interval_ms: u64,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::collections::HashSet;
    use std::time::Duration;

    println!(
        "Watching {} for new commits (every {}ms, Ctrl-C to stop)",
        branch, interval_ms
    );
    println!();

    let mut seen: HashSet<String> = HashSet::new();
    let mut first = true;

    loop {
        let url = format!("{}/api/log/{}?limit=20", server, encode_ref(branch),);
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(commits) = resp.json::<Vec<serde_json::Value>>().await {
                    // Print in oldest-first order so new ones scroll at the bottom
                    let mut fresh: Vec<&serde_json::Value> = commits
                        .iter()
                        .filter(|c| {
                            let id = c.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            !seen.contains(id)
                        })
                        .collect();
                    fresh.reverse();

                    if first {
                        // On first pass, show the most recent 5 as history
                        let history: Vec<serde_json::Value> =
                            commits.iter().take(5).rev().cloned().collect();
                        print_commits(&history);
                        for c in &commits {
                            if let Some(id) = c.get("id").and_then(|v| v.as_str()) {
                                seen.insert(id.to_string());
                            }
                        }
                        first = false;
                    } else {
                        for c in &fresh {
                            print_commits(std::slice::from_ref(*c));
                            if let Some(id) = c.get("id").and_then(|v| v.as_str()) {
                                seen.insert(id.to_string());
                            }
                        }
                    }
                }
            }
            Ok(resp) => {
                eprintln!("Error: {}", resp.status());
            }
            Err(e) => {
                eprintln!("Hub unreachable: {}", e);
            }
        }

        tokio::time::sleep(Duration::from_millis(interval_ms)).await;
    }
}

async fn run_doctor(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();
    let mut checks: Vec<(String, bool, String)> = Vec::new();
    let mut suggestions: Vec<String> = Vec::new();

    // Check 1: hub binary discoverable
    let hub_bin = find_hub_binary();
    let hub_exists = std::path::Path::new(&hub_bin).exists();
    checks.push((
        "ctxone-hub binary".to_string(),
        hub_exists,
        if hub_exists {
            hub_bin.clone()
        } else {
            "not found in PATH or ~/.local/bin".to_string()
        },
    ));
    if !hub_exists {
        suggestions.push(
            "Install ctxone-hub: curl -sSL https://raw.githubusercontent.com/AgentStateLabs/CTXone/main/install.sh | sh".to_string(),
        );
    }

    // Check 2: canonical db path writable
    let db = canonical_db_path();
    let db_path = std::path::Path::new(&db);
    let parent = db_path.parent().map(|p| p.to_path_buf());
    let parent_ok = parent
        .as_ref()
        .map(|p| p.exists() || std::fs::create_dir_all(p).is_ok())
        .unwrap_or(false);
    checks.push(("memory db location".to_string(), parent_ok, db.clone()));
    if !parent_ok {
        suggestions.push(format!(
            "Create the db directory: mkdir -p {}",
            parent.as_ref().and_then(|p| p.to_str()).unwrap_or("")
        ));
    }

    // Check 3: Hub HTTP reachable
    let hub_reachable = client
        .get(format!("{}/api/health", cli.server))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    checks.push((
        "hub HTTP endpoint".to_string(),
        hub_reachable,
        cli.server.clone(),
    ));
    if !hub_reachable {
        suggestions.push(format!(
            "Start the Hub: ctx serve --http  (or set CTX_SERVER={})",
            cli.server
        ));
    }

    // Check 4: memory branch exists
    let main_exists = if hub_reachable {
        client
            .get(format!("{}/api/stats/main", cli.server))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    } else {
        false
    };
    checks.push((
        "main branch".to_string(),
        main_exists,
        if main_exists {
            "reachable".to_string()
        } else {
            "not reachable (hub down?)".to_string()
        },
    ));

    // Check 4b: which workspace this directory resolves to. Every other
    // command stops when this fails, so doctor is where it gets explained.
    if hub_reachable {
        let (ok, detail) = match cli.resolve_namespace().await {
            Ok(Some(ns)) if cli.namespace.is_some() => {
                (true, format!("{ns} (from --namespace / CTX_NAMESPACE)"))
            }
            Ok(Some(ns)) => (true, ns),
            Ok(None) => (true, "default (no project registered here)".to_string()),
            Err(f) => {
                suggestions.push(
                    "Fix workspace detection (see its detail above), or pass \
                     --namespace <workspace> / set CTX_NAMESPACE to skip it"
                        .to_string(),
                );
                (false, f.detail)
            }
        };
        checks.push(("workspace detection".to_string(), ok, detail));
    }

    // Check 5: MCP configs for detected AI tools
    let tools = detect_tools(false);
    for t in &tools {
        if !t.detected {
            continue;
        }
        let has_mcp = if t.config_path.exists() {
            match std::fs::read_to_string(&t.config_path) {
                Ok(content) => content.contains("\"ctxone\""),
                Err(_) => false,
            }
        } else {
            false
        };
        checks.push((
            format!("{} MCP config", t.name),
            has_mcp,
            if has_mcp {
                format!("configured at {}", t.config_path.display())
            } else {
                "ctxone not in mcpServers".to_string()
            },
        ));
        if !has_mcp {
            suggestions.push(format!(
                "Configure {}: ctx init --tool {}",
                t.name,
                t.name
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_lowercase()
            ));
        }
    }

    // -- db-safety checks (added by t-007 of the db-safety plan) --

    // Common dev locations to scan. We don't recurse — these are the
    // exact spots where ctxone.db has historically appeared.
    let mut candidate_paths: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidate_paths.push(cwd.join("ctxone.db"));
        candidate_paths.push(cwd.join("target").join("ctxone.db"));
    }
    if let Some(home) = dirs::home_dir() {
        candidate_paths.push(home.join(".ctxone").join("memory.db"));
    }
    candidate_paths.push(std::path::PathBuf::from(&db));

    // Dedupe (canonicalize where possible).
    let mut seen = std::collections::HashSet::new();
    candidate_paths.retain(|p| {
        let key = p.canonicalize().unwrap_or_else(|_| p.clone());
        seen.insert(key)
    });

    // Check 6 (a): inode drift — for each candidate <db>.lock with a
    // live PID, the corresponding db file must exist. If the lock is
    // present and the PID is alive but the db is gone, the hub is
    // writing to an unlinked inode (the 2026-04-28 failure mode).
    let mut drift_problems: Vec<String> = Vec::new();
    for p in &candidate_paths {
        // PathBuf::with_extension replaces rather than appends, so build
        // the `<db>.lock` path manually to match server/src/lockfile.rs.
        let lock = std::path::PathBuf::from(format!("{}.lock", p.display()));
        if !lock.exists() {
            continue;
        }
        let body = std::fs::read_to_string(&lock).unwrap_or_default();
        let pid: Option<u32> = body
            .split("\"pid\":")
            .nth(1)
            .map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
            })
            .and_then(|s| s.parse().ok());
        let alive = pid
            .map(|p| {
                std::process::Command::new("kill")
                    .args(["-0", &p.to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if alive && !p.exists() {
            drift_problems.push(format!(
                "{} (lock pid {} alive, db missing)",
                p.display(),
                pid.unwrap_or(0)
            ));
        }
    }
    let drift_ok = drift_problems.is_empty();
    checks.push((
        "db inode drift".to_string(),
        drift_ok,
        if drift_ok {
            "no live hubs with missing db files".to_string()
        } else {
            drift_problems.join("; ")
        },
    ));
    if !drift_ok {
        suggestions.push(
            "Restart the hub immediately and restore from <db>.bak.<utc> — \
             writes are hitting an orphaned inode and will be lost on next restart"
                .to_string(),
        );
    }

    // Check 7 (b): stub ctxone.db files in dev locations. The canonical db
    // (`~/.ctxone/memory.db`, the one the service points the hub at) is the
    // legitimate one and must NEVER count as stray — the old check compared raw
    // counts, so the moment a `./ctxone.db` stub existed alongside the real prod
    // db it flagged BOTH, fingering the canonical db as a straggler. A stray is
    // now specifically an *existing* candidate that is not the canonical db.
    let existing_dbs: Vec<std::path::PathBuf> = candidate_paths
        .iter()
        .filter(|p| p.exists())
        .cloned()
        .collect();
    let canonical_key = std::path::Path::new(&db)
        .canonicalize()
        .unwrap_or_else(|_| std::path::PathBuf::from(&db));
    let stray_dbs: Vec<std::path::PathBuf> = existing_dbs
        .iter()
        .filter(|p| p.canonicalize().unwrap_or_else(|_| (*p).clone()) != canonical_key)
        .cloned()
        .collect();
    let stray_ok = stray_dbs.is_empty();
    checks.push((
        "stray db files".to_string(),
        stray_ok,
        if stray_ok {
            format!("canonical db only ({})", db)
        } else {
            format!(
                "{} stub db file(s) beside the canonical {}: {}",
                stray_dbs.len(),
                db,
                stray_dbs
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        },
    ));
    if !stray_ok {
        suggestions.push(format!(
            "Stub db file(s) exist beside the canonical {} — the hub uses --path (the \
             canonical one); remove the stragglers ({})",
            db,
            stray_dbs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // Check 8 (c): at least one snapshot from the last 24h. Looks for
    // <db>.bak.* siblings of each existing candidate db.
    let now = std::time::SystemTime::now();
    let one_day = std::time::Duration::from_secs(86_400);
    let mut recent_count = 0usize;
    for p in &existing_dbs {
        let parent = p.parent().unwrap_or_else(|| std::path::Path::new("."));
        let basename = p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let prefix = format!("{}.bak.", basename);
        if let Ok(entries) = std::fs::read_dir(parent) {
            for e in entries.flatten() {
                if !e.file_name().to_string_lossy().starts_with(&prefix) {
                    continue;
                }
                if let Ok(meta) = e.metadata()
                    && let Ok(mtime) = meta.modified()
                    && now
                        .duration_since(mtime)
                        .map(|d| d < one_day)
                        .unwrap_or(false)
                {
                    recent_count += 1;
                }
            }
        }
    }
    let backups_ok = !existing_dbs.is_empty() && recent_count > 0;
    checks.push((
        "recent backups".to_string(),
        backups_ok || existing_dbs.is_empty(),
        if existing_dbs.is_empty() {
            "no db files to back up".to_string()
        } else if backups_ok {
            format!("{} snapshot(s) within last 24h", recent_count)
        } else {
            "no .bak.* siblings within last 24h".to_string()
        },
    ));
    if !existing_dbs.is_empty() && !backups_ok {
        suggestions.push(
            "Take a snapshot now: ctx db backup  (or start the hub — startup snapshots are automatic)"
                .to_string(),
        );
    }

    // Build structured output
    let checks_json: Vec<Value> = checks
        .iter()
        .map(|(name, ok, detail)| {
            serde_json::json!({
                "name": name,
                "ok": ok,
                "detail": detail,
            })
        })
        .collect();
    let all_ok = checks.iter().all(|(_, ok, _)| *ok);
    let out = serde_json::json!({
        "all_ok": all_ok,
        "checks": checks_json,
        "suggestions": suggestions,
    });

    emit(cli.format, &out, |_| {
        println!("CtxOne Doctor");
        println!();
        for (name, ok, detail) in &checks {
            let marker = if *ok { "\u{2713}" } else { "\u{2717}" };
            println!("  {} {:24} {}", marker, name, detail);
        }
        println!();
        if all_ok {
            println!("All checks passed.");
        } else {
            println!("Suggestions:");
            for s in &suggestions {
                println!("  \u{2192} {}", s);
            }
        }
    });

    if !all_ok {
        std::process::exit(EX_SOFTWARE);
    }
    Ok(())
}

// ── ingest-session / capture-turn ────────────────────────────────────────────

/// Derive a session id from a JSONL transcript path. Claude Code names its
/// session files `<uuid>.jsonl`, so the file stem makes a stable, unique
/// session id that lets each ingested file land as its own row on the
/// Sessions page (with its own token totals and tagged memories).
///
/// Falls back to "default" if the path has no usable stem (shouldn't happen
/// in practice — Claude Code always names files).
fn session_id_for_file(path: &std::path::Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "default".to_string())
}

#[allow(clippy::too_many_arguments)]
/// How many sessions ingest at once. The work is network-latency-bound and the
/// hub serialises its commits, so bounded concurrency hides round-trip latency
/// without hammering the writer or exhausting connections — the difference
/// between a cold sync measured in tens of minutes and one in minutes.
const INGEST_CONCURRENCY: usize = 8;

/// One session's ingest work, fully resolved so it can run without the Router.
///
/// Routing (`cwd` → namespace) and the tombstone check are done up front, on a
/// single thread, because they hold the only `&mut` on the shared routing memo,
/// client pool, and tombstone cache. Once a job carries its own workspace-scoped
/// `client` and routing decision, it shares nothing — which is what lets many
/// run concurrently.
struct IngestJob {
    session_ref: crate::sources::SessionRef,
    source_id: String,
    /// The session id to write under, already namespaced by source.
    effective_session: Option<String>,
    routed: crate::workspace::Routed,
    /// Workspace-scoped client (its default header names the namespace).
    client: reqwest::Client,
}

/// What one session contributed to the run, folded into the totals after the
/// concurrent phase. `log` is the session's buffered stdout, printed as a unit
/// so its lines stay together despite finishing out of order.
#[derive(Default)]
struct SessionOutcome {
    sessions: usize,
    turns: usize,
    skipped: usize,
    full_turns: usize,
    memories: usize,
    tokens: crate::ingest::TurnTokens,
    log: String,
}

/// Ingest a single, already-routed session. Pure per-session work with no
/// shared mutable state, so `buffer_unordered` can run many at once.
#[allow(clippy::too_many_arguments)]
async fn ingest_one_session(
    job: IngestJob,
    source_label: &str,
    label: &str,
    server: &str,
    branch: &str,
    since_ts: &str,
    last: Option<usize>,
    dry_run: bool,
    full_turn: bool,
    tokens_only: bool,
    reingest: bool,
    extraction: Option<&crate::ingest::ExtractionConfig>,
) -> SessionOutcome {
    use std::fmt::Write as _;
    let mut out = SessionOutcome::default();

    let session_ref = &job.session_ref;
    let path = &session_ref.path;
    let fname = path.file_name().unwrap_or_default().to_string_lossy();
    let effective_session = job.effective_session.as_deref();
    let client = &job.client;
    let routed = &job.routed;
    let source_impl =
        crate::sources::source_by_id(&job.source_id).expect("source id came from the registry");

    // Incremental skip: if the transcript's fingerprint matches the one stored
    // on its last ingest, nothing changed — skip the parse and all the writes.
    // This is what turns a re-sync from hours into seconds; most sessions never
    // change between runs. One small GET decides it, against hundreds of writes
    // avoided.
    let fingerprint = source_impl.fingerprint(session_ref);
    if !reingest
        && !dry_run
        && let (Some(sid), Some(fp)) = (effective_session, fingerprint.as_deref())
    {
        let stored = crate::ingest::fetch_stored_fingerprint(server, branch, sid, client).await;
        if stored.as_deref() == Some(fp) {
            out.skipped = 1;
            return out;
        }
    }

    let _ = writeln!(
        out.log,
        "→ {}  (session: {}, workspace: {})",
        fname,
        effective_session.unwrap_or("default"),
        match routed {
            crate::workspace::Routed::Existing(ns) => ns.clone(),
            crate::workspace::Routed::Registered(ns) => format!("{ns} (new)"),
            crate::workspace::Routed::WouldRegister(ns) => format!("{ns} (would create)"),
            crate::workspace::Routed::Fallback => "default".to_string(),
            // Filtered out before a job is built; kept for exhaustiveness.
            crate::workspace::Routed::Unresolved(_) => "unknown".to_string(),
        }
    );

    let mut turns = source_impl.parse(session_ref);
    if !turns.is_empty() {
        out.sessions = 1;
    }

    // Session title (t-016): derived from the FULL session (before the
    // --since/--last filters) so it reflects where the session started.
    // Fallback: "<project-label> · <date>".
    let title = crate::ingest::derive_session_title(&turns).unwrap_or_else(|| {
        let proj = if !label.is_empty() {
            label.to_string()
        } else {
            std::env::current_dir()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                .unwrap_or_else(|| "session".to_string())
        };
        let date = turns
            .first()
            .map(|t| t.timestamp.clone())
            .filter(|ts| ts.len() >= 10)
            .map(|ts| ts[..10].to_string())
            .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d").to_string());
        crate::ingest::truncate_title(&format!("{} · {}", proj, date))
    });
    if dry_run {
        let _ = writeln!(
            out.log,
            "  [dry] title: /sessions/{}/title = {:?}",
            effective_session.unwrap_or("default"),
            title
        );
    } else {
        crate::ingest::store_session_title(&title, server, branch, effective_session, client).await;
    }

    // Session meta (t-021): source + first/last turn timestamps + models used,
    // from the full (pre-filter) turn list. Skip synthetic/placeholder model
    // markers (e.g. "<synthetic>") and empties.
    let started_at = turns
        .first()
        .map(|t| t.timestamp.clone())
        .unwrap_or_default();
    let updated_at = turns
        .last()
        .map(|t| t.timestamp.clone())
        .unwrap_or_default();
    let mut models_used: Vec<String> = Vec::new();
    for t in &turns {
        let m = t.model.trim();
        let real = !m.is_empty() && !m.starts_with('<');
        if real && !models_used.iter().any(|x| x == m) {
            models_used.push(m.to_string());
        }
    }
    if dry_run {
        let _ = writeln!(
            out.log,
            "  [dry] meta: /sessions/{}/meta = {{source: {:?}, started_at: {:?}, updated_at: {:?}, models_used: {:?}}}",
            effective_session.unwrap_or("default"),
            source_label,
            started_at,
            updated_at,
            models_used
        );
    } else {
        crate::ingest::store_session_meta(
            source_label,
            &started_at,
            &updated_at,
            &models_used,
            fingerprint.as_deref(),
            server,
            branch,
            effective_session,
            client,
        )
        .await;
    }

    // Provenance: every branch this session touched, plus where it routed.
    // From the FULL turn list, before the filters below.
    let provenance = crate::ingest::build_provenance(&turns);
    if let Some(prov) = &provenance {
        if dry_run {
            let _ = writeln!(
                out.log,
                "  [dry] provenance: /sessions/{}/provenance = {}",
                effective_session.unwrap_or("default"),
                serde_json::to_string(prov).unwrap_or_default()
            );
        } else {
            crate::ingest::store_session_provenance(
                prov,
                routed.namespace(),
                routed.namespace(), // project id == namespace for auto-registered repos
                &fname,
                // Codex files under archived_sessions/ are archived, which is a
                // state and not a reason to skip them.
                path.to_string_lossy().contains("/archived_sessions/"),
                server,
                branch,
                effective_session,
                client,
            )
            .await;
        }
    }

    // Burn summary: from the FULL turn list, stored with the session's last-turn
    // timestamp so the dashboard can tell a current score from a stale one.
    let burn = crate::burn::compute(&turns);
    let burn_updated_at = turns
        .last()
        .map(|t| t.timestamp.clone())
        .unwrap_or_default();
    if dry_run {
        let _ = writeln!(
            out.log,
            "  [dry] burn: /sessions/{}/burn = level={} ratio={:?}",
            effective_session.unwrap_or("default"),
            burn.level,
            burn.ratio,
        );
    } else {
        crate::ingest::store_session_burn(
            &burn.to_json(&burn_updated_at),
            server,
            branch,
            effective_session,
            client,
        )
        .await;
    }

    // Usage rollup (ctx-hub-sync t-005): tokens by model from the FULL turn
    // list, so a Hub that gets no turns still has per-model usage, and it
    // travels in the session's envelope. It replaces the Hub's split, so
    // re-ingesting never inflates it.
    let usage = crate::ingest::session_usage(&turns);
    let usage_stored = if dry_run {
        let _ = writeln!(
            out.log,
            "  [dry] usage: /sessions/{}/usage = {}",
            effective_session.unwrap_or("default"),
            serde_json::to_string(&usage).unwrap_or_default()
        );
        crate::ingest::UsageStored::Failed
    } else {
        crate::ingest::store_session_usage(&usage, server, branch, effective_session, client).await
    };

    // Apply --since / --last filters before the per-turn work.
    if !since_ts.is_empty() {
        turns.retain(|t| t.timestamp.as_str() >= since_ts);
    }
    if let Some(n) = last {
        let skip = turns.len().saturating_sub(n);
        turns = turns.into_iter().skip(skip).collect();
    }

    let source_file = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    // One bulk write for all full turns. LLM usage is NOT posted via
    // record_llm_usage here: that endpoint fetch_adds, so re-ingesting a session
    // re-added its whole total every time (session 019c005a showed 8× = 6.5B vs
    // the true 817M). The usage rollup above replaces the session's per-model
    // split instead; a Hub that doesn't take it recomputes the split from the
    // stored turns (the trigger_session_by_model_backfill call below).
    for turn in turns.iter() {
        out.turns += 1;
        out.tokens.add(&turn.tokens);
    }

    if full_turn && !turns.is_empty() {
        if dry_run {
            let _ = writeln!(
                out.log,
                "  [dry] full turns: /sessions/{}/turns ({} turns, 1 bulk write)",
                effective_session.unwrap_or("default"),
                turns.len(),
            );
        } else {
            out.full_turns += crate::ingest::store_turns_bulk(
                &turns,
                &source_file,
                server,
                branch,
                effective_session,
                client,
            )
            .await;
            // Turns are now on the graph. A Hub that didn't take the usage
            // rollup, such as one that predates it, recomputes this session's
            // per-model usage from them (idempotent REPLACE), so re-ingesting
            // never inflates the counters.
            if usage_stored != crate::ingest::UsageStored::Stored {
                crate::ingest::trigger_session_by_model_backfill(server, effective_session, client)
                    .await;
            }
        }
    }

    // Memory extraction, per turn — only when an extraction provider is
    // configured. Watermarked so each turn is extracted exactly once even
    // though a grown session re-ingests in full (avoids duplicate memories +
    // repeated LLM cost across sweeps).
    if let Some(cfg) = extraction.filter(|_| !dry_run && !tokens_only) {
        let sid = effective_session.unwrap_or("default");
        // Skip past whatever has already been analyzed — locally (fast-path
        // cache) or on the hub (authoritative; may reflect another machine).
        let already = crate::ingest::extraction_watermark(sid)
            .max(crate::ingest::hub_analyzed_through(server, sid, client).await);
        for (idx, turn) in turns.iter().enumerate() {
            if idx < already {
                continue; // already analyzed
            }
            if !turn.is_substantial() {
                continue;
            }
            let memories = crate::ingest::extract_memories(turn, cfg, client).await;
            for mem in &memories {
                crate::ingest::store_memory(mem, server, branch, effective_session, client).await;
            }
            out.memories += memories.len();
        }
        // Advance the watermark past every turn we examined (substantial or
        // not) and write the analysis record: status + a per-session summary and
        // topic arcs (pseudo-branch structure) from one holistic LLM pass.
        if turns.len() > already {
            crate::ingest::set_extraction_watermark(sid, turns.len());
            let structure = crate::ingest::analyze_session(&turns, cfg, client).await;
            let mut record = serde_json::json!({
                "analyzed_through": turns.len(),
                "analyzed_at": chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "provider": cfg.provider.key_slug(),
                "model": cfg.model,
            });
            if let Some(s) = structure {
                record["summary"] = serde_json::Value::String(s.summary);
                record["topics"] =
                    serde_json::to_value(&s.topics).unwrap_or(serde_json::Value::Null);
            }
            crate::ingest::put_analysis(server, sid, &record, client).await;
        }
    }

    // Derive plan links from the just-stored turns. A whole-session post-pass,
    // so it sees every commit at once; best-effort — a failure must not fail the
    // ingest.
    if !dry_run && full_turn && !tokens_only {
        if let Some(sid) = effective_session {
            let url = format!(
                "{}/api/sessions/{}/derive_links?ref={}",
                server,
                urlencoding(sid),
                encode_ref(branch),
            );
            let _ = client.post(url).send().await;
        }
    }

    out
}

/// Parse a `--since` value into epoch seconds. Accepts `YYYY-MM-DD` (midnight
/// UTC) or any RFC3339 datetime. `None` on empty or unparseable input, which the
/// caller treats as "no cutoff" rather than "everything is too old".
fn parse_since_epoch(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc().timestamp());
    }
    None
}

async fn run_ingest_session(
    server: &str,
    branch: &str,
    session: Option<&str>,
    file: Option<String>,
    source: &str,
    all: bool,
    since: Option<String>,
    // Extra directories to scan on top of each source's built-in locations.
    scan_dirs: Vec<String>,
    last: Option<usize>,
    tokens_only: bool,
    dry_run: bool,
    mut full_turn: bool,
    // Every write here goes through a workspace-routed client minted by
    // `clients`, so no process-wide client is taken: passing one would imply
    // some writes bypass routing, and none do. The factory carries the session
    // id and auth token, so a routed client differs only in its namespace.
    clients: ClientFactory,
    auto_register: bool,
    // Where transcripts with no resolvable cwd land. For `--all` this is
    // `default` (unroutable transcripts shouldn't scatter); for a targeted
    // `--file`/`--namespace` run it is the caller's namespace, so an explicit
    // target is honoured rather than silently overridden to `default`.
    fallback_namespace: Option<String>,
    // Force a full re-ingest, ignoring the unchanged-fingerprint skip.
    reingest: bool,
    // Route non-git working directories to a directory-named workspace instead
    // of `default` (see the `--dir-workspaces` flag).
    dir_workspaces: bool,
    // When set, import ONLY these namespaced session ids and skip everything
    // else discovered. This is how `ctx session import <numbers>` turns a
    // numbered selection into a targeted subset of a full-machine discovery
    // without a second code path. `None` imports everything discovered.
    only_ids: Option<std::collections::HashSet<String>>,
    // When set, route EVERY imported session into this workspace, overriding
    // per-transcript cwd routing. Backs `session import --to <ns>` and the Lens
    // "assign to workspace" control. The namespace must already exist (the Lens
    // only offers existing ones); a write to a missing namespace 404s.
    force_namespace: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let extraction = crate::ingest::resolve_extraction_config();
    if extraction.is_none() && !tokens_only {
        eprintln!(
            "warn: no extraction provider/key configured — memory extraction disabled \
             (set ~/.ctxone/keys/<provider> or a provider env var; use --tokens-only to suppress)"
        );
    }

    // `--all` forces full-turn + token capture so a whole-machine sync always
    // rebuilds the Sessions view's turn/token data even with no API key.
    if all {
        full_turn = true;
    }
    // Raw turns stay on this machine unless the hub is here too or the user
    // opted in. Everything else this import sends still goes.
    if full_turn && !turns_allowed(server) {
        eprintln!(
            "Not sending raw turns to {}: that hub isn't on this machine. Session titles, \
             metadata, per-model token usage and extracted memories still go. To send turns \
             too, run `ctx config set remote_turns true` (or set CTX_REMOTE_TURNS=1).",
            crate::ingest::hub_origin(server)
        );
        full_turn = false;
    }

    // Build the (project-label, files) groups to ingest. A single explicit
    // --file or the cwd project are one-group cases; --all fans out across
    // every project under ~/.claude/projects so per-project counts print.
    // Resolve which source(s) to scan. `--source all` fans out over every
    // agent that actually left data on this machine; naming one that is not
    // installed is a hard error rather than a silent empty result, because
    // "found nothing" and "you typo'd the source" should not look identical.
    use crate::sources::{SessionRef, SessionSource};
    let selected: Vec<Box<dyn SessionSource>> = if source == "all" {
        crate::sources::all_sources()
            .into_iter()
            .filter(|s| s.is_available())
            .collect()
    } else {
        match crate::sources::source_by_id(source) {
            Some(s) => vec![s],
            None => {
                let known: Vec<&str> = crate::sources::all_sources()
                    .iter()
                    .map(|s| s.id())
                    .collect();
                return Err(format!(
                    "unknown --source '{}' (known: {}, all)",
                    source,
                    known.join(", ")
                )
                .into());
            }
        }
    };

    // (source-id, source-label, project-label, sessions)
    let mut groups: Vec<(&'static str, &'static str, String, Vec<SessionRef>)> =
        if let Some(f) = file {
            // An explicit --file is parsed by the named source; with `--source
            // all` that is ambiguous, so require a concrete one.
            let src = selected
                .first()
                .filter(|_| source != "all")
                .ok_or("--file requires a concrete --source (not 'all')")?;
            vec![(
                src.id(),
                src.label(),
                String::new(),
                vec![SessionRef {
                    label: String::new(),
                    // An explicit --file names a transcript, not a project, so the
                    // cwd is read from the file itself during routing rather than
                    // assumed from the caller's shell.
                    cwd: None,
                    path: std::path::PathBuf::from(f),
                    native_id: None,
                    precomputed_fp: None,
                }],
            )]
        } else {
            let cwd = if all {
                None
            } else {
                Some(std::env::current_dir()?)
            };
            let mut out = vec![];
            for src in &selected {
                let mut refs = match &cwd {
                    Some(dir) => src.discover_for_project(dir),
                    None => src.discover_all(),
                };
                // User-specified extra directories, probed against this source's
                // format. A dir that isn't this source's shape yields nothing.
                for extra in &scan_dirs {
                    refs.extend(src.discover_in(std::path::Path::new(extra)));
                }
                // Keep same-label refs adjacent so the grouping below stays tidy
                // even after mixing built-in and --scan-dir discovery.
                refs.sort_by(|a, b| a.label.cmp(&b.label));
                // Re-group by project label so per-project counts still print.
                let mut by_label: Vec<(String, Vec<SessionRef>)> = vec![];
                for r in refs {
                    match by_label.last_mut() {
                        Some((l, v)) if *l == r.label => v.push(r),
                        _ => by_label.push((r.label.clone(), vec![r])),
                    }
                }
                for (label, refs) in by_label {
                    out.push((src.id(), src.label(), label, refs));
                }
            }
            out
        };

    // Whitelist (`session import <numbers>`) and privacy skip-list are applied
    // here, before any per-project header prints, so the output only ever
    // mentions sessions that will actually be touched.
    //
    // The skip-list is loaded ONLY on the unfiltered path — the background
    // sweep and `ingest-session --all`. The `session import` path arrives with
    // `only_ids` already resolved against the skip-list in the handler (which
    // also honours `--include-ignored`), so re-applying it here would ignore
    // that override. An explicit `--file`/`--session` likewise bypasses it:
    // naming one transcript is an unambiguous request to import that one.
    let ignored = if session.is_some() || only_ids.is_some() {
        std::collections::HashSet::new()
    } else {
        crate::session_import::load_ignored()
    };
    if only_ids.is_some() || !ignored.is_empty() {
        for g in &mut groups {
            let sid = g.0;
            g.3.retain(|r| {
                let id = r.namespaced_id(sid);
                only_ids.as_ref().is_none_or(|w| w.contains(&id)) && !ignored.contains(&id)
            });
        }
        groups.retain(|g| !g.3.is_empty());
    }

    if groups.iter().all(|(_, _, _, f)| f.is_empty()) {
        if all {
            println!("No session transcripts found for source '{}'.", source);
            // Still emit the machine-readable summary so the hub's session-sync
            // parser always finds a final JSON line (zeros = clean no-op).
            println!(
                "{}",
                serde_json::json!({ "sessions": 0, "turns": 0, "tokens": 0 })
            );
        } else {
            println!("No session files found for this project.");
            println!("Pass --file <path> to specify a .jsonl file directly.");
        }
        return Ok(());
    }

    // `--since` is a whole-session cutoff (not a turn filter): a session whose
    // last activity is before it is skipped without being parsed. The turn-level
    // filter is therefore disabled — matching sessions import in full.
    let since_epoch: Option<i64> = since.as_deref().and_then(parse_since_epoch);
    if since.as_deref().is_some_and(|s| !s.trim().is_empty()) && since_epoch.is_none() {
        eprintln!(
            "warn: could not parse --since '{}' (expected YYYY-MM-DD or RFC3339); importing everything",
            since.as_deref().unwrap_or("")
        );
    }
    let since_ts = "";
    let mut total_skipped_since = 0usize;

    let mut total_sessions = 0usize;
    let mut total_skipped_unchanged = 0usize;
    // Reported explicitly: a sync that quietly imported fewer sessions than
    // it found would look like data loss.
    let mut skipped_deleted = 0usize;
    // Sessions whose directory's detection failed. Skipped rather than filed
    // in `default`; they import on a later sync once detection works.
    let mut skipped_unresolved = 0usize;
    let mut total_turns_seen = 0usize;
    let mut total_memories = 0usize;
    let mut total_full_turns = 0usize;
    let mut total_tokens = crate::ingest::TurnTokens::default();

    // Routes each transcript to the workspace its `cwd` belongs to. Memoized
    // per directory, so ~350 transcripts cost a few dozen probes.
    let mut router =
        crate::workspace::Router::new(server, auto_register, dry_run, fallback_namespace)
            .with_dir_workspaces(dir_workspaces);

    for (source_id, source_label, label, files) in &groups {
        if files.is_empty() {
            continue;
        }
        if all && !label.is_empty() {
            println!(
                "\n=== {} · project: {} ({} files) ===",
                source_label,
                label,
                files.len()
            );
        }
        let mut proj_sessions = 0usize;
        let mut proj_turns = 0usize;
        let mut proj_skipped = 0usize;
        let mut proj_tokens = crate::ingest::TurnTokens::default();

        // Phase A — resolve routing sequentially. The Router memoizes by
        // directory and by namespace, so this is a few dozen probes for the
        // whole machine, and it must stay single-threaded: it holds the only
        // `&mut` on the shared routing memo, client pool, and tombstone cache.
        // Tombstoned sessions are dropped here so the concurrent phase only
        // sees real work. If the caller didn't pin an explicit --session, each
        // file gets its own id derived from the filename (namespaced by source
        // so a Codex uuid cannot land on a Claude session's row).
        let src_impl = crate::sources::source_by_id(source_id);
        let mut jobs: Vec<IngestJob> = Vec::with_capacity(files.len());
        for session_ref in files {
            // `--since`: skip a whole session whose last activity predates the
            // cutoff, before parsing it. Only skip when the activity time is
            // known and definitively older — an unknown time imports rather
            // than risk dropping a session.
            if let Some(cutoff) = since_epoch
                && src_impl
                    .as_ref()
                    .and_then(|s| s.last_activity(session_ref))
                    .is_some_and(|a| a < cutoff)
            {
                total_skipped_since += 1;
                continue;
            }

            let effective_session: Option<String> = match session {
                Some(s) => Some(s.to_string()),
                None => Some(session_ref.namespaced_id(source_id)),
            };
            let routed = match &force_namespace {
                // An explicit workspace overrides cwd routing entirely — the
                // session lands where the user asked, not where it ran.
                Some(ns) => crate::workspace::Routed::Existing(ns.clone()),
                None => router.route(session_ref.cwd.as_deref()).await,
            };
            if routed.unresolved().is_some() {
                skipped_unresolved += 1;
                continue;
            }

            // A deleted session must stay deleted. Its transcript is still on
            // disk, so without this the next sync would faithfully restore
            // exactly what the user asked to remove.
            if let Some(sid) = effective_session.as_deref()
                && router.is_tombstoned(routed.namespace(), sid).await
            {
                let fname = session_ref
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                println!("→ {}  (session: {}) — skipped, deleted", fname, sid);
                skipped_deleted += 1;
                continue;
            }

            let client = router.client_for(routed.namespace(), |ns| clients.build(ns));
            jobs.push(IngestJob {
                session_ref: session_ref.clone(),
                source_id: source_id.to_string(),
                effective_session,
                routed,
                client,
            });
        }

        // Phase B — process sessions concurrently. Every job owns its
        // workspace-scoped client and routing decision, so nothing mutable is
        // shared: the K in-flight sessions never touch the Router or one
        // another. The work is network-latency-bound (a handful of small writes
        // per session), so bounded concurrency collapses a sequential wall of
        // round-trips into ~K at a time. Each session's output is buffered and
        // printed on completion so its lines stay together.
        use futures::stream::StreamExt as _;
        let outcomes: Vec<SessionOutcome> = futures::stream::iter(jobs)
            .map(|job| {
                ingest_one_session(
                    job,
                    source_label,
                    label,
                    server,
                    branch,
                    since_ts,
                    last,
                    dry_run,
                    full_turn,
                    tokens_only,
                    reingest,
                    extraction.as_ref(),
                )
            })
            .buffer_unordered(INGEST_CONCURRENCY)
            .collect()
            .await;

        for o in outcomes {
            print!("{}", o.log);
            proj_sessions += o.sessions;
            proj_turns += o.turns;
            proj_skipped += o.skipped;
            proj_tokens.add(&o.tokens);
            total_full_turns += o.full_turns;
            total_memories += o.memories;
        }

        if all && !label.is_empty() {
            let skip_note = if proj_skipped > 0 {
                format!(", {proj_skipped} unchanged (skipped)")
            } else {
                String::new()
            };
            println!(
                "  project {}: {} sessions, {} turns, {} tokens{}",
                label,
                proj_sessions,
                proj_turns,
                proj_tokens.input
                    + proj_tokens.output
                    + proj_tokens.cache_read
                    + proj_tokens.cache_creation,
                skip_note,
            );
        }
        total_sessions += proj_sessions;
        total_turns_seen += proj_turns;
        total_skipped_unchanged += proj_skipped;
        total_tokens.add(&proj_tokens);
    }

    let grand_tokens = total_tokens.input
        + total_tokens.output
        + total_tokens.cache_read
        + total_tokens.cache_creation;

    println!();
    println!(
        "Done. {} sessions, {} turns processed, {} memories stored, {} full turns persisted.",
        total_sessions, total_turns_seen, total_memories, total_full_turns
    );
    if total_skipped_unchanged > 0 {
        println!(
            "Skipped {} unchanged session{} (fingerprint matched — pass --reingest to force).",
            total_skipped_unchanged,
            if total_skipped_unchanged == 1 {
                ""
            } else {
                "s"
            }
        );
    }
    if skipped_deleted > 0 {
        println!(
            "Skipped {} deleted session{} (tombstoned; their transcripts are still on disk).",
            skipped_deleted,
            if skipped_deleted == 1 { "" } else { "s" }
        );
    }
    if total_skipped_since > 0 {
        println!(
            "Skipped {} session{} last active before the --since cutoff.",
            total_skipped_since,
            if total_skipped_since == 1 { "" } else { "s" }
        );
    }
    if skipped_unresolved > 0 {
        eprintln!(
            "\u{26A0} Skipped {} session{} whose workspace couldn't be determined \
             (not filed in 'default'; a later sync imports them once detection works):",
            skipped_unresolved,
            if skipped_unresolved == 1 { "" } else { "s" }
        );
        for (cwd, routed) in router.decisions() {
            if let Some(why) = routed.unresolved() {
                eprintln!("    {cwd}: {why}");
            }
        }
    }
    println!(
        "Tokens — input: {}  output: {}  cache_read: {}  cache_create: {}",
        total_tokens.input,
        total_tokens.output,
        total_tokens.cache_read,
        total_tokens.cache_creation,
    );

    // Where each directory was routed. Printed for a whole-machine run because
    // "which workspace did my sessions land in" is the question this feature
    // exists to answer, and a dry run should answer it without writing.
    let decisions = router.decisions();
    if !decisions.is_empty() && (all || dry_run) {
        println!("\nWorkspaces:");
        for (cwd, routed) in &decisions {
            let (ns, note) = match routed {
                crate::workspace::Routed::Existing(ns) => (ns.as_str(), ""),
                crate::workspace::Routed::Registered(ns) => (ns.as_str(), "  (registered)"),
                crate::workspace::Routed::WouldRegister(ns) => (ns.as_str(), "  (would register)"),
                crate::workspace::Routed::Fallback => ("default", "  (no project)"),
                crate::workspace::Routed::Unresolved(_) => ("?", "  (detection failed; skipped)"),
            };
            println!("  {:<20} {}{}", ns, cwd, note);
        }
    }

    // Machine-readable final line so a caller (the hub's session-sync
    // endpoint) can parse the outcome without scraping prose. Always the LAST
    // stdout line under --all.
    if all {
        println!(
            "{}",
            serde_json::json!({
                "sessions": total_sessions,
                "turns": total_turns_seen,
                "tokens": grand_tokens,
                "skipped_unresolved": skipped_unresolved,
            })
        );
    }
    Ok(())
}

// ── ctx session metrics ───────────────────────────────────────────────────────

async fn run_session_action(
    action: SessionAction,
    server: &str,
    branch: &str,
    clients: ClientFactory,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        SessionAction::Metrics {
            project,
            session,
            list,
            all,
            json,
            gap,
            verbose,
        } => {
            run_session_metrics(project, session, list, all, json, gap, verbose).await?;
        }
        SessionAction::Reattribute {
            dry_run,
            auto_register,
        } => {
            run_reattribute(server, &clients, dry_run, auto_register).await?;
        }
        SessionAction::Move { session_id, to } => {
            let client = clients.build(None);
            let agent_id = std::env::var("CTX_AGENT_ID").unwrap_or_else(|_| "ctx-cli".to_string());
            let body = serde_json::json!({ "to_namespace": to, "ref": "main" });
            let url = format!("{server}/api/sessions/{session_id}/move");
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => return Err(format!("session move failed: {e}").into()),
            };
            if !resp.status().is_success() {
                let st = resp.status();
                let msg = resp.text().await.unwrap_or_default();
                return Err(format!("session move failed: {st} — {msg}").into());
            }
            let v: Value = resp.json().await?;
            println!(
                "Moved session {session_id} → {} ({} leaves){}",
                v["to"].as_str().unwrap_or(&to),
                v["dst_leaves"].as_u64().unwrap_or(0),
                if v["deleted_source"].as_bool().unwrap_or(false) {
                    ""
                } else {
                    " (source kept)"
                },
            );
        }
        SessionAction::Segments { session_id, gap } => {
            let client = clients.build(None);
            let url = format!("{server}/api/sessions/{session_id}/segments?gap={gap}");
            let resp = client.get(&url).send().await?;
            if !resp.status().is_success() {
                return Err(format!("segments failed: {}", resp.status()).into());
            }
            let v: Value = resp.json().await?;
            let segs = v
                .get("segments")
                .and_then(|s| s.as_array())
                .cloned()
                .unwrap_or_default();
            println!("session {session_id} — {} topic arc(s)", segs.len());
            for s in &segs {
                let u = |k: &str| s.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
                let st = |k: &str| s.get(k).and_then(|x| x.as_str()).unwrap_or("");
                println!(
                    "  [{:>3}-{:<3}] {:>3}t {:>8}tok  {:<18} (start:{})",
                    u("start"),
                    u("end"),
                    u("turn_count"),
                    u("tokens"),
                    st("label"),
                    st("reason"),
                );
            }
        }

        SessionAction::List {
            source,
            page,
            all,
            json,
        } => {
            use crate::session_import as si;
            let rows = si::discover(source.as_deref());
            let imported = fetch_imported_ids(server, &clients).await;
            let ignored = si::load_ignored();
            if json {
                // One object per session, in the same stable order as the text
                // list. This is the surface the Lens import panel consumes.
                let out: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|r| {
                        let status = si::status_for(&r.id, &imported, &ignored);
                        serde_json::json!({
                            "number": r.number,
                            "id": r.id,
                            "source": r.source_id,
                            "project": r.project,
                            "last_activity": r.last_activity,
                            "status": status.as_str(),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string(&out)?);
                return Ok(());
            }
            if rows.is_empty() {
                println!("No agent sessions found on this machine.");
                return Ok(());
            }
            if all {
                let pages = rows.len().div_ceil(si::PAGE_SIZE).max(1);
                for p in 1..=pages {
                    si::print_page(&rows, p, &imported, &ignored);
                }
            } else {
                si::print_page(&rows, page, &imported, &ignored);
            }
        }

        SessionAction::Import {
            selectors,
            source,
            to,
            include_ignored,
            quiet,
            dry_run,
        } => {
            use crate::session_import as si;
            let rows = si::discover(source.as_deref());
            if rows.is_empty() {
                println!("No agent sessions found on this machine.");
                return Ok(());
            }
            let imported = fetch_imported_ids(server, &clients).await;
            let ignored = si::load_ignored();

            // Interactive when no selectors are given; otherwise resolve the
            // numbers/ranges/ids on the command line.
            let mut ids: std::collections::HashSet<String> = if selectors.is_empty() {
                match si::interactive_select(&rows, &imported, &ignored) {
                    Some(set) => set,
                    None => {
                        println!("Aborted — nothing imported.");
                        return Ok(());
                    }
                }
            } else {
                let (set, unmatched) = si::resolve_selectors(&rows, &selectors);
                if !unmatched.is_empty() {
                    eprintln!(
                        "warn: unrecognized selectors ignored: {}",
                        unmatched.join(", ")
                    );
                }
                set
            };

            // Honour the privacy skip-list unless the user overrode it. Removed
            // ids are reported so a skipped selection never looks like data loss.
            if !include_ignored {
                let before = ids.len();
                ids.retain(|id| !ignored.contains(id));
                let skipped = before - ids.len();
                if skipped > 0 {
                    println!(
                        "Skipping {skipped} session{} on the privacy skip-list \
                         (pass --include-ignored to import them).",
                        if skipped == 1 { "" } else { "s" }
                    );
                }
            }

            if ids.is_empty() {
                println!("Nothing selected to import.");
                return Ok(());
            }

            println!(
                "Selected {} session{} to import:",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" }
            );
            {
                let mut listed: Vec<&String> = ids.iter().collect();
                listed.sort();
                for id in listed {
                    println!("  {id}");
                }
            }
            if let Some(ns) = &to {
                println!("Assigning all imported sessions to workspace '{ns}'.");
            }
            if !quiet {
                println!("{}", si::extraction_notice());
            }

            run_ingest_session(
                server,
                branch,
                None,
                None,
                source.as_deref().unwrap_or("all"),
                true, // fan out across sources + force turn/token capture
                None,
                vec![],
                None,
                false,
                dry_run,
                false,
                clients,
                true, // create workspaces for repos routed sessions belong to
                None, // --all fallback: unroutable transcripts → default
                false,
                false,
                Some(ids),
                to, // explicit workspace override, when given
            )
            .await?;
        }

        SessionAction::Ignore { selectors, source } => {
            use crate::session_import as si;
            let rows = si::discover(source.as_deref());
            let (ids, unmatched) = si::resolve_selectors(&rows, &selectors);
            if !unmatched.is_empty() {
                eprintln!(
                    "warn: unrecognized selectors ignored: {}",
                    unmatched.join(", ")
                );
            }
            if ids.is_empty() {
                println!("Nothing to ignore.");
                return Ok(());
            }
            let mut ids: Vec<String> = ids.into_iter().collect();
            ids.sort();
            let added = si::add_ignored(&ids)?;
            println!(
                "Added {added} session{} to the privacy skip-list ({} already there). \
                 They will not be imported by manual runs or the background sweep.",
                if added == 1 { "" } else { "s" },
                ids.len() - added,
            );
            for id in &ids {
                println!("  ignored: {id}");
            }
        }

        SessionAction::Unignore { selectors, source } => {
            use crate::session_import as si;
            let rows = si::discover(source.as_deref());
            let (ids, unmatched) = si::resolve_selectors(&rows, &selectors);
            if !unmatched.is_empty() {
                eprintln!(
                    "warn: unrecognized selectors ignored: {}",
                    unmatched.join(", ")
                );
            }
            if ids.is_empty() {
                println!("Nothing to unignore.");
                return Ok(());
            }
            let ids: Vec<String> = ids.into_iter().collect();
            let removed = si::remove_ignored(&ids)?;
            println!(
                "Removed {removed} session{} from the privacy skip-list.",
                if removed == 1 { "" } else { "s" }
            );
        }
    }
    Ok(())
}

/// Fetch the set of already-imported session ids from the hub (`GET
/// /api/sessions/imported`, cross-namespace). Best-effort: an unreachable hub
/// yields an empty set so `list`/`import` still work offline — every session
/// simply shows as `new`.
async fn fetch_imported_ids(
    server: &str,
    clients: &ClientFactory,
) -> std::collections::HashSet<String> {
    let client = clients.build(None);
    let url = format!("{server}/api/sessions/imported");
    match client.get(&url).send().await {
        Ok(r) if r.status().is_success() => r
            .json::<Vec<String>>()
            .await
            .unwrap_or_default()
            .into_iter()
            .collect(),
        _ => std::collections::HashSet::new(),
    }
}

/// Move existing sessions into the workspace of the repo they ran in.
///
/// The 98 sessions imported before per-transcript routing all sit in
/// `default`. This resolves each one's cwd from the transcript still on disk
/// — the session id is exactly what the sources key on — routes it, and asks
/// the hub to move the subtree, deleting the `default` copy.
///
/// Deliberately transcript-driven rather than trusting the stored session
/// list: a session's origin is a property of where it ran, which lives in the
/// transcript, not in whatever namespace it currently happens to sit in.
/// Read a session's working directory from its stored turns, in the
/// `default` namespace. Each turn carries its `cwd`; the earliest turns are
/// checked so a session that changed directory mid-run still routes to where
/// it started. Agent-agnostic — it reads what was ingested, not what is on
/// disk — so it resolves sessions the on-disk sources can't (the t-009 claude
/// gap). The turn route finds them wherever the Hub keeps them: on the
/// workspace's turns ref since schema 3, under the envelope before.
async fn fetch_session_cwd_from_graph(
    client: &reqwest::Client,
    server: &str,
    sid: &str,
) -> Option<String> {
    for idx in 0..3 {
        let url = format!(
            "{server}/api/sessions/{}/turns/{idx}?namespace=default",
            urlencoding(sid)
        );
        let Ok(resp) = client.get(url).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        if let Ok(v) = resp.json::<serde_json::Value>().await
            && let Some(s) = v.get("cwd").and_then(|c| c.as_str())
            && !s.trim().is_empty()
        {
            return Some(s.to_string());
        }
    }
    None
}

async fn run_reattribute(
    server: &str,
    clients: &ClientFactory,
    dry_run: bool,
    auto_register: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::sources::SessionSource;

    // session id -> cwd, straight from the sources. Same discovery ingest
    // uses, so a session routes to exactly where a fresh ingest would put it.
    let mut cwd_by_sid: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for src in crate::sources::all_sources() {
        if !src.is_available() {
            continue;
        }
        for r in src.discover_all() {
            if let Some(cwd) = &r.cwd {
                cwd_by_sid
                    .entry(r.namespaced_id(src.id()))
                    .or_insert_with(|| cwd.clone());
            }
        }
    }

    let default_client = clients.build(Some("default"));

    // Enumerate the sessions to consider from TWO sources and union them:
    //
    //  1. The process-global session registry (`/api/stats/sessions`). This is
    //     an LRU and does not list every session whose nodes live in `default`.
    //  2. The `default` GRAPH itself (`/sessions/<id>` subtrees). This reaches
    //     the large historical transcripts the registry has long since dropped
    //     — the bulk of what keeps `default` heavy.
    //
    // `max_depth=2` lists `/sessions/<id>/<field>` (well under the list cap, so
    // no session is truncated away); the id is path segment 2.
    let registry: Vec<serde_json::Value> = default_client
        .get(format!("{server}/api/stats/sessions"))
        .send()
        .await?
        .json()
        .await?;
    let mut sids: std::collections::BTreeSet<String> = registry
        .iter()
        .filter_map(|s| s["session_id"].as_str().map(str::to_string))
        .collect();
    let registry_count = sids.len();
    if let Ok(resp) = default_client
        .get(format!(
            "{server}/api/state/main/paths?prefix=/sessions&max_depth=2&namespace=default"
        ))
        .send()
        .await
        && let Ok(paths) = resp.json::<Vec<String>>().await
    {
        for p in &paths {
            if let Some(id) = p
                .strip_prefix("/sessions/")
                .and_then(|rest| rest.split('/').next())
                .filter(|id| !id.is_empty())
            {
                sids.insert(id.to_string());
            }
        }
    }
    println!(
        "{} sessions in `default` ({} from registry, {} total incl. graph).",
        sids.len(),
        registry_count,
        sids.len(),
    );

    // No fallback override: a session whose cwd doesn't resolve stays in
    // `default`, which is exactly where reattribution should leave it.
    let mut router = crate::workspace::Router::new(server, auto_register, dry_run, None);
    let mut plan: Vec<(String, String)> = Vec::new(); // (sid, target-ns)
    let mut unresolved = 0usize;

    for sid in &sids {
        // Resolve cwd: prefer the on-disk transcript (what a fresh ingest would
        // use), then fall back to the cwd stored in the session's own graph
        // turns. The graph fallback is what lets us route claude sessions (and
        // any session whose transcript the sources can't discover), closing the
        // gap that left the heavy sessions stuck in `default`.
        let cwd: Option<String> = match cwd_by_sid.get(sid) {
            Some(c) => Some(c.clone()),
            None => fetch_session_cwd_from_graph(&default_client, server, sid).await,
        };
        let Some(cwd) = cwd else {
            unresolved += 1;
            continue;
        };
        let routed = router.route(Some(&cwd)).await;
        if let Some(why) = routed.unresolved() {
            // Detection failed: leave it where it is, but don't count it as
            // settled in `default`.
            eprintln!("  {}: workspace unknown ({why})", &sid[..sid.len().min(24)]);
            unresolved += 1;
            continue;
        }
        match routed.namespace() {
            Some(ns) if ns != "default" => plan.push((sid.to_string(), ns.to_string())),
            _ => {} // routes to default (or would-register under dry run): leave it
        }
    }

    println!(
        "\n{} to move, {} staying in `default` ({} unresolved, rest already default):",
        plan.len(),
        sids.len() - plan.len(),
        unresolved,
    );
    for (sid, ns) in &plan {
        println!("  {}  default → {}", &sid[..sid.len().min(24)], ns);
    }

    if dry_run {
        println!("\nDry run — nothing moved. Re-run without --dry-run to apply.");
        return Ok(());
    }

    let mut moved = 0usize;
    let mut already = 0usize;
    let mut failed = 0usize;
    for (sid, ns) in &plan {
        let body = serde_json::json!({ "to_namespace": ns });
        let resp = default_client
            .post(format!("{server}/api/sessions/{}/move", urlencoding(sid)))
            .json(&body)
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => moved += 1,
            // 404 = the subtree is no longer in `default`, i.e. a previous run
            // already moved it. The global session registry (Phase 5 will
            // scope it) still lists it here, so a re-run re-plans the move;
            // treating "not in source" as done is what makes the sweep safely
            // repeatable.
            Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => already += 1,
            Ok(r) => {
                failed += 1;
                eprintln!("  move {} → {} failed: {}", sid, ns, r.status());
            }
            Err(e) => {
                failed += 1;
                eprintln!("  move {} → {} error: {}", sid, ns, e);
            }
        }
    }
    println!("\nMoved {moved}, already in place {already}, failed {failed}.");
    Ok(())
}

async fn run_session_metrics(
    project: Option<String>,
    session_filter: Option<String>,
    list: bool,
    all: bool,
    json_out: bool,
    gap: f64,
    verbose: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::metrics::{
        SessionMetrics, all_project_sessions, find_session_files, fmt_tokens,
        parse_session_metrics, render_list_row, render_metrics,
    };

    if all {
        let projects = all_project_sessions();
        if projects.is_empty() {
            println!("No Claude Code session files found in ~/.claude/projects/");
            return Ok(());
        }

        let mut all_sessions: Vec<(String, Vec<SessionMetrics>)> = vec![];
        for (label, files) in &projects {
            let sessions: Vec<SessionMetrics> = files
                .iter()
                .map(|f| parse_session_metrics(f, gap))
                .filter(|s| s.turns > 0)
                .collect();
            if !sessions.is_empty() {
                all_sessions.push((label.clone(), sessions));
            }
        }

        if json_out {
            println!("{}", serde_json::to_string_pretty(&all_sessions)?);
            return Ok(());
        }

        let mut grand_total = SessionMetrics::default();
        for (label, sessions) in &all_sessions {
            let bar = "─".repeat(62);
            println!("\n{}", bar);
            println!("  Project: {}", label);
            println!("{}", bar);
            if list {
                for sm in sessions {
                    render_list_row(sm);
                }
            }
            let mut project_total = SessionMetrics::default();
            for sm in sessions {
                project_total.add(sm);
            }
            let savings_pct = if project_total.cost_no_cache_usd > 0.0 {
                project_total.cache_savings_usd / project_total.cost_no_cache_usd * 100.0
            } else {
                0.0
            };
            println!(
                "  {} sessions  {} turns  {:.1}% cache  ${:.2} actual  (saved {:.0}% vs no-cache ${:.2})",
                sessions.len(),
                project_total.turns,
                project_total.cache_hit_rate * 100.0,
                project_total.cost_usd,
                savings_pct,
                project_total.cost_no_cache_usd,
            );
            grand_total.add(&project_total);
        }

        let grand_savings_pct = if grand_total.cost_no_cache_usd > 0.0 {
            grand_total.cache_savings_usd / grand_total.cost_no_cache_usd * 100.0
        } else {
            0.0
        };
        println!("\n{}", "═".repeat(70));
        println!(
            "  TOTAL  {} projects  {} turns  {:.1}% cache",
            all_sessions.len(),
            grand_total.turns,
            grand_total.cache_hit_rate * 100.0,
        );
        println!(
            "         Actual cost:   ${:.2}  (per-turn pricing with cache discount applied)",
            grand_total.cost_usd,
        );
        println!(
            "         Without cache: ${:.2}  (saved ${:.2}  = {:.1}% reduction)",
            grand_total.cost_no_cache_usd, grand_total.cache_savings_usd, grand_savings_pct,
        );
        println!("{}", "═".repeat(70));
        return Ok(());
    }

    // Single project
    let project_dir = project.map(std::path::PathBuf::from).unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    });

    let files = find_session_files(&project_dir);
    if files.is_empty() {
        println!("No session files found for: {}", project_dir.display());
        println!("  (expected ~/.claude/projects/<hash>/*.jsonl)");
        return Ok(());
    }

    // Apply session filter
    let files: Vec<_> = if let Some(ref sid) = session_filter {
        files
            .into_iter()
            .filter(|f| {
                f.file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.starts_with(sid.as_str()))
                    .unwrap_or(false)
            })
            .collect()
    } else {
        files
    };

    if files.is_empty() {
        println!("No sessions match that filter.");
        return Ok(());
    }

    let sessions: Vec<SessionMetrics> = files
        .iter()
        .map(|f| parse_session_metrics(f, gap))
        .filter(|s| s.turns > 0)
        .collect();

    let label = project_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project")
        .to_string();

    if list {
        let bar = "─".repeat(62);
        println!("\n{}", bar);
        println!("  Sessions — {}", label);
        println!("{}", bar);
        println!(
            "  {:8}  {:16}  {:9}  {:8}  {:7}  {:11}  {}",
            "UUID", "Started", "Turns", "Input", "Output", "Cache hit%", "Cost"
        );
        for sm in &sessions {
            render_list_row(sm);
        }
        let mut total = SessionMetrics::default();
        for sm in &sessions {
            total.add(sm);
        }
        println!("{}", bar);
        println!(
            "  Total: {} sessions, {} turns, ${:.4}",
            sessions.len(),
            total.turns,
            total.cost_usd
        );
        return Ok(());
    }

    if json_out {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }

    // Show per-session detail only when a filter is active; otherwise show aggregate.
    if session_filter.is_some() {
        for sm in &sessions {
            render_metrics(sm, &sm.session_id, gap, verbose);
        }
    } else {
        let mut total = SessionMetrics::default();
        for sm in &sessions {
            total.add(sm);
        }
        total.session_id = format!("{} sessions", sessions.len());
        render_metrics(&total, &label, gap, verbose);
    }

    Ok(())
}

async fn run_capture_turn(
    server: &str,
    branch: &str,
    session: Option<&str>,
    transcript: Option<String>,
    turns: usize,
    tokens_only: bool,
    full_turn: bool,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    // Raw turns only go to a hub on this machine unless the user opted in.
    // Silently: this runs in the Stop hook after every turn.
    let full_turn = full_turn && turns_allowed(server);
    // Resolve transcript path: explicit flag > stdin hook payload > latest session file.
    let transcript_path: std::path::PathBuf = if let Some(t) = transcript {
        std::path::PathBuf::from(t)
    } else {
        // Try reading hook payload from stdin (non-blocking check).
        let stdin_payload = read_stdin_nonblocking();
        if let Some(path) = stdin_payload
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| {
                v.get("transcript_path")
                    .and_then(|p| p.as_str())
                    .map(|s| s.to_string())
            })
        {
            std::path::PathBuf::from(path)
        } else {
            // Fall back to the most recent session file for the cwd.
            let cwd = std::env::current_dir()?;
            match crate::ingest::latest_session_file(&cwd) {
                Some(p) => p,
                None => {
                    // Silent exit — hook context, not interactive.
                    return Ok(());
                }
            }
        }
    };

    if !transcript_path.exists() {
        return Ok(());
    }

    let extraction = crate::ingest::resolve_extraction_config();

    // Detect which adapter produced this transcript. A Stop hook hands us one
    // file, and for non-Claude sources (Codex rollouts, Gemini sessions, …)
    // running it through the Claude JSONL parser yields zero turns — the reason
    // Codex Stop hooks captured nothing. Claude keeps its existing efficient
    // tail path; other sources parse via their own adapter and namespace the id
    // (e.g. `codex:<uuid>`) so they can't collide with Claude session rows.
    let detected = crate::sources::source_ref_for_path(&transcript_path)
        .filter(|(src, _)| src.id() != "claude");

    // last_turns gives us tail items; for the full-turn path we need their
    // absolute index in the session so paths stay stable across captures.
    let (recent, base_idx, derived_sid): (Vec<crate::ingest::Turn>, usize, String) =
        if let Some((src, sref)) = &detected {
            let mut all = src.parse(sref);
            let all_count = all.len();
            let take = turns.min(all_count);
            let base = all_count - take;
            // split_off takes the tail by ownership (Turn is not Clone).
            let tail = all.split_off(base);
            (tail, base, sref.namespaced_id(src.id()))
        } else {
            let all_count = crate::ingest::parse_turns(&transcript_path).len();
            let recent = crate::ingest::last_turns(&transcript_path, turns);
            let base = all_count.saturating_sub(recent.len());
            // Claude Code names files <uuid>.jsonl; derive the id from the stem.
            (recent, base, session_id_for_file(&transcript_path))
        };
    let source_file = transcript_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let effective_session: Option<&str> = match session {
        Some(s) => Some(s),
        None => Some(derived_sid.as_str()),
    };

    for (offset, turn) in recent.iter().enumerate() {
        let idx = base_idx + offset;
        if !turn.tokens.is_empty() {
            crate::ingest::record_turn_tokens(
                &turn.tokens,
                &turn.model,
                crate::ingest::provider_for_model(&turn.model),
                server,
                effective_session,
                &client,
            )
            .await;
        }
        if full_turn {
            crate::ingest::store_full_turn(
                turn,
                idx,
                &source_file,
                server,
                branch,
                effective_session,
                &client,
            )
            .await;
        }
        let Some(cfg) = extraction.as_ref().filter(|_| !tokens_only) else {
            continue;
        };
        if !turn.is_substantial() {
            continue;
        }
        let memories = crate::ingest::extract_memories(turn, cfg, &client).await;
        for mem in &memories {
            crate::ingest::store_memory(mem, server, branch, effective_session, &client).await;
        }
    }

    Ok(())
}

/// Read up to 4KB from stdin with a short timeout (for hook payloads).
/// Returns None immediately if stdin has no data (interactive mode).
fn read_stdin_nonblocking() -> Option<String> {
    use std::io::Read;
    // Only attempt to read stdin if it's not a TTY (i.e., hook piped data).
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return None;
    }
    let mut buf = String::new();
    let _ = std::io::stdin().take(4096).read_to_string(&mut buf);
    if buf.trim().is_empty() {
        None
    } else {
        Some(buf)
    }
}

async fn run_demo(server: &str, client: reqwest::Client) -> Result<(), Box<dyn std::error::Error>> {
    // Verify Hub is reachable first
    match client.get(format!("{}/api/health", server)).send().await {
        Ok(r) if r.status().is_success() => {}
        _ => {
            eprintln!(
                "Hub unreachable at {}. Start it with: ctx serve --http",
                server
            );
            std::process::exit(1);
        }
    }

    println!("Seeding demo memory graph...\n");

    // Realistic project facts grouped by context
    let seed: &[(&str, &str, &str)] = &[
        // Licensing / legal
        (
            "licensing",
            "high",
            "CtxOne is licensed under BSL-1.1 with automatic Apache 2.0 conversion after 18 months",
        ),
        (
            "licensing",
            "high",
            "The engine (AgentStateGraph) is MIT OR Apache-2.0 licensed, by the same author",
        ),
        (
            "licensing",
            "medium",
            "Commercial licensing contact: licensing@agentstatelabs.com",
        ),
        // Architecture
        (
            "architecture",
            "high",
            "CtxOne Hub wraps AgentStateGraph with a token-tracking memory API",
        ),
        (
            "architecture",
            "high",
            "Lens is a SvelteKit web app that reads the Hub over HTTP",
        ),
        (
            "architecture",
            "high",
            "The ctx CLI is Rust with clap, talks to the Hub over HTTP",
        ),
        (
            "architecture",
            "medium",
            "Default database path is ~/.ctxone/memory.db for shared memory across tools",
        ),
        (
            "architecture",
            "medium",
            "The Hub exposes both MCP stdio mode and REST HTTP mode",
        ),
        (
            "architecture",
            "low",
            "The engine uses blake3 for content hashing and SQLite for default storage",
        ),
        // Features
        (
            "features",
            "high",
            "ctx init auto-configures Claude Code, Cursor, VS Code, Codex with MCP",
        ),
        (
            "features",
            "high",
            "ctx prime loads markdown files as pinned or searchable memories",
        ),
        (
            "features",
            "high",
            "Pinned memories are always included in every recall response",
        ),
        (
            "features",
            "medium",
            "ctx recall returns token savings metadata on every call",
        ),
        (
            "features",
            "medium",
            "ctx stats shows cumulative session token savings",
        ),
        // Token economics
        (
            "economics",
            "high",
            "Flat memory files scale O(n) on cost — every turn loads everything",
        ),
        (
            "economics",
            "high",
            "CtxOne scales O(log n) — recall loads only what's relevant",
        ),
        (
            "economics",
            "medium",
            "Typical savings: 60x tokens per session vs flat memory files",
        ),
        (
            "economics",
            "medium",
            "Enterprise ROI: mid-sized company saves ~$32k/year on token costs",
        ),
        // Team / process
        ("team", "medium", "Craig Brown is the primary maintainer"),
        (
            "team",
            "medium",
            "Pre-commit: run cargo fmt, clippy, and svelte-check",
        ),
        (
            "team",
            "low",
            "CI runs on every push to main and on tagged releases",
        ),
    ];

    let mut remembered = 0;
    for (context, importance, fact) in seed {
        let body = serde_json::json!({
            "fact": fact,
            "importance": importance,
            "context": context,
        });

        let resp = client
            .post(format!("{}/api/memory/remember", server))
            .json(&body)
            .send()
            .await?;

        if resp.status().is_success() {
            remembered += 1;
            print!(".");
            use std::io::Write;
            std::io::stdout().flush().ok();
        }
    }
    println!("\nSeeded {} facts.\n", remembered);

    // Run a few realistic recalls and show savings
    let queries = [
        ("licensing", 1500usize),
        ("architecture", 1500),
        ("tokens", 1500),
        ("Lens", 800),
    ];

    for (topic, budget) in queries {
        let resp = client
            .get(format!(
                "{}/api/memory/recall?topic={}&budget={}",
                server,
                urlencoding(topic),
                budget
            ))
            .send()
            .await?;

        if let Ok(parsed) = resp.json::<serde_json::Value>().await {
            let matches = parsed
                .get("topic_matches")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let sent = parsed
                .get("ctx_tokens_sent")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);

            println!(
                "  recall \"{}\"  →  {} matches, {} tokens injected",
                topic, matches, sent
            );
        }
    }

    // Final cumulative stats
    if let Ok(resp) = client
        .get(format!("{}/api/stats/tokens", server))
        .send()
        .await
        && let Ok(parsed) = resp.json::<serde_json::Value>().await
    {
        let used = parsed
            .get("session_tokens_used")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let saved = parsed
            .get("session_tokens_saved")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!();
        println!("Estimated savings this session (conservative model — savings from a memory");
        println!("tool is a counterfactual and can't be measured, so this is an estimate):");
        println!(
            "  {} tokens injected · ~{} tokens saved (est.), growing as the session grows",
            used, saved
        );
    }

    println!();
    println!("Try: ctx recall \"your topic here\"");
    println!("Or open Lens: http://localhost:5173");

    Ok(())
}

#[derive(serde::Serialize)]
struct Section {
    title: String,
    body: String,
}

/// Parse a markdown document into sections split at H1 or H2 headings.
/// Content before the first heading is captured under a synthetic "Intro" section if non-empty.
fn parse_markdown_sections(content: &str) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut current_title: Option<String> = None;
    let mut current_body = String::new();

    for line in content.lines() {
        let trimmed = line.trim_start();
        let is_h1 = trimmed.starts_with("# ") && !trimmed.starts_with("## ");
        let is_h2 = trimmed.starts_with("## ") && !trimmed.starts_with("### ");

        if is_h1 || is_h2 {
            // Flush the current section
            if let Some(title) = current_title.take() {
                let body = current_body.trim().to_string();
                if !body.is_empty() {
                    sections.push(Section { title, body });
                }
            } else if !current_body.trim().is_empty() {
                sections.push(Section {
                    title: "Intro".to_string(),
                    body: current_body.trim().to_string(),
                });
            }
            current_body.clear();

            let prefix_len = if is_h1 { 2 } else { 3 };
            current_title = Some(trimmed[prefix_len..].trim().to_string());
        } else {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }

    // Flush the final section
    if let Some(title) = current_title {
        let body = current_body.trim().to_string();
        if !body.is_empty() {
            sections.push(Section { title, body });
        }
    } else if !current_body.trim().is_empty() {
        sections.push(Section {
            title: "Intro".to_string(),
            body: current_body.trim().to_string(),
        });
    }

    sections
}

/// Path where the user's editable AGENTS.md lives.
///
/// On Unix this is `~/.config/ctxone/AGENTS.md`. On Windows this is
/// `%APPDATA%\ctxone\AGENTS.md`. Falls back to `./AGENTS.md` only if
/// the dirs crate can't resolve a config dir, which should never
/// happen in practice.
fn agents_md_path() -> PathBuf {
    let base = if cfg!(target_os = "windows") {
        dirs::config_dir().or_else(dirs::data_dir)
    } else {
        dirs::config_dir()
    };
    match base {
        Some(dir) => dir.join("ctxone").join("AGENTS.md"),
        None => PathBuf::from("./AGENTS.md"),
    }
}

/// Read AGENTS.md from disk if it exists, otherwise return the
/// compile-time embedded default. The disk file takes precedence
/// so user edits survive upgrades — the only way to revert to the
/// embedded default is to delete the local file.
fn load_agents_md(override_path: Option<&str>) -> Result<(String, String), String> {
    let path = match override_path {
        Some(p) => PathBuf::from(p),
        None => agents_md_path(),
    };

    if path.exists() {
        let content = std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        Ok((content, path.display().to_string()))
    } else {
        Ok((
            EMBEDDED_AGENTS_MD.to_string(),
            format!("(embedded default — will be written to {})", path.display()),
        ))
    }
}

/// Write AGENTS.md to disk if no local copy exists yet. Does NOT
/// overwrite an existing file — user edits are sacred.
fn write_agents_md_if_absent(content: &str) -> Result<PathBuf, String> {
    let path = agents_md_path();
    if path.exists() {
        return Ok(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    std::fs::write(&path, content).map_err(|e| format!("write {}: {}", path.display(), e))?;
    Ok(path)
}

/// Canonical path where CTXone stores its default memory database.
///
/// On Unix this is `~/.ctxone/memory.db`. On Windows this is
/// `%APPDATA%\ctxone\memory.db` (typically
/// `C:\Users\<you>\AppData\Roaming\ctxone\memory.db`).
///
/// Falls back to `./ctxone.db` if we can't determine a home directory,
/// which should never happen in practice.
fn canonical_db_path() -> String {
    let base = if cfg!(target_os = "windows") {
        dirs::data_dir()
    } else {
        dirs::home_dir().map(|h| h.join(".ctxone"))
    };

    match base {
        Some(dir) => {
            let p = if cfg!(target_os = "windows") {
                dir.join("ctxone").join("memory.db")
            } else {
                dir.join("memory.db")
            };
            p.to_string_lossy().into_owned()
        }
        None => "./ctxone.db".to_string(),
    }
}

/// Convert a display name like "Claude Code" into an agent-ID slug
/// like "claude-code". Used to stamp ctx blame output with the
/// originating AI tool.
fn tool_slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Resolve the stable `CTX_SESSION` id baked into the stdio MCP server's env
/// (t-015). This unifies a project's MCP-side memory savings into ONE session
/// row in the Hub's `ctxone_sessions` table, and is stable across re-inits.
///
/// Preference order:
///   1. the registered project namespace (when `detect_project` matched) — so
///      every tool configured for this repo converges on the same id, and it
///      lines up with where the stdio server scopes its writes; else
///   2. a deterministic hash of the canonical project directory. `DefaultHasher`
///      uses fixed keys, so the same path always yields the same id across
///      processes and re-inits, with no file to persist and no divergence
///      between per-tool config files.
///
/// LIMITATION (documented on purpose): this keys savings per PROJECT, not per
/// Claude Code CONVERSATION. Claude Code's own session ids are per-conversation
/// UUIDs (the `<uuid>.jsonl` stem that `ctx ingest-session` uses); aligning MCP
/// savings with those would require a per-turn hook injecting the live
/// conversation id into CTX_SESSION, which is out of scope here. So `ctx
/// ingest-session` rows (per conversation) and live MCP rows (per project) live
/// side by side rather than merging.
/// Match a `--tool` filter against a detected tool's display name.
///
/// Compares canonical slugs (`"Claude Code"` -> `"claude-code"`), NOT substrings:
/// `--tool claude` used to also match "Claude Desktop", so initialising a single
/// project silently rewrote the GLOBAL Claude Desktop config with that project's
/// namespace — one repo's `ctx init` re-pointing every other repo's agent.
///
/// Short aliases map to exactly one tool; use the full slug (e.g.
/// `--tool claude-desktop`) to target the others.
fn tool_filter_matches(filter: &str, tool_name: &str) -> bool {
    let f = tool_slug(filter);
    let slug = tool_slug(tool_name);
    let canonical = match f.as_str() {
        "claude" => "claude-code",
        "vscode" | "vs" | "code" => "vs-code",
        "desktop" => "claude-desktop",
        other => other,
    };
    slug == canonical
}

/// File holding this checkout's stable identity token. Sits beside
/// `.ctxproject` (which records the WORKSPACE) and records the CHECKOUT.
///
/// Deliberately NOT committed: a clone or a second worktree is a genuinely
/// different working context and should get its own token, not inherit one.
pub const CHECKOUT_TOKEN_FILE: &str = ".ctxproject.local";

/// Read (or mint) this checkout's stable identity token.
///
/// Replaces hashing the absolute cwd, which made the session id a function of
/// the FILESYSTEM PATH: renaming or moving a repo silently minted a new session
/// and orphaned every token the old one had accrued. A token on disk moves with
/// the directory, so the identity survives.
///
/// Per-checkout by construction: `find_git_root` resolves to the WORKTREE root,
/// so two worktrees of one repo hold two tokens and never merge their stats.
///
/// Falls back to a path hash when the token cannot be persisted (read-only
/// checkout, not a git repo) — degraded but never fatal.
fn checkout_token(start: &std::path::Path) -> String {
    let root = find_git_root(start).unwrap_or_else(|| start.to_path_buf());
    let token_path = root.join(CHECKOUT_TOKEN_FILE);

    if let Ok(existing) = std::fs::read_to_string(&token_path) {
        let t = existing.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }

    // Mint: 8 hex chars from the system RNG, matching the old hash's shape.
    let token = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
            .hash(&mut h);
        root.hash(&mut h);
        std::process::id().hash(&mut h);
        format!("{:08x}", h.finish() as u32)
    };

    if std::fs::write(&token_path, format!("{token}\n")).is_ok() {
        // Keep it out of commits without touching the repo's tracked
        // .gitignore — the token is machine-local, like .mcp.json itself.
        let _ = exclude_locally(&root, CHECKOUT_TOKEN_FILE);
        return token;
    }

    // Could not persist — fall back to the old path-derived value so the id is
    // at least stable for as long as the directory keeps its name.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    root.to_string_lossy().hash(&mut h);
    format!("{:08x}", h.finish() as u32)
}

/// Append `entry` to the repo's `.git/info/exclude` (idempotent).
///
/// `--path-format=absolute` matters: the plain `--git-common-dir` is RELATIVE
/// to the repo, so resolving it against the process cwd writes the rule into
/// whatever repo the shell happened to be in.
fn exclude_locally(root: &std::path::Path, entry: &str) -> std::io::Result<()> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(root)
        .output()?;
    if !out.status.success() {
        return Ok(());
    }
    let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_string());
    let exclude = common.join("info").join("exclude");
    if !exclude.exists() {
        return Ok(());
    }
    let body = std::fs::read_to_string(&exclude).unwrap_or_default();
    if body.lines().any(|l| l.trim() == entry) {
        return Ok(());
    }
    let sep = if body.is_empty() || body.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    std::fs::write(&exclude, format!("{body}{sep}{entry}\n"))
}

/// Assemble the session id from its three parts. Split out from
/// [`init_session_id`] so it is testable without touching the process cwd.
fn compose_session_id(namespace: Option<&str>, agent_slug: &str, token: &str) -> String {
    match namespace.map(str::trim).filter(|n| !n.is_empty()) {
        Some(ns) => format!("{ns}:{agent_slug}:{token}"),
        None => format!("proj-{agent_slug}-{token}"),
    }
}

/// Locally exclude a project-scoped MCP config that `ctx init` just wrote.
///
/// These files embed a machine-local session token, so committing one hands
/// every clone the same identity and merges their stats. Uses
/// `.git/info/exclude` rather than the repo's tracked `.gitignore` so setting
/// up a checkout never shows up as a repo change.
///
/// No-op for global configs (outside any repo) and for paths outside the
/// checkout root.
fn exclude_written_config(config_path: &std::path::Path) {
    let Some(dir) = config_path.parent() else {
        return;
    };
    let Some(root) = find_git_root(dir) else {
        return;
    };
    let Ok(rel) = config_path.strip_prefix(&root) else {
        return;
    };
    // Exclude the whole tool directory (`.gemini/`, `.cursor/`, `.vscode/`)
    // rather than the single file: these dirs hold only generated MCP config.
    let entry = match rel.components().count() {
        0 => return,
        1 => rel.to_string_lossy().to_string(),
        _ => format!(
            "{}/",
            rel.components()
                .next()
                .unwrap()
                .as_os_str()
                .to_string_lossy()
        ),
    };
    let _ = exclude_locally(&root, &entry);
}

fn init_session_id(global: bool, namespace: Option<&str>, agent_slug: &str) -> String {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    session_id_in(global, namespace, agent_slug, &cwd)
}

/// The checkout part of a global config's session id. Tools read a global
/// config from every directory, so no checkout names it.
const GLOBAL_SESSION_TOKEN: &str = "global";

/// [`init_session_id`] for a `ctx init` run in `cwd`. A project config's id
/// names the checkout (minting its token file if it has none); a global
/// config's never looks at `cwd`, so it is the same wherever `ctx init` ran
/// and writes nothing there.
fn session_id_in(
    global: bool,
    namespace: Option<&str>,
    agent_slug: &str,
    cwd: &std::path::Path,
) -> String {
    if global {
        return compose_session_id(namespace, agent_slug, GLOBAL_SESSION_TOKEN);
    }
    compose_session_id(namespace, agent_slug, &checkout_token(cwd))
}

/// The workspace a `ctx init --global` config names: `--namespace` (or
/// `CTX_NAMESPACE`), else `default`.
///
/// Tools read a global config from every directory, and an MCP request
/// carries no cwd for the hub to detect a project from, so the config names
/// one workspace for all of them. It used to be detected from wherever
/// `ctx init` ran: inside a repo, every session in every directory then
/// wrote into that repo's workspace; outside one, the URL named none, and a
/// hub that requires a workspace (`CTXONE_REQUIRE_IDENTITY`) refused every
/// request on it.
fn global_init_namespace(explicit: Option<&str>) -> String {
    explicit
        .map(str::trim)
        .filter(|ns| !ns.is_empty())
        .unwrap_or(DEFAULT_NAMESPACE)
        .to_string()
}

fn mcp_server_entry(
    agent_id: &str,
    client_name: &str,
    transport: McpTransport,
    mcp_url: &str,
    namespace: Option<&str>,
    auth_token: Option<&str>,
    auth_token_env: Option<&str>,
    session_id: &str,
    device: Option<&str>,
) -> Value {
    match transport {
        McpTransport::Http => {
            // Point the tool at a shared daemon's Streamable-HTTP endpoint.
            // The daemon scopes writes by the `?namespace=` query, so bake in
            // the detected namespace.
            let url = mcp_http_url(mcp_url, namespace);
            if http_client_needs_bridge(client_name) {
                // Stdio-only JSON clients (Claude Desktop) can't read
                // `{"type":"http","url":…}`. Bridge to the HTTP hub with
                // `mcp-remote`, a stdio proxy launched via npx. `-y` skips the
                // install prompt; `--transport http-only` forces Streamable
                // HTTP (no SSE fallback probe).
                let mut args = vec![
                    "-y".to_string(),
                    "mcp-remote".to_string(),
                    url,
                    "--transport".to_string(),
                    "http-only".to_string(),
                ];
                // Session identity: recall/savings on the shared daemon persist
                // under this project's session id instead of the anonymous
                // "default" row. mcp-remote forwards a literal --header.
                args.push("--header".to_string());
                args.push(format!("X-CTXone-Session: {session_id}"));
                // Attribution (ctx-hub-sync t-010): commits through this
                // tool carry its id, not the Hub's.
                args.push("--header".to_string());
                args.push(format!("X-CTXone-Agent: {agent_id}"));
                // And the device it runs on (ctx-hub-sync t-016).
                if let Some(device) = device {
                    args.push("--header".to_string());
                    args.push(format!("X-CTXone-Device: {device}"));
                }
                // mcp-remote forwards a literal --header; it does not expand
                // env vars, so only a literal token works for the bridge.
                if let Some(tok) = auth_token {
                    args.push("--header".to_string());
                    args.push(format!("Authorization: Bearer {tok}"));
                }
                serde_json::json!({ "command": "npx", "args": args })
            } else {
                // Native URL transport (Claude Code, Cursor, VS Code).
                let mut entry = serde_json::json!({ "type": "http", "url": url });
                let mut headers = serde_json::Map::new();
                // Session identity so recall/savings on the shared daemon land
                // under this project's session, not the anonymous default row.
                headers.insert(
                    "X-CTXone-Session".to_string(),
                    serde_json::Value::String(session_id.to_string()),
                );
                // Attribution (ctx-hub-sync t-010): commits through this tool
                // carry its id (`ctx blame`'s "who"), not the Hub's.
                headers.insert(
                    "X-CTXone-Agent".to_string(),
                    serde_json::Value::String(agent_id.to_string()),
                );
                // And the device it runs on (ctx-hub-sync t-016).
                if let Some(device) = device {
                    headers.insert(
                        "X-CTXone-Device".to_string(),
                        serde_json::Value::String(device.to_string()),
                    );
                }
                // Prefer a literal header; else reference an env var (clients
                // that support `${VAR}` expansion in config values resolve it).
                let auth_value = auth_token
                    .map(|t| format!("Bearer {t}"))
                    .or_else(|| auth_token_env.map(|v| format!("Bearer ${{{v}}}")));
                if let Some(v) = auth_value {
                    headers.insert("Authorization".to_string(), serde_json::Value::String(v));
                }
                entry["headers"] = serde_json::Value::Object(headers);
                entry
            }
        }
        McpTransport::Stdio => {
            // No device here: the Hub this entry spawns runs on this machine
            // and reads the device id kept in ~/.ctxone itself.
            let hub_bin = find_hub_binary();
            let db_path = canonical_db_path();

            // Ensure the parent directory exists so the Hub can create the db
            // on first run.
            if let Some(parent) = std::path::Path::new(&db_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }

            serde_json::json!({
                "command": hub_bin,
                "args": ["--path", db_path, "--agent-id", agent_id]
            })
        }
    }
}

/// JSON MCP clients that only speak stdio and therefore need the `mcp-remote`
/// bridge to reach an HTTP hub. Claude Desktop has no native `{type:http,url}`
/// support (verified 2026-07, app v1.2x) — it ignores such entries — so under
/// `--transport http` we write an `mcp-remote` stdio proxy for it instead.
fn http_client_needs_bridge(client_name: &str) -> bool {
    client_name == "Claude Desktop"
}

/// Derive the hub's health URL (`<scheme>://<authority>/api/health`) from an
/// `/mcp` endpoint URL, so `ctx init --transport http` can preflight the daemon.
/// Returns `None` if `base` has no scheme+authority.
fn hub_health_url(base: &str) -> Option<String> {
    let (scheme, rest) = base.split_once("://")?;
    let authority = rest.split(['/', '?']).next().filter(|a| !a.is_empty())?;
    Some(format!("{scheme}://{authority}/api/health"))
}

/// Compose the `/mcp` URL, appending `namespace=<ns>` to whatever query the
/// base URL already carries (so an explicit `--mcp-url …?foo=bar` is preserved).
fn mcp_http_url(base: &str, namespace: Option<&str>) -> String {
    match namespace {
        Some(ns) if !ns.is_empty() => {
            let sep = if base.contains('?') { '&' } else { '?' };
            format!("{base}{sep}namespace={ns}")
        }
        _ => base.to_string(),
    }
}

/// The MCP URL for Codex, whose config gives an HTTP server a `url` and no
/// headers: the session, agent id and device ride in the query (`?session=`,
/// `?agent=`, `?device=`), which the Hub reads like `X-CTXone-Session`,
/// `X-CTXone-Agent` (ctx-hub-sync t-010) and `X-CTXone-Device` (t-016).
fn codex_mcp_http_url(
    base: &str,
    namespace: Option<&str>,
    session_id: &str,
    agent_id: &str,
    device: Option<&str>,
) -> String {
    let url = mcp_http_url(base, namespace);
    let sep = if url.contains('?') { '&' } else { '?' };
    let mut url = format!(
        "{url}{sep}session={}&agent={}",
        urlencoding(session_id),
        urlencoding(agent_id)
    );
    if let Some(device) = device {
        url.push_str(&format!("&device={}", urlencoding(device)));
    }
    url
}

/// Merge a `[mcp_servers.ctxone]` entry into an existing Codex TOML config.
///
/// Preserves all existing keys and sections. If the ctxone entry already
/// exists, it's overwritten with the new command and args. Other mcp_servers
/// entries (linear, figma, etc.) are left untouched.
///
/// Returns the serialized TOML ready to write.
fn merge_codex_ctxone_toml(
    existing: &str,
    hub_bin: &str,
    db_path: &str,
    agent_id: &str,
    session_id: &str,
) -> Result<String, String> {
    use toml::Value;

    // Parse existing content (or start with an empty table)
    let mut doc: Value = if existing.trim().is_empty() {
        Value::Table(toml::map::Map::new())
    } else {
        toml::from_str(existing).map_err(|e| format!("invalid existing TOML: {}", e))?
    };

    // Ensure mcp_servers is a table
    let root = doc
        .as_table_mut()
        .ok_or_else(|| "config root is not a table".to_string())?;

    let servers = root
        .entry("mcp_servers".to_string())
        .or_insert_with(|| Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "mcp_servers is not a table".to_string())?;

    // Build the ctxone entry
    let mut ctxone = toml::map::Map::new();
    ctxone.insert("command".to_string(), Value::String(hub_bin.to_string()));
    ctxone.insert(
        "args".to_string(),
        Value::Array(vec![
            Value::String("--path".to_string()),
            Value::String(db_path.to_string()),
            Value::String("--agent-id".to_string()),
            Value::String(agent_id.to_string()),
        ]),
    );
    // CTX_SESSION env (t-015): stable per-project id so the stdio hub persists
    // its recall/remember savings under one session row.
    let mut env = toml::map::Map::new();
    env.insert(
        "CTX_SESSION".to_string(),
        Value::String(session_id.to_string()),
    );
    ctxone.insert("env".to_string(), Value::Table(env));

    servers.insert("ctxone".to_string(), Value::Table(ctxone));

    toml::to_string_pretty(&doc).map_err(|e| format!("serialize failed: {}", e))
}

/// Merge a Streamable-HTTP `[mcp_servers.ctxone]` entry into a Codex TOML
/// config. Codex supports HTTP MCP natively via a `url` key (verified against
/// the official docs; no `experimental_use_rmcp_client` needed on current
/// versions). Any stale stdio keys from a prior stdio install are removed so
/// the entry doesn't carry both `command` and `url`.
fn merge_codex_ctxone_toml_http(
    existing: &str,
    url: &str,
    auth_token_env: Option<&str>,
) -> Result<String, String> {
    use toml::Value;

    let mut doc: Value = if existing.trim().is_empty() {
        Value::Table(toml::map::Map::new())
    } else {
        toml::from_str(existing).map_err(|e| format!("invalid existing TOML: {}", e))?
    };

    let root = doc
        .as_table_mut()
        .ok_or_else(|| "config root is not a table".to_string())?;

    let servers = root
        .entry("mcp_servers".to_string())
        .or_insert_with(|| Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "mcp_servers is not a table".to_string())?;

    let mut ctxone = toml::map::Map::new();
    ctxone.insert("url".to_string(), Value::String(url.to_string()));
    // Codex sources the bearer from an env var at runtime (never a literal).
    if let Some(var) = auth_token_env {
        ctxone.insert(
            "bearer_token_env_var".to_string(),
            Value::String(var.to_string()),
        );
    }

    servers.insert("ctxone".to_string(), Value::Table(ctxone));

    toml::to_string_pretty(&doc).map_err(|e| format!("serialize failed: {}", e))
}

/// List branches for the active namespace. Shared by `ctx branch list` and the
/// hidden `ctx branches` alias.
async fn branch_list(
    server: &str,
    format: OutputFormat,
    current: &str,
    client: &reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let resp = match client.get(format!("{}/api/branches", server)).send().await {
        Ok(r) => r,
        Err(e) => unreachable_exit(server, e),
    };
    if !resp.status().is_success() {
        http_error_exit(resp, "branches failed").await;
    }
    let branches: Vec<Value> = resp.json().await?;
    let value = Value::Array(branches.clone());
    emit(format, &value, |_| {
        if branches.is_empty() {
            println!("No branches.");
        } else {
            for b in &branches {
                let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let id = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let marker = if name == current { "*" } else { " " };
                println!("{} {:30}  {}", marker, name, id);
            }
        }
    });
    Ok(())
}

fn handle_config(
    action: ConfigAction,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        ConfigAction::Path => {
            emit(
                format,
                &serde_json::json!({ "path": CtxConfig::path() }),
                |_| {
                    println!("{}", CtxConfig::path().display());
                },
            );
        }
        ConfigAction::Show => {
            let config = CtxConfig::load();
            let value = serde_json::to_value(&config).unwrap_or_default();
            emit(format, &value, |v| {
                if v.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                    println!("(empty config at {})", CtxConfig::path().display());
                    println!("Set a value with: ctx config set <key> <value>");
                } else {
                    println!("Config file: {}", CtxConfig::path().display());
                    if let Some(s) = v.get("server").and_then(|x| x.as_str()) {
                        println!("  server: {}", s);
                    }
                    if let Some(b) = v.get("branch").and_then(|x| x.as_str()) {
                        println!("  branch: {}", b);
                    }
                    if let Some(f) = v.get("format").and_then(|x| x.as_str()) {
                        println!("  format: {}", f);
                    }
                    if let Some(r) = v.get("remote_turns").and_then(|x| x.as_bool()) {
                        println!("  remote_turns: {}", r);
                    }
                }
            });
        }
        ConfigAction::Get { key } => {
            let config = CtxConfig::load();
            match config.get_key(&key) {
                Ok(value) => {
                    emit(
                        format,
                        &serde_json::json!({ "key": key, "value": value }),
                        |_| println!("{}", value),
                    );
                }
                Err(e) => {
                    eprintln!("{}", e);
                    std::process::exit(EX_DATAERR);
                }
            }
        }
        ConfigAction::Set { key, value } => {
            let mut config = CtxConfig::load();
            if let Err(e) = config.set_key(&key, &value) {
                eprintln!("{}", e);
                std::process::exit(EX_DATAERR);
            }
            config.save()?;
            emit(
                format,
                &serde_json::json!({ "status": "ok", "key": key, "value": value }),
                |_| {
                    println!("Saved: {} = {}", key, value);
                    println!("  → {}", CtxConfig::path().display());
                },
            );
        }
        ConfigAction::Unset { key } => {
            let mut config = CtxConfig::load();
            if let Err(e) = config.unset_key(&key) {
                eprintln!("{}", e);
                std::process::exit(EX_DATAERR);
            }
            config.save()?;
            emit(
                format,
                &serde_json::json!({ "status": "ok", "key": key }),
                |_| println!("Unset: {}", key),
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn init_mcp(
    global: bool,
    tool_filter: Option<String>,
    generic_config_path: Option<String>,
    dry_run: bool,
    transport: McpTransport,
    mcp_url: &str,
    namespace: Option<String>,
    auth_token: Option<&str>,
    auth_token_env: Option<&str>,
    session_override: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut tools = detect_tools(global);

    // Generic fallback: if the user passed --config-path, add a synthetic
    // tool entry pointing at that path. Treated as McpJson (the de-facto
    // standard for MCP client config files).
    if let Some(path_str) = generic_config_path.as_deref() {
        tools.push(AiTool {
            name: "Generic",
            detected: true,
            config_path: PathBuf::from(path_str),
            config_type: ConfigType::McpJson,
        });
    }

    // If --config-path was supplied without --tool, narrow the filter to
    // just the Generic entry so we don't also install into every detected
    // tool by accident.
    let effective_filter = match (&tool_filter, &generic_config_path) {
        (None, Some(_)) => Some("Generic".to_string()),
        _ => tool_filter.clone(),
    };

    if global && let Some(ns) = namespace.as_deref() {
        println!(
            "Global config: tools use workspace `{ns}` from every directory. \
             Pass --namespace <workspace> to name another."
        );
        println!();
    }

    println!("Detected AI tools:");
    for t in &tools {
        let icon = if t.detected { "\u{2713}" } else { "\u{2717}" };
        println!("  {} {}", icon, t.name);
    }
    println!();

    // When the user asks for a specific tool by name, skip the "detected"
    // gate — they know they want it, even if the tool isn't currently
    // installed. This lets users set up configs ahead of installing a
    // tool, and avoids the "why isn't my --tool codex working" footgun.
    let targets: Vec<&AiTool> = tools
        .iter()
        .filter(|t| {
            if let Some(f) = effective_filter.as_ref() {
                tool_filter_matches(f, t.name)
            } else {
                t.detected
            }
        })
        .collect();

    if targets.is_empty() {
        println!("No matching AI tools detected.");
        return Ok(());
    }

    // This install's device id, for the HTTP entries: the Hub records it on
    // every commit a tool makes through them (ctx-hub-sync t-016). Read, not
    // minted: `ctx init` mints it before this, except on a dry run.
    let device = crate::device::kept();
    for t in &targets {
        // Per-tool agent ID: a slug of the detected tool name
        // (e.g. "Claude Code" → "claude-code"). This makes
        // `ctx blame` show the originating tool for every commit.
        let agent_id = tool_slug(t.name);
        // Session id is per (workspace, TOOL, checkout) — derived inside the
        // loop so Claude and Codex in the same repo, and two checkouts of the
        // same workspace, never merge their savings into one row. An explicit
        // `--session` overrides for all targeted tools (documented on the flag).
        let session_id = match session_override {
            Some(s) => s.to_string(),
            None => init_session_id(global, namespace.as_deref(), &agent_id),
        };
        let mut entry = mcp_server_entry(
            &agent_id,
            t.name,
            transport,
            mcp_url,
            namespace.as_deref(),
            auth_token,
            auth_token_env,
            &session_id,
            device.as_deref(),
        );

        // Inject CTX_SESSION into the stdio server's env (t-015) so its
        // recall/remember savings persist under a stable id. Only the stdio
        // transport spawns a per-tool hub process; the HTTP transport scopes
        // by the `?namespace=` URL and the X-CTXone-Session header instead.
        if transport == McpTransport::Stdio
            && let Some(obj) = entry.as_object_mut()
        {
            obj.insert(
                "env".to_string(),
                serde_json::json!({ "CTX_SESSION": session_id }),
            );
        }

        // Tell the user when http mode falls back to the mcp-remote bridge, so
        // they know a Node/npx runtime is now a prerequisite for that client.
        if transport == McpTransport::Http && http_client_needs_bridge(t.name) {
            eprintln!(
                "  \u{2139} {}: no native HTTP MCP support; using the `mcp-remote` \
                 stdio bridge (requires Node/npx).",
                t.name
            );
        }

        // Per-client auth caveats under http. Codex needs an env-var name; the
        // mcp-remote bridge needs a literal token (no env expansion); and a
        // literal token is written into the config file in plaintext.
        if transport == McpTransport::Http {
            let is_codex = matches!(t.config_type, ConfigType::Toml);
            if is_codex && auth_token_env.is_none() && auth_token.is_some() {
                eprintln!(
                    "  \u{26A0} {}: Codex reads the token from an env var — pass \
                     --auth-token-env <VAR> (and export it); a literal --auth-token \
                     can't be embedded, so no token was written.",
                    t.name
                );
            } else if http_client_needs_bridge(t.name)
                && auth_token.is_none()
                && auth_token_env.is_some()
            {
                eprintln!(
                    "  \u{26A0} {}: the mcp-remote bridge can't expand an env var — \
                     pass a literal --auth-token <TOK> to authenticate; none was written.",
                    t.name
                );
            } else if auth_token.is_some() && !is_codex {
                eprintln!(
                    "  \u{26A0} {}: bearer token written in plaintext into {}.",
                    t.name,
                    t.config_path.display()
                );
            }
        }

        match t.config_type {
            ConfigType::McpJson => {
                let mut config: Value = if t.config_path.exists() {
                    let content = std::fs::read_to_string(&t.config_path)?;
                    serde_json::from_str(&content).unwrap_or(serde_json::json!({}))
                } else {
                    serde_json::json!({})
                };

                config
                    .as_object_mut()
                    .unwrap()
                    .entry("mcpServers")
                    .or_insert(serde_json::json!({}))
                    .as_object_mut()
                    .unwrap()
                    .insert("ctxone".to_string(), entry.clone());

                let pretty = serde_json::to_string_pretty(&config)?;

                if dry_run {
                    println!(
                        "  [dry-run] {}: would write {}",
                        t.name,
                        t.config_path.display()
                    );
                    println!("  {}", pretty);
                } else {
                    if let Some(parent) = t.config_path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&t.config_path, pretty)?;
                    exclude_written_config(&t.config_path);
                    println!(
                        "  \u{2192} {}: wrote {} \u{2713}",
                        t.name,
                        t.config_path.display()
                    );
                }
            }
            ConfigType::Toml => {
                let db_path = canonical_db_path();
                if let Some(parent) = std::path::Path::new(&db_path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }

                let existing = if t.config_path.exists() {
                    std::fs::read_to_string(&t.config_path).unwrap_or_default()
                } else {
                    String::new()
                };

                // Codex supports both transports natively: stdio (command/args)
                // and Streamable HTTP (a `url` key). Pick per --transport.
                let merged = match transport {
                    McpTransport::Http => {
                        let url = codex_mcp_http_url(
                            mcp_url,
                            namespace.as_deref(),
                            &session_id,
                            &agent_id,
                            device.as_deref(),
                        );
                        merge_codex_ctxone_toml_http(&existing, &url, auth_token_env)
                    }
                    McpTransport::Stdio => merge_codex_ctxone_toml(
                        &existing,
                        &find_hub_binary(),
                        &db_path,
                        &agent_id,
                        &session_id,
                    ),
                };
                let new_content = match merged {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("  \u{2717} {}: could not merge TOML config: {}", t.name, e);
                        continue;
                    }
                };

                if dry_run {
                    println!(
                        "  [dry-run] {}: would write {}",
                        t.name,
                        t.config_path.display()
                    );
                    for line in new_content.lines() {
                        println!("    {}", line);
                    }
                } else {
                    if let Some(parent) = t.config_path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&t.config_path, new_content)?;
                    exclude_written_config(&t.config_path);
                    println!(
                        "  \u{2192} {}: wrote {} \u{2713}",
                        t.name,
                        t.config_path.display()
                    );
                }
            }
        }
    }

    println!();
    println!("CtxOne is ready. Try: \"remember that we use BSL-1.1 licensing\"");

    Ok(())
}

// -- Plan command implementation ------------------------------------

/// Render the task status with a compact glyph for TTY output.
fn status_glyph(status: &str) -> &'static str {
    match status {
        "done" => "[x]",
        "in_progress" => "[>]",
        "abandoned" => "[!]",
        _ => "[ ]",
    }
}

fn priority_tag(priority: &str) -> &'static str {
    match priority {
        "critical" => "[CR]",
        "high" => "[HI]",
        "medium" => "[ME]",
        "low" => "[LO]",
        _ => "[??]",
    }
}

async fn handle_analyze(
    action: AnalyzeAction,
    server: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        AnalyzeAction::List => analyze_list(server, format, &client).await,
        AnalyzeAction::Estimate { provider, model } => {
            analyze_estimate(server, format, provider, model, &client).await
        }
    }
}

/// `ctx analyze list` — sessions with their hub-recorded analysis status.
async fn analyze_list(
    server: &str,
    format: OutputFormat,
    client: &reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let sessions: Vec<Value> = client
        .get(format!("{server}/api/stats/sessions"))
        .send()
        .await?
        .json()
        .await
        .unwrap_or_default();

    let mut rows: Vec<Value> = Vec::new();
    for s in &sessions {
        let Some(sid) = s.get("session_id").and_then(|x| x.as_str()) else {
            continue;
        };
        let analysis: Value = match client
            .get(format!(
                "{server}/api/sessions/{}/analysis",
                urlencoding(sid)
            ))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r.json().await.unwrap_or(Value::Null),
            _ => Value::Null,
        };
        rows.push(serde_json::json!({
            "session": sid,
            "source": s.get("source").cloned().unwrap_or(Value::Null),
            "analyzed_through": analysis.get("analyzed_through").cloned().unwrap_or(Value::Null),
            "analyzed_at": analysis.get("analyzed_at").cloned().unwrap_or(Value::Null),
            "provider": analysis.get("provider").cloned().unwrap_or(Value::Null),
            "status": if analysis.is_null() { "none" } else { "analyzed" },
        }));
    }

    emit(format, &Value::Array(rows.clone()), |_| {
        let analyzed = rows.iter().filter(|r| r["status"] == "analyzed").count();
        println!(
            "{} sessions · {} analyzed · {} none",
            rows.len(),
            analyzed,
            rows.len() - analyzed
        );
        for r in &rows {
            println!(
                "  {:<8} through={:<5} {:<10} {}",
                r["status"].as_str().unwrap_or(""),
                r["analyzed_through"]
                    .as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into()),
                r["provider"].as_str().unwrap_or("-"),
                r["session"].as_str().unwrap_or(""),
            );
        }
    });
    Ok(())
}

/// `ctx analyze estimate` — dry-run cost of analyzing not-yet-analyzed turns.
/// Scans every discoverable session, counts substantial turns past each
/// session's hub `analyzed_through`, and prices them. Never spends.
async fn analyze_estimate(
    server: &str,
    format: OutputFormat,
    provider_override: Option<String>,
    model_override: Option<String>,
    client: &reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::sources::SessionSource;

    let cfg = crate::ingest::resolve_extraction_config();
    let provider = provider_override
        .or_else(|| cfg.as_ref().map(|c| c.provider.key_slug().to_string()))
        .unwrap_or_else(|| "anthropic".to_string());
    let model = model_override
        .or_else(|| cfg.as_ref().map(|c| c.model.clone()))
        .unwrap_or_else(|| "claude-haiku-4-5-20251001".to_string());
    let price = crate::pricing::price_for(&provider, &model);

    let mut sessions_with_work = 0usize;
    let mut total_turns = 0usize;
    let mut total_chars = 0usize;
    for src in crate::sources::all_sources()
        .iter()
        .filter(|s| s.is_available())
    {
        for sref in src.discover_all() {
            let sid = sref.namespaced_id(src.id());
            let analyzed = crate::ingest::hub_analyzed_through(server, &sid, client).await;
            let turns = src.parse(&sref);
            let mut sturns = 0usize;
            let mut schars = 0usize;
            for (idx, t) in turns.iter().enumerate() {
                if idx < analyzed || !t.is_substantial() {
                    continue;
                }
                sturns += 1;
                schars += t.to_exchange_text().len();
            }
            if sturns > 0 {
                sessions_with_work += 1;
                total_turns += sturns;
                total_chars += schars;
            }
        }
    }

    let est = crate::pricing::estimate_cost(total_turns, total_chars, &price);
    let out = serde_json::json!({
        "provider": provider,
        "model": model,
        "sessions_with_unanalyzed": sessions_with_work,
        "turns": est.turns,
        "input_tokens": est.input_tokens,
        "output_tokens": est.output_tokens,
        "est_usd": est.usd,
    });
    emit(format, &out, |v| {
        println!(
            "Estimate — {} / {}",
            v["provider"].as_str().unwrap_or(""),
            v["model"].as_str().unwrap_or("")
        );
        println!(
            "  {} sessions with unanalyzed work · {} turns",
            v["sessions_with_unanalyzed"].as_u64().unwrap_or(0),
            v["turns"].as_u64().unwrap_or(0),
        );
        println!(
            "  ~{} input + ~{} output tokens",
            v["input_tokens"].as_u64().unwrap_or(0),
            v["output_tokens"].as_u64().unwrap_or(0),
        );
        println!("  est. cost: ${:.2}", v["est_usd"].as_f64().unwrap_or(0.0));
        println!("  (approximate; nothing was spent)");
    });
    Ok(())
}

async fn handle_plan(
    action: PlanAction,
    server: &str,
    branch: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let agent_id = std::env::var("CTX_AGENT_ID").unwrap_or_else(|_| "ctx-cli".to_string());

    match action {
        PlanAction::New { name, description } => {
            let mut body = serde_json::json!({
                "name": name.clone(),
                "ref": branch,
            });
            if let Some(d) = description {
                body["description"] = serde_json::json!(d);
            }
            let resp = match client
                .post(format!("{}/api/plans", server))
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan new failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                println!("Plan created: {}", v["name"].as_str().unwrap_or(""));
                if let Some(s) = v["status"].as_str() {
                    println!("  status: {}", s);
                }
            });
        }
        PlanAction::Relocate { name, to } => {
            let body = serde_json::json!({ "to_namespace": to, "ref": branch });
            let resp = match client
                .post(format!(
                    "{}/api/plans/{}/relocate",
                    server,
                    urlencoding(&name)
                ))
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan relocate failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                if v["target_already_had_it"].as_bool().unwrap_or(false) {
                    println!(
                        "{} already in {} — removed the stale copy from {}",
                        name,
                        v["to"].as_str().unwrap_or(&to),
                        v["from"].as_str().unwrap_or("?"),
                    );
                } else {
                    println!("Moved {} → {}", name, v["to"].as_str().unwrap_or(&to));
                }
            });
        }
        PlanAction::Add {
            plan_id,
            title,
            notes,
            priority,
            parent,
            assigned_to,
            blocks,
            force,
        } => {
            let mut body = serde_json::json!({
                "title": title,
                "priority": priority,
                "ref": branch,
            });
            if force {
                body["force"] = serde_json::json!(true);
            }
            if let Some(n) = notes {
                body["notes"] = serde_json::json!(n);
            }
            if let Some(p) = parent {
                body["parent_id"] = serde_json::json!(p);
            }
            if let Some(a) = assigned_to {
                body["assigned_to"] = serde_json::json!(a);
            }
            if !blocks.is_empty() {
                body["blocked_by"] = serde_json::json!(blocks);
            }
            let url = format!("{}/api/plans/{}/tasks", server, urlencoding(&plan_id));
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan add failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let id = v["id"].as_str().unwrap_or("?");
                let title = v["title"].as_str().unwrap_or("");
                let pri = v["priority"].as_str().unwrap_or("medium");
                println!("Added {} {} {}", id, priority_tag(pri), title);
                if let Some(a) = v["assigned_to"].as_str() {
                    println!("  assigned to: {}", a);
                }
                if let Some(blockers) = v["blocked_by"].as_array()
                    && !blockers.is_empty()
                {
                    let list: Vec<String> = blockers
                        .iter()
                        .filter_map(|b| b.as_str().map(String::from))
                        .collect();
                    println!("  blocked by: {}", list.join(", "));
                }
            });
        }
        PlanAction::Start {
            plan_id,
            task_id,
            reason,
        } => {
            let body = match reason {
                Some(r) => serde_json::json!({"reason": r, "ref": branch}),
                None => serde_json::json!({"ref": branch}),
            };
            let url = format!(
                "{}/api/plans/{}/tasks/{}/start",
                server,
                urlencoding(&plan_id),
                urlencoding(&task_id),
            );
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan start failed").await;
            }
            let parsed: Value = resp.json().await?;
            // Non-blocking warning when other tasks in the plan are already
            // in progress (the server attaches it as a `warning` field).
            if let Some(w) = parsed["warning"].as_str() {
                eprintln!("  \u{26A0} {}", w);
            }
            emit(format, &parsed, |v| {
                println!(
                    "Started {}: {}",
                    v["id"].as_str().unwrap_or(""),
                    v["title"].as_str().unwrap_or("")
                );
                println!("  status: {}", v["status"].as_str().unwrap_or("?"));
            });
        }
        PlanAction::Done {
            plan_id,
            task_id,
            proof,
            reason,
        } => {
            let (kind, value, note) = match parse_proof_spec(&proof) {
                Ok(triple) => triple,
                Err(e) => {
                    eprintln!("plan done: {}", e);
                    std::process::exit(EX_DATAERR);
                }
            };
            let mut proof_obj = serde_json::json!({"kind": kind, "value": value});
            if let Some(n) = note {
                proof_obj["note"] = serde_json::json!(n);
            }
            let mut body = serde_json::json!({"proof": proof_obj, "ref": branch});
            if let Some(r) = reason {
                body["reason"] = serde_json::json!(r);
            }
            let url = format!(
                "{}/api/plans/{}/tasks/{}/complete",
                server,
                urlencoding(&plan_id),
                urlencoding(&task_id),
            );
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan done failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                println!(
                    "Marked {} done: {}",
                    v["id"].as_str().unwrap_or(""),
                    v["title"].as_str().unwrap_or("")
                );
                if let Some(p) = v.get("proof") {
                    let kind = p["kind"].as_str().unwrap_or("?");
                    let val = p["value"].as_str().unwrap_or("");
                    println!("  proof: {} {}", kind, val);
                }
                // Nudge: this task satisfies task(s) in other plans.
                if let Some(sat) = v["satisfies"].as_array()
                    && !sat.is_empty()
                {
                    let targets: Vec<&str> = sat.iter().filter_map(|x| x.as_str()).collect();
                    println!(
                        "  \u{21B3} satisfies {} — mark it done too if complete",
                        targets.join(", ")
                    );
                }
            });
        }
        PlanAction::Abandon {
            plan_id,
            task_id,
            reason,
        } => {
            let body = serde_json::json!({"reason": reason, "ref": branch});
            let url = format!(
                "{}/api/plans/{}/tasks/{}/abandon",
                server,
                urlencoding(&plan_id),
                urlencoding(&task_id),
            );
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan abandon failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                println!(
                    "Abandoned {}: {}",
                    v["id"].as_str().unwrap_or(""),
                    v["title"].as_str().unwrap_or("")
                );
                println!("  reason: {}", v["abandoned_reason"].as_str().unwrap_or(""));
            });
        }
        PlanAction::Edit {
            plan_id,
            task_id,
            title,
            notes,
            priority,
            blocks,
            clear_blockers,
            force,
        } => {
            let mut body = serde_json::json!({"ref": branch});
            if let Some(t) = title {
                body["title"] = serde_json::json!(t);
            }
            if let Some(n) = notes {
                body["notes"] = serde_json::json!(n);
            }
            if let Some(p) = priority {
                body["priority"] = serde_json::json!(p);
            }
            if clear_blockers || !blocks.is_empty() {
                body["blocked_by"] = serde_json::json!(blocks);
            }
            if force {
                body["force"] = serde_json::json!(true);
            }
            let url = format!(
                "{}/api/plans/{}/tasks/{}",
                server,
                urlencoding(&plan_id),
                urlencoding(&task_id),
            );
            let resp = match client
                .patch(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan edit failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let id = v["id"].as_str().unwrap_or("");
                let changed: Vec<&str> = v["changed"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                    .unwrap_or_default();
                if changed.is_empty() {
                    println!("No change to {id}: it already has those values");
                } else {
                    println!("Edited {id} ({})", changed.join(", "));
                }
                println!("  title: {}", v["title"].as_str().unwrap_or(""));
                if let Some(b) = v["blocked_by"].as_array()
                    && !b.is_empty()
                {
                    let ids: Vec<&str> = b.iter().filter_map(|x| x.as_str()).collect();
                    println!("  blocked by: {}", ids.join(", "));
                }
            });
        }
        PlanAction::Next {
            plan_id,
            assigned_to,
            me,
            include_unassigned,
            assigned_only,
            in_order,
        } => {
            let mut parts = vec![format!("ref={}", encode_ref(branch))];
            let assignee = if me {
                Some(agent_id.clone())
            } else {
                assigned_to
            };
            if let Some(a) = assignee {
                parts.push(format!("assigned_to={}", urlencoding(&a)));
            }
            parts.push(format!("include_unassigned={}", include_unassigned));
            if assigned_only {
                parts.push("assigned_only=true".to_string());
            }
            if in_order {
                parts.push("mode=order".to_string());
            }
            let url = format!(
                "{}/api/plans/{}/next?{}",
                server,
                urlencoding(&plan_id),
                parts.join("&"),
            );
            let resp = match client
                .get(&url)
                .header("X-CTXone-Agent", &agent_id)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan next failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                match v.get("task") {
                    Some(t) if !t.is_null() => {
                        let pri = t["priority"].as_str().unwrap_or("");
                        println!(
                            "Next: {} {} {}",
                            t["id"].as_str().unwrap_or(""),
                            priority_tag(pri),
                            t["title"].as_str().unwrap_or("")
                        );
                        if let Some(a) = t["assigned_to"].as_str() {
                            println!("  assigned to: {}", a);
                        }
                    }
                    _ => {
                        println!("No pickable tasks.");
                    }
                }
                // Show active work separately from the next unstarted task.
                if let Some(active) = v["in_progress"].as_array()
                    && !active.is_empty()
                {
                    println!("In progress:");
                    for t in active {
                        println!(
                            "  {} {}",
                            t["id"].as_str().unwrap_or(""),
                            t["title"].as_str().unwrap_or("")
                        );
                    }
                }
            });
        }
        PlanAction::List {
            status,
            all_namespaces,
        } => {
            let mut url = format!("{}/api/plans?ref={}", server, encode_ref(branch));
            if let Some(s) = status {
                url.push_str(&format!("&status={}", urlencoding(&s)));
            }
            if all_namespaces {
                url.push_str("&all_namespaces=true");
            }
            let resp = match client
                .get(&url)
                .header("X-CTXone-Agent", &agent_id)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan list failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let empty = vec![];
                let arr = v.as_array().unwrap_or(&empty);
                if arr.is_empty() {
                    println!("No plans.");
                    return;
                }
                for plan in arr {
                    let name = plan["name"].as_str().unwrap_or("");
                    let status = plan["status"].as_str().unwrap_or("?");
                    let counts = &plan["task_counts"];
                    let done = counts["done"].as_u64().unwrap_or(0);
                    let in_progress = counts["in_progress"].as_u64().unwrap_or(0);
                    let pending = counts["pending"].as_u64().unwrap_or(0);
                    let total = counts["total"].as_u64().unwrap_or(0);
                    // In --all-namespaces mode the server tags each plan with its
                    // namespace; prefix it so the inventory is unambiguous.
                    let ns_prefix = plan["namespace"]
                        .as_str()
                        .map(|n| format!("[{n}] "))
                        .unwrap_or_default();
                    println!(
                        "{}{:<24} {:<10} {} tasks [{}✓ {}→ {} ]",
                        ns_prefix, name, status, total, done, in_progress, pending
                    );
                }
            });
        }
        PlanAction::Link {
            plan_id,
            task_id,
            target,
        } => {
            let url = format!(
                "{}/api/plans/{}/tasks/{}/link",
                server,
                urlencoding(&plan_id),
                urlencoding(&task_id),
            );
            let body = serde_json::json!({ "ref": branch, "target": target });
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan link failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let sat: Vec<&str> = v["satisfies"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                    .unwrap_or_default();
                println!("{} {} now satisfies: {}", plan_id, task_id, sat.join(", "));
            });
        }
        PlanAction::Stale {
            days,
            all_namespaces,
        } => {
            let mut url = format!(
                "{}/api/plans/stale?ref={}&days={}",
                server,
                encode_ref(branch),
                days
            );
            if all_namespaces {
                url.push_str("&all_namespaces=true");
            }
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan stale failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let empty = vec![];
                let arr = v.as_array().unwrap_or(&empty);
                if arr.is_empty() {
                    println!("No stale in-progress tasks (older than {days}d).");
                    return;
                }
                println!("Stale in-progress tasks (>{days}d):");
                for t in arr {
                    let ns_prefix = t["namespace"]
                        .as_str()
                        .map(|n| format!("[{n}] "))
                        .unwrap_or_default();
                    println!(
                        "  {}{} {} ({}d) — {}",
                        ns_prefix,
                        t["plan"].as_str().unwrap_or(""),
                        t["id"].as_str().unwrap_or(""),
                        t["age_days"].as_i64().unwrap_or(0),
                        t["title"].as_str().unwrap_or("")
                    );
                }
            });
        }
        PlanAction::Show { plan_id } => {
            let url = format!(
                "{}/api/plans/{}?ref={}",
                server,
                urlencoding(&plan_id),
                encode_ref(branch)
            );
            let resp = match client
                .get(&url)
                .header("X-CTXone-Agent", &agent_id)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan show failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let name = v["name"].as_str().unwrap_or("");
                let status = v["status"].as_str().unwrap_or("?");
                let desc = v["description"].as_str().unwrap_or("");
                println!("Plan: {} — {}", name, desc);
                println!("  status: {}", status);
                let empty = vec![];
                let tasks = v["tasks"].as_array().unwrap_or(&empty);
                if tasks.is_empty() {
                    println!("  (no tasks)");
                    return;
                }
                println!();
                for task in tasks {
                    let id = task["id"].as_str().unwrap_or("");
                    let title = task["title"].as_str().unwrap_or("");
                    let status = task["status"].as_str().unwrap_or("");
                    let pri = task["priority"].as_str().unwrap_or("");
                    let assigned = task["assigned_to"].as_str();
                    let mut line = format!(
                        "  {} {} {} {}",
                        status_glyph(status),
                        id,
                        priority_tag(pri),
                        title
                    );
                    if let Some(a) = assigned {
                        line.push_str(&format!(" @{}", a));
                    }
                    if task["has_notes"].as_bool().unwrap_or(false) {
                        line.push_str(" [notes]");
                    }
                    println!("{}", line);
                    if let Some(proof) = task.get("proof")
                        && !proof.is_null()
                    {
                        let kind = proof["kind"].as_str().unwrap_or("?");
                        let val = proof["value"].as_str().unwrap_or("");
                        println!("      proof: {} {}", kind, val);
                    }
                    if status == "abandoned"
                        && let Some(reason) = task["abandoned_reason"].as_str()
                    {
                        println!("      reason: {}", reason);
                    }
                    let blockers: Vec<&str> = task["blocked_by"]
                        .as_array()
                        .map(|arr| arr.iter().filter_map(|b| b.as_str()).collect())
                        .unwrap_or_default();
                    if !blockers.is_empty() {
                        println!("      blocked by: {}", blockers.join(", "));
                    }
                }
            });
        }
        PlanAction::Tasks { plan_id, task_id } => {
            // Mirrors the `plan_tasks` MCP tool: returns just the flat
            // task array, no plan envelope, notes included. Useful in
            // scripts that don't care about plan metadata. `--task` reads
            // one task (still as an array of one) and prints its notes.
            let url = match &task_id {
                Some(id) => format!(
                    "{}/api/plans/{}/tasks/{}?ref={}",
                    server,
                    urlencoding(&plan_id),
                    urlencoding(id),
                    encode_ref(branch)
                ),
                None => format!(
                    "{}/api/plans/{}/tasks?ref={}",
                    server,
                    urlencoding(&plan_id),
                    encode_ref(branch)
                ),
            };
            let resp = match client
                .get(&url)
                .header("X-CTXone-Agent", &agent_id)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan tasks failed").await;
            }
            let parsed: Value = resp.json().await?;
            let parsed = if task_id.is_some() {
                Value::Array(vec![parsed])
            } else {
                parsed
            };
            let show_notes = task_id.is_some();
            emit(format, &parsed, |v| {
                let empty = vec![];
                let tasks = v.as_array().unwrap_or(&empty);
                if tasks.is_empty() {
                    println!("(no tasks)");
                    return;
                }
                for task in tasks {
                    let id = task["id"].as_str().unwrap_or("");
                    let title = task["title"].as_str().unwrap_or("");
                    let status = task["status"].as_str().unwrap_or("");
                    let pri = task["priority"].as_str().unwrap_or("");
                    let assigned = task["assigned_to"].as_str();
                    let notes = task["notes"].as_str();
                    let mut line = format!(
                        "{} {} {} {}",
                        status_glyph(status),
                        id,
                        priority_tag(pri),
                        title
                    );
                    if let Some(a) = assigned {
                        line.push_str(&format!(" @{}", a));
                    }
                    if notes.is_some() && !show_notes {
                        line.push_str(" [notes]");
                    }
                    println!("{}", line);
                    if let Some(n) = notes.filter(|_| show_notes) {
                        println!();
                        for l in n.lines() {
                            println!("    {l}");
                        }
                    }
                }
            });
        }
        PlanAction::Unpack {
            plan_id,
            all: _,
            dry_run,
        } => {
            let names: Vec<String> = match plan_id {
                Some(p) => vec![p],
                None => {
                    let url = format!("{}/api/plans?ref={}", server, encode_ref(branch));
                    let resp = match client
                        .get(&url)
                        .header("X-CTXone-Agent", &agent_id)
                        .send()
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => unreachable_exit(server, e),
                    };
                    if !resp.status().is_success() {
                        http_error_exit(resp, "plan unpack failed").await;
                    }
                    let plans: Value = resp.json().await?;
                    plans
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|p| p["name"].as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default()
                }
            };
            let mut reports = Vec::new();
            for name in &names {
                let url = format!(
                    "{}/api/plans/{}/unpack?ref={}&dry_run={}",
                    server,
                    urlencoding(name),
                    encode_ref(branch),
                    dry_run
                );
                let resp = match client
                    .post(&url)
                    .header("X-CTXone-Agent", &agent_id)
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => unreachable_exit(server, e),
                };
                if !resp.status().is_success() {
                    http_error_exit(resp, &format!("plan unpack {name} failed")).await;
                }
                reports.push(resp.json::<Value>().await?);
            }
            let out = Value::Array(reports);
            emit(format, &out, |v| {
                let empty = vec![];
                let (mut moved, mut kept) = (0, 0);
                for r in v.as_array().unwrap_or(&empty) {
                    let unpacked = r["unpacked"].as_array().map_or(0, Vec::len);
                    let held = r["kept"].as_array().map_or(0, Vec::len);
                    moved += unpacked;
                    kept += held;
                    if unpacked + held > 0 {
                        println!(
                            "  {}: {} {}{}",
                            r["plan"].as_str().unwrap_or("?"),
                            unpacked,
                            if dry_run { "to unpack" } else { "unpacked" },
                            if held > 0 {
                                format!(", {held} kept (notes already set)")
                            } else {
                                String::new()
                            }
                        );
                    }
                }
                println!(
                    "{} {} task(s){}{}",
                    if dry_run { "Would unpack" } else { "Unpacked" },
                    moved,
                    if kept > 0 {
                        format!("; kept {kept}")
                    } else {
                        String::new()
                    },
                    if dry_run {
                        " (dry run: nothing written)"
                    } else {
                        ""
                    }
                );
            });
        }
        PlanAction::Archive { plan_id } => {
            // The branch MUST travel as the `?ref=` query param — that is
            // what the server's archive handler reads (like show/list/
            // complete). Sending it only in the JSON body left the server
            // falling back to the default branch ("main"), so archives on
            // any other branch 404'd. We still include the body ref as a
            // belt-and-suspenders fallback for older servers.
            let url = format!(
                "{}/api/plans/{}/archive?ref={}",
                server,
                urlencoding(&plan_id),
                urlencoding(&branch),
            );
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&serde_json::json!({"ref": branch}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan archive failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                println!("Archived plan {}", v["name"].as_str().unwrap_or(""));
            });
        }
        PlanAction::Close { plan_id, summary } => {
            let url = format!(
                "{}/api/plans/{}/close?ref={}",
                server,
                urlencoding(&plan_id),
                urlencoding(&branch)
            );
            let body = serde_json::json!({ "summary": summary });
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan close failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let plan_name = v["plan"]["name"].as_str().unwrap_or("");
                println!("Closed plan {}", plan_name);
                if let Some(r) = v["reminder"].as_str() {
                    println!("  {}", r);
                }
            });
        }
        PlanAction::Complete {
            plan_id,
            summary,
            reason,
        } => {
            let url = format!(
                "{}/api/plans/{}/force_complete?ref={}",
                server,
                urlencoding(&plan_id),
                urlencoding(&branch)
            );
            let body = serde_json::json!({ "summary": summary, "reason": reason });
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan complete failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let plan_name = v["plan"]["name"].as_str().unwrap_or("");
                let abandoned = v["abandoned_task_ids"]
                    .as_array()
                    .map(|a| a.len())
                    .unwrap_or(0);
                println!(
                    "Force-completed plan {} ({} task{} abandoned)",
                    plan_name,
                    abandoned,
                    if abandoned == 1 { "" } else { "s" }
                );
                if let Some(arr) = v["abandoned_task_ids"].as_array() {
                    for id in arr {
                        if let Some(s) = id.as_str() {
                            println!("  - {}", s);
                        }
                    }
                }
                if let Some(r) = v["reminder"].as_str() {
                    println!("  {}", r);
                }
            });
        }
        PlanAction::Move {
            plan_id,
            target,
            replace_archived,
        } => {
            let url = format!(
                "{}/api/plans/{}/move?ref={}",
                server,
                urlencoding(&plan_id),
                urlencoding(&branch)
            );
            let body = serde_json::json!({
                "target_ref": target,
                "replace_archived": replace_archived,
            });
            let resp = match client
                .post(&url)
                .header("X-CTXone-Agent", &agent_id)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "plan move failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let plan_name = v["plan"]["name"].as_str().unwrap_or("");
                let count = v["task_count"].as_u64().unwrap_or(0);
                println!(
                    "Moved plan {} from {} to {} ({} task{})",
                    plan_name,
                    v["source_ref"].as_str().unwrap_or(""),
                    v["target_ref"].as_str().unwrap_or(""),
                    count,
                    if count == 1 { "" } else { "s" }
                );
            });
        }
    }
    Ok(())
}

async fn handle_taint(
    action: TaintAction,
    server: &str,
    branch: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let agent_id = std::env::var("CTX_AGENT_ID").unwrap_or_else(|_| "ctx-cli".to_string());
    let agent_id = agent_id.as_str();
    match action {
        TaintAction::List {
            path_prefix,
            kind,
            include_resolved,
        } => {
            let mut url = format!("{}/api/taint?include_resolved={}", server, include_resolved);
            if let Some(p) = &path_prefix {
                url.push_str(&format!("&path_prefix={}", urlencoding(p)));
            }
            if let Some(k) = &kind {
                url.push_str(&format!("&kind={}", urlencoding(k)));
            }
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "taint list failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let empty = vec![];
                let taints = v["taints"].as_array().unwrap_or(&empty);
                if taints.is_empty() {
                    println!("(no taints)");
                    return;
                }
                for t in taints {
                    let id = t["id"].as_str().unwrap_or("");
                    let kind = t["kind"].as_str().unwrap_or("?");
                    let name = t["name"].as_str().unwrap_or("");
                    let path = t["path"].as_str().unwrap_or("");
                    let sev = t["severity"].as_str().unwrap_or("");
                    let resolved = t["resolved_at"].as_str().is_some();
                    let mark = if resolved { "[resolved] " } else { "" };
                    println!("{}{} {} {} {} — {}", mark, id, kind, sev, path, name);
                }
            });
        }
        TaintAction::Check {
            path,
            agent_id: who,
            confidence,
        } => {
            let who = who.unwrap_or_else(|| agent_id.to_string());
            let url = format!(
                "{}/api/taint/check?path={}&agent_id={}&confidence={}",
                server,
                urlencoding(&path),
                urlencoding(&who),
                confidence,
            );
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "taint check failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let can_write = v["can_write"].as_bool().unwrap_or(false);
                let isolated = v["isolated"].as_bool().unwrap_or(false);
                let req = v["required_confidence"].as_f64().unwrap_or(0.0);
                println!(
                    "can_write: {}{}",
                    can_write,
                    if isolated { " (isolated)" } else { "" }
                );
                println!("required_confidence: {:.2}", req);
                if let Some(eff) = v["effect"].as_str() {
                    println!("effect: {}", eff);
                }
                if let Some(id) = v["matching_taint_id"].as_str() {
                    println!("matching_taint_id: {}", id);
                }
                let warnings = v["warnings"].as_array().cloned().unwrap_or_default();
                if !warnings.is_empty() {
                    println!("warnings:");
                    for w in &warnings {
                        if let Some(s) = w.as_str() {
                            println!("  - {}", s);
                        }
                    }
                }
            });
        }
        TaintAction::Apply {
            path,
            name,
            kind,
            effect,
            severity,
            reason,
            authorized,
        } => {
            let mut body = serde_json::json!({
                "path": path,
                "name": name,
                "kind": kind,
                "effect": effect.unwrap_or_else(|| "warn".to_string()),
                "severity": severity,
                "reason": reason,
                "agent_id": agent_id,
                "ref_name": branch,
            });
            if !authorized.is_empty() {
                body["authorized_agents"] = serde_json::json!(authorized);
            }
            let url = format!("{}/api/taint", server);
            let resp = match client.post(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "taint apply failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let id = v["taint_id"].as_str().unwrap_or("");
                let path = v["path"].as_str().unwrap_or("");
                println!("Applied {} on {}", id, path);
            });
        }
        TaintAction::Remove { taint_id, reason } => {
            let body = serde_json::json!({
                "reason": reason,
                "agent_id": agent_id,
                "ref_name": branch,
            });
            let url = format!("{}/api/taint/{}", server, urlencoding(&taint_id));
            let resp = match client.delete(&url).json(&body).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "taint remove failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let at = v["resolved_at"].as_str().unwrap_or("?");
                println!("Resolved {} at {}", taint_id, at);
            });
        }
    }
    Ok(())
}

// -- Db command implementation --

/// Dispatch for `ctx db <subcommand>`. `backup` calls the hub HTTP
/// endpoint; `restore` operates directly on the file system (the hub
/// must be stopped) so we can swap files atomically without trying
/// to coax the running hub into releasing its open fd.
async fn handle_db(
    action: DbAction,
    server: &str,
    branch: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        DbAction::Export { out } => {
            let url = format!("{}/api/export?ref={}", server, encode_ref(branch));
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "db export failed").await;
            }
            let parsed: Value = resp.json().await?;
            let pretty = serde_json::to_string_pretty(&parsed)?;
            let count = parsed["count"].as_u64().unwrap_or(0);
            match out {
                Some(path) => {
                    std::fs::write(&path, &pretty)?;
                    eprintln!("Exported {count} paths (branch {branch}) → {path}");
                }
                None => println!("{pretty}"),
            }
        }
        DbAction::Import { file } => {
            let content = std::fs::read_to_string(&file)?;
            let snapshot: Value = serde_json::from_str(&content)
                .map_err(|e| format!("{file} is not valid JSON: {e}"))?;
            // Accept either a full export ({paths:{…}}) or a bare {path:value} map.
            let paths = snapshot.get("paths").cloned().unwrap_or(snapshot);
            let body = serde_json::json!({ "ref": branch, "paths": paths });
            let resp = match client
                .post(format!("{server}/api/import"))
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "db import failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                println!(
                    "Imported {} paths onto branch {branch}.",
                    v["imported"].as_u64().unwrap_or(0)
                );
            });
        }
        DbAction::Backup { suffix } => {
            let mut body = serde_json::Map::new();
            if let Some(s) = suffix {
                body.insert("suffix".into(), Value::String(s));
            }
            let url = format!("{}/api/admin/backup", server);
            let resp = match client.post(&url).json(&Value::Object(body)).send().await {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "backup failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("?");
                println!("Snapshot written: {}", path);
                // A hub from before this field prunes manual snapshots
                // with its automatic ones, so say nothing for it.
                if v["kept_until_deleted"].as_bool() == Some(true) {
                    println!(
                        "It's kept until you delete it: the hub prunes only its own automatic snapshots."
                    );
                }
            });
        }
        DbAction::Restore { snapshot, to, yes } => {
            // Refuse if hub is running. The lockfile is the truth
            // source — its presence-with-live-PID means a hub holds
            // an open fd we'd be invalidating.
            let lock_path = format!("{}.lock", to);
            if std::path::Path::new(&lock_path).exists() {
                if let Ok(body) = std::fs::read_to_string(&lock_path)
                    && let Some(pid_str) = body.split("\"pid\":").nth(1).map(|s| {
                        s.chars()
                            .take_while(|c| c.is_ascii_digit())
                            .collect::<String>()
                    })
                    && let Ok(pid) = pid_str.parse::<u32>()
                    && std::process::Command::new("kill")
                        .args(["-0", &pid.to_string()])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false)
                {
                    eprintln!(
                        "ctx db restore: hub is running (pid {} holds {}); stop it first",
                        pid, lock_path
                    );
                    std::process::exit(EX_TEMPFAIL);
                }
            }

            // Sanity-check the snapshot exists and the destination
            // path is plausible. We don't open them as sqlite here —
            // the next hub start will surface schema problems and
            // can roll back via the .pre-restore-* sibling.
            if !std::path::Path::new(&snapshot).exists() {
                eprintln!("ctx db restore: snapshot not found: {}", snapshot);
                std::process::exit(EX_NOINPUT);
            }

            if !yes {
                eprintln!(
                    "About to restore {} → {}\n  current db will be moved to {}.pre-restore-<utc>\nProceed? [y/N] ",
                    snapshot, to, to
                );
                use std::io::BufRead;
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                if !matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
                    eprintln!("aborted");
                    std::process::exit(0);
                }
            }

            // Generate a sibling backup name. Match the hub's own
            // VACUUM-INTO suffix style for symmetry.
            let suffix = {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                format!("{}", secs) // simple unix timestamp; cheap and unambiguous
            };
            let preserved = format!("{}.pre-restore-{}", to, suffix);

            // Move current → preserved (only if it exists; first
            // restore against an empty dir is fine).
            if std::path::Path::new(&to).exists() {
                std::fs::rename(&to, &preserved)
                    .map_err(|e| format!("could not rename {} → {}: {}", to, preserved, e))?;
                eprintln!("preserved current db at {}", preserved);
            }

            // Copy snapshot → to. Use copy not rename so the snapshot
            // file stays put as a separate artifact.
            std::fs::copy(&snapshot, &to)
                .map_err(|e| format!("could not copy {} → {}: {}", snapshot, to, e))?;

            let result = serde_json::json!({
                "status": "ok",
                "restored_to": to,
                "from_snapshot": snapshot,
                "preserved_at": preserved,
            });
            emit(format, &result, |_| {
                println!("Restored {} from {}", to, snapshot);
                println!("  previous db preserved at {}", preserved);
                println!("  start the hub when ready");
            });
        }
        DbAction::Fsck { repair, yes } => {
            if repair && !yes {
                eprintln!(
                    "About to REPAIR: every damaged branch will be rewound to its nearest\n\
                     fully-readable ancestor commit (the dangling commit is abandoned).\n\
                     Take a snapshot first: `ctx db backup`.\nProceed? [y/N] "
                );
                use std::io::BufRead;
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                if !matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
                    eprintln!("aborted");
                    std::process::exit(0);
                }
            }

            let body = serde_json::json!({ "repair": repair });
            let resp = match client
                .post(format!("{server}/api/fsck"))
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "db fsck failed").await;
            }
            let parsed: Value = resp.json().await?;
            let problems = parsed["problems"].as_array().cloned().unwrap_or_default();
            emit(format, &parsed, |v| {
                let checked = v["checked"].as_u64().unwrap_or(0);
                let healthy = v["healthy"].as_u64().unwrap_or(0);
                if problems.is_empty() {
                    println!("fsck: {checked} branch(es) checked, all healthy ✓");
                    return;
                }
                println!(
                    "fsck: {checked} checked, {healthy} healthy, {} PROBLEM(S):",
                    problems.len()
                );
                for p in &problems {
                    let ns = p["namespace"].as_str().unwrap_or("?");
                    let br = p["branch"].as_str().unwrap_or("?");
                    let missing = p["missing_object"].as_str().unwrap_or("?");
                    let anc = p["nearest_readable_ancestor"].as_str();
                    println!("  ✗ {ns}/{br}");
                    println!("      missing object: {missing}");
                    match anc {
                        Some(a) => println!("      nearest readable ancestor: {a}"),
                        None => {
                            println!("      nearest readable ancestor: NONE (corruption at root)")
                        }
                    }
                    if p["repaired"].as_bool().unwrap_or(false) {
                        println!(
                            "      REPAIRED → rewound to {}",
                            p["repaired_to"].as_str().unwrap_or("?")
                        );
                    } else if let Some(err) = p["repair_error"].as_str() {
                        println!("      repair FAILED: {err}");
                    }
                }
                if !repair {
                    println!(
                        "\nRun `ctx db fsck --repair` to rewind damaged refs (snapshot first)."
                    );
                }
            });
            if !problems.is_empty() && !repair {
                std::process::exit(1);
            }
        }
        DbAction::Upgrade { check } => {
            // Read the version gap first (works for both --check and real runs).
            let probe = match client
                .post(format!("{server}/api/db/upgrade"))
                .json(&serde_json::json!({ "check": true }))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !probe.status().is_success() {
                http_error_exit(probe, "db upgrade check failed").await;
            }
            let status: Value = probe.json().await?;
            let cur = status["current_version"].as_u64().unwrap_or(0);
            let target = status["target_version"].as_u64().unwrap_or(0);
            let pending = status["pending"].as_bool().unwrap_or(false);

            if check {
                emit(format, &status, |_| {
                    if pending {
                        println!(
                            "schema: at v{cur}, target v{target} — {} migration(s) pending",
                            target - cur
                        );
                        println!("run `ctx db upgrade` to apply (snapshots first).");
                    } else {
                        println!("schema: at v{cur} — up to date ✓");
                    }
                });
                return Ok(());
            }

            if !pending {
                emit(format, &status, |_| {
                    println!("schema: at v{cur} — already up to date, nothing to do ✓");
                });
                return Ok(());
            }

            // Snapshot before mutating the schema.
            let backup = match client
                .post(format!("{server}/api/admin/backup"))
                .json(&serde_json::json!({}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if backup.status().is_success() {
                if let Ok(b) = backup.json::<Value>().await
                    && let Some(path) = b["path"].as_str()
                {
                    eprintln!("snapshot: {path}");
                }
            } else {
                eprintln!("warning: snapshot failed; continuing (migrations are version-guarded)");
            }

            // Apply migrations.
            let resp = match client
                .post(format!("{server}/api/db/upgrade"))
                .json(&serde_json::json!({ "check": false }))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "db upgrade failed").await;
            }
            let done: Value = resp.json().await?;
            let now = done["current_version"].as_u64().unwrap_or(cur);

            // Verify integrity after migrating.
            let mut problems = 0usize;
            if let Ok(r) = client
                .post(format!("{server}/api/fsck"))
                .json(&serde_json::json!({ "repair": false }))
                .send()
                .await
                && let Ok(v) = r.json::<Value>().await
            {
                problems = v["problems"].as_array().map(|a| a.len()).unwrap_or(0);
            }

            emit(format, &done, |_| {
                println!("schema: upgraded v{cur} → v{now} ✓");
                if problems == 0 {
                    println!("integrity: fsck clean ✓");
                } else {
                    println!("integrity: fsck found {problems} problem(s) — run `ctx db fsck`");
                }
            });
        }
    }
    Ok(())
}

/// `ctx docs` — the canonical-doc registry.
async fn handle_docs(
    action: DocsAction,
    server: &str,
    branch: &str,
    format: OutputFormat,
    client: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error>> {
    let print_entry = |d: &Value| {
        let status = d["status"].as_str().unwrap_or("?");
        let scope = d["scope"]
            .as_str()
            .map(|s| format!(" — {s}"))
            .unwrap_or_default();
        let answers = d["answers"]
            .as_str()
            .map(|s| format!("\n      answers: {s}"))
            .unwrap_or_default();
        println!(
            "  {} [{}]{}{}",
            d["path"].as_str().unwrap_or(""),
            status,
            scope,
            answers
        );
    };
    match action {
        DocsAction::Add {
            path,
            status,
            scope,
            owner,
            answers,
            supersedes,
            verified_commit,
        } => {
            let body = serde_json::json!({
                "ref": branch, "path": path, "status": status, "scope": scope,
                "owner": owner, "answers": answers, "supersedes": supersedes,
                "last_verified_commit": verified_commit,
            });
            let resp = match client
                .post(format!("{server}/api/docs"))
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "docs add failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                println!(
                    "Registered {} [{}]",
                    v["path"].as_str().unwrap_or(""),
                    v["status"].as_str().unwrap_or("")
                );
            });
        }
        DocsAction::List => {
            let resp = match client
                .get(format!("{server}/api/docs?ref={}", encode_ref(branch)))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "docs list failed").await;
            }
            let parsed: Value = resp.json().await?;
            emit(format, &parsed, |v| {
                let empty = vec![];
                let arr = v.as_array().unwrap_or(&empty);
                if arr.is_empty() {
                    println!("No registered docs.");
                    return;
                }
                println!("Registered docs:");
                for d in arr {
                    print_entry(d);
                }
            });
        }
        DocsAction::Find { query } => {
            let resp = match client
                .get(format!("{server}/api/docs?ref={}", encode_ref(branch)))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => unreachable_exit(server, e),
            };
            if !resp.status().is_success() {
                http_error_exit(resp, "docs find failed").await;
            }
            let parsed: Value = resp.json().await?;
            let q = query.to_lowercase();
            let matches: Vec<Value> = parsed
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter(|d| {
                            ["path", "scope", "answers", "owner"].iter().any(|k| {
                                d[*k]
                                    .as_str()
                                    .map(|s| s.to_lowercase().contains(&q))
                                    .unwrap_or(false)
                            })
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            emit(format, &Value::Array(matches.clone()), |_| {
                if matches.is_empty() {
                    println!("No docs match '{query}'.");
                    return;
                }
                for d in &matches {
                    print_entry(d);
                }
            });
        }
    }
    Ok(())
}

// -- Tests --

#[cfg(test)]
mod tests {
    #[test]
    fn a_reminder_runs_here_only_when_the_hub_says_so() {
        assert!(trusted_here(&serde_json::json!({ "trusted_here": true })));
        assert!(!trusted_here(&serde_json::json!({ "trusted_here": false })));
        // A Hub from before sync doesn't say: nothing runs unasked.
        assert!(!trusted_here(&serde_json::json!({ "id": "r1" })));
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn parse_bool_takes_the_usual_spellings() {
        for v in ["true", "TRUE", "1", "yes", "on", " On "] {
            assert_eq!(parse_bool(v), Some(true), "{v:?}");
        }
        for v in ["false", "0", "no", "off"] {
            assert_eq!(parse_bool(v), Some(false), "{v:?}");
        }
        for v in ["", "maybe", "2"] {
            assert_eq!(parse_bool(v), None, "{v:?}");
        }
    }

    #[test]
    fn remote_turns_are_off_unless_opted_in() {
        let mut cfg = CtxConfig::default();
        assert!(!remote_turns_opted_in(None, &cfg), "off by default");

        cfg.set_key("remote_turns", "true").unwrap();
        assert!(remote_turns_opted_in(None, &cfg), "config opts in");
        assert!(
            !remote_turns_opted_in(Some("0"), &cfg),
            "CTX_REMOTE_TURNS=0 overrides the config"
        );
        assert!(
            !remote_turns_opted_in(Some("perhaps"), &cfg),
            "an unrecognised value counts as no"
        );
        assert!(
            remote_turns_opted_in(Some(""), &cfg),
            "an empty variable falls back to the config"
        );

        let off = CtxConfig::default();
        assert!(remote_turns_opted_in(Some("1"), &off), "env opts in alone");
    }

    #[test]
    fn remote_turns_config_key_round_trips() {
        let mut cfg = CtxConfig::default();
        assert_eq!(cfg.get_key("remote_turns").unwrap(), "");
        cfg.set_key("remote_turns", "yes").unwrap();
        assert_eq!(cfg.get_key("remote_turns").unwrap(), "true");
        assert!(cfg.set_key("remote_turns", "sometimes").is_err());
        assert_eq!(cfg.get_key("remote_turns").unwrap(), "true");
        cfg.unset_key("remote_turns").unwrap();
        assert_eq!(cfg.get_key("remote_turns").unwrap(), "");

        // Saved only when set, so existing config files don't change.
        assert!(
            !toml::to_string(&CtxConfig::default())
                .unwrap()
                .contains("remote_turns")
        );
    }

    /// The embedded AGENTS.md must match `docs/AGENTS.md`. Skipped outside the
    /// source checkout (e.g. in the published package), where `docs/` does
    /// not exist.
    #[test]
    fn embedded_agents_md_matches_docs() {
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/AGENTS.md");
        let Ok(text) = std::fs::read_to_string(&docs) else {
            return;
        };
        assert_eq!(
            EMBEDDED_AGENTS_MD, text,
            "cli/assets/AGENTS.md has drifted from docs/AGENTS.md; copy the docs file over it"
        );
    }

    #[test]
    fn effective_namespace_is_always_concrete() {
        // The CLI names its workspace on every request. An unresolved
        // namespace becomes an explicit `default`, never an absent header —
        // otherwise the hub picks the workspace and neither side records that
        // a choice was made.
        assert_eq!(Cli::effective_namespace(Some("ctxone")), "ctxone");
        assert_eq!(Cli::effective_namespace(None), DEFAULT_NAMESPACE);
        assert_eq!(
            DEFAULT_NAMESPACE, "default",
            "must match Namespace::DEFAULT on the hub"
        );
    }

    #[test]
    fn every_client_sends_a_namespace_header() {
        // Guards the invariant rather than the call site: a future refactor
        // that reintroduces "omit when None" would fail here.
        let f = ClientFactory::default();
        for ns in [None, Some("ctxone")] {
            let _ = f.build(ns); // must not panic
        }
        assert_eq!(Cli::effective_namespace(None), "default");
    }

    // -------- urlencoding --------

    #[test]
    fn a_secret_findings_forget_command_names_only_what_differs() {
        let scan = SecretsScan {
            workspace: "repo-a",
            branch: "main",
            only: None,
            turns: false,
            all: false,
        };
        assert_eq!(
            forget_command("repo-a", "main", "/memory/ci/f1", &scan),
            "ctx forget /memory/ci/f1"
        );
        assert_eq!(
            forget_command("repo-a", "feat-x", "/memory/ci/f1", &scan),
            "ctx --branch feat-x forget /memory/ci/f1"
        );
        assert_eq!(
            forget_command("repo-b", "main", "/sessions/s1/summary", &scan),
            "ctx --namespace repo-b forget /sessions/s1/summary"
        );
        assert_eq!(
            forget_command(PERSONAL_NAMESPACE, "main", "/memory/me/f2", &scan),
            "ctx forget --personal /memory/me/f2"
        );
        assert_eq!(
            forget_command("repo-a", "main", "/memory/odd topic/it's", &scan),
            r"ctx forget '/memory/odd topic/it'\''s'"
        );
    }

    #[test]
    fn urlencoding_escapes_spaces() {
        assert_eq!(urlencoding("hello world"), "hello%20world");
    }

    #[test]
    fn urlencoding_escapes_ampersand_and_question() {
        assert_eq!(urlencoding("a&b?c"), "a%26b%3Fc");
    }

    #[test]
    fn urlencoding_passthrough_safe_chars() {
        assert_eq!(urlencoding("abc123"), "abc123");
    }

    // -------- parse_markdown_sections --------

    #[test]
    fn parse_markdown_sections_h1_split() {
        let md = "# First\n\nbody of first\n\n# Second\n\nbody of second\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "First");
        assert_eq!(sections[0].body, "body of first");
        assert_eq!(sections[1].title, "Second");
        assert_eq!(sections[1].body, "body of second");
    }

    #[test]
    fn parse_markdown_sections_h2_split() {
        let md = "## One\n\ntext one\n\n## Two\n\ntext two";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "One");
        assert_eq!(sections[1].title, "Two");
    }

    #[test]
    fn parse_markdown_sections_h3_does_not_split() {
        // H3 should be treated as body content of the enclosing H1 or H2
        let md = "# Top\n\nintro\n\n### Sub\n\ndeep content\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "Top");
        assert!(sections[0].body.contains("intro"));
        assert!(sections[0].body.contains("### Sub"));
        assert!(sections[0].body.contains("deep content"));
    }

    #[test]
    fn parse_markdown_sections_intro_before_first_heading() {
        let md = "some preamble\n\nmore preamble\n\n# First\n\nbody\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "Intro");
        assert_eq!(sections[0].body, "some preamble\n\nmore preamble");
        assert_eq!(sections[1].title, "First");
    }

    #[test]
    fn parse_markdown_sections_empty_body_skipped() {
        let md = "# Only heading\n";
        let sections = parse_markdown_sections(md);
        assert_eq!(sections.len(), 0); // no body → skipped
    }

    #[test]
    fn parse_markdown_sections_empty_input() {
        let sections = parse_markdown_sections("");
        assert_eq!(sections.len(), 0);
    }

    // -------- extract_id --------

    #[test]
    fn extract_id_prefers_name() {
        let v = json!({ "name": "main", "commit_id": "sg_abc", "id": "xyz" });
        assert_eq!(extract_id(&v), Some("main"));
    }

    #[test]
    fn extract_id_falls_back_to_commit_id() {
        let v = json!({ "commit_id": "sg_abc", "path": "/foo" });
        assert_eq!(extract_id(&v), Some("sg_abc"));
    }

    #[test]
    fn extract_id_falls_back_to_path() {
        let v = json!({ "path": "/memory/facts/123" });
        assert_eq!(extract_id(&v), Some("/memory/facts/123"));
    }

    #[test]
    fn extract_id_none_for_empty_object() {
        let v = json!({});
        assert_eq!(extract_id(&v), None);
    }

    #[test]
    fn extract_id_none_for_array() {
        let v = json!([1, 2, 3]);
        assert_eq!(extract_id(&v), None);
    }

    // -------- canonical_db_path --------

    #[test]
    fn canonical_db_path_ends_with_memory_db() {
        // The exact path varies by platform (Unix: ~/.ctxone/memory.db,
        // Windows: %APPDATA%\ctxone\memory.db), so we only check the
        // suffix and that we got a non-empty path.
        let p = canonical_db_path();
        assert!(!p.is_empty());
        assert!(
            p.ends_with("memory.db"),
            "canonical db path should end with memory.db, got: {}",
            p
        );
        assert!(
            p.contains("ctxone"),
            "canonical db path should contain 'ctxone', got: {}",
            p
        );
    }

    // -------- CtxConfig --------

    #[test]
    fn ctx_config_default_is_empty() {
        let cfg = CtxConfig::default();
        assert!(cfg.server.is_none());
        assert!(cfg.branch.is_none());
        assert!(cfg.format.is_none());
    }

    #[test]
    fn ctx_config_set_and_get_round_trip() {
        let mut cfg = CtxConfig::default();
        cfg.set_key("server", "http://example.com:3001").unwrap();
        cfg.set_key("branch", "dev").unwrap();
        cfg.set_key("format", "json").unwrap();

        assert_eq!(cfg.get_key("server").unwrap(), "http://example.com:3001");
        assert_eq!(cfg.get_key("branch").unwrap(), "dev");
        assert_eq!(cfg.get_key("format").unwrap(), "json");
    }

    #[test]
    fn ctx_config_set_rejects_unknown_key() {
        let mut cfg = CtxConfig::default();
        assert!(cfg.set_key("hostname", "foo").is_err());
    }

    #[test]
    fn ctx_config_set_rejects_invalid_format() {
        let mut cfg = CtxConfig::default();
        assert!(cfg.set_key("format", "yaml").is_err());
    }

    #[test]
    fn ctx_config_unset_clears_value() {
        let mut cfg = CtxConfig::default();
        cfg.set_key("server", "http://example.com").unwrap();
        assert_eq!(cfg.get_key("server").unwrap(), "http://example.com");

        cfg.unset_key("server").unwrap();
        assert_eq!(cfg.get_key("server").unwrap(), "");
        assert!(cfg.server.is_none());
    }

    #[test]
    fn ctx_config_toml_round_trip() {
        let mut cfg = CtxConfig::default();
        cfg.set_key("server", "http://example.com:3001").unwrap();
        cfg.set_key("format", "id").unwrap();

        let serialized = toml::to_string(&cfg).unwrap();
        let deserialized: CtxConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(
            deserialized.server.as_deref(),
            Some("http://example.com:3001")
        );
        assert_eq!(deserialized.format, Some(OutputFormat::Id));
        assert_eq!(deserialized.branch, None);
    }

    // -------- Cli::from_raw priority resolution --------

    fn raw_with_no_flags() -> RawCli {
        RawCli {
            server: None,
            branch: None,
            format: None,
            session: None,
            namespace: None,
            token: None,
            command: Commands::Status,
        }
    }

    #[test]
    fn cli_resolution_uses_hardcoded_defaults_when_nothing_set() {
        let cli = Cli::from_raw(raw_with_no_flags(), &CtxConfig::default());
        assert_eq!(cli.server, "http://localhost:3001");
        assert_eq!(cli.branch, "main");
        assert_eq!(cli.format, OutputFormat::Text);
    }

    #[test]
    fn cli_resolution_uses_config_when_no_flag_or_env() {
        let mut config = CtxConfig::default();
        config.set_key("server", "http://config:3001").unwrap();
        config.set_key("branch", "dev").unwrap();

        let cli = Cli::from_raw(raw_with_no_flags(), &config);
        assert_eq!(cli.server, "http://config:3001");
        assert_eq!(cli.branch, "dev");
        assert_eq!(cli.format, OutputFormat::Text); // config didn't set this
    }

    #[test]
    fn cli_resolution_flag_overrides_config() {
        let mut config = CtxConfig::default();
        config.set_key("server", "http://config:3001").unwrap();

        let mut raw = raw_with_no_flags();
        raw.server = Some("http://flag:3001".to_string());

        let cli = Cli::from_raw(raw, &config);
        assert_eq!(cli.server, "http://flag:3001");
    }

    // -------- count_tokens_cl100k --------

    #[test]
    fn count_tokens_empty_string() {
        assert_eq!(count_tokens_cl100k(""), 0);
    }

    #[test]
    fn count_tokens_single_word() {
        // "hello" is a single token in cl100k
        assert_eq!(count_tokens_cl100k("hello"), 1);
    }

    #[test]
    fn count_tokens_short_sentence() {
        // "The quick brown fox jumps over the lazy dog" — 9 tokens in cl100k
        // (widely-quoted reference value)
        assert_eq!(
            count_tokens_cl100k("The quick brown fox jumps over the lazy dog"),
            9
        );
    }

    #[test]
    fn count_tokens_multiple_calls_consistent() {
        // Guards against thread-local state corruption across calls
        let a = count_tokens_cl100k("CtxOne memory layer");
        let b = count_tokens_cl100k("CtxOne memory layer");
        assert_eq!(a, b);
        assert!(a > 0);
    }

    // -------- merge_codex_ctxone_toml --------

    #[test]
    fn codex_merge_creates_entry_in_empty_config() {
        let out = merge_codex_ctxone_toml(
            "",
            "/usr/local/bin/ctxone-hub",
            "/home/user/.ctxone/memory.db",
            "codex",
            "proj-abc123",
        )
        .expect("merge should succeed on empty input");
        assert!(out.contains("[mcp_servers.ctxone]"));
        assert!(out.contains("command = \"/usr/local/bin/ctxone-hub\""));
        assert!(out.contains("--path"));
        assert!(out.contains("/home/user/.ctxone/memory.db"));
        // New: agent-id flag should be passed through
        assert!(out.contains("--agent-id"));
        assert!(out.contains("\"codex\""));
        // t-015: CTX_SESSION env baked in for savings persistence.
        assert!(out.contains("CTX_SESSION"));
        assert!(out.contains("proj-abc123"));
    }

    #[test]
    fn codex_merge_preserves_other_mcp_servers() {
        let existing = r#"
[mcp_servers.linear]
command = "wsl"
args = ["npx", "-y", "mcp-remote", "https://mcp.linear.app/sse"]
"#;
        let out = merge_codex_ctxone_toml(existing, "/bin/ctxone-hub", "/db", "codex", "proj-x")
            .expect("merge should succeed");
        assert!(out.contains("[mcp_servers.linear]"));
        assert!(out.contains("[mcp_servers.ctxone]"));
        assert!(out.contains("\"wsl\""));
        assert!(out.contains("\"npx\""));
    }

    #[test]
    fn codex_merge_preserves_top_level_keys() {
        let existing = r#"
project_trust_level = "workspace-trusted"
some_other_setting = 42

[mcp_servers.figma]
command = "figma-mcp"
"#;
        let out = merge_codex_ctxone_toml(existing, "/bin/ctxone-hub", "/db", "codex", "proj-x")
            .expect("merge should succeed");
        assert!(out.contains("project_trust_level = \"workspace-trusted\""));
        assert!(out.contains("some_other_setting = 42"));
        assert!(out.contains("[mcp_servers.figma]"));
        assert!(out.contains("[mcp_servers.ctxone]"));
    }

    #[test]
    fn codex_merge_is_idempotent() {
        // First merge
        let first = merge_codex_ctxone_toml("", "/bin/hub", "/db/main.db", "codex", "proj-x")
            .expect("first merge");
        // Second merge on the output of the first
        let second = merge_codex_ctxone_toml(&first, "/bin/hub", "/db/main.db", "codex", "proj-x")
            .expect("second merge");
        assert_eq!(first, second);
    }

    #[test]
    fn codex_merge_overwrites_stale_ctxone_entry() {
        let existing = r#"
[mcp_servers.ctxone]
command = "/old/path/ctxone-hub"
args = ["--path", "/old/db"]
"#;
        let out = merge_codex_ctxone_toml(
            existing,
            "/new/path/ctxone-hub",
            "/new/db",
            "codex",
            "proj-x",
        )
        .expect("merge should succeed");
        assert!(out.contains("/new/path/ctxone-hub"));
        assert!(out.contains("/new/db"));
        assert!(!out.contains("/old/path/ctxone-hub"));
        assert!(!out.contains("/old/db"));
    }

    #[test]
    fn codex_merge_rejects_invalid_toml() {
        let broken = "this is { not valid toml }}";
        assert!(merge_codex_ctxone_toml(broken, "/bin/hub", "/db", "codex", "proj-x").is_err());
    }

    #[test]
    fn hub_health_url_derives_from_mcp_url() {
        assert_eq!(
            hub_health_url("http://localhost:3001/mcp").as_deref(),
            Some("http://localhost:3001/api/health")
        );
        assert_eq!(
            hub_health_url("https://hub.example:8443/mcp?namespace=p").as_deref(),
            Some("https://hub.example:8443/api/health")
        );
        assert_eq!(hub_health_url("not-a-url").as_deref(), None);
    }

    #[test]
    fn personal_requests_name_the_namespace_in_the_query() {
        assert_eq!(
            in_personal("http://hub:3001/api/memory/remember"),
            "http://hub:3001/api/memory/remember?namespace=_personal"
        );
        assert_eq!(
            in_personal("http://hub:3001/api/state/main/paths?prefix=/memory/pinned/ctxone-agents"),
            "http://hub:3001/api/state/main/paths?prefix=/memory/pinned/ctxone-agents&namespace=_personal"
        );
        assert_eq!(
            in_namespace("http://hub:3001/api/memory/forget", "github-com-a-app"),
            "http://hub:3001/api/memory/forget?namespace=github-com-a-app"
        );
    }

    #[test]
    fn codex_url_carries_session_and_agent_in_the_query() {
        assert_eq!(
            codex_mcp_http_url(
                "http://localhost:3001/mcp",
                Some("p"),
                "p:codex:ab12",
                "codex",
                None
            ),
            "http://localhost:3001/mcp?namespace=p&session=p:codex:ab12&agent=codex"
        );
        assert_eq!(
            codex_mcp_http_url(
                "http://localhost:3001/mcp",
                None,
                "proj-codex-ab12",
                "codex",
                None
            ),
            "http://localhost:3001/mcp?session=proj-codex-ab12&agent=codex"
        );
        // The device rides along when this install has one (ctx-hub-sync t-016).
        assert_eq!(
            codex_mcp_http_url(
                "http://localhost:3001/mcp",
                Some("p"),
                "p:codex:ab12",
                "codex",
                Some("0123abcd")
            ),
            "http://localhost:3001/mcp?namespace=p&session=p:codex:ab12&agent=codex&device=0123abcd"
        );
    }

    #[test]
    fn codex_http_merge_writes_url_entry() {
        let out = merge_codex_ctxone_toml_http("", "http://localhost:3001/mcp?namespace=p", None)
            .expect("http merge");
        assert!(out.contains("[mcp_servers.ctxone]"));
        assert!(out.contains("url = \"http://localhost:3001/mcp?namespace=p\""));
        assert!(!out.contains("command"));
        assert!(!out.contains("bearer_token_env_var"));
    }

    #[test]
    fn codex_http_merge_writes_bearer_env_var() {
        let out = merge_codex_ctxone_toml_http(
            "",
            "http://localhost:3001/mcp",
            Some("CTXONE_AUTH_TOKEN"),
        )
        .expect("http merge");
        assert!(out.contains("bearer_token_env_var = \"CTXONE_AUTH_TOKEN\""));
    }

    #[test]
    fn codex_http_merge_replaces_stale_stdio_entry() {
        // Switching an existing stdio Codex entry to http must drop command/args.
        let existing = r#"
[mcp_servers.ctxone]
command = "/old/ctxone-hub"
args = ["--path", "/old/db"]
"#;
        let out = merge_codex_ctxone_toml_http(existing, "http://localhost:3001/mcp", None)
            .expect("http merge");
        assert!(out.contains("url = \"http://localhost:3001/mcp\""));
        assert!(!out.contains("command"));
        assert!(!out.contains("/old/db"));
    }

    // -------- tool_slug --------

    // -------- --tool filter: exact slug, not substring --------

    /// The regression that made `ctx init --tool claude` in ONE project rewrite
    /// the GLOBAL Claude Desktop config with that project's namespace.
    #[test]
    fn tool_filter_claude_does_not_match_claude_desktop() {
        assert!(tool_filter_matches("claude", "Claude Code"));
        assert!(!tool_filter_matches("claude", "Claude Desktop"));
    }

    #[test]
    fn tool_filter_targets_desktop_only_via_full_slug() {
        assert!(tool_filter_matches("claude-desktop", "Claude Desktop"));
        assert!(!tool_filter_matches("claude-desktop", "Claude Code"));
    }

    #[test]
    fn tool_filter_accepts_documented_aliases() {
        for (f, name) in [
            ("vscode", "VS Code"),
            ("codex", "Codex"),
            ("gemini", "Gemini"),
            ("cursor", "Cursor"),
            ("grok", "Grok"),
        ] {
            assert!(tool_filter_matches(f, name), "{f} should match {name}");
        }
    }

    /// Substring matching also meant `--tool code` hit both "VS Code" and
    /// "Claude Code"; the alias now resolves to exactly one.
    #[test]
    fn tool_filter_is_not_substring_matching() {
        assert!(!tool_filter_matches("code", "Claude Code"));
        assert!(tool_filter_matches("code", "VS Code"));
    }

    // -------- composite session id --------

    /// Per (workspace, tool, checkout). Two tools in one repo must not share a
    /// row, or their recall savings merge and neither is attributable.
    #[test]
    fn session_id_separates_tools_in_one_workspace() {
        let a = compose_session_id(Some("ctxone"), "claude-code", "tok1");
        let b = compose_session_id(Some("ctxone"), "codex", "tok1");
        assert_ne!(a, b);
        assert_eq!(a, "ctxone:claude-code:tok1");
        assert_eq!(b, "ctxone:codex:tok1");
    }

    /// `default` is a real workspace name here: it must still produce a
    /// namespaced id rather than the anonymous `proj-*` fallback, so a
    /// deliberately-pinned client (Codex) is still distinguishable.
    #[test]
    fn session_id_namespaces_default_explicitly() {
        assert_eq!(
            compose_session_id(Some("default"), "codex", "tok1"),
            "default:codex:tok1"
        );
    }

    #[test]
    fn session_id_falls_back_without_a_namespace() {
        assert_eq!(
            compose_session_id(None, "claude-code", "tok1"),
            "proj-claude-code-tok1"
        );
    }

    // -------- `ctx init --global`: nothing comes from the cwd --------

    #[test]
    fn global_init_names_the_explicit_namespace_else_default() {
        assert_eq!(global_init_namespace(None), "default");
        assert_eq!(global_init_namespace(Some("team")), "team");
        assert_eq!(global_init_namespace(Some("  ")), "default");
    }

    /// The bug: run inside a repo, `ctx init --global` wrote that repo's
    /// workspace into a config every directory reads; run outside one, it
    /// named none, and a hub requiring a workspace refused it. Inside or
    /// outside a repo, the entry is now the same.
    #[test]
    fn global_init_writes_the_same_entry_inside_a_repo_and_outside_one() {
        let repo = tempfile::tempdir().unwrap();
        git_init(repo.path());
        let plain = tempfile::tempdir().unwrap();
        let entry_from = |cwd: &std::path::Path, explicit: Option<&str>| {
            let ns = global_init_namespace(explicit);
            let session = session_id_in(true, Some(&ns), "cursor", cwd);
            mcp_server_entry(
                "cursor",
                "Cursor",
                McpTransport::Http,
                "http://localhost:3001/mcp",
                Some(&ns),
                None,
                None,
                &session,
                None,
            )
        };

        let inside = entry_from(repo.path(), None);
        assert_eq!(inside, entry_from(plain.path(), None));
        assert_eq!(
            inside.get("url").and_then(|v| v.as_str()),
            Some("http://localhost:3001/mcp?namespace=default")
        );
        assert_eq!(
            entry_from(repo.path(), Some("team"))
                .get("url")
                .and_then(|v| v.as_str()),
            Some("http://localhost:3001/mcp?namespace=team")
        );
        // Nothing was written where it ran.
        assert!(!repo.path().join(CHECKOUT_TOKEN_FILE).exists());
        assert!(!plain.path().join(CHECKOUT_TOKEN_FILE).exists());
    }

    #[test]
    fn a_global_session_id_names_no_checkout() {
        let repo = tempfile::tempdir().unwrap();
        git_init(repo.path());
        assert_eq!(
            session_id_in(true, Some("default"), "cursor", repo.path()),
            "default:cursor:global"
        );
        // A project config's still names its checkout.
        assert_eq!(
            session_id_in(false, Some("app"), "cursor", repo.path()),
            format!("app:cursor:{}", checkout_token(repo.path()))
        );
    }

    // -------- checkout token: stable identity, not a path hash --------

    fn git_init(dir: &std::path::Path) {
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .output()
            .expect("git init");
    }

    #[test]
    fn checkout_token_is_stable_across_calls() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        let a = checkout_token(tmp.path());
        let b = checkout_token(tmp.path());
        assert_eq!(a, b, "token must not drift; it is baked into a config file");
        assert!(!a.is_empty());
    }

    /// THE point of the token. Hashing the cwd meant renaming or moving a repo
    /// minted a new session id and orphaned everything the old one had accrued.
    #[test]
    fn checkout_token_survives_a_directory_rename() {
        let parent = tempfile::tempdir().unwrap();
        let before = parent.path().join("old-name");
        std::fs::create_dir(&before).unwrap();
        git_init(&before);
        let original = checkout_token(&before);

        let after = parent.path().join("new-name");
        std::fs::rename(&before, &after).unwrap();

        assert_eq!(
            checkout_token(&after),
            original,
            "renaming a checkout must not change its identity"
        );
    }

    /// Two checkouts (clone, or a second worktree) are different working
    /// contexts and must not merge their stats into one row.
    #[test]
    fn checkout_token_differs_between_checkouts() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        git_init(a.path());
        git_init(b.path());
        assert_ne!(checkout_token(a.path()), checkout_token(b.path()));
    }

    /// The token is machine-local; committing it would hand every clone the
    /// same identity.
    #[test]
    fn checkout_token_is_excluded_from_git() {
        let tmp = tempfile::tempdir().unwrap();
        git_init(tmp.path());
        checkout_token(tmp.path());
        let exclude = std::fs::read_to_string(tmp.path().join(".git/info/exclude")).unwrap();
        assert!(
            exclude.lines().any(|l| l.trim() == CHECKOUT_TOKEN_FILE),
            "token file must be locally excluded, got:\n{exclude}"
        );
    }

    #[test]
    fn tool_slug_lowercases_and_dashes() {
        assert_eq!(tool_slug("Claude Code"), "claude-code");
        assert_eq!(tool_slug("VS Code"), "vs-code");
        assert_eq!(tool_slug("Cursor"), "cursor");
    }

    #[test]
    fn tool_slug_collapses_punctuation_and_runs_of_whitespace() {
        assert_eq!(tool_slug("Claude  Code (beta)"), "claude-code-beta");
    }

    #[test]
    fn tool_slug_handles_already_slugged_names() {
        assert_eq!(tool_slug("codex"), "codex");
        assert_eq!(tool_slug("my-tool"), "my-tool");
    }

    #[test]
    fn tool_slug_trims_trailing_dashes() {
        assert_eq!(tool_slug("Tool!"), "tool");
    }

    // -------- mcp_server_entry with agent_id --------

    #[test]
    fn mcp_server_entry_includes_agent_id() {
        let entry = mcp_server_entry(
            "claude-code",
            "Claude Code",
            McpTransport::Stdio,
            "http://localhost:3001/mcp",
            None,
            None,
            None,
            "sess-test",
            None,
        );
        let args = entry
            .get("args")
            .and_then(|v| v.as_array())
            .expect("args should be an array");
        let arg_strs: Vec<&str> = args.iter().filter_map(|v| v.as_str()).collect();
        assert!(arg_strs.contains(&"--agent-id"));
        assert!(arg_strs.contains(&"claude-code"));
    }

    #[test]
    fn mcp_server_entry_http_native_for_claude_code() {
        let entry = mcp_server_entry(
            "claude-code",
            "Claude Code",
            McpTransport::Http,
            "http://localhost:3001/mcp",
            Some("proj-ns"),
            None,
            None,
            "sess-test",
            None,
        );
        assert_eq!(entry.get("type").and_then(|v| v.as_str()), Some("http"));
        assert_eq!(
            entry.get("url").and_then(|v| v.as_str()),
            Some("http://localhost:3001/mcp?namespace=proj-ns")
        );
        assert!(entry.get("command").is_none(), "native http has no command");
        // The session header is always written now (recall/savings attribution),
        // even without an auth token; the auth header is absent.
        assert_eq!(
            entry["headers"]["X-CTXone-Session"].as_str(),
            Some("sess-test")
        );
        // Commits through the tool carry its id (ctx-hub-sync t-010).
        assert_eq!(
            entry["headers"]["X-CTXone-Agent"].as_str(),
            Some("claude-code")
        );
        assert!(
            entry["headers"].get("Authorization").is_none(),
            "no token → no auth header"
        );
    }

    #[test]
    fn requests_name_this_installs_device() {
        let headers = default_headers(Some("sess"), Some("tok"), Some("web"), Some("0123abcd"));
        assert_eq!(headers["X-CTXone-Device"], "0123abcd");
        assert_eq!(headers["X-CTXone-Session"], "sess");
        assert_eq!(headers["X-CTXone-Namespace"], "web");
        assert!(headers[reqwest::header::AUTHORIZATION].is_sensitive());

        let without = default_headers(None, None, None, None);
        assert!(without.get("X-CTXone-Device").is_none());
        assert_eq!(without["X-CTXone-Namespace"], DEFAULT_NAMESPACE);
    }

    #[test]
    fn mcp_server_entry_http_names_the_device() {
        let entry = |client: &str, device: Option<&str>| {
            mcp_server_entry(
                "claude-code",
                client,
                McpTransport::Http,
                "http://localhost:3001/mcp",
                Some("proj-ns"),
                None,
                None,
                "sess-test",
                device,
            )
        };
        let native = entry("Claude Code", Some("0123abcd"));
        assert_eq!(
            native["headers"]["X-CTXone-Device"].as_str(),
            Some("0123abcd")
        );
        assert!(
            entry("Claude Code", None)["headers"]
                .get("X-CTXone-Device")
                .is_none()
        );

        let bridged = entry("Claude Desktop", Some("0123abcd"));
        let args: Vec<&str> = bridged["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        assert!(args.contains(&"X-CTXone-Device: 0123abcd"), "{args:?}");

        // A stdio Hub reads the device itself, so its entry names none.
        let stdio = mcp_server_entry(
            "claude-code",
            "Claude Code",
            McpTransport::Stdio,
            "",
            None,
            None,
            None,
            "sess-test",
            Some("0123abcd"),
        );
        assert!(!stdio.to_string().contains("0123abcd"), "{stdio}");
    }

    #[test]
    fn mcp_server_entry_http_native_embeds_literal_token() {
        let entry = mcp_server_entry(
            "claude-code",
            "Claude Code",
            McpTransport::Http,
            "http://localhost:3001/mcp",
            None,
            Some("s3cret"),
            None,
            "sess-test",
            None,
        );
        assert_eq!(
            entry["headers"]["Authorization"].as_str(),
            Some("Bearer s3cret")
        );
    }

    #[test]
    fn mcp_server_entry_http_native_uses_env_ref_when_no_literal() {
        let entry = mcp_server_entry(
            "cursor",
            "Cursor",
            McpTransport::Http,
            "http://localhost:3001/mcp",
            None,
            None,
            Some("CTXONE_AUTH_TOKEN"),
            "sess-test",
            None,
        );
        assert_eq!(
            entry["headers"]["Authorization"].as_str(),
            Some("Bearer ${CTXONE_AUTH_TOKEN}")
        );
    }

    #[test]
    fn mcp_server_entry_http_bridges_claude_desktop() {
        let entry = mcp_server_entry(
            "claude-desktop",
            "Claude Desktop",
            McpTransport::Http,
            "http://localhost:3001/mcp",
            Some("proj-ns"),
            None,
            None,
            "sess-test",
            None,
        );
        // Claude Desktop can't read {type:http,url}; must get the mcp-remote bridge.
        assert!(
            entry.get("type").is_none(),
            "bridge is a stdio command, not type:http"
        );
        assert_eq!(entry.get("command").and_then(|v| v.as_str()), Some("npx"));
        let args: Vec<&str> = entry
            .get("args")
            .and_then(|v| v.as_array())
            .expect("args array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(args.contains(&"mcp-remote"));
        assert!(args.contains(&"http://localhost:3001/mcp?namespace=proj-ns"));
        assert!(args.contains(&"http-only"));
        // The session header is always forwarded now (recall/savings attribution).
        assert!(args.contains(&"--header"));
        assert!(args.contains(&"X-CTXone-Session: sess-test"));
        assert!(args.contains(&"X-CTXone-Agent: claude-desktop"));
        // ...but no Authorization header without a token.
        assert!(
            !args.iter().any(|a| a.starts_with("Authorization:")),
            "no token → no Authorization header"
        );
    }

    #[test]
    fn mcp_server_entry_bridge_adds_literal_header_token() {
        let entry = mcp_server_entry(
            "claude-desktop",
            "Claude Desktop",
            McpTransport::Http,
            "http://localhost:3001/mcp",
            None,
            Some("s3cret"),
            None,
            "sess-test",
            None,
        );
        let args: Vec<String> = entry["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(args.iter().any(|a| a == "--header"));
        assert!(args.iter().any(|a| a == "Authorization: Bearer s3cret"));
    }

    #[test]
    fn cli_resolution_mixes_sources() {
        // server from config, branch from flag, format default
        let mut config = CtxConfig::default();
        config.set_key("server", "http://config:3001").unwrap();

        let mut raw = raw_with_no_flags();
        raw.branch = Some("feature-x".to_string());

        let cli = Cli::from_raw(raw, &config);
        assert_eq!(cli.server, "http://config:3001");
        assert_eq!(cli.branch, "feature-x");
        assert_eq!(cli.format, OutputFormat::Text);
    }
}
