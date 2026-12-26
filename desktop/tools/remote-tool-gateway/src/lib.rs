//! MyPowerTools Remote Tool Gateway (Rust rewrite).
//!
//! - Backend (`feature = "backend"`, enabled by default): Tailscale-only HTTP/1.1 listener for
//!   `/mpt-control/v1`, per-device grants with secret-store isolation, atomic desktop confirmation
//!   workflow, invocation-id matching & audit, grant revocation, cancellation, and typed core
//!   dispatch callbacks (default fail closed).
//! - UI (`feature = "ui"`): Native Chinese CPUI `=0.4.3` compact page without global navigation.

#[cfg(feature = "backend")]
pub mod connection_code;
#[cfg(feature = "backend")]
pub mod crypto;
#[cfg(feature = "backend")]
pub mod dispatcher;
#[cfg(feature = "backend")]
pub mod http;
#[cfg(feature = "backend")]
pub mod module;
#[cfg(feature = "backend")]
pub mod policy;
#[cfg(feature = "backend")]
pub mod redaction;
#[cfg(feature = "backend")]
pub mod service;
#[cfg(feature = "backend")]
pub mod store;
#[cfg(feature = "backend")]
pub mod tailnet;
#[cfg(feature = "backend")]
pub mod wire;

#[cfg(feature = "backend")]
pub use dispatcher::{
    BoxFuture, CallbackDispatcher, CoreDispatchCallback, CoreDispatchRequest,
    CoreDispatchResponse, CoreDispatcher, EventSink, FailClosedDispatcher, GatewayError,
    HostCancellation, HostCatalog, HostCommandDescriptor, HostExecutionEvent, HostToolDescriptor,
};
#[cfg(feature = "backend")]
pub use module::{
    GatewayHandle, execute, reset_core_dispatcher, run, set_core_dispatch_callback,
    set_core_dispatcher, set_secret_store, shared_handle, shutdown,
};
#[cfg(feature = "backend")]
pub use service::{ChangeListener, RemoteToolGatewayOptions, RemoteToolGatewayService};
#[cfg(feature = "backend")]
pub use store::{
    AuditStore, GatewayAuditEntry, GatewayGrant, GrantStore, InMemorySecretStore, InvocationRecord,
    InvocationStore, LocalFileSecretStore, SecretStore, UnavailableSecretStore,
};

#[cfg(feature = "ui")]
mod qr;
#[cfg(feature = "ui")]
pub mod ui;
