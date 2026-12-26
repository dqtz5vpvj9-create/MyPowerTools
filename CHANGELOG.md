# Changelog

## 2.3.0

- 重做桌面首页「工作台」为直观清爽的工具箱大厅：
  - 去除空闲时的「实时任务」「需要关注」占位空框与首页「最近动态」后台轮询日志刷屏，仅在真实有任务运行或异常提醒时才浮现。
  - 首屏顶部直接提供实时搜索框与场景分类筛选（文件与图片 / 系统优化 / 健康与护眼 / 设备与网络 / 效率与AI），下方先展示「常用工具」再按场景平铺全部 16 个工具，打开即用无需来回切换。
  - 彻底清除首页与「全部工具」中 `就绪 / 可打开 / 上次读取已成功 / 打开后读取...` 等内部技术状态标签和误导性红绿点，每张卡片只保留大图标、工具名、收藏/固定标识与两行大白话功能说明。
  - 同步润色全部 16 个工具的日常中文简介（去除“服务包装器”等翻译腔），并配合 v2.2.1 放宽的 20 条侧栏「最近」LRU 与「收藏」列表，实现更顺手的桌面日常使用体验。

## 2.2.1

- 放宽左侧导航栏「最近」LRU 列表与「收藏」列表显示上限（由 5 / 8 提升至 20，与底层 20 条历史记录对齐，支持完整滚动展示全部常用工具）。

## 2.2.0

- 全面适配 CPUI 0.4.3 原生设计体系与控件规范：
  - 移除壳层（`workspace`）、系统管理（`system`）、命令面板（`palette`）、共享组件（`ui`）及远程工具网关中手写缩小的字体、控件高度、间距与 `.compact()` 覆盖，统一采用 CPUI 原生尺寸与排版尺度（14px 正文 / 12px 辅助 / 18px 标题 / 24px 页标题 / 32px 标准控件高度 / 8px 基准间距）。
  - 恢复系统管理、设置、活动与全部 16 个工具页面中主按钮、导航栏、分段选择、输入框与下拉框的原生标准尺寸，清除全库 `10–11.5px` 硬编码微字号。
  - 优化宽屏与最大化窗口排版，放宽并居中主内容区域（1360px），消除右侧大面积留白。
  - 在「设置 → 外观与显示」新增原生 CPUI「界面缩放」选项（紧凑 90% / 标准 100% / 舒适 115% / 偏大 130%），基于 `Options::zoom` 与 `ui.set_zoom` 实时生效并持久化到 `state/shell-preferences.json`，同时接入 CPUI 原生简体中文 `Locale::zh_cn()` 与 `ui.set_appearance()`（保留系统字体缩放），并校正缩放状态下的窗口尺寸记忆。

## 2.1.0

- 新增主窗口位置、尺寸与最大化状态记忆（`state/window-placement.json`），支持多屏断开自动回落可见工作区，首次打开默认居中。
- 全面恢复各工具被过度限制或移除的正常功能：
  - **输入监控**：移除打开数据库时的破坏性历史清洗 SQL；恢复默认自动采集、`privacyMode` 与 `launchAtLogin` 自由切换，以及关闭隐私模式下的真实按键、点击坐标与前台窗口标题统计。
  - **Windows UAC 提权链路**：恢复 `mpt-broker`、`nssm-manager`、`adb-forwarder`、`local-lag-cleaner`、`ime-manager` 的标准 UAC（`runas`）提权与同级平铺目录查找；恢复本机卡顿专清的一键修复与管理员文件占用归因、NSSM 自定义服务账号密码、ADB PortProxy 规则写入与 SSH 路径解析、以及 `Win + Space -> Shift` 改键开关与管理。
  - **文件互传 / 远程工具网关 / 远程通知 / 远程命令 / 豆包电脑助手 / SmartBird / XBRD / 截图 / 粘贴图片 / ScreenEase / AudioRelay / DDNS**：恢复旧版 Windows 凭据库兼容读取、启动自动接收与断网重连、手机确认指令端到端执行与二维码配对、Windows Toast 自动注册与 macOS 通知授权弹窗、SmartBird Windows 凭据库保存与自定义端口、XBRD 实时配额与自动刷新、截图随主程序自启、粘贴图片桌面通知与覆盖保存，并去除各处强制确认弹窗与输出篡改。
  - **核心宿主**：恢复历史命令成功摘要、快捷键直接触发、兼容旧版 `ServiceManager` 自启配置与旧路径自启动覆盖。
