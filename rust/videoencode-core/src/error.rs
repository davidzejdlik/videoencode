use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("{0}")]
    AuthError(String),

    #[error("Required tool '{tool}' was not found on PATH. {install_hint}")]
    MissingTool { tool: String, install_hint: String },

    #[error("Reed-Solomon uncorrectable error: {0}")]
    UncorrectableRS(String),

    #[error("interrupted")]
    Cancelled,

    #[error("Output file already exists: {} (pass --force to overwrite)", .0.display())]
    OverwriteRefused(PathBuf),

    #[error("File not found: {}", .0.display())]
    NotFound(PathBuf),

    #[error("{0}")]
    InvalidInput(String),

    #[error("{0}")]
    Format(String),

    #[error("{0}")]
    ProcessFailed(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl CoreError {
    pub fn is_auth_error(&self) -> bool {
        matches!(self, Self::AuthError(_))
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    pub fn is_decode_probe_miss(&self) -> bool {
        matches!(self, Self::UncorrectableRS(_) | Self::Format(_))
    }
}
