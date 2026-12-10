//! `ctxone-hub tenant export` and `import`: everything a tenant keeps on a
//! multi-tenant Hub, in one file, and back.
//!
//! A tenant has two AgentStateGraph stores in the Hub's database: its data,
//! AgentStateGraph tenant `<name>`, and its ASD judgment, `<name>.asd`
//! ([`crate::asd_sync`]). An export carries each as a bundle from
//! [`Repository::export_store`]: every ref in every namespace, the commits
//! they reach, the objects those need, and the control ref, which holds the
//! taints, reminders and epochs. Beside them go the tenant's rows of the Hub's
//! own tables that a copy needs ([`HubRows`]).
//!
//! An import loads an export into a tenant whose stores are empty, or into a
//! new single-tenant SQLite store (`ctxone-hub --path`). It reads the whole
//! file through first, checking every record, so a damaged file changes
//! nothing; then it loads each store with [`Repository::import_store`], which
//! moves no ref until everything the refs need is in.
//!
//! # File format, version 1
//!
//! ```text
//! ctxone-tenant-export 1
//! section manifest <length>   JSON: the tenant, when, and the ctxone-hub version
//! section data <length>       an AgentStateGraph bundle of the data store
//! section asd <length>        an AgentStateGraph bundle of the ASD judgment store
//! section hub <length>        JSON: the tenant's rows of the Hub's tables
//! end
//! ```
//!
//! Each line ends with `\n`. A section's `<length>` is its size in bytes, in
//! decimal, and its bytes follow its line directly. The sections come in this
//! order, all four, and nothing follows `end`. A store no Hub ever opened is
//! an empty bundle.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Take, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agentstategraph::Repository;
use agentstategraph::sync::{
    BundleLimits, BundleReader, ExportReport, ImportReport, Record, TransferError,
};
use agentstategraph_core::ObjectId;
use agentstategraph_storage::{MemoryStorage, PostgresStorage, SqliteStorage, Storage, TenantPool};
use serde::{Deserialize, Serialize};

use crate::hub_store::{PgStore, pg_error};
use crate::tenant::Tenant;

/// An export's first line, without its `\n`.
const MAGIC: &str = "ctxone-tenant-export 1";
/// What every version's first line starts with.
const MAGIC_PREFIX: &str = "ctxone-tenant-export ";
const MANIFEST: &str = "manifest";
const DATA: &str = "data";
const ASD: &str = "asd";
const HUB: &str = "hub";
const END: &str = "end";
/// The longest line a reader accepts: `section manifest ` and 20 digits fit.
const MAX_LINE: usize = 64;

/// What an export says about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The tenant it was exported from.
    pub tenant: String,
    /// When, in UTC.
    pub exported_at: String,
    /// The ctxone-hub version that wrote it.
    pub ctxone_hub: String,
}

impl Manifest {
    /// A manifest for exporting `tenant` now.
    pub fn now(tenant: &Tenant) -> Self {
        Self {
            tenant: tenant.as_str().to_owned(),
            exported_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ctxone_hub: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

/// A tenant's rows of the Hub's own tables that an export carries.
///
/// - `ctxone_projects` and `ctxone_project_paths`, the project registry. The
///   personal namespace keeps a copy of each project's namespace, remote and
///   name ([`crate::project::sync_personal_registry`]), but not its local
///   paths or when it was registered.
/// - `ctxone_sessions`, the session statistics Lens shows: tokens sent and
///   saved, and LLM usage. Nothing else keeps them.
///
/// Not `ctxone_mcp_sessions`: how each open MCP session began, so that
/// another Hub process can continue it ([`crate::mcp_sessions`]). It's
/// transport state that means nothing once the tenant is elsewhere, and a
/// client whose session is unknown starts a new one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubRows {
    /// By id.
    #[serde(default)]
    pub projects: Vec<ProjectRow>,
    /// By session id.
    #[serde(default)]
    pub sessions: Vec<SessionRow>,
}

/// A row of `ctxone_projects`, with its `ctxone_project_paths`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRow {
    pub id: String,
    pub remote_url: Option<String>,
    pub namespace_id: String,
    pub display_name: Option<String>,
    pub created_at: String,
    /// Sorted.
    #[serde(default)]
    pub local_paths: Vec<String>,
}

/// A row of `ctxone_sessions`. `extra_tokens` and `by_model` are JSON, kept
/// as the Hub wrote them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub session_id: String,
    pub tokens_sent: i64,
    pub tokens_saved: i64,
    pub llm_input_tokens: i64,
    pub llm_output_tokens: i64,
    pub llm_cache_read_tokens: i64,
    pub llm_cache_create_tokens: i64,
    pub llm_call_count: i64,
    pub last_model: Option<String>,
    pub last_provider: Option<String>,
    pub extra_tokens: Option<String>,
    pub by_model: Option<String>,
    pub updated_at: String,
}

/// What exporting or importing one store counted: never any of its content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreCounts {
    pub refs: usize,
    pub commits: usize,
    pub objects: usize,
    /// Commits without their parents, which the store no longer had.
    pub shallow: usize,
    /// Commits without their trees, which a retention sweep took.
    pub pruned: usize,
}

impl From<&ExportReport> for StoreCounts {
    fn from(r: &ExportReport) -> Self {
        Self {
            refs: r.refs,
            commits: r.commits,
            objects: r.objects,
            shallow: r.shallow,
            pruned: r.pruned,
        }
    }
}

