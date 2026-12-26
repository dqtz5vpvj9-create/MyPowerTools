# `mpt-transfer-cloud`

Rust backend crate implementing the cloud/OpenList storage providers, OS credential storage, OpenList runtime lifecycle, WebDAV relay protocol, public relay shared chat queues, device-pairing deposit inbox, and assistant public room interoperability for MyPowerTools `file-transfer`.

## Public Entry Points

```rust
pub async fn execute(
    root: &std::path::Path,
    command: &str,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value>;

pub async fn run(
    root: std::path::PathBuf,
    unit: String,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()>;
```

- `root` is `MPT_DATA_ROOT`. Shared state, caches, locks, event broadcast channel, active transfer cancellations, and `OpenListRuntime` handles are isolated per canonicalized `root`.
- Pure inspection commands (`file-transfer.cloud.accounts.inspect`, `file-transfer.assistant.inspect`, `file-transfer.assistant.preferences.inspect`, `file-transfer.assistant.storage.inspect`, `file-transfer.assistant.link.preview`) perform zero network calls and do not depend on a live installation.
- Secrets (`password`, `openlist-admin`, `managed-relay`, `cloud-account-<id>`, `conversation-id`, `conversation-key`, `conversation-linked`, `private-conversation-*`, `inbox-identity`, `inbox-deposit-<peer>`) are stored via `SecretStore` (`OsSecretStore` using Windows Credential Manager with automatic chunking up to 32 KiB, macOS Keychain `SecKeychain*`, Linux `secret-tool` via stdin; `MemorySecretStore` for isolated tests).

## Owned Commands (`HANDLED_COMMANDS` / `handles_command`)

### Legacy Cloud & OpenList WebDAV
- `file-transfer.send.cloud`
- `file-transfer.cloud.list`
- `file-transfer.cloud.download`
- `file-transfer.cloud.check`
- `file-transfer.cloud.export`
- `file-transfer.cloud.import`
- `file-transfer.cancel`
- `file-transfer.openlist.start`
- `file-transfer.openlist.connect`
- `file-transfer.openlist.stop`

### Cloud Provider Accounts
- `file-transfer.cloud.accounts.inspect`
- `file-transfer.cloud.accounts.authorize.begin`
- `file-transfer.cloud.accounts.authorize.status`
- `file-transfer.cloud.accounts.authorize.cancel`
- `file-transfer.cloud.accounts.authorize.complete`
- `file-transfer.cloud.accounts.default`
- `file-transfer.cloud.accounts.pause`
- `file-transfer.cloud.accounts.disconnect`
- `file-transfer.cloud.accounts.folders`
- `file-transfer.cloud.accounts.directory`
- `file-transfer.cloud.accounts.preferences`

### Assistant Public Room
- `file-transfer.assistant.public.join`
- `file-transfer.assistant.public.leave`
- `file-transfer.assistant.public.private`

### Assistant Cloud & Relay
- `file-transfer.assistant.inspect`
- `file-transfer.assistant.send`
- `file-transfer.assistant.sync`
- `file-transfer.assistant.retry`
- `file-transfer.assistant.cancel`
- `file-transfer.assistant.open`
- `file-transfer.assistant.storage.inspect`
- `file-transfer.assistant.storage.clean`
- `file-transfer.assistant.preferences.inspect`
- `file-transfer.assistant.preferences.update`
- `file-transfer.assistant.link.export`
- `file-transfer.assistant.link.preview`
- `file-transfer.assistant.link.import`

## Background Service Units (`run`)

- `relay-receive` / `transfer-cloud.relay-receive`: Public relay long-poll loop (`/mpt/relay/v1/changes?since=N`), bounded backoff on errors, pauses on auth errors or when receiving is disabled.
- `relay-worker` / `transfer-cloud.relay-worker`: Single-flight durable `AssistantSync` queue runner driven by `Notify`.
- `inbox-receive` / `transfer-cloud.inbox-receive`: Owner long-poll loops across fixed `InboxRelays` (`tail`, `public`), serializing adoption and writing real receipts only after durable save.
- `inbox-deposit` / `transfer-cloud.inbox-deposit`: Independent deposit and receipt-confirmation loop driven by `Notify`.
- `cloud-payloads` / `transfer-cloud.cloud-payloads`: Reverse cloud payload stream worker (`GET /mpt/relay/v1/cloud/requests?deviceId=...&wait=25`), blocks indefinitely when no active cloud mappings exist.
- `all` / `transfer-cloud` / `file-transfer-cloud`: Runs all five loops concurrently and stops the managed OpenList process on cancellation.

## Integration with `file-transfer` / C05

C05 owns Tailscale direct TCP transfer (`file-transfer.send.direct`, `receive.start`/`receive.stop`, `peer.check`, `peers.remove`, `pairing`, `pair.*`, `assistant.devices`, `assistant.receive.respond`, `drop.*`).

The `file-transfer` host router should:
1. Check `mpt_transfer_cloud::handles_command(command)` and delegate matching commands to `mpt_transfer_cloud::execute(root, command, args)`.
2. For overlapping composite views (`file-transfer.inspect` and `file-transfer.assistant.inspect`), merge C05's direct listener/discovery/peer-check/pending-request fields with `CloudContext::cloud_summary_json()`, `relay_json()`, `inbox_json()`, and `assistant.inspect`.
3. When hosting a custom `SecretStore` or external Downloads publisher (e.g., Android SAF / Windows Downloads), register it once per `MPT_DATA_ROOT` via `register_context(root, RuntimeOverrides { ... })`.
4. Subscribe to `ctx.subscribe_events()` to forward `transfer.changed`, `transfer.idle`, `file-transfer.assistant.changed`, and `file-transfer.cloud.accounts.changed` events to the UI shell.

## Persisted State Compatibility

Preserves legacy file paths and camelCase JSON schemas under `MPT_DATA_ROOT`:
- `preferences.json`
- `history.json`
- `publish-pending.json`
- `relay-account.json`
- `cloud-accounts.json`
- `cloud-payloads.json`
- `own-devices.json`
- `assistant/assistant.json`, `assistant/payload/<id>/<name>`, `assistant/inbox/<id>/<name>`

Corrupted state files are never overwritten or silently reset; errors include the offending file path.

## Security & Protocol Guarantees

- Automatic HTTP redirects are disabled on all authenticated clients. WebDAV downloads follow redirects only without `Authorization`, rejecting foreign plain-HTTP hops; `PublicInboxClient` refuses all redirects outright.
- OpenList plain HTTP is restricted to loopback, Tailscale CGNAT/ULA, or the fixed trusted Tail relay host (`http://mpt-relay.tail.lixinrui000.cn`).
- Quark owner requests and anonymous share/CDN requests use strictly isolated HTTP clients and cookie jars.
- `OpenListSetup` reuses an existing account only on exact saved identity match (never claiming by `mpt-` prefix).
- Credential strings, cookies, tokens, and `mpt://` codes are redacted from error messages via `redact::redact_secrets`.
