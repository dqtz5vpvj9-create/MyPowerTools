//! Shared legacy identifiers, endpoints, models, prompts, and limits.

#![cfg_attr(not(feature = "backend"), allow(dead_code))]

pub const MODULE_ID: &str = "doubao-agent";
pub const MODULE_VERSION: &str = "0.3.0";
pub const CONTROLLER_UNIT_ID: &str = "doubao-agent.controller.service";
pub const CONTROLLER_PIPE_NAME: &str = "mypowertools.doubao-agent.controller";
pub const CONTROLLER_INSTANCE_TOKEN: &str = "doubao-agent-controller-v1";

pub const TOOL_SERVER_PORT: u16 = 38102;
pub const MCP_SERVER_PORT: u16 = 38080;
pub const PLANNER_PORT: u16 = 38189;
pub const SERVICE_PORTS: [u16; 3] = [TOOL_SERVER_PORT, MCP_SERVER_PORT, PLANNER_PORT];

pub const CANONICAL_PLANNER_BASE_URL: &str = "http://127.0.0.1:38189";
pub const CANONICAL_TOOL_BASE_URL: &str = "http://127.0.0.1:38102";
pub const CANONICAL_MCP_BASE_URL: &str = "http://127.0.0.1:38080";
pub const CANONICAL_MCP_SSE_URL: &str = "http://127.0.0.1:38080/sse";

pub const PLANNER_HEALTH_PATH: &str = "/health";
pub const TOOL_HEALTH_PATH: &str = "/config";
pub const MCP_HEALTH_PATH: &str = "/sse";

pub const DEFAULT_PLANNER_API_BASE_URL: &str = "https://ark.cn-beijing.volces.com/api/v3";
pub const PREFERRED_DEFAULT_MODEL_NAME: &str = "doubao-seed-2-0-lite-260428";

pub const DEFAULT_TASK_INSTRUCTION: &str =
    "打开 Edge 浏览器访问 https://example.com，等待页面加载完成后 finished(content='edge_example_loaded')。";

pub const DEFAULT_SYSTEM_PROMPT: &str =
    "你是本机 Windows VLM computer use agent。每一步必须先观察截图，基于截图完成 grounding，并返回一个可执行动作。动作坐标必须来自本轮截图和执行时获取到的坐标转换。遇到账户、安全、支付、验证码、删除、安装器确认时调用用户。";

pub const FALLBACK_MODELS: &[(&str, &str)] = &[
    ("doubao-1.5-ui-tars-250328", "Doubao-1.5-UI-TARS"),
    ("doubao-seed-2-0-lite-260428", "Doubao-Seed-2.0-Lite"),
    ("doubao-seed-2-1-turbo-260628", "Doubao-Seed-2.1-Turbo"),
    ("doubao-seed-2-1-pro-260628", "Doubao-Seed-2.1-Pro"),
];

pub const MAX_SCREENSHOT_ENCODED_CHARS: usize = 28 * 1024 * 1024;
pub const MAX_TRACE_RAW_CHARS: usize = 128 * 1024;
pub const MAX_TRACE_DETAIL_CHARS: usize = 32 * 1024;
pub const MAX_TRACE_ITEMS: usize = 64;
pub const MAX_INSTRUCTION_CHARS: usize = 10_000;
pub const MAX_SYSTEM_PROMPT_CHARS: usize = 20_000;
pub const MAX_MODEL_NAME_CHARS: usize = 200;
pub const MAX_SECRET_CHARS: usize = 8_192;
pub const MAX_REPORT_CHARS: usize = 4 * 1024 * 1024;
pub const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;

pub const DEFAULT_OVERLAY_X: i32 = 640;
pub const DEFAULT_OVERLAY_Y: i32 = 360;
pub const DEFAULT_OVERLAY_DURATION_MS: i32 = 1800;
pub const DEFAULT_OVERLAY_RADIUS: i32 = 34;
pub const MIN_OVERLAY_DURATION_MS: i32 = 200;
pub const MAX_OVERLAY_DURATION_MS: i32 = 6000;
pub const MIN_OVERLAY_RADIUS: i32 = 8;
pub const MAX_OVERLAY_RADIUS: i32 = 120;

pub const MAX_RESTART_ATTEMPTS: u32 = 4;
pub const RESTART_BACKOFF_SECS: u64 = 30;
pub const DEFAULT_PROBE_INTERVAL_MS: u64 = 3000;
pub const TASK_IDLE_TIMEOUT_SECS: u64 = 120;
pub const START_READY_TIMEOUT_SECS: u64 = 45;
pub const STOP_READY_TIMEOUT_SECS: u64 = 10;
