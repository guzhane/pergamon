//! Error types for Pergamon core operations.

/// Unified error type for `.perg` pack creation, reading, and verification.
#[derive(Debug, thiserror::Error)]
pub enum PergamonError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid .perg file: expected application_id 0x50455247, got 0x{0:08X}")]
    InvalidMagic(u32),
    #[error("unsupported .perg format version: {0}")]
    UnsupportedVersion(String),
    #[error("compression error: {0}")]
    Compression(String),
    #[error("integrity mismatch in {target}: expected {expected}, got {actual}")]
    IntegrityMismatch {
        target: String,
        expected: String,
        actual: String,
    },
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid pack: {0}")]
    InvalidPack(String),
}

/// Convenience result alias for Pergamon operations.
pub type Result<T> = std::result::Result<T, PergamonError>;
