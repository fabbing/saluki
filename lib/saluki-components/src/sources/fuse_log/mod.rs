use std::{
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    num::NonZeroU32,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use fuse3::{
    raw::{prelude::*, Request},
    FileType, MountOptions,
};
use futures::{stream, Stream};
use memory_accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_config::GenericConfiguration;
use saluki_core::{
    components::{sources::*, ComponentContext},
    data_model::event::{log::Log, Event, EventType},
    topology::OutputDefinition,
};
use saluki_error::{generic_error, GenericError};
use serde::Deserialize;
use stringtheory::MetaString;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use tracing::{debug, error, trace, warn};

// ── Constants ────────────────────────────────────────────────────────────────

const ROOT_INODE: u64 = 1;

/// Attribute TTL advertised to the kernel. One second is a reasonable default
/// for a dynamic, write-only filesystem — short enough to pick up new inodes
/// quickly, long enough to avoid hammering the daemon with getattr calls.
const ATTR_TTL: Duration = Duration::from_secs(1);

/// Maximum per-handle line buffer size. If a writer never emits `\n` and keeps
/// appending, we force-flush the accumulated bytes as an oversized log event
/// rather than buffering indefinitely.
const MAX_LINE_BUFFER: usize = 1024 * 1024; // 1 MiB

// ── Configuration ────────────────────────────────────────────────────────────

/// FUSE log source.
///
/// Mounts a virtual filesystem at a configurable path. Any write to a file
/// under `<mount_path>/<service>/<source>/` is captured line by line and
/// forwarded to Datadog as a log event with the corresponding `service` and
/// `source` metadata extracted from the path.
///
/// Example: writing `"user logged in\n"` to `/agent/logs/payments/java/app.log`
/// produces a log event with `service=payments`, `ddsource=java`.
///
/// When ADP is not running or crashes (with `auto_unmount` enabled), the kernel
/// automatically removes the FUSE mount and the underlying real directory
/// becomes accessible again, acting as a natural fallback buffer.
#[derive(Debug, Deserialize)]
pub struct FuseLogConfiguration {
    /// Filesystem mount path.
    ///
    /// The directory must exist before ADP starts. Defaults to `/agent/logs`.
    #[serde(default = "default_mount_path")]
    mount_path: PathBuf,

    /// Hostname to attach to emitted log events.
    ///
    /// Should be set via `with_hostname` after construction, using the hostname
    /// resolved by the environment provider.
    #[serde(skip)]
    hostname: String,
}

fn default_mount_path() -> PathBuf {
    PathBuf::from("/agent/logs")
}

impl FuseLogConfiguration {
    /// Constructs a `FuseLogConfiguration` from a generic configuration.
    pub fn from_configuration(config: &GenericConfiguration) -> Result<Self, GenericError> {
        Ok(config.as_typed()?)
    }

    /// Sets the hostname to attach to emitted log events.
    pub fn with_hostname(mut self, hostname: String) -> Self {
        self.hostname = hostname;
        self
    }
}

#[async_trait]
impl SourceBuilder for FuseLogConfiguration {
    async fn build(&self, _context: ComponentContext) -> Result<Box<dyn Source + Send>, GenericError> {
        Ok(Box::new(FuseLogSource {
            mount_path: self.mount_path.clone(),
            hostname: self.hostname.clone(),
        }))
    }

    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: &[OutputDefinition<EventType>] = &[OutputDefinition::default_output(EventType::Log)];
        OUTPUTS
    }
}

impl MemoryBounds for FuseLogConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder.minimum().with_single_value::<FuseLogSource>("component struct");
        // TODO: _fab_ file handle buffers?
    }
}

// ── Source ───────────────────────────────────────────────────────────────────

struct FuseLogSource {
    mount_path: PathBuf,
    hostname: String,
}

