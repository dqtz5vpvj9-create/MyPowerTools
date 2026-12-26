//! Performance and memory budget definitions and full-precision policy enforcement.

use crate::json::{JsonObj, JsonValue};
use crate::model::{MIB, Platform, within_budget_f64};

/// Default background budget: 100 MiB (`mpt-core` and companion background MPT processes).
pub const DEFAULT_BACKGROUND_BUDGET_MIB: f64 = 100.0;
/// Default combined desktop budget: 160 MiB (`shell + background`).
pub const DEFAULT_DESKTOP_BUDGET_MIB: f64 = 160.0;
/// Default UI shell budget: 60 MiB (`MyPowerTools`).
pub const DEFAULT_SHELL_BUDGET_MIB: f64 = 60.0;
/// Default combined CPU budget: 1.0% of one logical core.
pub const DEFAULT_CPU_BUDGET_PERCENT: f64 = 1.0;
/// Default UI shell CPU budget: 0.1% of one logical core.
pub const DEFAULT_SHELL_CPU_BUDGET_PERCENT: f64 = 0.1;
/// Default macOS minimum observation duration: 120 seconds (per `docs/MACOS_POWER_ACCEPTANCE.md`).
pub const DEFAULT_MAC_MIN_DURATION_SECS: f64 = 120.0;
/// Default warm-up period before sampling begins: 60 seconds.
pub const DEFAULT_WARMUP_SECS: f64 = 60.0;
/// Default sampling spacing: 5 seconds.
pub const DEFAULT_INTERVAL_SECS: f64 = 5.0;

/// Configured resource budgets enforced on process-tree measurements.
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetPolicy {
    pub background_max_bytes: u64,
    pub desktop_max_bytes: u64,
    pub shell_max_bytes: u64,
    pub total_cpu_max_percent: f64,
    pub shell_cpu_max_percent: f64,
    pub mac_min_duration_secs: f64,
    pub min_warmup_secs: f64,
    /// When `true`, resident (WorkingSet/RSS) must also stay within memory budgets.
    /// Otherwise resident is always measured and reported separately, with private
    /// commit / physical footprint serving as the primary hard gate.
    pub enforce_resident: bool,
}

impl Default for BudgetPolicy {
    fn default() -> Self {
        Self {
            background_max_bytes: mib_to_bytes(DEFAULT_BACKGROUND_BUDGET_MIB),
            desktop_max_bytes: mib_to_bytes(DEFAULT_DESKTOP_BUDGET_MIB),
            shell_max_bytes: mib_to_bytes(DEFAULT_SHELL_BUDGET_MIB),
            total_cpu_max_percent: DEFAULT_CPU_BUDGET_PERCENT,
            shell_cpu_max_percent: DEFAULT_SHELL_CPU_BUDGET_PERCENT,
            mac_min_duration_secs: DEFAULT_MAC_MIN_DURATION_SECS,
            min_warmup_secs: DEFAULT_WARMUP_SECS,
            enforce_resident: false,
        }
    }
}

impl BudgetPolicy {
    /// Validates finite, positive thresholds.
    pub fn validate(&self) -> Result<(), String> {
        if self.background_max_bytes == 0
            || self.desktop_max_bytes == 0
            || self.shell_max_bytes == 0
        {
            return Err("memory budgets must be strictly positive".to_owned());
        }
        if !self.total_cpu_max_percent.is_finite() || self.total_cpu_max_percent <= 0.0 {
            return Err("total CPU budget must be a finite positive percentage".to_owned());
        }
        if !self.shell_cpu_max_percent.is_finite() || self.shell_cpu_max_percent <= 0.0 {
            return Err("shell CPU budget must be a finite positive percentage".to_owned());
        }
        if !self.mac_min_duration_secs.is_finite() || self.mac_min_duration_secs <= 0.0 {
            return Err("macOS minimum duration must be a finite positive value".to_owned());
        }
        if !self.min_warmup_secs.is_finite() || self.min_warmup_secs < 0.0 {
            return Err("minimum warm-up duration must be finite and non-negative".to_owned());
        }
        Ok(())
    }

