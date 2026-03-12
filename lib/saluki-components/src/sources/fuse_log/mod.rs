mod filesystem;
mod level;

use std::path::PathBuf;

use async_trait::async_trait;
use fuse3::{raw::Session, MountOptions};
use memory_accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_config::GenericConfiguration;
use saluki_core::{
    components::{sources::*, ComponentContext},
    data_model::event::EventType,
    topology::OutputDefinition,
};
use saluki_error::{generic_error, GenericError};
use serde::Deserialize;
use tracing::{debug, error};

use filesystem::LogFuseFs;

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
