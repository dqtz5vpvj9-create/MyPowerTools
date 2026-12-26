use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::codex_quota::{CodexQuotaSnapshot, CodexQuotaWindow};
use crate::time_util::{format_beijing_datetime, redact_sensitive, unix_secs, write_atomic};

const SEND_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MailConfig {
    #[serde(alias = "enabled")]
    pub enabled: bool,
    #[serde(alias = "recipient")]
    pub recipient: String,
    #[serde(alias = "cliPath")]
    pub cli_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MailNotice {
    #[serde(alias = "subject")]
    pub subject: String,
    #[serde(alias = "body")]
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MailState {
    #[serde(default, alias = "previous")]
    pub previous: Option<CodexQuotaSnapshot>,
    #[serde(
        alias = "ObservedAt",
        alias = "observedAt",
        alias = "observedAtEpoch",
        deserialize_with = "deserialize_epoch_or_iso"
    )]
    pub observed_at_epoch: i64,
    #[serde(default, alias = "pending")]
    pub pending: Vec<MailNotice>,
}

fn deserialize_epoch_or_iso<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| serde::de::Error::custom("invalid ObservedAt integer")),
        Value::String(s) => crate::time_util::parse_rfc3339(&s)
            .map(unix_secs)
            .or_else(|| s.trim().parse::<i64>().ok())
            .ok_or_else(|| serde::de::Error::custom("invalid ObservedAt timestamp")),
        _ => Err(serde::de::Error::custom("invalid ObservedAt type")),
    }
}

/// Detects quota resets or recoveries matching `QuotaResetMail.Detect` exactly.
pub fn detect_reset_changes(
    previous: &CodexQuotaSnapshot,
    current: &CodexQuotaSnapshot,
    now: SystemTime,
) -> Vec<String> {
    let now_epoch = unix_secs(now);
    let mut changes = Vec::new();
    check_window(
        "短周期额度",
        previous.short_window.as_ref(),
        current.short_window.as_ref(),
        now_epoch,
        &mut changes,
    );
    check_window(
        "每周额度",
        previous.weekly_window.as_ref(),
        current.weekly_window.as_ref(),
        now_epoch,
        &mut changes,
    );
    changes
}

fn check_window(
    name: &str,
    before: Option<&CodexQuotaWindow>,
    after: Option<&CodexQuotaWindow>,
    now_epoch: i64,
    changes: &mut Vec<String>,
) {
    let (Some(before), Some(after)) = (before, after) else {
        return;
    };
    if before.window_minutes != after.window_minutes {
        return;
    }
    if !before.used_percent.is_finite()
        || !after.used_percent.is_finite()
        || !(0.0..=100.0).contains(&before.used_percent)
        || !(0.0..=100.0).contains(&after.used_percent)
    {
        return;
    }

    let renewed = match (before.resets_at_epoch, after.resets_at_epoch) {
        (Some(old_reset), Some(new_reset)) => {
            old_reset <= now_epoch && new_reset > now_epoch && new_reset > old_reset
        }
        _ => false,
    };
    let recovered = after.used_percent < before.used_percent;
    if !renewed && !recovered {
        return;
    }
    let reason = if renewed {
        "周期重置"
    } else {
        "检测到额度恢复（提前重置或额度调整）"
    };
    changes.push(format!(
        "{name}：{reason}；剩余 {}% → {}%。",
        before.remaining_percent(),
        after.remaining_percent()
    ));
}

pub struct QuotaResetMail {
    data_root: PathBuf,
}

impl QuotaResetMail {
    pub fn new(data_root: PathBuf) -> Self {
        Self { data_root }
    }

    pub async fn observe_async(
        &self,
        current: &CodexQuotaSnapshot,
        now: SystemTime,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.observe_with_sender(current, now, cancel, |cfg, msg, token| {
            let (cfg, msg, token) = (cfg.clone(), msg.clone(), token.clone());
            async move { send_via_cli(&cfg, &msg, &token).await }
        })
            .await
    }