impl From<&ImportReport> for StoreCounts {
    fn from(r: &ImportReport) -> Self {
        Self {
            refs: r.refs,
            commits: r.commits,
            objects: r.objects,
            shallow: r.shallow,
            pruned: r.pruned,
        }
    }
}

impl std::fmt::Display for StoreCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}, {}, {}",
            counted(self.refs, "ref"),
            counted(self.commits, "commit"),
            counted(self.objects, "object")
        )?;
        if self.shallow > 0 {
            write!(f, ", {} without their parents", self.shallow)?;
        }
        if self.pruned > 0 {
            write!(f, ", {} without their trees", self.pruned)?;
        }
        Ok(())
    }
}

fn counted(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// What [`export_postgres`] or [`write_export`] wrote.
#[derive(Debug, Clone, Default)]
pub struct Exported {
    pub data: StoreCounts,
    pub asd: StoreCounts,
    pub projects: usize,
    pub sessions: usize,
    /// The file's size.
    pub bytes: u64,
}

impl Exported {
    /// What was written, a line for each part, for the person exporting.
    pub fn summary(&self) -> String {
        summary(
            &self.data.to_string(),
            &self.asd.to_string(),
            self.projects,
            self.sessions,
        )
    }
}

/// What an import loaded.
#[derive(Debug, Clone, Default)]
pub struct Imported {
    pub data: StoreCounts,
    /// `None` when the export's ASD store was empty, so none was made.
    pub asd: Option<StoreCounts>,
    pub projects: usize,
    pub sessions: usize,
}

impl Imported {
    /// What was loaded, a line for each part, for the person importing.
    pub fn summary(&self) -> String {
        let asd = self
            .asd
            .map_or_else(|| "none in the export".to_owned(), |a| a.to_string());
        summary(&self.data.to_string(), &asd, self.projects, self.sessions)
    }
}

fn summary(data: &str, asd: &str, projects: usize, sessions: usize) -> String {
    format!(
        "  data store: {data}\n  ASD store: {asd}\n  Hub tables: {}, {}",
        counted(projects, "project"),
        counted(sessions, "session")
    )
}

// ── Writing ─────────────────────────────────────────────────────────────────

/// Export `tenant` from the database `root` is on to a new file at `out`:
/// its data store, its ASD judgment store and its rows of the Hub's tables.
/// `root` may be any tenant's storage: each store is read on a connection
/// that works for it, so with row-level security on, a role that doesn't
/// skip it (such as the Hub's own) sees that store's rows and only those. A
/// store no Hub has opened is exported empty, without creating it.
pub fn export_postgres(
    root: &PostgresStorage,
    tenant: &Tenant,
    out: &Path,
) -> Result<Exported, String> {
    refuse_existing(out)?;
    let data = open_if_present(root, tenant.as_str())?;
    let asd = open_if_present(root, &crate::asd_sync::tenant_id(tenant.as_str()))?;
    let hub = read_pg_rows(&root.tenant_pool(), tenant)?;
    write_export(out, &Manifest::now(tenant), &data, &asd, &hub)
}

/// Write an export of `data`, `asd` and `hub` to a new file at `out`, which
/// only its owner can read. Never replaces a file: it writes a temporary file
/// beside `out`, syncs it, and then gives it `out`'s name only if nothing has
/// that name.
pub fn write_export(
    out: &Path,
    manifest: &Manifest,
    data: &Repository,
    asd: &Repository,
    hub: &HubRows,
) -> Result<Exported, String> {
    let (mut exported, bytes) = write_new_file(out, |file| {
        let mut w = Writer::new(file)?;
        w.section(MANIFEST, |out| write_json(out, manifest))?;
        let data = w.section(DATA, |out| write_bundle(out, data))?;
        let asd = w.section(ASD, |out| write_bundle(out, asd))?;
        w.section(HUB, |out| write_json(out, hub))?;
        w.finish()?;
        Ok(Exported {
            data,
            asd,
            projects: hub.projects.len(),
            sessions: hub.sessions.len(),
            bytes: 0,
        })
    })?;
    exported.bytes = bytes;
    Ok(exported)
}

fn write_json<W: Write, T: Serialize>(out: &mut W, value: &T) -> Result<(), String> {
    serde_json::to_writer_pretty(&mut *out, value).map_err(|e| e.to_string())?;
    out.write_all(b"\n").map_err(|e| e.to_string())
}

fn write_bundle<W: Write>(out: &mut W, repo: &Repository) -> Result<StoreCounts, String> {
    repo.export_store(out)
        .map(|(_, report)| StoreCounts::from(&report))
        .map_err(|e| e.to_string())
}

/// Writes an export's lines and sections.
struct Writer<W: Write + Seek> {
    out: W,
}

impl<W: Write + Seek> Writer<W> {
    fn new(mut out: W) -> Result<Self, String> {
        writeln!(out, "{MAGIC}").map_err(write_error)?;
        Ok(Self { out })
    }

    /// Write section `name`: its line, then what `body` writes, and then go
    /// back and put the body's length in the line.
    fn section<T>(
        &mut self,
        name: &str,
        body: impl FnOnce(&mut W) -> Result<T, String>,
    ) -> Result<T, String> {
        write!(self.out, "section {name} ").map_err(write_error)?;
        let length_at = self.out.stream_position().map_err(write_error)?;
        writeln!(self.out, "{:020}", 0).map_err(write_error)?;
        let start = self.out.stream_position().map_err(write_error)?;
        let value = body(&mut self.out).map_err(|e| format!("the {name} section: {e}"))?;
        let end = self.out.stream_position().map_err(write_error)?;
        self.out
            .seek(SeekFrom::Start(length_at))
            .map_err(write_error)?;
        write!(self.out, "{:020}", end - start).map_err(write_error)?;
        self.out.seek(SeekFrom::Start(end)).map_err(write_error)?;
        Ok(value)
    }

    fn finish(mut self) -> Result<W, String> {
        writeln!(self.out, "{END}").map_err(write_error)?;
        Ok(self.out)
    }
}

fn write_error(e: std::io::Error) -> String {
    format!("write the export: {e}")
}

/// Refuse `out` if anything has that name.
pub(crate) fn refuse_existing(out: &Path) -> Result<(), String> {
    match out.symlink_metadata() {
        Ok(_) => Err(format!(
            "{} exists; export never replaces a file, so pick another --out",
            out.display()
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("can't check {}: {e}", out.display())),
    }
}

/// Write a new file at `out` with `write`, readable by its owner only, and
/// return what `write` returned and the file's size. The file appears whole
/// or not at all, and never in place of another.
fn write_new_file<T>(
    out: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> Result<T, String>,
) -> Result<(T, u64), String> {
    refuse_existing(out)?;
    let name = out
        .file_name()
        .ok_or_else(|| format!("{} doesn't name a file", out.display()))?
        .to_string_lossy()
        .into_owned();
    let dir = match out.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp = dir.join(format!(".{name}.{}-{nanos}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(&tmp)
        .map_err(|e| format!("can't create {}: {e}", tmp.display()))?;
    let written = (|| {
        // Whatever the umask left.
        #[cfg(unix)]
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(|e| format!("can't make {} private: {e}", tmp.display()))?;
        let mut buffered = BufWriter::new(file);
        let value = write(&mut buffered)?;
        let file = buffered
            .into_inner()
            .map_err(|e| write_error(e.into_error()))?;
        file.sync_all().map_err(write_error)?;
        let bytes = file.metadata().map_err(write_error)?.len();
        drop(file);
        publish(&tmp, out)?;
        // So the new name survives a crash too.
        #[cfg(unix)]
        if let Ok(dir) = File::open(&dir) {
            let _ = dir.sync_all();
        }
        Ok((value, bytes))
    })();
    // Gone already after a rename; after a link, the temporary name goes and
    // `out` stays.
    let _ = std::fs::remove_file(&tmp);
    written
}

/// Give the file at `tmp` the name `out`, unless something has that name: a
/// hard link, which fails rather than replace, where a rename would replace.
fn publish(tmp: &Path, out: &Path) -> Result<(), String> {
    match std::fs::hard_link(tmp, out) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => refuse_existing(out),
        // A filesystem without hard links: rename, after checking again.
        Err(_) => {
            refuse_existing(out)?;
            std::fs::rename(tmp, out).map_err(|e| format!("can't write {}: {e}", out.display()))
        }
    }
}

// ── Reading ─────────────────────────────────────────────────────────────────

/// Where a section's bytes are in the file.
#[derive(Debug, Clone, Copy)]
struct Span {
    start: u64,
    len: u64,
}

/// An export read through and checked by [`check`]: every record of both
/// bundles verified, and both JSON sections parsed.
#[derive(Debug, Clone)]
pub struct Checked {
    pub manifest: Manifest,
    pub hub: HubRows,
    /// Refs the data bundle carries.
    pub data_refs: usize,
    /// Refs the ASD bundle carries.
    pub asd_refs: usize,
    data: Span,
    asd: Span,
}

/// Read the export at `input` through, checking that it's whole: every
/// commit and object in its bundles hashes to its id, and nothing is missing
/// or left over. Changes nothing.
pub fn check(input: &Path) -> Result<Checked, String> {
    let shown = input.display();
    let file = File::open(input).map_err(|e| format!("can't read {shown}: {e}"))?;
    let mut reader = Reader {
        input: BufReader::new(file),
        at: 0,
    };
    let fail = |e: String| format!("{shown}: {e}");
    match reader.line().ok().flatten().as_deref() {
        Some(MAGIC) => {}
        Some(line) if line.starts_with(MAGIC_PREFIX) => {
            return Err(format!(
                "{shown} is a CTXone tenant export of a version this ctxone-hub can't read \
                 (`{line}`); use a newer ctxone-hub"
            ));
        }
        _ => return Err(format!("{shown} isn't a CTXone tenant export")),
    }
    let (_, manifest) = reader.section(MANIFEST, read_json).map_err(fail)?;
    let (data, data_refs) = reader.section(DATA, count_refs).map_err(fail)?;
    let (asd, asd_refs) = reader.section(ASD, count_refs).map_err(fail)?;
    let (_, hub) = reader.section(HUB, read_json).map_err(fail)?;
    match reader.line().map_err(fail)?.as_deref() {
        Some(END) => {}
        Some(_) => return Err(fail(format!("expected `{END}` after the {HUB} section"))),
        None => return Err(fail("it ends early".into())),
    }
    let mut extra = [0u8; 1];
    if reader
        .input
        .read(&mut extra)
        .map_err(|e| fail(e.to_string()))?
        != 0
    {
        return Err(fail(format!("something follows `{END}`")));
    }
    Ok(Checked {
        manifest,
        hub,
        data_refs,
        asd_refs,
        data,
        asd,
    })
}

struct Reader {
    input: BufReader<File>,
    /// Where `input` is in the file.
    at: u64,
}

impl Reader {
    /// The next line, without its `\n`: `None` at the end of the file.
    fn line(&mut self) -> Result<Option<String>, String> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = self.input.read(&mut byte).map_err(|e| e.to_string())?;
            if n == 0 {
                return if line.is_empty() {
                    Ok(None)
                } else {
                    Err("it ends early".into())
                };
            }
            self.at += 1;
            if byte[0] == b'\n' {
                break;
            }
            if line.len() == MAX_LINE {
                return Err("a line is too long; this isn't a CTXone tenant export".into());
            }
            line.push(byte[0]);
        }
        String::from_utf8(line)
            .map(Some)
            .map_err(|_| "a line isn't text; this isn't a CTXone tenant export".into())
    }

    /// Read section `name` with `read`, which must read all of it.
    fn section<T>(
        &mut self,
        name: &str,
        read: impl FnOnce(&mut dyn Read) -> Result<T, String>,
    ) -> Result<(Span, T), String> {
        let line = self.line()?.ok_or("it ends early")?;
        let len = line
            .strip_prefix("section ")
            .and_then(|rest| rest.strip_prefix(name))
            .and_then(|rest| rest.strip_prefix(' '))
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
            .ok_or_else(|| format!("expected the {name} section"))?;
        let span = Span {
            start: self.at,
            len,
        };
        let mut body: Take<&mut BufReader<File>> = (&mut self.input).take(len);
        let value = read(&mut body).map_err(|e| format!("its {name} section: {e}"))?;
        if body.limit() != 0 {
            return Err(format!(
                "its {name} section has {} bytes after its end",
                body.limit()
            ));
        }
        self.at += len;
        Ok((span, value))
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(input: &mut dyn Read) -> Result<T, String> {
    serde_json::from_reader(input).map_err(|e| e.to_string())
}

/// Read a bundle through, verifying every record, and count its refs.
fn count_refs(input: &mut dyn Read) -> Result<usize, String> {
    let mut reader =
        BundleReader::new(input, BundleLimits::unlimited()).map_err(|e| e.to_string())?;
    let mut refs = 0;
    while let Some(record) = reader.next_record().map_err(|e| e.to_string())? {
        if matches!(record, Record::Ref(_)) {
            refs += 1;
        }
    }
    Ok(refs)
}

/// Load the bundle at `span` of the export at `input` into `repo`.
fn import_bundle(input: &Path, span: Span, repo: &Repository) -> Result<StoreCounts, String> {
    let mut file = File::open(input).map_err(|e| format!("can't read {}: {e}", input.display()))?;
    file.seek(SeekFrom::Start(span.start))
        .map_err(|e| format!("can't read {}: {e}", input.display()))?;
    let body = BufReader::new(file).take(span.len);
    repo.import_store(body, BundleLimits::unlimited())
        .map(|report| StoreCounts::from(&report))
        .map_err(|e| match e {
            TransferError::RefConflict(refs) => format!(
                "{} of its refs already point elsewhere in this store",
                refs.len()
            ),
            e => e.to_string(),
        })
}

// ── Stores ──────────────────────────────────────────────────────────────────

/// Every ref of `storage`, in every namespace, as `<namespace>/<name>`, with
/// its target.
pub fn store_refs(storage: &dyn Storage) -> Result<BTreeMap<String, ObjectId>, String> {
    let mut refs = BTreeMap::new();
    for ns in storage.list_namespaces().map_err(|e| e.to_string())? {
        for (name, target) in storage.list_refs(&ns, "").map_err(|e| e.to_string())? {
            refs.insert(format!("{ns}/{name}"), target);
        }
    }
    Ok(refs)
}

/// A store with nothing in it, to export for a store no Hub has opened.
fn empty_store() -> Repository {
    Repository::new(Box::new(MemoryStorage::new()))
}

/// Whether AgentStateGraph tenant `id` has a store on `root`'s database: a
/// Hub that opens a store gives it its `default` namespace.
fn store_present(root: &PostgresStorage, id: &str) -> Result<bool, String> {
    let pool = root.tenant_pool().for_tenant(id);
    let id = id.to_owned();
    PostgresStorage::run(async move {
        let client = pool.get().await.map_err(|e| e.to_string())?;
        client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM namespaces WHERE tenant_id = $1)",
                &[&id],
            )
            .await
            .map(|row| row.get(0))
            .map_err(|e| pg_error(&e))
    })
}

/// AgentStateGraph tenant `id`'s store, or an empty one if it has none.
fn open_if_present(root: &PostgresStorage, id: &str) -> Result<Repository, String> {
    if !store_present(root, id)? {
        return Ok(empty_store());
    }
    let storage = root
        .for_tenant(id)
        .map_err(|e| format!("open store {id}: {e}"))?;
    Ok(Repository::new(Box::new(storage)))
}

// ── The Hub's tables on Postgres ────────────────────────────────────────────

/// `tenant`'s rows of the Hub's tables, read in one snapshot. `pool` may be
/// any tenant's.
pub fn read_pg_rows(pool: &TenantPool, tenant: &Tenant) -> Result<HubRows, String> {
    let pool = pool.for_tenant(tenant.as_str());
    let tenant = tenant.as_str().to_owned();
    PostgresStorage::run(async move {
        let mut client = pool.get().await.map_err(|e| e.to_string())?;
        let tx = client.transaction().await.map_err(|e| pg_error(&e))?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await
            .map_err(|e| pg_error(&e))?;
        let projects = tx
            .query(
                "SELECT id, remote_url, namespace_id, display_name, created_at
                 FROM ctxone_projects WHERE tenant_id = $1 ORDER BY id",
                &[&tenant],
            )
            .await
            .map_err(|e| format!("read ctxone_projects: {}", pg_error(&e)))?;
        let paths = tx
            .query(
                "SELECT project_id, local_path FROM ctxone_project_paths
                 WHERE tenant_id = $1 ORDER BY project_id, local_path",
                &[&tenant],
            )
            .await
            .map_err(|e| format!("read ctxone_project_paths: {}", pg_error(&e)))?;
        let sessions = tx
            .query(
                "SELECT session_id, tokens_sent, tokens_saved, llm_input_tokens,
                        llm_output_tokens, llm_cache_read_tokens, llm_cache_create_tokens,
                        llm_call_count, last_model, last_provider, extra_tokens, by_model,
                        updated_at
                 FROM ctxone_sessions WHERE tenant_id = $1 ORDER BY session_id",
                &[&tenant],
            )
            .await
            .map_err(|e| format!("read ctxone_sessions: {}", pg_error(&e)))?;
        tx.commit().await.map_err(|e| pg_error(&e))?;
        let projects = projects
            .iter()
            .map(|row| {
                let id: String = row.get(0);
                let local_paths = paths
                    .iter()
                    .filter(|p| p.get::<_, String>(0) == id)
                    .map(|p| p.get(1))
                    .collect();
                ProjectRow {
                    remote_url: row.get(1),
                    namespace_id: row.get(2),
                    display_name: row.get(3),
                    created_at: row.get(4),
                    local_paths,
                    id,
                }
            })
            .collect();
        let sessions = sessions
            .iter()
            .map(|row| SessionRow {
                session_id: row.get(0),
                tokens_sent: row.get(1),
                tokens_saved: row.get(2),
                llm_input_tokens: row.get(3),
                llm_output_tokens: row.get(4),
                llm_cache_read_tokens: row.get(5),
                llm_cache_create_tokens: row.get(6),
                llm_call_count: row.get(7),
                last_model: row.get(8),
                last_provider: row.get(9),
                extra_tokens: row.get(10),
                by_model: row.get(11),
                updated_at: row.get(12),
            })
            .collect();
        Ok(HubRows { projects, sessions })
    })
}

/// How many rows `tenant` has in the Hub's tables that an import writes.
fn pg_rows_held(pool: &TenantPool, tenant: &Tenant) -> Result<i64, String> {
    let pool = pool.for_tenant(tenant.as_str());
    let tenant = tenant.as_str().to_owned();
    PostgresStorage::run(async move {
        let client = pool.get().await.map_err(|e| e.to_string())?;
        client
            .query_one(
                "SELECT (SELECT count(*) FROM ctxone_projects WHERE tenant_id = $1)
                      + (SELECT count(*) FROM ctxone_project_paths WHERE tenant_id = $1)
                      + (SELECT count(*) FROM ctxone_sessions WHERE tenant_id = $1)",
                &[&tenant],
            )
            .await
            .map(|row| row.get(0))
            .map_err(|e| pg_error(&e))
    })
}

/// Write `rows` as `tenant`'s, in one transaction.
fn insert_pg_rows(pool: &TenantPool, tenant: &Tenant, rows: &HubRows) -> Result<(), String> {
    let pool = pool.for_tenant(tenant.as_str());
    let tenant = tenant.as_str().to_owned();
    let rows = rows.clone();
    PostgresStorage::run(async move {
        let mut client = pool.get().await.map_err(|e| e.to_string())?;
        let tx = client.transaction().await.map_err(|e| pg_error(&e))?;
        for p in &rows.projects {
            tx.execute(
                "INSERT INTO ctxone_projects
                    (tenant_id, id, remote_url, namespace_id, display_name, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                &[
                    &tenant,
                    &p.id,
                    &p.remote_url,
                    &p.namespace_id,
                    &p.display_name,
                    &p.created_at,
                ],
            )
            .await
            .map_err(|e| format!("write ctxone_projects: {}", pg_error(&e)))?;
            for path in &p.local_paths {
                tx.execute(
                    "INSERT INTO ctxone_project_paths (tenant_id, project_id, local_path)
                     VALUES ($1, $2, $3)",
                    &[&tenant, &p.id, path],
                )
                .await
                .map_err(|e| format!("write ctxone_project_paths: {}", pg_error(&e)))?;
            }
        }
        for s in &rows.sessions {
            tx.execute(
                "INSERT INTO ctxone_sessions
                    (tenant_id, session_id, tokens_sent, tokens_saved, llm_input_tokens,
                     llm_output_tokens, llm_cache_read_tokens, llm_cache_create_tokens,
                     llm_call_count, last_model, last_provider, extra_tokens, by_model,
                     updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
                &[
                    &tenant,
                    &s.session_id,
                    &s.tokens_sent,
                    &s.tokens_saved,
                    &s.llm_input_tokens,
                    &s.llm_output_tokens,
                    &s.llm_cache_read_tokens,
                    &s.llm_cache_create_tokens,
                    &s.llm_call_count,
                    &s.last_model,
                    &s.last_provider,
                    &s.extra_tokens,
                    &s.by_model,
                    &s.updated_at,
                ],
            )
            .await
            .map_err(|e| format!("write ctxone_sessions: {}", pg_error(&e)))?;
        }
        tx.commit().await.map_err(|e| pg_error(&e))
    })
}

// ── Importing ───────────────────────────────────────────────────────────────

/// Load the export at `input`, already [`check`]ed, into `tenant` on the
/// database `root` is on. Refuses, loading nothing, unless both of the
/// tenant's stores and its rows of the Hub's tables are empty, as a tenant
/// no Hub has opened is. Holds the tenant's open lock meanwhile, so a Hub
/// that gets a request for it waits rather than set it up halfway through.
/// `root` may be any tenant's storage, as for [`export_postgres`].
pub fn import_postgres(
    root: &PostgresStorage,
    tenant: &Tenant,
    input: &Path,
    checked: &Checked,
) -> Result<Imported, String> {
    // The Hub's tables, set up as a Hub starting on the database would.
    PgStore::new(root)?;
    let pool = root.tenant_pool();
    let _lock = crate::tenant_cache::hold_open_lock(&pool, tenant)
        .map_err(|e| format!("lock the tenant: {e}"))?;

    let asd_id = crate::asd_sync::tenant_id(tenant.as_str());
    let data_storage = root
        .for_tenant(tenant.as_str())
        .map_err(|e| format!("open the data store: {e}"))?;
    let asd_storage = if store_present(root, &asd_id)? {
        Some(
            root.for_tenant(&asd_id)
                .map_err(|e| format!("open the ASD store: {e}"))?,
        )
    } else {
        None
    };
    // Counts only: what's there is the tenant's data.
    let mut found = Vec::new();
    let data_refs = store_refs(&data_storage)?.len();
    if data_refs > 0 {
        found.push(format!("its data store has {}", counted(data_refs, "ref")));
    }
    if let Some(storage) = &asd_storage {
        let asd_refs = store_refs(storage)?.len();
        if asd_refs > 0 {
            found.push(format!("its ASD store has {}", counted(asd_refs, "ref")));
        }
    }
    let rows = pg_rows_held(&pool, tenant)?;
    if rows > 0 {
        found.push(format!("the Hub's tables have {rows} of its rows"));
    }
    if !found.is_empty() {
        return Err(format!(
            "tenant {tenant} isn't empty: {}. Import loads only into a tenant whose stores are \
             empty, such as one just added that no Hub has opened yet. Nothing was imported",
            found.join(", ")
        ));
    }

    let data = Repository::new(Box::new(data_storage));
    let data_report = import_bundle(input, checked.data, &data)
        .map_err(|e| format!("load the data store: {e}. Nothing was imported"))?;
    let partly = |what: &str, e: String| {
        format!(
            "load {what}: {e}. Tenant {tenant} is partly loaded: disable and purge it, add it \
             again, and import again"
        )
    };
    let asd_report = if checked.asd_refs > 0 {
        let storage = match asd_storage {
            Some(s) => s,
            None => root
                .for_tenant(&asd_id)
                .map_err(|e| partly("the ASD store", e.to_string()))?,
        };
        let asd = Repository::new(Box::new(storage));
        Some(import_bundle(input, checked.asd, &asd).map_err(|e| partly("the ASD store", e))?)
    } else {
        None
    };
    insert_pg_rows(&pool, tenant, &checked.hub).map_err(|e| partly("the Hub's tables", e))?;
    Ok(Imported {
        data: data_report,
        asd: asd_report,
        projects: checked.hub.projects.len(),
        sessions: checked.hub.sessions.len(),
    })
}

/// The files SQLite may keep for a database at `db`.
fn sqlite_files(db: &Path) -> Vec<PathBuf> {
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            let mut name = db.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        })
        .collect()
}

/// Load the export at `input`, already [`check`]ed, into a new single-tenant
/// SQLite store at `db`, which `ctxone-hub --path <db>` serves: its data and
/// the Hub's tables in `db`, and its ASD judgment store beside it
/// ([`crate::asd_sync::sqlite_path`]) if the export has one. Refuses, writing
/// nothing, if either file exists; removes what it made if it fails.
pub fn import_sqlite(input: &Path, checked: &Checked, db: &Path) -> Result<Imported, String> {
    let asd_path = crate::asd_sync::sqlite_path(db);
    let ours: Vec<PathBuf> = sqlite_files(db)
        .into_iter()
        .chain(sqlite_files(&asd_path))
        .collect();
    for path in &ours {
        if path.symlink_metadata().is_ok() {
            return Err(format!(
                "{} exists; import makes a new SQLite store, so pass a --path where there's \
                 nothing",
                path.display()
            ));
        }
    }
    let loaded = (|| {
        let open = |path: &Path| {
            SqliteStorage::open(path)
                .map(|s| Repository::new(Box::new(s)))
                .map_err(|e| format!("create {}: {e}", path.display()))
        };
        let data = import_bundle(input, checked.data, &open(db)?)
            .map_err(|e| format!("load the data store: {e}"))?;
        let asd = if checked.asd_refs > 0 {
            Some(
                import_bundle(input, checked.asd, &open(&asd_path)?)
                    .map_err(|e| format!("load the ASD store: {e}"))?,
            )
        } else {
            None
        };
        insert_sqlite_rows(db, &checked.hub).map_err(|e| format!("write the Hub's tables: {e}"))?;
        Ok(Imported {
            data,
            asd,
            projects: checked.hub.projects.len(),
            sessions: checked.hub.sessions.len(),
        })
    })();
    if loaded.is_err() {
        for path in &ours {
            let _ = std::fs::remove_file(path);
        }
    }
    loaded
}

/// Write `rows` to the Hub's tables in the SQLite file at `db`, in one
/// transaction.
fn insert_sqlite_rows(db: &Path, rows: &HubRows) -> rusqlite::Result<()> {
    use rusqlite::params;
    let mut conn = rusqlite::Connection::open(db)?;
    crate::project::bootstrap(&conn)?;
    crate::memory_tools::sqlite_sessions_table(&conn)?;
    let tx = conn.transaction()?;
    for p in &rows.projects {
        tx.execute(
            "INSERT INTO projects (id, remote_url, namespace_id, display_name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                p.id,
                p.remote_url,
                p.namespace_id,
                p.display_name,
                p.created_at
            ],
        )?;
        for path in &p.local_paths {
            tx.execute(
                "INSERT INTO project_paths (project_id, local_path) VALUES (?1, ?2)",
                params![p.id, path],
            )?;
        }
    }
    for s in &rows.sessions {
        tx.execute(
            "INSERT INTO ctxone_sessions
                (session_id, tokens_sent, tokens_saved, llm_input_tokens, llm_output_tokens,
                 llm_cache_read_tokens, llm_cache_create_tokens, llm_call_count, last_model,
                 last_provider, extra_tokens, by_model, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                s.session_id,
                s.tokens_sent,
                s.tokens_saved,
                s.llm_input_tokens,
                s.llm_output_tokens,
                s.llm_cache_read_tokens,
                s.llm_cache_create_tokens,
                s.llm_call_count,
                s.last_model,
                s.last_provider,
                s.extra_tokens,
                s.by_model,
                s.updated_at
            ],
        )?;
    }
    tx.commit()
}