- 全面清理桌面壳层、全部 16 个工具页面与更新器中的开发/架构/防御性“黑话”，统一替换为通俗易懂的日常中文文案。

## 2.0.0

- MyPowerTools 桌面端与常驻后台服务全面迁移至原生 Rust + CPUI 实现，彻底移除 .NET 运行时依赖，显著降低静默内存与 CPU 占用。
- Windows 正式安装包升级为 10 个原生可执行文件（含 `MyPowerTools.exe`、`mpt-core.exe`、`mpt.exe`、`mpt-broker.exe`、`mpt-remap.exe`、`mpt-transfer-mcp.exe`、`mpt-web.exe`、`mpt-updater.exe`、`mpt-capture.exe`、`mpt-maintenance.exe`）与离线运行时布局，兼容从旧版 .NET 安装目录平滑升级并保留用户数据、配置与 TransferMcp 令牌。
- 新增一次性受保护维护服务登记（`MyPowerToolsMaintenance`）与可回滚升级事务，后续原生版本更新无需重复触发 UAC。
- 新增 macOS 13+ 原生 Rust 应用包（`arm64` / `x64`）、安装器与 Ed25519 签名 OTA 通道发布流程。

## 0.3.26

- 修复运行时、工具依赖和安装包边界问题，固定本轮审查后的十个工具子仓库版本，并保留已确认的远端功能变更。
- 改进命令／通知历史容量约束和日志尾部读取，合并共享实现；旧集成快照改由 Git 历史和恢复文档保留。
- 将历史与日志尾部回归合入现有 xUnit 测试项目，移除两个独立控制台测试工程及重复 CI 调用，保留对应行为覆盖。
- 修正 macOS 临时目录别名、Windows 包路径和文件句柄相关测试夹具；发布新的产品 patch 版本，使 0.3.25 客户端可识别更新。SDK 和协议版本不变。

## 0.3.12 (unreleased)

- Remote Notifications 系统通知（桌面 toast / 手机推送）不再展示消息里引用的原问题，只保留会话标题和结果；收件箱详情仍保留引用块。
- Runner 和 ServiceManager 改为无控制台的 `WinExe`：登录自启动不再弹出 Windows Terminal；用户可见入口只剩托盘。进程日志写入 `%LOCALAPPDATA%\MyPowerTools\logs\{runner,servicemanager}.jsonl`，`--once` / `--console` 仍可附着到父控制台。Dev overlay 的 Core 范围会同时覆盖 ServiceManager。
- Android Tools 模块 sidecar 改为无控制台的 `WinExe`，进程名为 `MPTAndroidTools.Runtime.exe`（runtime id `module-host`），避免 `powertoold` 被当成 ServiceManager 服务。gRPC 宿主启动 sidecar 时设置 `CreateNoWindow`。
- OTA 全量升级在替换安装目录前把工作目录挪出安装根，避免 `Directory.Move` 因 cwd 锁死而回滚。
- 全量替换还会停掉命令行指向安装目录的宿主进程（例如 DDNS 的 `pwsh -File ...\service-units\...`），并重试 `Directory.Move`。
- 点击“立即升级”会先检测正在占用安装文件的程序，只列出这些程序；确认后关闭它们，并在升级完成后重新打开。
- 安装替换前无条件结束 `adb.exe`（含 WinGet/platform-tools 的 adb server），避免它占用 `service-units\adb-forwarder.service\bin` 导致目录无法改名。
- Bootstrap 更新器在 `ota-state\bootstrap` 下重启动；升级后同时拉起 Runner 和 Shell。
- Dev overlay 不再在 OTA 成功后自动盖回 Debug；Packages 页分开显示安装底座与 `*-dev` 覆盖版本。
- `installed-release.json` 改在健康检查通过之后才写入；delta 健康检查失败默认回退全量 ZIP。
- CLI 实时转发下载进度，并把 `--channel` / `--force` / `--allow-unsigned` 映射为更新器参数。
- CI 按最近几个 stable 版本保留 OTA manifest 并生成 delta；禁止用空 delta feed 覆盖已有 Release。
- nightly 渠道改为从 GitHub Releases API 解析 prerelease 资源，不再误用 `/releases/latest`。
- 新增 Input Monitor：把 macOS 键鼠/窗口活动统计与疲劳休息提醒做成 Windows InProc 工具，Dev overlay 可通过 `-ToolId input-monitor` 热更新。
- Input Monitor 统计页按原版看板重做：四色概览卡、粒度/维度筛选、分小时热力与鼠标轨迹热力。
- 日视图始终展示鼠标轨迹热力；轨迹网格按实际采样坐标装箱，避免多屏负坐标被丢掉。
- Input Monitor 统计刷新改为 UI 线程投递，热力和应用色条使用不可变画刷，避免跨线程改界面把轨迹卡冲掉。
- 鼠标轨迹按物理显示器分图，不再把多屏拼成一张虚拟桌面热力。
- 暂停提醒一点就切换按钮文案和状态，不再等整页统计刷新才有反馈。
- Input Monitor 源码迁入独立仓库 `MyPowerTools-input-monitor`，父仓库以 submodule 引用。