#[async_trait]
impl Source for FuseLogSource {
    async fn run(self: Box<Self>, mut context: SourceContext) -> Result<(), GenericError> {
        let mut shutdown = context.take_shutdown_handle();
        let mut health = context.take_health_handle();

        // Clone the context so the FUSE filesystem can use the dispatcher.
        // The clone carries the Arc<inner> (and thus the dispatcher) but has no
        // shutdown/health handles — the filesystem isn't the owner of the
        // component lifecycle. The session takes ownership of the filesystem,
        // so no Arc wrapper is needed.
        let fs = LogFuseFs::new(context.clone(), self.hostname.clone());

        let mut mount_options = MountOptions::default();
        mount_options.allow_other(true); // let all users (not just root) write logs
        // TODO: _fab_ allow nonempty to overlay?

        debug!(mount_path = ?self.mount_path, "Mounting FUSE log filesystem.");

        let mut mount_handle = Session::new(mount_options)
            .mount_with_unprivileged(fs, &self.mount_path)
            .await
            .map_err(|e| generic_error!("Failed to mount FUSE log filesystem at {:?}: {}", self.mount_path, e))?;

        health.mark_ready();
        debug!("FUSE log source running.");

        tokio::select! {
            _ = &mut shutdown => {
                debug!("Shutdown received, unmounting FUSE log filesystem.");
                // auto_unmount handles cleanup on drop; this is belt-and-suspenders.
                drop(mount_handle);
            }
            result = &mut mount_handle => {
                match result {
                    Ok(()) => debug!("FUSE mount session ended."),
                    Err(e) => error!(error = %e, "FUSE mount session ended with error."),
                }
            }
        }

        debug!("FUSE log source stopped.");
        Ok(())
    }
}

// ── Inode data ───────────────────────────────────────────────────────────────

/// One entry in the inode table. Directories own their children directly so
/// that `lookup` and `readdir` are O(1) without a separate reverse index.
///
/// Every non-root variant stores `parent_inode` so that `..` entries in
/// `readdir`/`readdirplus` point to the correct inode rather than always
/// pointing at the root.
enum InodeData {
    Root {
        children: BTreeMap<OsString, u64>,
    },
    ServiceDir {
        parent_inode: u64,
        service: Arc<str>,
        children: BTreeMap<OsString, u64>,
    },
    SourceDir {
        parent_inode: u64,
        service: Arc<str>,
        source: Arc<str>,
        children: BTreeMap<OsString, u64>,
    },
    /// A log file. Any path component deeper than two levels is treated as a
    /// log file regardless of extension.
    LogFile {
        parent_inode: u64,
        service: Arc<str>,
        source: Arc<str>,
    },
}

impl InodeData {
    fn file_attr(&self, ino: u64) -> FileAttr {
        let now = SystemTime::now();
        match self {
            InodeData::Root { .. } | InodeData::ServiceDir { .. } | InodeData::SourceDir { .. } => FileAttr {
                ino,
                size: 0,
                blocks: 0,
                atime: now.into(),
                mtime: now.into(),
                ctime: now.into(),
                kind: FileType::Directory,
                perm: 0o755,
                nlink: 2,
                uid: 0,
                gid: 0,
                rdev: 0,
                blksize: 512,
            },
            InodeData::LogFile { .. } => FileAttr {
                ino,
                size: 0,
                blocks: 0,
                atime: now.into(),
                mtime: now.into(),
                ctime: now.into(),
                kind: FileType::RegularFile,
                perm: 0o222, // write-only: enforce the semantic at the OS level
                nlink: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
                blksize: 512,
            },
        }
    }

    fn file_type(&self) -> FileType {
        match self {
            InodeData::Root { .. } | InodeData::ServiceDir { .. } | InodeData::SourceDir { .. } => {
                FileType::Directory
            }
            InodeData::LogFile { .. } => FileType::RegularFile,
        }
    }

    fn children(&self) -> Option<&BTreeMap<OsString, u64>> {
        match self {
            InodeData::Root { children } => Some(children),
            InodeData::ServiceDir { children, .. } => Some(children),
            InodeData::SourceDir { children, .. } => Some(children),
            InodeData::LogFile { .. } => None,
        }
    }

    fn children_mut(&mut self) -> Option<&mut BTreeMap<OsString, u64>> {
        match self {
            InodeData::Root { children } => Some(children),
            InodeData::ServiceDir { children, .. } => Some(children),
            InodeData::SourceDir { children, .. } => Some(children),
            InodeData::LogFile { .. } => None,
        }
    }

    /// Inode of the parent directory. Root is its own parent.
    fn parent_inode(&self) -> u64 {
        match self {
            InodeData::Root { .. } => ROOT_INODE,
            InodeData::ServiceDir { parent_inode, .. }
            | InodeData::SourceDir { parent_inode, .. }
            | InodeData::LogFile { parent_inode, .. } => *parent_inode,
        }
    }
}

// ── Open file handle ─────────────────────────────────────────────────────────

