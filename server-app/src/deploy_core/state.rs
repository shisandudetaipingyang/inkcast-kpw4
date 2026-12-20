#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeploymentState {
    #[default]
    Idle,
    Checking,
    Downloading,
    Verifying,
    Extracting,
    Configuring,
    NeedsReboot,
    Importing,
    Starting,
    Ready,
    Uninstalling,
    Failed,
}

impl DeploymentState {
    pub fn busy(self) -> bool {
        !matches!(
            self,
            Self::Idle | Self::Ready | Self::Failed | Self::NeedsReboot
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub attempt: u8,
    pub max_attempts: u8,
}

#[derive(Clone, Debug, Default)]
pub struct DeploymentStatus {
    pub state: DeploymentState,
    pub progress: Option<DownloadProgress>,
    pub stage_message: String,
    pub last_error: Option<String>,
}

impl DeploymentStatus {
    pub fn stage(state: DeploymentState, message: &str) -> Self {
        Self {
            state,
            progress: None,
            stage_message: message.into(),
            last_error: (state == DeploymentState::Failed).then(|| message.to_owned()),
        }
    }
}

use super::config_diff::ConfigRecord;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub const DISTRO: &str = "InkCast-Redroid";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Binding {
    pub txn_id: String,
    pub owner_sid: String,
    pub canonical_install_dir: PathBuf,
    pub target_version: String,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Completed {
    Prepared,
    RebootRequired,
    Configured,
    Imported,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingResume {
    #[serde(flatten)]
    pub binding: Binding,
    pub completed_phase: Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstallState {
    pub schema_version: u32,
    pub instance_id: String,
    pub owner_sid: String,
    pub app_version: String,
    pub install_dir: PathBuf,
    pub wsl_distro: String,
    pub wsl_data_dir: PathBuf,
    pub kernel_path: PathBuf,
    pub firewall_rules: Vec<String>,
    pub wslconfig: ConfigRecord,
    pub pending_resume: Option<PendingResume>,
    // Retained for recovery if power fails after pending_resume is cleared.
    pub last_commit: Option<Binding>,
    pub registered: bool,
    pub provisioned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeVersion {
    pub config_version: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MachineState {
    pub schema_version: u32,
    pub registered_sids: BTreeSet<String>,
    pub needs_repair: bool,
    pub last_error: Option<String>,
}

impl MachineState {
    pub fn unregister(&mut self, sid: &str) -> bool {
        self.schema_version == 1
            && !self.needs_repair
            && self.registered_sids.remove(sid)
            && self.registered_sids.is_empty()
    }
}

pub fn random_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    inkcast_server::auth::fill_csprng(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub fn read<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(bytes.strip_prefix(&[239, 187, 191]).unwrap_or(&bytes))
            .map(Some)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {e}", path.display()),
                )
            }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn save(path: &Path, value: &impl Serialize) -> io::Result<()> {
    atomic_write(path, &serde_json::to_vec_pretty(value)?)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", random_id()?));
    let mut f = fs::File::create_new(&temp)?;
    let result = (|| {
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_resources_require_valid_last_registration() {
        let mut m:MachineState=serde_json::from_str(r#"{"schema_version":1,"registered_sids":["A","B","A"],"needs_repair":false,"last_error":null}"#).unwrap();
        assert_eq!(m.registered_sids.len(), 2);
        assert!(!m.unregister("A"));
        assert!(!m.unregister("A"));
        m.needs_repair = true;
        assert!(!m.unregister("B"));
        m.needs_repair = false;
        assert!(m.unregister("B"));
        assert!(serde_json::from_str::<MachineState>("{}").is_err());
    }
}