    /// Returns `true` if this policy does not loosen any canonical release threshold.
    pub fn meets_release_limits(&self) -> bool {
        self.background_max_bytes <= mib_to_bytes(DEFAULT_BACKGROUND_BUDGET_MIB)
            && self.desktop_max_bytes <= mib_to_bytes(DEFAULT_DESKTOP_BUDGET_MIB)
            && self.shell_max_bytes <= mib_to_bytes(DEFAULT_SHELL_BUDGET_MIB)
            && within_budget_f64(self.total_cpu_max_percent, DEFAULT_CPU_BUDGET_PERCENT)
            && within_budget_f64(self.shell_cpu_max_percent, DEFAULT_SHELL_CPU_BUDGET_PERCENT)
            && self.mac_min_duration_secs >= DEFAULT_MAC_MIN_DURATION_SECS
            && self.min_warmup_secs >= DEFAULT_WARMUP_SECS
    }

    /// Minimum required timed observation window for the target platform.
    pub fn required_duration_secs(&self, platform: Platform) -> f64 {
        match platform {
            Platform::MacOs => self.mac_min_duration_secs,
            _ => self.mac_min_duration_secs,
        }
    }

    pub fn to_json(&self) -> JsonValue {
        JsonObj::new()
            .insert(
                "background_max_bytes",
                JsonValue::from_u64(self.background_max_bytes),
            )
            .insert(
                "background_max_mib",
                JsonValue::from_f64(self.background_max_bytes as f64 / MIB as f64),
            )
            .insert(
                "desktop_max_bytes",
                JsonValue::from_u64(self.desktop_max_bytes),
            )
            .insert(
                "desktop_max_mib",
                JsonValue::from_f64(self.desktop_max_bytes as f64 / MIB as f64),
            )
            .insert("shell_max_bytes", JsonValue::from_u64(self.shell_max_bytes))
            .insert(
                "shell_max_mib",
                JsonValue::from_f64(self.shell_max_bytes as f64 / MIB as f64),
            )
            .insert(
                "total_cpu_max_percent",
                JsonValue::from_f64(self.total_cpu_max_percent),
            )
            .insert(
                "shell_cpu_max_percent",
                JsonValue::from_f64(self.shell_cpu_max_percent),
            )
            .insert(
                "mac_min_duration_secs",
                JsonValue::from_f64(self.mac_min_duration_secs),
            )
            .insert(
                "min_warmup_secs",
                JsonValue::from_f64(self.min_warmup_secs),
            )
            .insert("enforce_resident", JsonValue::Bool(self.enforce_resident))
            .build()
    }
}

/// Converts MiB to bytes safely, returning 0 if non-finite or non-positive.
pub fn mib_to_bytes(mib: f64) -> u64 {
    if !mib.is_finite() || mib <= 0.0 {
        return 0;
    }
    (mib * MIB as f64).round() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_matches_contract() {
        let p = BudgetPolicy::default();
        assert_eq!(p.background_max_bytes, 100 * MIB);
        assert_eq!(p.desktop_max_bytes, 160 * MIB);
        assert_eq!(p.shell_max_bytes, 60 * MIB);
        assert_eq!(p.total_cpu_max_percent, 1.0);
        assert_eq!(p.shell_cpu_max_percent, 0.1);
        assert_eq!(p.mac_min_duration_secs, 120.0);
        assert!(p.validate().is_ok());
        assert!(p.meets_release_limits());
    }

    #[test]
    fn detects_loosened_release_limits() {
        let p = BudgetPolicy {
            background_max_bytes: 101 * MIB,
            ..BudgetPolicy::default()
        };
        assert!(!p.meets_release_limits());

        let q = BudgetPolicy {
            shell_cpu_max_percent: 0.2,
            ..BudgetPolicy::default()
        };
        assert!(!q.meets_release_limits());

        let r = BudgetPolicy {
            mac_min_duration_secs: 30.0,
            ..BudgetPolicy::default()
        };
        assert!(!r.meets_release_limits());
    }
}
