//! Core `.perg` archive format: schema, types, writer, reader, and integrity verifier.

pub mod cold;
pub mod index_mode;
pub mod reader;
pub mod repack;
pub mod schema;
pub mod types;
pub mod verify;
pub mod writer;
pub mod zdb;
