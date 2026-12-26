# ADB Forwarder ↔ `mpt-broker` Integration Contract

This document captures the exact invocation contract observed (read-only) in
`desktop/tools/adb-forwarder/` and specifies how a non-privileged host integrates it with
`mpt_broker::client::BrokerClient`.

## 1. What `desktop/tools/adb-forwarder` Currently Produces

`adb-forwarder` **never** runs `netsh interface portproxy add/delete`, never invokes UAC, and
never launches `mpt-broker.exe`. Whenever a portproxy mutation is needed (via
`adb-forwarder.portproxy.apply`, `adb-forwarder.portproxy.revert`,
`adb-forwarder.workflow.start`, or `adb-forwarder.workflow.cleanup`), it:

1. Persists a schema v2 pending request file at:
   ```text
   <MPT_DATA_ROOT>/broker-requests/<token>.json
   ```
   written atomically via temp file + hard-link (no overwrite), UTF-8 without BOM.
2. Returns `MPT_PERMISSION_REQUIRED` with `details`:
   - `requestFile`: absolute path to `<token>.json`
   - `requestToken`: 32-char lowercase hex token
   - `requestDigest`: lowercase SHA-256 hex of raw JSON file bytes
   - `expiresAt`: RFC 3339 UTC timestamp (`createdAt + 5 min`)
   - `preStateSha256`: SHA-256 hex of JSON-serialized `preconditions`
   - `actionId`: `"network.portproxy.apply"` (`action: "Ensure"`) or `"network.portproxy.remove"` (`action: "Remove"`)
   - `expectedChange`, `rollback`, `desiredMappings`, `currentRules`, `warnings`, `scope`, `reason`, `partialFailurePolicy`
3. Exposes management commands (non-elevated):
   - `adb-forwarder.broker.requests.list`: lists pending files under `<MPT_DATA_ROOT>/broker-requests/` (expired flagged via `expired: true`).
   - `adb-forwarder.broker.requests.cancel`: deletes `<token>.json` after checking reparse points below `MPT_DATA_ROOT`.
4. Prunes `.json` files older than 10 minutes on the next request creation.

## 2. Exact Pending Request JSON (`adb-forwarder/src/config.rs`)

```json
{
  "schemaVersion": 2,
  "token": "<32 lowercase hex>",
  "moduleId": "adb-forwarder",
  "createdAt": "<RFC3339 UTC>",
  "expiresAt": "<RFC3339 UTC (+5 min)>",
  "action": "Ensure | Remove",
  "actionId": "network.portproxy.apply | network.portproxy.remove",
  "scope": "...",
  "reason": "...",
  "rules": [
    {
      "listenAddress": "0.0.0.0",
      "listenPort": 15557,
      "connectAddress": "127.0.0.1",
      "connectPort": 15556
    }
  ],
  "preconditions": [
    {
      "listenAddress": "0.0.0.0",
      "listenPort": 15557,
      "exists": false,
      "connectAddress": "",
      "connectPort": 0
    }
  ],
  "preStateSha256": "<sha256(serde_json::to_vec(preconditions))>",
  "broker": {
    "name": "NetworkBroker",
    "privilegedBroker": "PrivilegedBroker",
    "delivery": "host-broker-request"
  },
  "partialFailurePolicy": "Execute rollback steps in order through NetworkBroker and append audit entries for each elevated action."
}
```

When a `plan` is supplied (`portproxy.apply` / `portproxy.revert`), five additional keys are
present: `expectedChange`, `rollback`, `desiredMappings`, `currentRules`, `warnings`.

## 3. Contract Gaps vs `mpt-broker portproxy execute-request`

`mpt-broker` intentionally **does not** weaken its strict executor envelope to accept the
pending file directly. The exact differences are:

