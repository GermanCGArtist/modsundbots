use thiserror::Error;

#[derive(Debug, Error)]
pub enum MubError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Zip extraction error: {0}")]
    Zip(#[from] zip::result::ZipError),

    #[error("Authentication error: {0}")]
    Auth(String),

    #[error("Account not found: {0}")]
    AccountNotFound(String),

    #[error("Profile not found: {0}")]
    ProfileNotFound(String),

    #[error("Instance already running: {0}")]
    InstanceAlreadyRunning(String),

    #[error("Instance not running: {0}")]
    InstanceNotRunning(String),

    #[error("Download / verification error: {0}")]
    Download(String),

    #[error("Launcher error: {0}")]
    Launch(String),

    #[error("Archive error: {0}")]
    Archive(String),

    #[error("Archive operation cancelled")]
    ArchiveCancelled,

    #[error("Duplicate archive snapshot: {0}")]
    ArchiveDuplicate(String),

    #[error("Soho error: {0}")]
    Soho(String),

    #[error("SFTP error: {0}")]
    Sftp(String),

    #[error("Unknown SSH host key for {host}:{port} ({algorithm} {fingerprint})")]
    SftpHostKeyUnknown {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
    },

    #[error(
        "SSH host key mismatch for {host}:{port} ({algorithm}): expected {expected_fingerprint}, got {actual_fingerprint}"
    )]
    SftpHostKeyMismatch {
        host: String,
        port: u16,
        algorithm: String,
        expected_fingerprint: String,
        actual_fingerprint: String,
    },

    #[error("Update error: {0}")]
    Update(String),

    #[error("Java runtime error: {0}")]
    Java(String),

    #[error("Path resolution error: {0}")]
    Paths(String),

    #[error(
        "CurseForge file '{filename}' has third-party distribution disabled; download manually at {website_url}"
    )]
    CurseForgeDistributionRestricted {
        filename: String,
        website_url: String,
    },

    #[error("CurseForge authentication error: {0}")]
    CurseForgeAuth(String),

    #[error("Modpack error: {0}")]
    Modpack(String),

    #[error("Replay error: {0}")]
    Replay(String),

    #[error("Server provider error: {0}")]
    ServerProvider(String),
}

pub type Result<T> = std::result::Result<T, MubError>;