/// Per-`fh` state. Created on `open`/`create`, destroyed on `release`.
///
/// The buffer accumulates bytes until a `\n` is found, at which point a log
/// event is emitted. Any remaining bytes on `release` are emitted as a partial
/// (unterminated) line.
struct OpenHandle {
    service: Arc<str>,
    source: Arc<str>,
    line_buffer: Vec<u8>,
}

impl OpenHandle {
    fn new(service: Arc<str>, source: Arc<str>) -> Self {
        Self {
            service,
            source,
            line_buffer: Vec::new(),
        }
    }
}

// ── Filesystem ───────────────────────────────────────────────────────────────

struct LogFuseFs {
    hostname: String,
    context: SourceContext,
    // Two-level locking: the outer HashMap is locked briefly (to clone an Arc),
    // then released. Per-inode locks are then acquired independently. No method
    // ever holds both locks simultaneously, so deadlock is impossible.
    inodes: RwLock<HashMap<u64, Arc<RwLock<InodeData>>>>,
    handles: RwLock<HashMap<u64, OpenHandle>>,
    inode_seq: AtomicU64,
    handle_seq: AtomicU64,
}

impl LogFuseFs {
    fn new(context: SourceContext, hostname: String) -> Self {
        let mut root_map = HashMap::new();
        root_map.insert(ROOT_INODE, Arc::new(RwLock::new(InodeData::Root { children: BTreeMap::new() })));
        Self {
            hostname,
            context,
            inodes: RwLock::new(root_map),
            handles: RwLock::new(HashMap::new()),
            inode_seq: AtomicU64::new(ROOT_INODE + 1),
            handle_seq: AtomicU64::new(1),
        }
    }

    fn next_inode(&self) -> u64 {
        self.inode_seq.fetch_add(1, Ordering::Relaxed)
    }

