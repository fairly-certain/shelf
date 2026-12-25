//! CLI entry point for migrating a Setapp Paste.app backup into a Shelf store.
//!
//! Usage:
//!   shelf-migrate --source <paste-backup-dir> --dest <shelf-data-dir> [--dry-run] [--report <json>]

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use shelf_core::SystemClock;
use shelf_migrate::{
    MigrateConfig, migrate_paste_backup, repair_imported_files, repair_missing_image_thumbs,
};
use shelf_protocol::DeviceId;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            drop(writeln!(
                std::io::stderr().lock(),
                "shelf-migrate error: {msg}"
            ));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut source_dir: Option<PathBuf> = None;
    let mut dest_dir: Option<PathBuf> = None;
    let mut report_path: Option<PathBuf> = None;
    let mut device_id = String::from("local:mac");
    let mut dry_run = false;
    let mut repair_thumbs = false;
    let mut repair_files = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--source" => {
                source_dir = Some(PathBuf::from(
                    args.next().ok_or("--source requires a directory path")?,
                ));
            }
            "--dest" => {
                dest_dir = Some(PathBuf::from(
                    args.next().ok_or("--dest requires a directory path")?,
                ));
            }
            "--report" => {
                report_path = Some(PathBuf::from(
                    args.next().ok_or("--report requires a file path")?,
                ));
            }
            "--device-id" => {
                device_id = args.next().ok_or("--device-id requires a value")?;
            }
            "--dry-run" => dry_run = true,
            "--repair-thumbs" => repair_thumbs = true,
            "--repair-files" => repair_files = true,
            "-h" | "--help" => {
                let help = "Usage: shelf-migrate --source <paste-dir> --dest <shelf-dir> [--dry-run] [--report <json>] [--device-id <id>]\n       shelf-migrate --repair-files --source <paste-dir> --dest <shelf-dir> [--dry-run] [--report <json>] [--device-id <id>]\n       shelf-migrate --repair-thumbs --dest <shelf-dir>\n";
                std::io::stdout()
                    .lock()
                    .write_all(help.as_bytes())
                    .map_err(|e| e.to_string())?;
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let dest_dir = dest_dir.ok_or("missing required --dest <shelf-dir>")?;

    if repair_thumbs && repair_files {
        return Err("--repair-files and --repair-thumbs cannot be combined".into());
    }

    if repair_thumbs {
        let (repaired, skipped) = repair_missing_image_thumbs(&dest_dir, DeviceId::new(device_id))
            .map_err(|e| e.to_string())?;
        let line = format!(r#"{{"repaired":{repaired},"skipped":{skipped}}}"#);
        let mut out = std::io::stdout().lock();
        out.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        out.write_all(b"\n").map_err(|e| e.to_string())?;
        return Ok(());
    }

    let source_dir = source_dir.ok_or("missing required --source <paste-dir>")?;

    if repair_files {
        let report =
            repair_imported_files(&source_dir, &dest_dir, DeviceId::new(device_id), dry_run)
                .map_err(|e| e.to_string())?;
        let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        if let Some(path) = report_path {
            shelf_store::durable::write_atomic(&path, format!("{json}\n").as_bytes())
                .map_err(|e| e.to_string())?;
        }
        let mut out = std::io::stdout().lock();
        out.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
        out.write_all(b"\n").map_err(|e| e.to_string())?;
        return Ok(());
    }

    let config = MigrateConfig {
        source_dir,
        dest_dir,
        device_id: DeviceId::new(device_id),
        dry_run,
    };

    let clock = SystemClock;
    let report = migrate_paste_backup(&config, &clock).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;

    if let Some(path) = report_path {
        shelf_store::durable::write_atomic(&path, format!("{json}\n").as_bytes())
            .map_err(|e| e.to_string())?;
    }

    let mut out = std::io::stdout().lock();
    out.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
    out.write_all(b"\n").map_err(|e| e.to_string())?;
    Ok(())
}
