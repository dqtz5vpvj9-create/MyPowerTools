//! Unified Tokio service supervisor for embedded async tasks and external worker processes.
//!
//! `mpt-supervisor` implements the service-manager execution plane without gRPC or tool-specific
//! business logic:
//! - Unified lifecycle (`start`, `stop`, `restart`, `shutdown`) for embedded tasks and external workers
//! - Idempotent operations, no duplicate starts, per-unit isolation, and tool-scoped clients
//! - Nonblocking snapshots, readiness probing (`none`, `tcp`, `pipe`, `unix-socket`), and refresh
//! - Crash and panic containment with exponential restart backoff and healthy-window reset
//! - Bounded logs, monotonic lifecycle events, replay cursors, and explicit lag reporting
//! - Atomic persisted config/runtime state, dependency ordering, and activation-policy gating
//! - Breakaway/no-window external worker spawning and strict child-identity re-adoption
//!
//! # Integration Example
//!
//! ```rust
//! use std::time::Duration;
//! use mpt_supervisor::{
//!     RestartPolicy, Snapshot, Supervisor, UnitSpec, UnitState,
//! };
//! use tokio_util::sync::CancellationToken;
//!
//! # fn main() -> anyhow::Result<()> {
//! let rt = tokio::runtime::Builder::new_current_thread()
//!     .enable_all()
//!     .build()?;
//!
//! rt.block_on(async move {
//!     let specs = [
//!         UnitSpec::embedded("alpha.service", "alpha", "Alpha Service")
//!             .with_autostart(true)
//!             .with_restart_policy(RestartPolicy::new(2, Duration::from_millis(50))),
//!         UnitSpec::embedded("beta.service", "beta", "Beta Service"),
//!     ];
//!
//!     let supervisor = Supervisor::new(specs, |unit_id: String, cancel: CancellationToken| async move {
//!         let _ = unit_id;
//!         cancel.cancelled().await;
//!         Ok(())
//!     });
//!
//!     let started: Snapshot = supervisor.start("alpha.service").await?;
//!     assert_eq!(started.state, UnitState::Active);
//!     assert_eq!(started.pid, 0);
//!     assert_eq!(started.generation, 1);
//!
//!     // Idempotent start keeps the same generation.
//!     let again = supervisor.start("alpha.service").await?;
//!     assert_eq!(again.generation, started.generation);
//!
//!     // Restart increments generation for embedded units.
//!     let restarted = supervisor.restart("alpha.service").await?;
//!     assert_eq!(restarted.generation, 2);
//!
//!     // Scoped client restricts access to its own tool_id.
//!     let alpha = supervisor.scoped("alpha");
//!     assert_eq!(alpha.list().len(), 1);
//!     assert!(alpha.start("beta.service").await.is_err());
//!
//!     // Stopping one unit does not disturb others.
//!     let _beta = supervisor.start("beta.service").await?;
//!     let _ = supervisor.stop("alpha.service").await?;
//!     assert_eq!(supervisor.snapshot("beta.service")?.state, UnitState::Active);
//!
//!     supervisor.shutdown().await?;
//!     assert_eq!(supervisor.snapshot("beta.service")?.state, UnitState::Inactive);
//!     Ok::<(), anyhow::Error>(())
//! })
//! # }
//! ```

mod events;
mod logs;
pub mod process;
mod readiness;
mod store;
mod supervisor;
mod time;
mod types;

pub use events::{EventBus, EventItem, EventSubscription};
pub use logs::{LogItem, LogStore, LogSubscription, capture_stream, truncate_utf8};
pub use process::{
    find_matching_pids, process_alive, process_identity_matches, process_matches_spec,
    query_process_start_time, quote_windows_arg,
};
pub use readiness::{ProbeOutcome, wait_for_readiness};
pub use store::{
    ActivationPolicy, StateStore, UnitCatalog, expand_path, is_fully_qualified_os_path,
    is_rooted_or_posix_abs, order_by_dependencies, parse_manifest, sanitize_file_name,
    validate_unit_id, write_file_atomically,
};
pub use supervisor::{ScopedSupervisor, Supervisor};
pub use time::{format_rfc3339, now_rfc3339, parse_rfc3339, times_match, unix_millis_now};
pub use types::{
    DEFAULT_EVENT_CAPACITY, DEFAULT_LOG_CAPACITY, DEFAULT_MAX_LOG_LINE_BYTES, DEFAULT_MAX_RESTARTS,
    DEFAULT_READINESS_TIMEOUT, DEFAULT_RESTART_BACKOFF, DEFAULT_STOP_TIMEOUT,
    DEFAULT_STREAM_BUFFER, DEFAULT_TAIL_LINES, EventKind, EventsPage, LogEntry, LogLevel,
    LogStream, LogsPage, MAXIMUM_RESTART_BACKOFF, MINIMUM_HEALTHY_WINDOW, ReadinessKind,
    ReadinessProbe, ReadinessStatus, RestartPolicy, Snapshot, SupervisorConfig, SupervisorError,
    UnitEvent, UnitFactory, UnitFuture, UnitKind, UnitRuntimeState, UnitSpec, UnitState,
};