/// The Hub's table rows in the SQLite file at `db`, as [`read_pg_rows`]
/// reads them on Postgres.
pub fn read_sqlite_rows(db: &Path) -> rusqlite::Result<HubRows> {
    let conn = rusqlite::Connection::open(db)?;
    let mut paths = conn.prepare(
        "SELECT project_id, local_path FROM project_paths ORDER BY project_id, local_path",
    )?;
    let paths: Vec<(String, String)> = paths
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut projects = conn.prepare(
        "SELECT id, remote_url, namespace_id, display_name, created_at
         FROM projects ORDER BY id",
    )?;
    let projects = projects
        .query_map([], |r| {
            let id: String = r.get(0)?;
            Ok(ProjectRow {
                local_paths: paths
                    .iter()
                    .filter(|(p, _)| *p == id)
                    .map(|(_, path)| path.clone())
                    .collect(),
                remote_url: r.get(1)?,
                namespace_id: r.get(2)?,
                display_name: r.get(3)?,
                created_at: r.get(4)?,
                id,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut sessions = conn.prepare(
        "SELECT session_id, tokens_sent, tokens_saved, llm_input_tokens, llm_output_tokens,
                llm_cache_read_tokens, llm_cache_create_tokens, llm_call_count, last_model,
                last_provider, extra_tokens, by_model, updated_at
         FROM ctxone_sessions ORDER BY session_id",
    )?;
    let sessions = sessions
        .query_map([], |r| {
            Ok(SessionRow {
                session_id: r.get(0)?,
                tokens_sent: r.get(1)?,
                tokens_saved: r.get(2)?,
                llm_input_tokens: r.get(3)?,
                llm_output_tokens: r.get(4)?,
                llm_cache_read_tokens: r.get(5)?,
                llm_cache_create_tokens: r.get(6)?,
                llm_call_count: r.get(7)?,
                last_model: r.get(8)?,
                last_provider: r.get(9)?,
                extra_tokens: r.get(10)?,
                by_model: r.get(11)?,
                updated_at: r.get(12)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(HubRows { projects, sessions })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentstategraph::CommitOptions;
    use agentstategraph_core::{IntentCategory, Namespace};

    fn tenant(name: &str) -> Tenant {
        Tenant::new(name).unwrap()
    }

    fn opts(what: &str) -> CommitOptions {
        CommitOptions::new("itest", IntentCategory::Checkpoint, what)
    }

    /// A store with a branch, a second namespace and a sealed epoch.
    fn data_store() -> Repository {
        let repo = empty_store();
        repo.init().unwrap();
        repo.set_json(
            "main",
            "/memory/ops",
            &serde_json::json!({"n": 1}),
            opts("n"),
        )
        .unwrap();
        repo.branch("feature", "main").unwrap();
        repo.create_namespace("app").unwrap();
        let app = repo.fork_namespace(Namespace::new("app").unwrap());
        app.init().unwrap();
        app.set_json("main", "/t", &serde_json::json!("app"), opts("t"))
            .unwrap();
        repo.create_epoch("e", "work", vec![]).unwrap();
        repo.seal_epoch("e", "done").unwrap();
        repo
    }

    fn rows() -> HubRows {
        HubRows {
            projects: vec![ProjectRow {
                id: "app".into(),
                remote_url: Some("https://git.example.com/app.git".into()),
                namespace_id: "app".into(),
                display_name: None,
                created_at: "2026-01-02T03:04:05Z".into(),
                local_paths: vec!["/work/app".into(), "/work/app-2".into()],
            }],
            sessions: vec![SessionRow {
                session_id: "s1".into(),
                tokens_sent: 10,
                tokens_saved: 90,
                llm_input_tokens: 1,
                llm_output_tokens: 2,
                llm_cache_read_tokens: 3,
                llm_cache_create_tokens: 4,
                llm_call_count: 5,
                last_model: Some("m".into()),
                last_provider: None,
                extra_tokens: Some("{\"x\":1}".into()),
                by_model: None,
                updated_at: "2026-01-02T03:04:06Z".into(),
            }],
        }
    }

    fn export(dir: &tempfile::TempDir) -> (PathBuf, Repository, Exported) {
        let out = dir.path().join("alice.export");
        let data = data_store();
        let exported = write_export(
            &out,
            &Manifest::now(&tenant("alice")),
            &data,
            &empty_store(),
            &rows(),
        )
        .unwrap();
        (out, data, exported)
    }

    fn refs_of(repo: &Repository, ns: &[&str]) -> Vec<(String, Vec<String>)> {
        ns.iter()
            .map(|n| {
                let r = repo.fork_namespace(Namespace::new(*n).unwrap());
                let mut branches: Vec<String> = r
                    .list_branches(None)
                    .unwrap()
                    .into_iter()
                    .map(|(name, id)| format!("{name} {id}"))
                    .collect();
                branches.sort();
                (n.to_string(), branches)
            })
            .collect()
    }

    #[test]
    fn an_export_is_one_private_file_that_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let (out, _, exported) = export(&dir);
        assert!(exported.data.refs >= 4, "{exported:?}"); // main, feature, app/main, control
        assert_eq!(exported.asd.refs, 0);
        assert_eq!((exported.projects, exported.sessions), (1, 1));
        assert_eq!(exported.bytes, std::fs::metadata(&out).unwrap().len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Nothing left beside it.
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["alice.export"]);

        let checked = check(&out).unwrap();
        assert_eq!(checked.manifest.tenant, "alice");
        assert_eq!(checked.data_refs, exported.data.refs);
        assert_eq!(checked.asd_refs, 0);
        assert_eq!(checked.hub, rows());
        let text = std::fs::read(&out).unwrap();
        assert!(text.starts_with(b"ctxone-tenant-export 1\nsection manifest "));
        assert!(text.ends_with(b"\nend\n"));
    }

    #[test]
    fn export_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("taken");
        std::fs::write(&out, "mine").unwrap();
        let err = write_export(
            &out,
            &Manifest::now(&tenant("alice")),
            &data_store(),
            &empty_store(),
            &rows(),
        )
        .unwrap_err();
        assert!(err.contains("exists"), "{err}");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mine");
        // A name that appears while the export is written isn't replaced
        // either.
        let late = dir.path().join("late");
        let err = write_new_file(&late, |_| {
            std::fs::write(&late, "theirs").unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(err.contains("exists"), "{err}");
        assert_eq!(std::fs::read_to_string(&late).unwrap(), "theirs");
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["late", "taken"]);
    }

    #[test]
    fn a_damaged_or_foreign_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (out, _, _) = export(&dir);
        let bytes = std::fs::read(&out).unwrap();
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("cut", bytes[..bytes.len() / 2].to_vec(), ""),
            (
                "extra",
                [bytes.clone(), b"more".to_vec()].concat(),
                "follows",
            ),
            (
                "foreign",
                b"PK\x03\x04 a zip".to_vec(),
                "isn't a CTXone tenant export",
            ),
            (
                "newer",
                b"ctxone-tenant-export 2\n".to_vec(),
                "newer ctxone-hub",
            ),
            ("empty", Vec::new(), "isn't a CTXone tenant export"),
        ];
        for (name, content, says) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            let err = check(&path).unwrap_err();
            assert!(err.contains(says), "{name}: {err}");
        }
        // A flipped byte inside the data bundle fails its checks.
        let mut flipped = bytes.clone();
        let at = find(&flipped, b"section data ").unwrap() + 60;
        flipped[at] ^= 0xff;
        let path = dir.path().join("flipped");
        std::fs::write(&path, flipped).unwrap();
        let err = check(&path).unwrap_err();
        assert!(err.contains("data section"), "{err}");
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn an_export_loads_into_a_new_sqlite_store() {
        let dir = tempfile::tempdir().unwrap();
        let (out, data, exported) = export(&dir);
        let checked = check(&out).unwrap();
        let db = dir.path().join("hub").join("ctxone.db");
        std::fs::create_dir(db.parent().unwrap()).unwrap();
        let imported = import_sqlite(&out, &checked, &db).unwrap();
        assert_eq!(imported.data.refs, exported.data.refs);
        assert_eq!(imported.data.commits, exported.data.commits);
        assert!(imported.asd.is_none());
        // The export had no ASD store, so there's no file for one.
        assert!(!crate::asd_sync::sqlite_path(&db).exists());

        let copy = Repository::new(Box::new(SqliteStorage::open(&db).unwrap()));
        assert_eq!(
            refs_of(&copy, &["default", "app"]),
            refs_of(&data, &["default", "app"])
        );
        assert_eq!(
            copy.get_epoch("e").unwrap().seal_hash,
            data.get_epoch("e").unwrap().seal_hash
        );
        assert_eq!(read_sqlite_rows(&db).unwrap(), rows());

        // Once there, never again over it.
        let err = import_sqlite(&out, &checked, &db).unwrap_err();
        assert!(err.contains("exists"), "{err}");
    }

    #[test]
    fn a_failed_sqlite_import_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (out, _, _) = export(&dir);
        let mut checked = check(&out).unwrap();
        // Rows a Hub's tables can't take: the same project twice.
        let twice = checked.hub.projects[0].clone();
        checked.hub.projects.push(twice);
        let db = dir.path().join("ctxone.db");
        let err = import_sqlite(&out, &checked, &db).unwrap_err();
        assert!(err.contains("the Hub's tables"), "{err}");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["alice.export"]);
    }
}
