//! Read-only lossless migrator from Setapp `Paste.app` Core Data backups (`db.sqlite` +
//! `.db_SUPPORT/_EXTERNAL_DATA` + preferences plist) into `shelf-store` (Phase 2).

use serde::{Deserialize, Serialize};

/// Summary emitted after migrating or dry-running a Paste.app backup directory.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    /// Total items inspected in `ZITEMENTITY`.
    pub source_items: u64,
    /// Items written into `shelf-store`.
    pub imported_items: u64,
    /// Duplicate items collapsed via content hash.
    pub deduplicated_items: u64,
    /// Payload decode errors (must be zero for a lossless migration).
    pub decode_errors: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_migration_report_starts_clean() {
        let report = MigrationReport::default();
        assert_eq!(report.decode_errors, 0);
    }
}
