use std::{
    fs::{self, File, OpenOptions},
    io,
    path::Path,
};

/// Persistent lock files must never be unlinked on unlock: all contenders
/// must address the same file. Dropping the handles also handles process exit.
pub struct OperationLocks {
    _directory: File,
    _user: File,
}

fn exclusive(path: &Path, conflict: &str) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    // std::fs::File::try_lock uses LockFileEx(EXCLUSIVE | FAIL_IMMEDIATELY)
    // on Windows and flock(LOCK_EX | LOCK_NB) on Unix.
    file.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::WouldBlock, conflict.to_owned())
        }
        fs::TryLockError::Error(e) => e,
    })?;
    Ok(file)
}
impl OperationLocks {
    pub fn acquire(user: &Path, sid: &str, dir: &Path) -> io::Result<Self> {
        let locks = user.join("locks");
        fs::create_dir_all(&locks)?;
        let hash = super::download_meta::hex(&inkcast_server::auth::sha256(sid.as_bytes()));
        let user = exclusive(
            &locks.join(format!("user-{hash}.lock")),
            "该用户已有部署或卸载正在进行",
        )?;
        let directory = exclusive(&dir.join(".inkcast-dir.lock"), "此目录正在更新")?;
        Ok(Self {
            _directory: directory,
            _user: user,
        })
    }
}
#[test]
fn lock_scope_and_release_on_partial_acquisition() {
    let a = super::sandbox();
    let b = super::sandbox();
    let hold = OperationLocks::acquire(&a, "A", &a).unwrap();
    assert!(OperationLocks::acquire(&a, "A", &b).is_err());
    assert!(OperationLocks::acquire(&a, "B", &a).is_err());
    assert!(OperationLocks::acquire(&a, "B", &b).is_ok());
    drop(hold);
    assert!(OperationLocks::acquire(&a, "A", &a).is_ok());
    fs::remove_dir_all(a).unwrap();
    fs::remove_dir_all(b).unwrap();
}
