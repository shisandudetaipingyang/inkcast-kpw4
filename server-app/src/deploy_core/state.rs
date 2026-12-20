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
