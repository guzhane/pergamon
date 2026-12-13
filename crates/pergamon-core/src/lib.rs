//! Core domain types, errors, and configuration for Pergamon.

pub mod config;
pub mod downloader;
pub mod error;
pub mod library;
pub mod models;
pub mod pack;
pub mod publish;
pub mod taxonomy;
pub mod vec_sidecar;

#[cfg(test)]
mod tests {
    #[test]
    fn sqlite_has_fts5_enabled() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory sqlite");
        let enabled: i32 = conn
            .query_row(
                "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
                [],
                |row| row.get(0),
            )
            .expect("query sqlite_compileoption_used");
        assert_eq!(enabled, 1, "bundled SQLite3 must have FTS5 enabled");
    }
}
