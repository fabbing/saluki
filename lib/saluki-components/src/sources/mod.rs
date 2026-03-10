//! Source implementations.

mod dogstatsd;
pub use self::dogstatsd::DogStatsDConfiguration;

mod internal_metrics;
pub use self::internal_metrics::InternalMetricsConfiguration;

mod heartbeat;
pub use self::heartbeat::HeartbeatConfiguration;

mod otlp;
pub use self::otlp::OtlpConfiguration;

#[cfg(all(target_os = "linux", feature = "fuse-log"))]
mod fuse_log;
#[cfg(all(target_os = "linux", feature = "fuse-log"))]
pub use self::fuse_log::FuseLogConfiguration;