    pub async fn observe_with_sender<F, Fut>(
        &self,
        current: &CodexQuotaSnapshot,
        now: SystemTime,
        cancel: &CancellationToken,
        mut sender: F,
    ) -> Result<()>
    where
        F: FnMut(&MailConfig, &MailNotice, &CancellationToken) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let config_path = self.data_root.join("codex-reset-mail.json");
        if !config_path.is_file() {
            return Ok(());
        }
        let raw_cfg = std::fs::read_to_string(&config_path)
            .with_context(|| format!("Failed to read {}", config_path.display()))?;
        let config: MailConfig = serde_json::from_str(raw_cfg.trim_start_matches('\u{feff}'))
            .context("Invalid codex-reset-mail.json")?;
        if !config.enabled
            || config.recipient.trim().is_empty()
            || config.cli_path.trim().is_empty()
        {
            return Ok(());
        }

        let state_path = self.data_root.join("codex-reset-mail-state.json");
        let now_epoch = unix_secs(now);
        let mut state = if state_path.is_file() {
            let raw_state = std::fs::read_to_string(&state_path)
                .with_context(|| format!("Failed to read {}", state_path.display()))?;
            serde_json::from_str::<MailState>(raw_state.trim_start_matches('\u{feff}'))
                .context("Invalid reset mail state")?
        } else {
            MailState {
                previous: None,
                observed_at_epoch: now_epoch,
                pending: Vec::new(),
            }
        };

        if now_epoch <= state.observed_at_epoch && state.previous.is_some() {
            return Ok(());
        }

        if let Some(prev) = &state.previous {
            let changes = detect_reset_changes(prev, current, now);
            if !changes.is_empty() {
                let beijing = format_beijing_datetime(now);
                state.pending.push(MailNotice {
                    subject: "Codex 额度重置提醒".to_string(),
                    body: format!(
                        "检测时间：{beijing}（北京时间）\n\n{}\n\n额度数据来自本机 Codex 额度监视。",
                        changes.join("\n")
                    ),
                });
            }
        }

        // Persist baseline and outbox together BEFORE attempting delivery.
        state.previous = Some(current.clone());
        state.observed_at_epoch = now_epoch;
        save_state(&state_path, &state)?;

        while let Some(notice) = state.pending.first().cloned() {
            sender(&config, &notice, cancel).await.map_err(|err| {
                anyhow::anyhow!(
                    "{}",
                    redact_sensitive(&err.to_string(), &[config.recipient.trim()])
                )
            })?;
            state.pending.remove(0);
            save_state(&state_path, &state)?;
        }

        Ok(())
    }
}

fn save_state(path: &std::path::Path, state: &MailState) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(state).context("Failed to serialize reset mail state")?;
    write_atomic(path, &bytes)
}

async fn send_via_cli(
    config: &MailConfig,
    notice: &MailNotice,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut cmd = tokio::process::Command::new(config.cli_path.trim());
    cmd.args([
        "message",
        "+send",
        "--to",
        config.recipient.trim(),
        "--subject",
        &notice.subject,
        "--body",
        &notice.body,
        "--confirmed",
    ])
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let mut child = cmd.spawn().context("Cannot start mail CLI")?;
    let mut stdout = child.stdout.take().context("Mail CLI stdout missing")?;
    let mut stderr = child.stderr.take().context("Mail CLI stderr missing")?;

    let wait_output = async {
        let mut out_bytes = Vec::new();
        let mut err_bytes = Vec::new();
        let (out_res, err_res, status_res) = tokio::join!(
            stdout.read_to_end(&mut out_bytes),
            stderr.read_to_end(&mut err_bytes),
            child.wait()
        );
        out_res?;
        err_res?;
        let status = status_res?;
        if !status.success() {
            bail!("Mail CLI exit code {}", status.code().unwrap_or(-1));
        }
        let parsed: Value =
            serde_json::from_slice(&out_bytes).context("Mail CLI returned invalid JSON")?;
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            bail!("Mail CLI did not confirm delivery");
        }
        Ok(())
    };

    let res = tokio::select! {
        _ = cancel.cancelled() => Err(anyhow::anyhow!("Mail CLI cancelled")),
        timed = tokio::time::timeout(SEND_TIMEOUT, wait_output) => match timed {
            Ok(inner) => inner,
            Err(_) => Err(anyhow::anyhow!("Mail CLI timed out")),
        }
    };

    if res.is_err() {
        let _ = child.kill().await;
    }
    res
}
