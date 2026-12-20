pub mod apk_policy;
pub mod config_diff;
pub mod download_meta;
pub mod lock;
pub mod ownership;
pub mod state;
pub mod txn;
pub mod uninstall;

#[cfg(test)]
pub(crate) fn sandbox() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("inkcast-test-{}", state::random_id().unwrap()));
    std::fs::create_dir(&path).unwrap();
    path
}
