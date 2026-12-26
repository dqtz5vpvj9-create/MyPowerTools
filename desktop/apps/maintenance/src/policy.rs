//! Only the interactive install path may request enrollment. A failed
//! health check or a damaged enrollment is never a reason to prompt again.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

pub const SERVICE: &str = "MyPowerToolsMaintenance";
pub const EXE: &str = "mpt-maintenance.exe";
pub const RECEIPT: &str = "enrolled.json";
pub const UPDATE: &str = "mpt-maintenance.pkg";
pub const FIRST_SEQUENCE: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPlan {
    Enroll,
    Reuse,
    Recover,
}

pub fn plan(installation: bool, registered: bool, receipt: bool) -> InstallPlan {
    match (installation, registered, receipt) {
        (_, true, _) => InstallPlan::Reuse,
        (true, false, false) => InstallPlan::Enroll,
        _ => InstallPlan::Recover,
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    pub schema: u32,
    pub enrolled: bool,
    pub owner: String,
    pub sequence: u64,
    pub sha256: String,
}

impl Enrollment {
    pub fn for_image(owner: &str, sequence: u64, image: &[u8]) -> Result<Self> {
        let value = Self {
            schema: 1,
            enrolled: true,
            owner: owner.to_owned(),
            sequence,
            sha256: hex::encode(Sha256::digest(image)),
        };
        value.validate()?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.enrolled && self.schema == 1 && self.sequence >= FIRST_SEQUENCE,
            "不支持的维护记录"
        );
        ensure!(valid_owner(&self.owner), "安装用户标识无效");
        ensure!(
            self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "维护记录校验码错误"
        );
        Ok(())
    }

    pub fn matches_file(&self, path: &Path) -> Result<bool> {
        self.validate()?;
        let m = path.symlink_metadata()?;
        ensure!(
            m.is_file() && m.len() <= crate::package::MAX_PACKAGE_BYTES as u64,
            "维护文件格式异常"
        );
        Ok(self.sha256 == hex::encode(Sha256::digest(std::fs::read(path)?)))
    }
}

// SIDs come from GetTokenInformation. Never interpolate free-form caller
// input into a security descriptor or a command line.
pub fn valid_owner(s: &str) -> bool {
    let Some(part) = s
        .strip_prefix("S-1-5-21-")
        .or_else(|| s.strip_prefix("S-1-12-1-"))
    else {
        return false;
    };
    let mut n = 0;
    for value in part.split('-') {
        if value.is_empty()
            || value.len() > 10
            || !value.bytes().all(|b| b.is_ascii_digit())
            || value.parse::<u32>().is_err()
        {
            return false;
        }
        n += 1;
    }
    n == 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_and_reinstalls_never_ask_a_second_time() {
        use InstallPlan::*;
        assert_eq!(plan(true, false, false), Enroll);
        assert_eq!(plan(true, true, true), Reuse);
        assert_eq!(plan(true, true, false), Reuse);
        assert_eq!(plan(true, false, true), Recover);
        for receipt in [true, false] {
            for service in [true, false] {
                assert_ne!(plan(false, service, receipt), Enroll);
            }
        }
    }

    #[test]
    fn enrollment_is_tied_to_the_installed_bytes() -> Result<()> {
        let sid = "S-1-5-21-42-8-2-1001";
        let record = Enrollment::for_image(sid, 1, b"original")?;
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join(EXE);
        std::fs::write(&file, b"original")?;
        assert!(record.matches_file(&file)?);
        std::fs::write(&file, b"modified")?;
        assert!(!record.matches_file(&file)?);
        for bad in [
            "S-1-5-18",
            "S-1-1-0",
            "S-1-5-21-1-1-1-1)(A;;GA;;;WD",
            "S-1-5-21-1-2-3-4294967296",
        ] {
            assert!(!valid_owner(bad));
        }
        Ok(())
    }
}
