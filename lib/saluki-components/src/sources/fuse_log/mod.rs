use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    num::NonZeroU32,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use fuse3::{
    raw::{prelude::*, Request},
    FileType, MountOptions,
};
use futures::stream;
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
use tokio::sync::RwLock;
use tracing::{debug, error, trace};

// ── Constants ────────────────────────────────────────────────────────────────

const ROOT_INODE: u64 = 1;

/// Attribute TTL advertised to the kernel. One second is a reasonable default
/// for a dynamic, write-only filesystem — short enough to pick up new inodes
/// quickly, long enough to avoid hammering the daemon with getattr calls.
const ATTR_TTL: Duration = Duration::from_secs(1);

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
enum InodeData {
    Root {
        children: HashMap<OsString, u64>,
    },
    ServiceDir {
        service: Arc<str>,
        children: HashMap<OsString, u64>,
    },
    SourceDir {
        service: Arc<str>,
        source: Arc<str>,
        children: HashMap<OsString, u64>,
    },
    /// A log file. Any path component deeper than two levels is treated as a
    /// log file regardless of extension.
    LogFile {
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

    fn children(&self) -> Option<&HashMap<OsString, u64>> {
        match self {
            InodeData::Root { children } => Some(children),
            InodeData::ServiceDir { children, .. } => Some(children),
            InodeData::SourceDir { children, .. } => Some(children),
            InodeData::LogFile { .. } => None,
        }
    }

    fn children_mut(&mut self) -> Option<&mut HashMap<OsString, u64>> {
        match self {
            InodeData::Root { children } => Some(children),
            InodeData::ServiceDir { children, .. } => Some(children),
            InodeData::SourceDir { children, .. } => Some(children),
            InodeData::LogFile { .. } => None,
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
    inodes: RwLock<HashMap<u64, InodeData>>,
    handles: RwLock<HashMap<u64, OpenHandle>>,
    inode_seq: AtomicU64,
    handle_seq: AtomicU64,
}

impl LogFuseFs {
    fn new(context: SourceContext, hostname: String) -> Self {
        let mut root_map = HashMap::new();
        root_map.insert(ROOT_INODE, InodeData::Root { children: HashMap::new() });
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

    // ── DirEntryPlusStream (readdirplus, not implemented) ────────────────────
    //
    // fuse3 requires this associated type even if readdirplus is not used.
    type DirEntryPlusStream<'a>
        = stream::Empty<fuse3::Result<DirectoryEntryPlus>>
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
    async fn lookup(&self, _req: Request, parent: u64, name: &OsStr) -> fuse3::Result<ReplyEntry> {
        let mut inodes = self.inodes.write().await;

        // Check if the child already exists.
        if let Some(child_ino) = inodes.get(&parent).and_then(|p| p.children()).and_then(|c| c.get(name)).copied() {
            trace!(parent, name = ?name, inode = child_ino, "lookup: cache hit.");
            let attr = inodes[&child_ino].file_attr(child_ino);
            return Ok(ReplyEntry {
                ttl: ATTR_TTL,
                attr,
                generation: 0,
            });
        }

        // Determine what kind of inode to create based on the depth of the parent.
        let new_inode_data = match inodes.get(&parent) {
            Some(InodeData::Root { .. }) => {
                let service: Arc<str> = name.to_string_lossy().into_owned().into();
                debug!(parent, name = ?name, service = %service, "lookup: creating service directory.");
                InodeData::ServiceDir {
                    service,
                    children: HashMap::new(),
                }
            }
            Some(InodeData::ServiceDir { service, .. }) => {
                let service = Arc::clone(service);
                let source: Arc<str> = name.to_string_lossy().into_owned().into();
                debug!(parent, name = ?name, service = %service, source = %source, "lookup: creating source directory.");
                InodeData::SourceDir {
                    service,
                    source,
                    children: HashMap::new(),
                }
            }
            Some(InodeData::SourceDir { service, source, .. }) => {
                let service = Arc::clone(service);
                let source = Arc::clone(source);
                debug!(parent, name = ?name, service = %service, source = %source, "lookup: creating log file inode.");
                InodeData::LogFile { service, source }
            }
            // Files can't be parents; deeper nesting maps to the same SourceDir log file.
            Some(InodeData::LogFile { .. }) | None => {
                trace!(parent, name = ?name, "lookup: parent is a file or unknown inode, returning ENOTDIR.");
                return Err(libc::ENOTDIR.into());
            }
        };

        let new_ino = self.next_inode();
        trace!(parent, name = ?name, inode = new_ino, "lookup: assigned new inode.");
        let attr = new_inode_data.file_attr(new_ino);

        // Register the child in the parent's children map.
        if let Some(parent_data) = inodes.get_mut(&parent) {
            if let Some(children) = parent_data.children_mut() {
                children.insert(name.to_owned(), new_ino);
            }
        }

        inodes.insert(new_ino, new_inode_data);

        Ok(ReplyEntry {
            ttl: ATTR_TTL,
            attr,
            generation: 0,
        })
    }

    // ── getattr ──────────────────────────────────────────────────────────────
    //
    // stat(). Return attributes for any known inode, ENOENT otherwise.
    async fn getattr(&self, _req: Request, inode: u64, _fh: Option<u64>, _flags: u32) -> fuse3::Result<ReplyAttr> {
        let inodes = self.inodes.read().await;
        match inodes.get(&inode) {
            Some(data) => {
                trace!(inode, kind = ?data.file_type(), "getattr: returning attributes.");
                Ok(ReplyAttr {
                    ttl: ATTR_TTL,
                    attr: data.file_attr(inode),
                })
            }
            None => {
                trace!(inode, "getattr: inode not found.");
                Err(libc::ENOENT.into())
            }
        }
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
            let inodes = self.inodes.read().await;
            match inodes.get(&entry.attr.ino) {
                Some(InodeData::LogFile { service, source }) => (Arc::clone(service), Arc::clone(source)),
                _ => return Err(libc::EISDIR.into()),
            }
        };

        let fh = self.next_fh();
        debug!(inode = entry.attr.ino, fh, service = %service, source = %source, name = ?name, "create: opened new log file handle.");
        self.handles.write().await.insert(fh, OpenHandle::new(service, source));

        Ok(ReplyCreated {
            ttl: entry.ttl,
            attr: entry.attr,
            generation: entry.generation,
            fh,
            flags: 0,
        })
    }

    // ── open ─────────────────────────────────────────────────────────────────
    //
    // open() on an existing file. We allocate a fresh buffer regardless of
    // whether there are other openers — each file handle is independent.
    async fn open(&self, _req: Request, inode: u64, _flags: u32) -> fuse3::Result<ReplyOpen> {
        let (service, source) = {
            let inodes = self.inodes.read().await;
            match inodes.get(&inode) {
                Some(InodeData::LogFile { service, source }) => (Arc::clone(service), Arc::clone(source)),
                Some(_) => return Err(libc::EISDIR.into()),
                None => return Err(libc::ENOENT.into()),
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

        // Put the remaining (partial-line) bytes back.
        let remaining = buf.len();
        self.handles.write().await.get_mut(&fh).map(|h| h.line_buffer = buf);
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
        let inodes = self.inodes.read().await;
        let children = match inodes.get(&inode) {
            Some(data) => data.children(),
            None => return Err(libc::ENOENT.into()),
        };

        // The offset is the index into our entry list (after the mandatory . and ..).
        // The kernel uses it to resume a partial readdir.
        let mut entries: Vec<fuse3::Result<DirectoryEntry>> = Vec::new();

        // Always include . and ..
        if offset == 0 {
            entries.push(Ok(DirectoryEntry {
                inode,
                offset: 1,
                kind: FileType::Directory,
                name: OsString::from("."),
            }));
        }
        if offset <= 1 {
            entries.push(Ok(DirectoryEntry {
                inode: ROOT_INODE, // simplification: .. always points to root
                offset: 2,
                kind: FileType::Directory,
                name: OsString::from(".."),
            }));
        }

        if let Some(children) = children {
            for (idx, (name, &child_ino)) in children.iter().enumerate() {
                let entry_offset = (idx + 3) as i64; // 1-indexed, after . and ..
                if entry_offset <= offset {
                    continue;
                }
                let kind = match inodes.get(&child_ino) {
                    Some(data) => data.file_type(),
                    None => continue,
                };
                entries.push(Ok(DirectoryEntry {
                    inode: child_ino,
                    offset: entry_offset,
                    kind,
                    name: name.clone(),
                }));
            }
        }

        Ok(ReplyDirectory {
            entries: stream::iter(entries),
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
        let mut inodes = self.inodes.write().await;
        // Use a chain so the mutable borrow through get_mut is released before
        // calling inodes.remove — Rust's borrow checker requires this because
        // parent_data (and children) borrow from inodes.
        let child_ino = inodes
            .get_mut(&parent)
            .and_then(|p| p.children_mut())
            .and_then(|c| c.remove(name));
        if let Some(child_ino) = child_ino {
            debug!(parent, name = ?name, inode = child_ino, "unlink: removed log file inode.");
            inodes.remove(&child_ino);
        } else {
            trace!(parent, name = ?name, "unlink: file not found, silently succeeding.");
        }
        Ok(())
    }

    async fn rmdir(&self, _req: Request, parent: u64, name: &OsStr) -> fuse3::Result<()> {
        let mut inodes = self.inodes.write().await;
        let child_ino = inodes
            .get(&parent)
            .and_then(|p| p.children())
            .and_then(|c| c.get(name))
            .copied();

        let Some(child_ino) = child_ino else {
            trace!(parent, name = ?name, "rmdir: directory not found, silently succeeding.");
            return Ok(());
        };

        // Refuse if the directory has children (standard Unix semantics).
        if let Some(data) = inodes.get(&child_ino) {
            if data.children().map(|c| !c.is_empty()).unwrap_or(false) {
                debug!(parent, name = ?name, inode = child_ino, "rmdir: directory not empty, returning ENOTEMPTY.");
                return Err(libc::ENOTEMPTY.into());
            }
        }

        if let Some(parent_data) = inodes.get_mut(&parent) {
            if let Some(children) = parent_data.children_mut() {
                children.remove(name);
            }
        }
        debug!(parent, name = ?name, inode = child_ino, "rmdir: removed directory inode.");
        inodes.remove(&child_ino);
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