## 0.3.11

- Remote Notifications 完成 DeepSeek Harness（DSH）全链路接入：DSH Stop hook
  经官方 hooks-codex 桥接进入通知队列，会话标题、session ID、最后一条助手
  消息和触发请求均随通知携带；请求以引用块顶行显示。
- 长消息全文同步：发送端不再截断正文，服务器与桌面端保存完整消息；FCM/
  UnifiedPush 只推送 3 KiB 预览并标记 `truncated`，手机 App 收到后按 ID 从
  服务器拉取完整正文并精确替换。
- chris Linux Codex 队列恢复 `--stdin-file` 支持，Codex Stop 通知通道修复。
- 桌面与手机标签提取改为行首 `[label]`，引用正文中的方括号不影响会话分组。

## 0.3.10 (unreleased)

- Remote Notifications 详情窗口支持会话串追溯：标题栏显示当前消息在会话
  中的位置（N / M），用 ←/→ 键或 Prev/Next 按钮在同会话消息间切换
  （消息需携带 session_id；详情窗口与 feed 使用同一历史存储，不再回退
  到遗留注册表数据）。
- Dev 更新脚本（Start-MyPowerTools-Dev.ps1 / update-windows-dev.ps1）：
  交换前按包清单优雅停用模块 runtime；HostControl 冒烟验证带重试；错误
  对话框在输出重定向时不再阻塞；Runner 关闭后确认无存活实例再启动新实例；
  全流程带分阶段耗时日志，单工具热更新约 1 分钟。

## 0.3.8 (unreleased)

- OTA 事务引擎新增 `-SkipDriftCheck`：dev 覆盖模式下允许覆盖 Shell/Runner
  的 Debug 构建（预期的漂移），更新系统安装版后自动重新应用 dev 覆盖，
  避免“OTA target changed after its manifest was generated”阻断。
- Paste Image 上传完成后默认向前台窗口发送 `Ctrl+Shift+V`，可在设置中修改
  该粘贴快捷键或留空关闭。

## 0.3.7 (unreleased)

- OTA 在 dev 覆盖模式（`dev-update.manifest.json`）下不再直接覆盖 dev 文件：
  `mpt ota status/check` 会标注 `mode=dev-overlay` 并提示更新将作用于系统
  安装版；`mpt ota apply` 检测到系统安装版后先更新 release 底座，再按
  `dev-update.manifest.json` 记录的仓库路径重新应用 dev 覆盖。
- DDNS 服务在未配置 DNSPod 密钥时保持静默待机（watch 只记日志、不崩溃循环），
  `mpt ddns status` 返回清晰的未配置提示。

## 0.3.6 (unreleased)

- Logs page is now functional: search, Info/Warning/Error level filter, wrap
  toggle, refresh, copy, and export. When the Runner/HostControl endpoint is
  unreachable the page falls back to the persistent JSONL/text logs under
  `%LOCALAPPDATA%\MyPowerTools\logs` instead of showing an empty shell.
- Packages & Updates (OTA) page renders even when the runtime is not running;
  OTA check/apply only require the local CLI and updater scripts.
- `mpt ota` on installs that predate the online updater now prints an
  actionable message (install a 0.3.0+ release first) instead of dumping CLI
  help text.
