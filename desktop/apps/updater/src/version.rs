use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use crate::error::{Result, UpdaterError};

/// Strict three-part numeric version (`major.minor.patch`) matching legacy
/// `Compare-OtaVersion` and `MacInstallLogic.CompareVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OtaVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl OtaVersion {
    pub const ZERO: Self = Self {
        major: 0,
        minor: 0,
        patch: 0,
    };

    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn is_valid(value: &str) -> bool {
        Self::from_str(value).is_ok()
    }
}

impl Ord for OtaVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
    }
}

impl PartialOrd for OtaVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for OtaVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for OtaVersion {
    type Err = UpdaterError;

    fn from_str(value: &str) -> Result<Self> {
        let mut parts = value.split('.');
        let parse_part = |part: Option<&str>| -> Result<u64> {
            let text = part.ok_or_else(|| UpdaterError::InvalidVersion(value.to_owned()))?;
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(UpdaterError::InvalidVersion(value.to_owned()));
            }
            text.parse::<u64>()
                .map_err(|_| UpdaterError::InvalidVersion(value.to_owned()))
        };

        let major = parse_part(parts.next())?;
        let minor = parse_part(parts.next())?;
        let patch = parse_part(parts.next())?;
        if parts.next().is_some() {
            return Err(UpdaterError::InvalidVersion(value.to_owned()));
        }
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

/// Outcome of comparing an installed version against a feed/package version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateDecision {
    pub available: bool,
    pub reason: &'static str,
}

/// Decides whether `latest` should be installed over `current`, preventing
/// downgrades unless `force` is set. Matches `MacInstallLogic.DecideUpdate`
/// and `ota-update.ps1`.
pub fn decide_update(
    installed: bool,
    current: OtaVersion,
    latest: OtaVersion,
    force: bool,
) -> UpdateDecision {
    if !installed {
        return UpdateDecision {
            available: true,
            reason: "not-installed",
        };
    }

    match latest.cmp(&current) {
        Ordering::Greater => UpdateDecision {
            available: true,
            reason: "update-available",
        },
        Ordering::Equal if force => UpdateDecision {
            available: true,
            reason: "forced",
        },
        Ordering::Less if force => UpdateDecision {
            available: true,
            reason: "forced",
        },
        Ordering::Equal => UpdateDecision {
            available: false,
            reason: "up-to-date",
        },
        Ordering::Less => UpdateDecision {
            available: false,
            reason: "downgrade-blocked",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_numerically() {
        let parse = |s: &str| OtaVersion::from_str(s).expect("valid");
        assert_eq!(parse("1.2.3").cmp(&parse("1.2.3")), Ordering::Equal);
        assert_eq!(parse("1.2.10").cmp(&parse("1.2.9")), Ordering::Greater);
        assert_eq!(parse("0.9.9").cmp(&parse("1.0.0")), Ordering::Less);
        assert_eq!(parse("2.0.0").cmp(&parse("10.0.0")), Ordering::Less);
    }

    #[test]
    fn rejects_invalid_versions() {
        for bad in ["", "1.2", "1.2.3.4", "1.2.3-beta", "v1.2.3", "1..3", "1.a.3"] {
            assert!(OtaVersion::from_str(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn decide_update_matches_legacy_rules() {
        let v100 = OtaVersion::new(1, 0, 0);
        let v110 = OtaVersion::new(1, 1, 0);
        let v120 = OtaVersion::new(1, 2, 0);

        assert_eq!(
            decide_update(false, OtaVersion::ZERO, v100, false),
            UpdateDecision {
                available: true,
                reason: "not-installed",
            }
        );
        assert_eq!(
            decide_update(true, v100, v110, false),
            UpdateDecision {
                available: true,
                reason: "update-available",
            }
        );
        assert_eq!(
            decide_update(true, v110, v110, false),
            UpdateDecision {
                available: false,
                reason: "up-to-date",
            }
        );
        assert_eq!(
            decide_update(true, v120, v110, false),
            UpdateDecision {
                available: false,
                reason: "downgrade-blocked",
            }
        );
        assert_eq!(
            decide_update(true, v110, v110, true),
            UpdateDecision {
                available: true,
                reason: "forced",
            }
        );
        assert_eq!(
            decide_update(true, v120, v110, true),
            UpdateDecision {
                available: true,
                reason: "forced",
            }
        );
    }
}