    fn next_fh(&self) -> u64 {
        self.handle_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Clones the `Arc<RwLock<InodeData>>` for `ino` from the outer table.
    /// The outer read lock is held only for this lookup and released before returning.
    async fn get_inode(&self, ino: u64) -> fuse3::Result<Arc<RwLock<InodeData>>> {
        self.inodes.read().await.get(&ino).cloned().ok_or(libc::ENOENT.into())
    }

    /// Emit a single log line as a saluki `Log` event through the pipeline.
    async fn emit_line(&self, service: &str, source: &str, message: String) {
        trace!(service, source, message_len = message.len(), "emit_line: dispatching log event.");
        let log = Log::new(message)
            .with_hostname(MetaString::from(self.hostname.as_str()))
            .with_service(MetaString::from(service))
            .with_source(MetaString::from(source));

        let mut dispatcher = match self.context.dispatcher().buffered() {
            Ok(d) => d,
            Err(e) => {
                error!(error = %e, "Failed to get dispatcher for log event.");
                return;
            }
        };
        if let Err(e) = dispatcher.push(Event::Log(log)).await {
            error!(error = %e, "Failed to dispatch log event.");
            return;
        }
        if let Err(e) = dispatcher.flush().await {
            error!(error = %e, "Failed to flush log event.");
        }
    }

    /// Drain `buffer`, emitting one log event per line. Bytes after the last
    /// `\n` are left in `buffer` (they belong to the next write or `release`).
    async fn drain_lines(&self, service: &str, source: &str, buffer: &mut Vec<u8>) {
        let mut lines_emitted = 0usize;
        loop {
            match memchr::memchr(b'\n', buffer) {
                None => break,
                Some(pos) => {
                    let line = String::from_utf8_lossy(&buffer[..pos]).into_owned();
                    buffer.drain(..=pos);
                    if !line.is_empty() {
                        self.emit_line(service, source, line).await;
                        lines_emitted += 1;
                    }
                }
            }
        }
        if lines_emitted > 0 {
            trace!(service, source, lines_emitted, "drain_lines: emitted complete lines.");
        }
    }

    /// Flush whatever is left in `buffer` as a single unterminated log line.
    async fn flush_partial(&self, service: &str, source: &str, buffer: &mut Vec<u8>) {
        if !buffer.is_empty() {
            let line = String::from_utf8_lossy(buffer).into_owned();
            buffer.clear();
            self.emit_line(service, source, line).await;
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Build a `FileAttr` from just `(ino, kind)`. Used in `readdirplus` so that
/// `SystemTime::now()` is called at the moment fuse3 serialises each entry
/// rather than upfront for all entries.
fn make_file_attr(ino: u64, kind: FileType) -> FileAttr {
    let now = SystemTime::now();
    FileAttr {
        ino,
        size: 0,
        blocks: 0,
        atime: now.into(),
        mtime: now.into(),
        ctime: now.into(),
        kind,
        perm: match kind {
            FileType::Directory => 0o755,
            _ => 0o222,
        },
        nlink: match kind {
            FileType::Directory => 2,
            _ => 1,
        },
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 512,
    }
}

// ── ReaddirPlusStream ─────────────────────────────────────────────────────────
//
// A `Stream` that yields `DirectoryEntryPlus` entries for a single directory.
//
// Design: holds an `OwnedRwLockReadGuard` on the specific directory `InodeData`
// being listed. The outer inode table is NOT held — only the one inode is locked,
// allowing concurrent writes to other inodes (new files, new service dirs, etc.).
//
// Child `FileType` is derived from the parent's enum variant: our tree has fixed
// depth (Root → ServiceDir → SourceDir → LogFile), so children of a directory
// variant are always the next variant, and their file type is always determined.
// No child lookup is needed.
//
// `poll_next` calls `.nth(child_idx)` on the BTreeMap iterator — O(n) per entry,
// O(n²) total, but n is at most a handful of services/sources, so this is fine.
//
// No lifetime parameter: the guard owns its `Arc<RwLock<InodeData>>` internally.
struct ReaddirPlusStream {
    guard: OwnedRwLockReadGuard<InodeData>,
    inode_no: u64, // inode number of the directory being listed (for the "." entry)
    offset: u64,   // resume point: skip entries whose FUSE offset ≤ this value
    pos: usize,    // virtual position: 0 = ".", 1 = "..", 2+ = children[pos-2]
}

impl Stream for ReaddirPlusStream {
    type Item = fuse3::Result<DirectoryEntryPlus>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        // Virtual entry 0: "." (FUSE offset 1).
        if this.pos == 0 {
            this.pos = 1;
            if this.offset == 0 {
                return Poll::Ready(Some(Ok(DirectoryEntryPlus {
                    inode: this.inode_no,
                    generation: 0,
                    offset: 1,
                    kind: FileType::Directory,
                    name: OsString::from("."),
                    attr: make_file_attr(this.inode_no, FileType::Directory),
                    entry_ttl: ATTR_TTL,
                    attr_ttl: ATTR_TTL,
                })));
            }
        }

        // Virtual entry 1: ".." (FUSE offset 2).
        if this.pos == 1 {
            this.pos = 2;
            if this.offset <= 1 {
                let parent_inode = this.guard.parent_inode();
                return Poll::Ready(Some(Ok(DirectoryEntryPlus {
                    inode: parent_inode,
                    generation: 0,
                    offset: 2,
                    kind: FileType::Directory,
                    name: OsString::from(".."),
                    attr: make_file_attr(parent_inode, FileType::Directory),
                    entry_ttl: ATTR_TTL,
                    attr_ttl: ATTR_TTL,
                })));
            }
        }

        // Virtual entries 2+: children (FUSE offsets 3, 4, ...).
        //
        // Child FileType is determined by the parent variant — no outer table
        // access needed. BTreeMap::iter().nth(child_idx) gives the n-th entry
        // in stable sorted order.
        let child_kind = match &*this.guard {
            InodeData::Root { .. } | InodeData::ServiceDir { .. } => FileType::Directory,
            InodeData::SourceDir { .. } => FileType::RegularFile,
            InodeData::LogFile { .. } => return Poll::Ready(None), // files have no children
        };

        loop {
            let child_idx = this.pos - 2;
            let entry_offset = (child_idx as i64) + 3;
            this.pos += 1;

            // Walk the BTreeMap to the n-th child. The borrow ends after this block.
            let entry = this.guard
                .children()
                .and_then(|c| c.iter().nth(child_idx))
                .map(|(name, &child_ino)| (name.clone(), child_ino));

            let Some((name, child_ino)) = entry else {
                return Poll::Ready(None); // exhausted all children
            };

            if (entry_offset as u64) <= this.offset {
                continue; // already seen by the kernel in a previous call
            }

            return Poll::Ready(Some(Ok(DirectoryEntryPlus {
                inode: child_ino,
                generation: 0,
                offset: entry_offset,
                kind: child_kind,
                name,
                attr: make_file_attr(child_ino, child_kind),
                entry_ttl: ATTR_TTL,
                attr_ttl: ATTR_TTL,
            })));
        }
    }
}

// ── fuse3::Filesystem implementation ─────────────────────────────────────────

impl Filesystem for LogFuseFs {
    // ── init / destroy ───────────────────────────────────────────────────────

    async fn init(&self, _req: Request) -> fuse3::Result<ReplyInit> {
        debug!("FUSE filesystem initialized by kernel.");
        Ok(ReplyInit {
            max_write: NonZeroU32::new(128 * 1024).unwrap(),
        })
    }

    async fn destroy(&self, _req: Request) {
        debug!("FUSE filesystem destroyed by kernel.");
    }

    // ── DirEntryPlusStream ───────────────────────────────────────────────────
    //
    // Modern kernels negotiate FUSE_DO_READDIRPLUS at init time and then use
    // readdirplus exclusively (no fallback to readdir). We must implement it.
    type DirEntryPlusStream<'a>
        = ReaddirPlusStream
    where
        Self: 'a;

    // ── lookup ───────────────────────────────────────────────────────────────
    //
    // The kernel calls lookup when it needs to resolve a name inside a parent
    // directory to an inode. This is the entry point for all path traversal.
    //
    // Our strategy: if the name already exists in the parent's children map,
    // return it. Otherwise, create a new inode on-the-fly — any path is valid
    // by definition, so we never return ENOENT.
    //
    // Lock sequence (never nested, so deadlock-free):
    //   1. outer read  → clone parent Arc → release
    //   2. parent read → check child / read parent fields → release
    //   3. outer write → insert new inode → release
    //   4. parent write → register child → release
    //
    // TOCTOU: two concurrent lookups for the same name could both create a new
    // inode. The second write to the parent's children overwrites the first,
    // leaving an orphaned inode in the outer table (a minor memory leak). This
    // is benign for our append-only, low-contention filesystem.
    async fn lookup(&self, _req: Request, parent: u64, name: &OsStr) -> fuse3::Result<ReplyEntry> {
        let parent_arc = self.get_inode(parent).await?;

        // Check if child already exists.
        let child_ino = parent_arc.read().await.children().and_then(|c| c.get(name)).copied();
        if let Some(child_ino) = child_ino {
            trace!(parent, name = ?name, inode = child_ino, "lookup: cache hit.");
            let child_data = self.get_inode(child_ino).await?.read_owned().await;
            return Ok(ReplyEntry { ttl: ATTR_TTL, attr: child_data.file_attr(child_ino), generation: 0 });
        }

        // Build new InodeData from parent type.
        let new_inode_data = {
            let parent_data = parent_arc.read().await;
            match &*parent_data {
                InodeData::Root { .. } => {
                    let service: Arc<str> = name.to_string_lossy().into_owned().into();
                    debug!(parent, name = ?name, service = %service, "lookup: creating service directory.");
                    InodeData::ServiceDir { parent_inode: parent, service, children: BTreeMap::new() }
                }
                InodeData::ServiceDir { service, .. } => {
                    let service = Arc::clone(service);
                    let source: Arc<str> = name.to_string_lossy().into_owned().into();
                    debug!(parent, name = ?name, service = %service, source = %source, "lookup: creating source directory.");
                    InodeData::SourceDir { parent_inode: parent, service, source, children: BTreeMap::new() }
                }
                InodeData::SourceDir { service, source, .. } => {
                    let service = Arc::clone(service);
                    let source = Arc::clone(source);
                    debug!(parent, name = ?name, service = %service, source = %source, "lookup: creating log file inode.");
                    InodeData::LogFile { parent_inode: parent, service, source }
                }
                InodeData::LogFile { .. } => {
                    trace!(parent, name = ?name, "lookup: parent is a file, returning ENOTDIR.");
                    return Err(libc::ENOTDIR.into());
                }
            }
        };

        let new_ino = self.next_inode();
        trace!(parent, name = ?name, inode = new_ino, "lookup: assigned new inode.");
        let attr = new_inode_data.file_attr(new_ino);

        // Insert into outer table, then register in parent.
        self.inodes.write().await.insert(new_ino, Arc::new(RwLock::new(new_inode_data)));
        if let Some(children) = parent_arc.write().await.children_mut() {
            children.insert(name.to_owned(), new_ino);
        }

        Ok(ReplyEntry { ttl: ATTR_TTL, attr, generation: 0 })
    }

    // ── getattr ──────────────────────────────────────────────────────────────
    //
    // stat(). Return attributes for any known inode, ENOENT otherwise.
    async fn getattr(&self, _req: Request, inode: u64, _fh: Option<u64>, _flags: u32) -> fuse3::Result<ReplyAttr> {
        let data = self.get_inode(inode).await?.read_owned().await;
        trace!(inode, kind = ?data.file_type(), "getattr: returning attributes.");
        Ok(ReplyAttr { ttl: ATTR_TTL, attr: data.file_attr(inode) })
    }

    // ── mkdir ────────────────────────────────────────────────────────────────
    //
    // mkdir(). We reuse the lookup logic: create any directory on demand.
    async fn mkdir(
        &self, req: Request, parent: u64, name: &OsStr, _mode: u32, _umask: u32,
    ) -> fuse3::Result<ReplyEntry> {
        self.lookup(req, parent, name).await
    }

    // ── create ───────────────────────────────────────────────────────────────
    //
    // open() with O_CREAT. Creates the inode (via lookup) and immediately
    // opens it, returning both the inode attrs and a file handle.
    async fn create(
        &self, req: Request, parent: u64, name: &OsStr, _mode: u32, _flags: u32,
    ) -> fuse3::Result<ReplyCreated> {
        let entry = self.lookup(req, parent, name).await?;

        let (service, source) = {
            let data = self.get_inode(entry.attr.ino).await?.read_owned().await;
            match &*data {
                InodeData::LogFile { service, source, .. } => (Arc::clone(service), Arc::clone(source)),
                _ => return Err(libc::EISDIR.into()),
            }
        };

        let fh = self.next_fh();
        debug!(inode = entry.attr.ino, fh, service = %service, source = %source, name = ?name, "create: opened new log file handle.");
        self.handles.write().await.insert(fh, OpenHandle::new(service, source));

        Ok(ReplyCreated { ttl: entry.ttl, attr: entry.attr, generation: entry.generation, fh, flags: 0 })
    }

    // ── open ─────────────────────────────────────────────────────────────────
    //
    // open() on an existing file. We allocate a fresh buffer regardless of
    // whether there are other openers — each file handle is independent.
    async fn open(&self, _req: Request, inode: u64, _flags: u32) -> fuse3::Result<ReplyOpen> {
        let (service, source) = {
            let data = self.get_inode(inode).await?.read_owned().await;
            match &*data {
                InodeData::LogFile { service, source, .. } => (Arc::clone(service), Arc::clone(source)),
                _ => return Err(libc::EISDIR.into()),
            }
        };

        let fh = self.next_fh();
        debug!(inode, fh, service = %service, source = %source, "open: opened existing log file handle.");
        self.handles.write().await.insert(fh, OpenHandle::new(service, source));

        Ok(ReplyOpen { fh, flags: 0 })
    }

    // ── write ────────────────────────────────────────────────────────────────
    //
    // The hot path. Append incoming bytes to the per-handle buffer, then drain
    // complete lines (everything up to a `\n`). The kernel blocks the writing
    // process until we return — this is the backpressure mechanism.
    async fn write(
        &self, _req: Request, _inode: u64, fh: u64, _offset: u64, data: &[u8], _write_flags: u32, _flags: u32,
    ) -> fuse3::Result<ReplyWrite> {
        let mut handles = self.handles.write().await;
        let handle = match handles.get_mut(&fh) {
            Some(h) => h,
            None => {
                debug!(fh, "write: unknown file handle, returning EBADF.");
                return Err(libc::EBADF.into());
            }
        };

        trace!(fh, service = %handle.service, source = %handle.source, bytes = data.len(), "write: received data.");

        handle.line_buffer.extend_from_slice(data);

        // Drain complete lines while holding the handle lock. We clone the Arc
        // fields so we can drop the lock before the async emit_line/.await calls.
        let service = Arc::clone(&handle.service);
        let source = Arc::clone(&handle.source);

        // We need to temporarily take the buffer out to satisfy the borrow
        // checker: drain_lines takes &mut Vec but we also need &self.
        let mut buf = std::mem::take(&mut handle.line_buffer);
        drop(handles); // release the lock before any .await

        self.drain_lines(&service, &source, &mut buf).await;

        // If there's still no newline but the buffer is huge, force-flush it as
        // an oversized line rather than buffering indefinitely.
        if buf.len() > MAX_LINE_BUFFER {
            warn!(fh, service = %service, source = %source, bytes = buf.len(),
                "write: line buffer exceeded {MAX_LINE_BUFFER} bytes, flushing as oversized line.");
            self.flush_partial(&service, &source, &mut buf).await;
        }

        // Put the remaining (partial-line) bytes back.
        // If the handle was removed while we were draining (e.g. concurrent release),
        // flush any remaining partial bytes rather than silently discarding them.
        let remaining = buf.len();
        let mut handles = self.handles.write().await;
        match handles.get_mut(&fh) {
            Some(h) => h.line_buffer = buf,
            None if !buf.is_empty() => {
                drop(handles);
                debug!(fh, service = %service, source = %source, partial_bytes = remaining,
                    "write: handle removed during drain, flushing remaining bytes.");
                self.flush_partial(&service, &source, &mut buf).await;
            }
            None => {}
        }
        trace!(fh, remaining_bytes = remaining, "write: done, buffered partial line bytes.");

        Ok(ReplyWrite {
            written: data.len() as u32,
        })
    }

    // ── flush ────────────────────────────────────────────────────────────────
    //
    // Called on close() — may be called multiple times before release. We emit
    // any remaining partial line here as a safety net, then clear the buffer.
    // release() does the same thing, because flush is not guaranteed to be
    // called (e.g. NFS re-exports).
    async fn flush(&self, _req: Request, _inode: u64, fh: u64, _lock_owner: u64) -> fuse3::Result<()> {
        let (service, source, mut buf) = {
            let mut handles = self.handles.write().await;
            match handles.get_mut(&fh) {
                Some(h) => {
                    let s = Arc::clone(&h.service);
                    let src = Arc::clone(&h.source);
                    let buf = std::mem::take(&mut h.line_buffer);
                    (s, src, buf)
                }
                None => {
                    trace!(fh, "flush: handle already released, nothing to flush.");
                    return Ok(());
                }
            }
        };

        trace!(fh, service = %service, source = %source, partial_bytes = buf.len(), "flush: flushing partial line buffer.");
        self.flush_partial(&service, &source, &mut buf).await;
        Ok(())
    }

    // ── release ──────────────────────────────────────────────────────────────
    //
    // Called exactly once when the kernel's reference count for this fh reaches
    // zero. This is the true "file closed" signal. We flush any remaining bytes
    // and free the handle.
    //
    // Note: the kernel does NOT wait for release's return value — it fires and
    // forgets. Errors returned here are silently ignored. If delivery guarantee
    // matters, the work must happen in flush() (which the kernel does wait for).
    async fn release(
        &self, _req: Request, _inode: u64, fh: u64, _flags: u32, _lock_owner: u64, _flush: bool,
    ) -> fuse3::Result<()> {
        let handle = self.handles.write().await.remove(&fh);
        if let Some(mut h) = handle {
            debug!(fh, service = %h.service, source = %h.source, partial_bytes = h.line_buffer.len(), "release: closing file handle.");
            // Drain complete lines first, then flush any partial line.
            self.drain_lines(&h.service, &h.source, &mut h.line_buffer).await;
            self.flush_partial(&h.service, &h.source, &mut h.line_buffer).await;
        } else {
            trace!(fh, "release: handle already removed.");
        }
        Ok(())
    }

    // ── opendir / readdir / releasedir ────────────────────────────────────────

    async fn opendir(&self, _req: Request, _inode: u64, _flags: u32) -> fuse3::Result<ReplyOpen> {
        // Directory file handles are not meaningful for us. Hand out a dummy fh.
        Ok(ReplyOpen { fh: 0, flags: 0 })
    }

    type DirEntryStream<'a> = stream::Iter<std::vec::IntoIter<fuse3::Result<DirectoryEntry>>>
    where
        Self: 'a;

    async fn readdir<'a>(
        &'a self, _req: Request, inode: u64, _fh: u64, offset: i64,
    ) -> fuse3::Result<ReplyDirectory<Self::DirEntryStream<'a>>> {
        let data = self.get_inode(inode).await?.read_owned().await;

        let child_kind = match &*data {
            InodeData::Root { .. } | InodeData::ServiceDir { .. } => FileType::Directory,
            InodeData::SourceDir { .. } => FileType::RegularFile,
            InodeData::LogFile { .. } => return Ok(ReplyDirectory { entries: stream::iter(vec![]) }),
        };

        let mut entries: Vec<fuse3::Result<DirectoryEntry>> = Vec::new();

        if offset == 0 {
            entries.push(Ok(DirectoryEntry { inode, offset: 1, kind: FileType::Directory, name: OsString::from(".") }));
        }
        if offset <= 1 {
            entries.push(Ok(DirectoryEntry {
                inode: data.parent_inode(),
                offset: 2,
                kind: FileType::Directory,
                name: OsString::from(".."),
            }));
        }

        if let Some(children) = data.children() {
            for (idx, (name, &child_ino)) in children.iter().enumerate() {
                let entry_offset = (idx + 3) as i64;
                if entry_offset <= offset {
                    continue;
                }
                entries.push(Ok(DirectoryEntry { inode: child_ino, offset: entry_offset, kind: child_kind, name: name.clone() }));
            }
        }

        Ok(ReplyDirectory { entries: stream::iter(entries) })
    }

    // ── readdirplus ───────────────────────────────────────────────────────────
    //
    // Clone the Arc for the target inode (outer table locked briefly, then
    // released), acquire an OwnedRwLockReadGuard on just that InodeData, and
    // hand it to ReaddirPlusStream. The outer inode table is free from this
    // point on — only the one directory inode is locked while the kernel
    // processes entries.
    async fn readdirplus<'a>(
        &'a self, _req: Request, inode: u64, _fh: u64, offset: u64, _lock_owner: u64,
    ) -> fuse3::Result<ReplyDirectoryPlus<Self::DirEntryPlusStream<'a>>> {
        let guard = self.get_inode(inode).await?.read_owned().await;
        trace!(inode, offset, "readdirplus: constructing lazy stream.");
        Ok(ReplyDirectoryPlus {
            entries: ReaddirPlusStream { guard, inode_no: inode, offset, pos: 0 },
        })
    }

    async fn releasedir(&self, _req: Request, _inode: u64, _fh: u64, _flags: u32) -> fuse3::Result<()> {
        Ok(())
    }

    // ── unlink / rmdir ────────────────────────────────────────────────────────
    //
    // Silently succeed for compatibility with log rotation tools (logrotate,
    // etc.) that try to remove or rotate log files. Open handles remain valid
    // because they're indexed by fh, not by inode — the file "disappears" from
    // the directory listing but writes continue until the last fd is closed.

    async fn unlink(&self, _req: Request, parent: u64, name: &OsStr) -> fuse3::Result<()> {
        let parent_arc = self.get_inode(parent).await?;
        let child_ino = parent_arc.write().await.children_mut().and_then(|c| c.remove(name));
        if let Some(child_ino) = child_ino {
            debug!(parent, name = ?name, inode = child_ino, "unlink: removed log file inode.");
            self.inodes.write().await.remove(&child_ino);
        } else {
            trace!(parent, name = ?name, "unlink: file not found, silently succeeding.");
        }
        Ok(())
    }

    async fn rmdir(&self, _req: Request, parent: u64, name: &OsStr) -> fuse3::Result<()> {
        let parent_arc = self.get_inode(parent).await?;

        let child_ino = parent_arc.read().await.children().and_then(|c| c.get(name)).copied();
        let Some(child_ino) = child_ino else {
            trace!(parent, name = ?name, "rmdir: directory not found, silently succeeding.");
            return Ok(());
        };

        // Refuse if the directory has children (standard Unix semantics).
        {
            let child_data = self.get_inode(child_ino).await?.read_owned().await;
            if child_data.children().map(|c| !c.is_empty()).unwrap_or(false) {
                debug!(parent, name = ?name, inode = child_ino, "rmdir: directory not empty, returning ENOTEMPTY.");
                return Err(libc::ENOTEMPTY.into());
            }
        }

        if let Some(children) = parent_arc.write().await.children_mut() {
            children.remove(name);
        }
        debug!(parent, name = ?name, inode = child_ino, "rmdir: removed directory inode.");
        self.inodes.write().await.remove(&child_ino);
        Ok(())
    }

    // ── statfs ────────────────────────────────────────────────────────────────
    //
    // Called by df(1). Return plausible-looking fake stats so tools don't choke.
    async fn statfs(&self, _req: Request, _inode: u64) -> fuse3::Result<ReplyStatFs> {
        Ok(ReplyStatFs {
            blocks: u64::MAX / 2,
            bfree: u64::MAX / 2,
            bavail: u64::MAX / 2,
            files: u64::MAX / 2,
            ffree: u64::MAX / 2,
            bsize: 512,
            namelen: 255,
            frsize: 512,
        })
    }
}
