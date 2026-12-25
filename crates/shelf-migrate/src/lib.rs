//! Read-only lossless migrator from Setapp `Paste.app` Core Data backups (`db.sqlite` +
//! `.db_SUPPORT/_EXTERNAL_DATA` + preferences plist) into `shelf-store`.

pub mod decode;
pub mod importer;
pub mod uti;

use std::path::PathBuf;

use thiserror::Error;

pub use importer::{
    FileRepairReport, MigrateConfig, MigrationReport, migrate_paste_backup, repair_imported_files,
    repair_missing_image_thumbs,
};

/// Errors produced while inspecting or migrating a Paste.app backup.
#[derive(Debug, Error)]
pub enum MigrateError {
    /// Expected Paste `db.sqlite` was not found in the source directory.
    #[error("Paste database not found at {}", .0.display())]
    MissingSource(PathBuf),
    /// Source SQLite read error.
    #[error("source sqlite error: {0}")]
    SourceSqlite(#[from] rusqlite::Error),
    /// Destination Shelf store error.
    #[error("destination store error: {0}")]
    Store(#[from] shelf_store::StoreError),
    /// Payload or plist decode failure.
    #[error("decode error: {0}")]
    Decode(String),
    /// Filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
