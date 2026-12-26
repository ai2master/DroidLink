use thiserror::Error;

#[derive(Error, Debug)]
pub enum BackupError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Database error: {0}")]
    Database(String),
    #[error("Invalid changeset: {0}")]
    InvalidChangeset(String),
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Integrity check failed: {0}")]
    Integrity(String),
}

impl From<crate::db::DbError> for BackupError {
    fn from(e: crate::db::DbError) -> Self {
        BackupError::Database(e.to_string())
    }
}
