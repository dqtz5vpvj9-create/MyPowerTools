//! Generated gRPC protocol definitions, JSON/`google.protobuf.Struct` conversions,
//! bearer-token auth utilities, and OS-native IPC transport adapters for MyPowerTools.

/// Protocol version and default endpoint constants aligned with legacy .NET hosts.
pub const HOST_VERSION: &str = "0.2.0";
pub const MODULE_PROTOCOL_VERSION: &str = "1.0";
pub const HOST_CONTROL_PROTOCOL_VERSION: &str = "1.0";

/// Generated bindings for `mypowertools.hostcontrol.v1`.
#[allow(clippy::all, rustdoc::all)]
pub mod host {
    tonic::include_proto!("mypowertools.hostcontrol.v1");
}

/// Generated bindings for `mypowertools.servicemanager.v1`.
#[allow(clippy::all, rustdoc::all)]
pub mod service {
    tonic::include_proto!("mypowertools.servicemanager.v1");
}

/// Generated bindings for `mypowertools.module.v1`.
#[allow(clippy::all, rustdoc::all)]
pub mod module {
    tonic::include_proto!("mypowertools.module.v1");
}

pub mod auth;
pub mod ipc;
pub mod json;

pub use auth::{
    AuthTokenStore, BearerTokenClientInterceptor, BearerTokenServerInterceptor, CALLER_TOOL_HEADER,
    CallerToolInterceptor, DATA_ROOT_ENV, GENERATED_TOKEN_BYTES, HOST_CONTROL_AUTH_HEADER,
    HOST_CONTROL_TOKEN_REL_PATH, MIN_TOKEN_LEN, SERVICE_MANAGER_AUTH_HEADER,
    SERVICE_MANAGER_ENDPOINT_ENV, SERVICE_MANAGER_TOKEN_REL_PATH, caller_tool_id, generate_token,
    token_equals, verify_bearer_token,
};
pub use ipc::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_RUNNER_PIPE_NAME, DEFAULT_RUNNER_SOCKET_NAME,
    DEFAULT_SERVICE_MANAGER_PIPE_NAME, DEFAULT_SERVICE_MANAGER_SOCKET_NAME, IpcConnectInfo,
    IpcStream, connect, connect_with_timeout, default_host_control_endpoint,
    default_service_manager_endpoint, incoming, normalize_endpoint,
};
pub use json::{json_to_struct, json_to_value, struct_to_json, value_to_json};

pub mod resource_sample;