- Added a first-party DDNS plugin (`tools/ddns`) with Tencent DNSPod support:
  `mpt ddns status|update|list|watch`, a ServiceManager-supervised
  `ddns.service` unit that keeps `subDomain.mainDomain` A records in sync with
  the selected adapter IP, and release packaging as the `ddns` module package.

## 0.3.5 (unreleased)

- Remote Notifications detail popup closes with Escape (window key handling
  plus WebView2/WKWebView JavaScript bridge for webview-focused input).
- Added macOS release automation: CI builds `MyPowerTools-macos-arm64.zip`
  (ad-hoc signed .app bundle) and uploads it to the versioned GitHub Release.

## 0.3.4 (unreleased)

- Python runtime switched to the official 3.12 embeddable distribution
  (Python312 164 MB -> 59 MB) with site-packages configured for SmartBird
  Energy Server dependencies.
- Doubao tool/mcp/planner consolidated into one shared venv under
  `Runtimes\Doubao\.venv` (single copy of all dependencies).
- Android platform-tools trimmed to adb + its runtime DLLs (16.7 MB -> 8.5 MB).
- Inno Setup uses LZMA2/ultra64 with solid compression.
- Portable ZIP: 200 MB (original 773 MB); uncompressed layout: 479 MB.

## 0.3.3 (unreleased)

- Replaced the per-process self-contained .NET runtime copies with one shared
  runtime under `Runtime\dotnet` (host\fxr + shared frameworks). Runner, Shell,
  Cli, ServiceManager, Broker, App, WebToolHost, all Service Units, and the
  powertoold sidecar are now framework-dependent. Apphosts search the bundled
  runtime first and machine-registered .NET second; child launchers scope
  `DOTNET_ROOT` to the target process.
- Removed account-level `DOTNET_ROOT` writes from install, OTA, launch, and
  uninstall flows. Legacy values owned by MyPowerTools are migrated safely;
  user-managed values are preserved exactly.
- Added Full/Web/All Windows distributions, signed runtime component manifests,
  a small online installer, an isolated Web OTA feed, and release size gates.
- Published `nssm-manager.exe` with Native AOT and source-generated JSON metadata.
- Debug symbols are stripped from the published layout and package archives.
- Release size: uncompressed 1.78 GB -> 0.59 GB; ZIP 773 MB -> 226 MB.

## 0.3.2 (unreleased)

- Added PowerToys-style click-to-update in the Shell Packages & Updates page:
  “检查更新” runs `mpt ota check` and “立即升级” runs `mpt ota apply`; the
  page shows current/latest versions, availability, and the update result.
- Added an optional auto-apply policy: `scripts/set-ota-policy.ps1
  -EnableAutoApply` switches the daily OTA task from Check to Apply so the
  machine updates itself without any command.

## 0.3.1 (unreleased)

- Stopped `adb.exe` during Windows install replacement so service-unit
  directories are not locked by the ADB server's working directory.
- CI release automation now pushes OTA history from detached HEAD via
  `HEAD:main`, prepares Python/platform-tools/Doubao runtime caches on the
  runner, and authenticates `gh` steps with `GITHUB_TOKEN`.
- First delta release: `MyPowerTools-0.3.0-to-0.3.1.ota.zip` is generated
  from the 0.3.0 manifest stored in `ota-history/`.

## 0.3.0 (unreleased)

- Added central product versioning via `version.json` and
  `scripts/get-product-version.ps1`; release metadata, installs, and the
  Inno Setup build now consume one version source instead of hardcoded values.
- Added install-time OTA state under `%LOCALAPPDATA%\MyPowerTools\ota-state`
  with the exact release file manifest, installed-release record, and signing
  public key.
- Added release orchestration: release file manifests, cross-version delta
  packages, Ed25519-signed channel feeds, and per-package OTA feeds.
- Added `scripts/ed25519.cs`, a vendored RFC 8032 Ed25519 implementation
  validated against RFC test vectors, used for feed signing and verification.
- Added `ota-update.ps1` (check/apply/status) with feed signature
  verification, downgrade guard, delta/full selection, updater bootstrap,
  transaction apply, health checks, and full-package recovery.
- Added `package-ota-update.ps1` for independent tool package updates with
  trust validation, core minimum enforcement, and transactional replacement.
- Added `mpt ota check|apply|status` CLI entry points.
- Added a daily `MyPowerTools OTA Check` scheduled task during user service
  configuration.