| Field / Invariant | `desktop/tools/adb-forwarder` pending file | `mpt-broker portproxy execute-request` |
| --- | --- | --- |
| Root keys | 14–19 keys (includes `actionId`, `scope`, `reason`, `partialFailurePolicy`, optional plan fields) | Exact 10 keys only (`schemaVersion`, `token`, `moduleId`, `createdAt`, `expiresAt`, `action`, `rules`, `preconditions`, `preStateSha256`, `broker`) |
| `broker` object | `{ name, privilegedBroker, delivery: "host-broker-request" }` | Exact 2 keys: `{ path: "<abs mpt-broker.exe>", sha256: "<64 hex>" }` |
| `preStateSha256` | `sha256(serde_json::to_vec(preconditions))` (camelCase JSON) | `sha256("{norm_listen}\|{listen_port}\|{0\|1}\|{norm_connect}\|{connect_port}\n"...)` sorted canonically |
| IP normalization | `trim().to_ascii_lowercase()` only (IPv6 not canonicalized) | `IpAddr::to_string().to_ascii_lowercase()` (canonical IPv4/IPv6) |
| Rule bounds | No explicit `<= 4` cap in `create_broker_request` | Strictly `1..=4` unique listeners with safe address tokens and ports `1..=65535` |
| Directory root | `<MPT_DATA_ROOT>/broker-requests/<token>.json` | `%LOCALAPPDATA%\MyPowerTools\broker-requests\<token>.json` |
| Consumption | Caller must cancel/remove after execution | Executor atomically renames to `.claimed` and deletes on completion |

## 4. Host Integration Flow (Fail Closed)

The non-privileged host MUST bridge pending requests using `mpt_broker::client::BrokerClient`:

1. Read the pending request file path and `requestDigest` from the `MPT_PERMISSION_REQUIRED`
   response (or `adb-forwarder.broker.requests.list`).
2. Read the current live `netsh interface portproxy show v4tov4` snapshot (read-only).
3. Call:
   ```rust
   let outcome = client.execute_adb_forwarder_pending(
       Path::new(&request_file),
       &mpt_data_root,
       Some(&request_digest),
       &live_current_rules,
       cancel_flag,
   )?;
   ```
   Internally, `BrokerClient::execute_adb_forwarder_pending`:
   - Calls `AdbForwarderPendingRequest::load_and_verify` (reparse-free check, `<= 64 KiB` bound,
     strict RFC 8259 JSON, `schemaVersion == 2`, `moduleId == "adb-forwarder"`, token matches
     filename, `broker.delivery == "host-broker-request"`, `actionId` matches `action`,
     lifetime window `createdAt`/`expiresAt` valid & unexpired, `1..=4` unique safe rules,
     verifies `requestDigest` and `adb-forwarder`'s JSON `preStateSha256`).
   - Re-captures canonical `AdbPortProxyPreState` from `live_current_rules` and verifies
     equivalence against the pending request's `preconditions`.
   - Validates the sibling `mpt-broker.exe` binary (absolute, reparse-free, protected location
     or canonical user-install layout, PE GUI subsystem `2`, caller SID identity).
   - Stages a **fresh** broker-bound 10-key execution request in
     `%LOCALAPPDATA%\MyPowerTools\broker-requests\<new_token>.json` with `{ path, sha256 }` and
     canonical pipe-delimited `preStateSha256`.
   - Launches `mpt-broker.exe portproxy execute-request --request-file ... --token ... --digest ... --broker-sha256 ...`
     via `ShellExecuteExW` (`Verb = "runas"`, `SW_HIDE`, GUI process only).
   - Maps exit codes: `0` -> `AdbPortProxyOutcome::Applied`, `10` -> `AdbPortProxyOutcome::Noop`,
     anything else -> `BrokerClientError::BrokerRejected` (`1` execution/rollback failure,
     `2` invalid request, `3` claimed/busy/drift/conflict, `4` non-Windows/untrusted broker).
   - Deletes the staged execution request file and writes redacted audit entries for every
     transition (`staged`, `launched`, `succeeded` / `noop` / `uac-cancelled` / `failed`).
4. On `Ok(Applied | Noop)`, the host calls `adb-forwarder.broker.requests.cancel` with the
   original `requestToken` and prompts/triggers `adb-forwarder.workflow.start` (`retry: true`)
   or `adb-forwarder.workflow.cleanup`.

Note: on `workflow.start` retry after `Ensure`, `adb-forwarder` treats an already-present rule
as externally owned (`port_proxy_owned` remains `false`). If the host wants `adb-forwarder` to
track ownership, the `adb-forwarder` owner should add explicit receipt confirmation.

## 5. Recommended Follow-Up for `adb-forwarder` Owner (Out of Scope Here)

- Canonicalize IPv4/IPv6 addresses with `std::net::IpAddr::parse` in `model::normalize_addr`.
- Enforce the `1..=4` rule limit in `create_broker_request` (or chunk multi-rule plans into
  batches of `<= 4`).
- Keep `workflow-state.json` `port_proxy_owned` tied to an authenticated host execution receipt
  rather than relying solely on rule presence.
