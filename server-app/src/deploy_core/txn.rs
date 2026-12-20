use super::state::{self, Binding};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Phase {
    Staging,
    MovingOldToBak,
    MovingNewToActive,
    ActivePendingVerify,
    Committed,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Transaction {
    #[serde(flatten)]
    pub binding: Binding,
    pub phase: Phase,
    pub has_backup: bool,
}
pub const JOURNAL: &str = "runtime.txn.json";
pub const STAGE: &str = "runtime.staging";
pub const BACKUP: &str = "runtime.bak";

fn remove_tree(dir: &Path) -> io::Result<()> {
    if dir.try_exists()? {
        if dir.canonicalize()? != dir {
            return Err(io::Error::other("拒绝清理重定向的目录"));
        }
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}
impl Transaction {
    pub fn root(&self) -> &Path {
        &self.binding.canonical_install_dir
    }
    pub fn record(&mut self, phase: Phase) -> io::Result<()> {
        self.phase = phase;
        state::save(&self.root().join(JOURNAL), self)
    }
    pub fn authorize(&self, dir: &Path, sid: &str, receipt: Option<&Binding>) -> io::Result<()> {
        if self.root() != dir
            || self.binding.owner_sid != sid
            || receipt != Some(&self.binding)
            || self.binding.txn_id.is_empty()
            || self.binding.target_version.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "请使用原账户在原目录继续完成未结束的部署",
            ));
        }
        Ok(())
    }
    pub fn recover_interrupted_runtime_txn(
        &mut self,
        dir: &Path,
        sid: &str,
        receipt: Option<&Binding>,
    ) -> io::Result<Phase> {
        self.authorize(dir, sid, receipt)?;
        if matches!(self.phase, Phase::MovingOldToBak | Phase::MovingNewToActive) {
            self.rollback()?;
        }
        Ok(self.phase)
    }
    pub fn activate(&mut self, new_runtime: &Path) -> io::Result<()> {
        let active = self.root().join("runtime");
        let backup = self.root().join(BACKUP);
        if backup.try_exists()? || self.phase != Phase::Staging {
            return Err(io::Error::other("已有未处理的运行时备份或事务"));
        }
        self.has_backup = active.try_exists()?;
        if self.has_backup {
            self.record(Phase::MovingOldToBak)?;
            fs::rename(&active, backup)?;
        }
        self.record(Phase::MovingNewToActive)?;
        fs::rename(new_runtime, active)?;
        self.record(Phase::ActivePendingVerify)
    }
    pub fn rollback(&mut self) -> io::Result<()> {
        if matches!(self.phase, Phase::Committed | Phase::Staging) {
            return Ok(());
        }
        let active = self.root().join("runtime");
        let backup = self.root().join(BACKUP);
        if self.has_backup {
            if backup.try_exists()? {
                self.record(Phase::MovingOldToBak)?;
                if active.try_exists()? {
                    let failed = self.root().join(STAGE).join("failed");
                    remove_tree(&failed)?;
                    fs::rename(&active, failed)?;
                }
                fs::rename(backup, &active)?;
            } else if self.phase != Phase::MovingOldToBak || !active.try_exists()? {
                return Err(io::Error::other("升级备份缺失，保留现场"));
            }
            self.has_backup = false;
            self.record(Phase::Staging)?;
        } else if self.phase == Phase::MovingNewToActive {
            self.record(if active.try_exists()? {
                Phase::ActivePendingVerify
            } else {
                Phase::Staging
            })?;
        }
        Ok(())
    }
    /// Caller must durably clear matching user pending state and RunOnce first.
    pub fn cleanup(&self) -> io::Result<()> {
        if self.phase != Phase::Committed {
            return Err(io::Error::other("事务尚未提交"));
        }
        if self.has_backup {
            remove_tree(&self.root().join(BACKUP))?;
        }
        remove_tree(&self.root().join(STAGE))?;
        fs::remove_file(self.root().join(JOURNAL))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Transaction {
        let root = crate::deploy_core::sandbox().canonicalize().unwrap();
        fs::create_dir(root.join(STAGE)).unwrap();
        Transaction {
            binding: Binding {
                txn_id: "T".into(),
                owner_sid: "A".into(),
                canonical_install_dir: root,
                target_version: "v2".into(),
            },
            phase: Phase::Staging,
            has_backup: false,
        }
    }
    #[test]
    fn wrong_session_preserves_backup_then_owner_recovers() {
        let mut t = fixture();
        let b = t.binding.clone();
        let dir = &b.canonical_install_dir;
        fs::create_dir(dir.join(BACKUP)).unwrap();
        t.has_backup = true;
        t.record(Phase::MovingNewToActive).unwrap();
        let mut t: Transaction = state::read(&dir.join(JOURNAL)).unwrap().unwrap();
        assert!(t
            .recover_interrupted_runtime_txn(dir, "B", Some(&b))
            .is_err());
        assert!(t
            .recover_interrupted_runtime_txn(&dir.join("other"), "A", Some(&b))
            .is_err());
        for other in [
            Binding {
                txn_id: "X".into(),
                ..b.clone()
            },
            Binding {
                target_version: "v1".into(),
                ..b.clone()
            },
        ] {
            assert!(t
                .recover_interrupted_runtime_txn(dir, "A", Some(&other))
                .is_err());
        }
        assert!(dir.join(BACKUP).exists());
        assert_eq!(
            t.recover_interrupted_runtime_txn(dir, "A", Some(&b))
                .unwrap(),
            Phase::Staging
        );
        assert!(dir.join("runtime").is_dir());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn upgrade_failure_then_committed_replay() {
        let mut t = fixture();
        let b = t.binding.clone();
        let dir = &b.canonical_install_dir;
        let new = dir.join(STAGE).join("new");
        let old = dir.join("runtime");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("v1"), "old").unwrap();
        fs::create_dir(&new).unwrap();
        t.activate(&new).unwrap();
        t.rollback().unwrap();
        assert!(old.join("v1").exists());
        fs::create_dir(&new).unwrap();
        t.activate(&new).unwrap();
        t.record(Phase::Committed).unwrap();
        let mut t: Transaction = state::read(&dir.join(JOURNAL)).unwrap().unwrap();
        assert_eq!(
            t.recover_interrupted_runtime_txn(dir, "A", Some(&b))
                .unwrap(),
            Phase::Committed
        );
        t.rollback().unwrap();
        t.cleanup().unwrap();
        assert!(old.is_dir() && !old.join("v1").exists() && !dir.join(BACKUP).exists());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn fresh_install_remains_retryable() {
        let mut t = fixture();
        let new = t.root().join(STAGE).join("new");
        fs::create_dir(&new).unwrap();
        t.activate(&new).unwrap();
        t.rollback().unwrap();
        assert_eq!(t.phase, Phase::ActivePendingVerify);
        assert!(t.root().join("runtime").exists());
        fs::remove_dir_all(t.root()).unwrap();
    }
}