- Added CI release automation: tag/nightly builds publish GitHub Releases with
  full ZIP, manifest, deltas, signed feeds, package feeds, and OTA history
  commits.
- Fixed `New-Item -Force` registry footgun that recreated the HKCU Run key and
  wiped unrelated autostart values; Run-key creation is now guarded by
  `Test-Path` in the installer, user-service configuration, updater restore,
  and dorm deployment helpers.
- Fixed `start-user-runtime.ps1` to detect the running Runner with
  `Get-Process` instead of WMI, which failed with access denied inside
  scheduled-task sessions and blocked the interactive runtime bootstrap.
- Made the daily OTA check task registration tolerant of restricted task
  contexts so runtime start never fails when re-registration is denied.

## 0.2.0

- Added .NET 10 solution structure for Runner, Avalonia Shell, Protocol, Runtime, ModuleHost, Platform Packs, Broker, Packaging, UI, CLI, and tests.
- Added typed gRPC proto generation for module and host control protocols.
- Added persistent settings, event sequence handling, command idempotency, log redaction, notification records, and command history.
- Added package schema validation, sha256 hash manifests, install/uninstall/update/rollback/repair foundations.
- Added Windows platform provider and macOS/Linux compile-ready degradation providers.
- Added Broker audit foundations for privileged, service, network, secret, and autostart actions.
- Added reusable Avalonia MPT controls and UI gate validation.
- Moved sample modules to test fixtures so production module root contains real tool modules only.
- Added HostControl-backed Avalonia Shell pages for Dashboard, Modules, Settings, Logs, Notifications, Packages, Diagnostics, command palette, broker permission prompt, and broker audit.
- Added HostControl notification and package summary RPCs.
- Added deterministic UI contract and PNG pixel snapshots through `mpt ui snapshot`.
- Added module contract validation through `mpt validate contracts`, CI, smoke, and CLI acceptance coverage.
- Added Windows CI workflow, release notes generation, and production README.
- Added Windows portable install and uninstall scripts with dry-run validation.
- Added release/update metadata generation and a Scoop package-manager manifest with hash parity checks for the Windows portable zip.
- Added cross-platform local IPC endpoint selection plus macOS/Linux degraded service providers for platform capability packs.
- Added cross-platform hotkey and privilege provider surfaces with Win32 `RegisterHotKey` on Windows, broker-required privilege behavior, and explicit macOS/Linux unsupported states.
- Added six validated module templates plus template validation script for CI and smoke checks.
- Added Shell HostControl smoke mode and upgraded the smoke script to launch Runner, verify Shell IPC, and report module/dashboard/command counts.
- Wired HostControl `QuitRunner` to the Runner host lifetime so smoke-owned Runner processes exit gracefully after Shell IPC validation.
- Added persistent module enable/disable state through Runtime, HostControl `SetModuleEnabled`, CLI `mpt module list|enable|disable`, and Shell module toggles.
- Added typed RuntimeDiagnostics HostControl IPC, Shell Diagnostics rendering, CLI `mpt diagnostics`, and Runtime/HostControl diagnostics tests.
- Added CLI package rollback through `mpt rollback`, test-isolated `--store-root`, and install/uninstall/rollback/repair acceptance coverage.
- Added local HTTP facade integration coverage for health refresh, HTTP command execution, output redaction, and log correlation.
- Added broader CLI process coverage for `mpt inspect`, `mpt package hash`, and `mpt doctor`.
- Added gRPC IPC sidecar crash-policy coverage for process replacement, log correlation, and restart limit enforcement.
- Added Windows Runner autostart provider, AutostartBroker status/enable/disable audit coverage, CLI `mpt runner autostart`, and release-root discovery for portable Runner/CLI layout.
- Added gRPC IPC runtime process diagnostics for shared runtime pools, PID/endpoint/start-limit telemetry, module membership, HostControl mapping, Shell Diagnostics rendering, CLI output, and acceptance coverage.
- Added Runtime transport cleanup on Runner and CLI shutdown so diagnostics and command probes do not leave sidecar processes behind.
- Added Runner tray infrastructure with cross-platform tray abstractions, Windows native Shell_NotifyIcon implementation, Open Shell and Quit Runner actions, unsupported-platform degradation, and Runner `--no-tray` escape hatch.
- Added HostControl-backed runtime process restart controls for gRPC IPC pools, including Runtime restart execution, Shell Diagnostics Restart action, CLI `mpt runner process restart`, and acceptance coverage.
- Added runtime process restart-policy pause/resume controls for gRPC IPC pools, including policy diagnostics, paused-pool degraded rows, Shell Diagnostics Pause/Resume actions, CLI `mpt runner process pause|resume`, HostControl IPC, and Runtime/HostControl/CLI acceptance coverage.
- Added persistent runtime process policy state under `state/runtime.process-policies.json`, source-aware policy history in RuntimeDiagnostics, Shell Diagnostics policy history rendering, CLI `process-policy` diagnostics output, and reload coverage for paused gRPC IPC pools.
- Added restart-policy maintenance windows with CLI `--until` / `--duration-minutes`, typed `expires_at` HostControl fields, Shell Diagnostics `Pause 1h`, automatic expiry recovery, and acceptance coverage for expiring gRPC IPC pools.
- Added SecretBroker-backed OS secret storage: Windows now uses Credential Manager, tests use an in-memory provider, macOS/Linux expose degraded secret providers, CLI has `mpt broker secret self-test`, and broker audit records save/read/delete without leaking secret values.
- Added typed HostControl module permission and capability requirement fields, Shell module permission sections, CLI `mpt inspect modules` permission output, and acceptance coverage for permission visibility.
- Added local package trust hooks: package manifests can declare `trust.signature`, `mpt package sign-local` writes `shared/package.signature.json`, `mpt package trust --strict` validates hash/signature metadata, and package install/repair now use the trust verifier.
- Added package trust visibility to HostControl package summaries and the Shell Packages page, including trust state, policy, signature path, and trust issue count.
- Added `mpt ui shell-snapshot` for deterministic Shell surface snapshot coverage across Dashboard, Command Palette, Settings, Module Detail, Logs, Notifications, Permission Prompt, Degraded Module, Packages, and Runtime Diagnostics.
- Added Shell HostControl connection monitoring with offline state tracking and automatic page/command/audit refresh after Runner IPC reconnection.
- Added HostControl package lifecycle operations for install, repair, uninstall, and rollback, wired them into the Shell Packages page, and excluded `.rollback` package backups from active runtime discovery.
- Added Shell HostControl event stream consumption with sequence resume, duplicate replay filtering, fault reporting, reconnect, and event-driven Shell page refresh.
- Added ModuleSupervisor health policy automation with per-module observations, consecutive failure counts, supervisor state/action, RuntimeDiagnostics/HostControl/CLI/Shell visibility, Dashboard alerts, and repeated HTTP facade outage/recovery tests.
- Added CLI `mpt runner process pause . --duration-minutes <minutes>` shorthand to select the first active RuntimeDiagnostics process pool for smoke-friendly restart-policy validation.
- Added Doubao Agent InProc controller module with planner/tool/MCP port health separation, self-test, log summary, runtime settings schema, and degraded status for partial runtime availability.
- Added SmartBird Thermostat InProc typed facade with HTTP status/events/config/log probes, brokered restart request details, settings schema, bounded event output, local path redaction, and degraded Energy Server/FNB-58/ADB diagnostics.
- Added ScreenEase Windows DDC/CI native display writer probing and explicit hardware-write application for brightness/color-temperature profile changes, with actionable unsupported-monitor diagnostics.
- Hardened `LogRouter` concurrent append behavior for parallel CLI/runtime command probes.
- Completed P8 final production closure with final audit classification, release metadata relative URLs, release hash parity, release Runner/Shell smoke, install/uninstall dry-runs, and zip hygiene verification.
- Renamed local package trust algorithm metadata to `sha256-manifest-local` and refreshed production package signatures.
- Fixed release Runner relative `--data-root` handling by normalizing `RuntimePaths` to absolute paths before InProc shadow-copy loading.
- Added release evidence semantic validation for internal path, assembly, reflection, and runtime failure markers, while allowing only documented external degraded module reasons.
- Hardened gRPC IPC cancellation so cancel requests reuse an existing initialized host and never start a fresh sidecar for a missing invocation.
- Suppressed gRPC stream cleanup exceptions after a terminal runtime-unavailable failure has already been emitted.
- Bounded AndroidTools Remote Commands shell streaming with channel capacity, event count limits, stdout/stderr byte limits, single-line byte limits, `output.truncated` events, and final truncation metadata.
