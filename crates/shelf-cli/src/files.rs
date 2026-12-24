//! Every file `shelf` reads or writes on someone's behalf.
//!
//! - `shelf put --file` and `shelf get --out` run in the caller's shell, with the caller's reach.
//! - MCP callers get less, because a web page can talk an agent into a tool call. Reads go through
//!   [`read_offered`]. Writes only ever land in Shelf's own `exports/` folder.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, UNIX_EPOCH};

use shelf_core::{WireErrorCode, hash_bytes};
use shelf_platform::MAX_REPRESENTATION_BYTES;
use shelf_protocol::ItemId;
use shelf_store::ShelfStore;

use crate::content::extension;
use crate::ops::CmdError;

const EXPORTS_DIR: &str = "exports";
/// How long an export stays after it was last asked for.
const EXPORT_LIFETIME: Duration = Duration::from_hours(24);

fn bad_path(message: String) -> CmdError {
    CmdError::new(WireErrorCode::InvalidArgument, message)
}

fn refused(path: &Path, why: &str) -> CmdError {
    CmdError::new(
        WireErrorCode::PolicyDenied,
        format!(
            "will not read {}: {why}. Copy it somewhere ordinary first, or send text or base64",
            path.display()
        ),
    )
}

/// Reads a regular file of at most [`MAX_REPRESENTATION_BYTES`].
pub fn read(path: &Path) -> Result<Vec<u8>, CmdError> {
    let cannot = |e: std::io::Error| bad_path(format!("cannot read {}: {e}", path.display()));
    // Checked before opening because opening a named pipe would wait for a writer.
    if !fs::metadata(path).map_err(cannot)?.is_file() {
        return Err(bad_path(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    read_open(File::open(path).map_err(cannot)?, path)
}

fn read_open(file: File, path: &Path) -> Result<Vec<u8>, CmdError> {
    let limit = u64::try_from(MAX_REPRESENTATION_BYTES).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| bad_path(format!("cannot read {}: {e}", path.display())))?;
    if bytes.len() > MAX_REPRESENTATION_BYTES {
        return Err(CmdError::new(
            WireErrorCode::BlobTooLarge,
            format!(
                "{} is over the {} MiB limit",
                path.display(),
                MAX_REPRESENTATION_BYTES / (1024 * 1024)
            ),
        ));
    }
    Ok(bytes)
}

/// Reads a file an MCP caller named.
///
/// The rule: an absolute path to a regular file that is not itself a symlink, whose own name does
/// not start with a dot, and which is not in Shelf's own folder, in `~/Library`, or in any
/// dot-folder at the top of the home folder. The path is judged both as written and with symlinks
/// resolved, and folders are compared by identity, so neither a link into `~/.ssh` nor a `~/.ssh`
/// that is itself a link (as dotfile managers make) gets round it.
///
/// This stops one tool call from filing `~/.ssh/id_ed25519`, `~/.aws/credentials`, a project's
/// `.env`, a browser profile or a keychain. It does not stop an agent that has its own shell or
/// file tools, which can read those files and send the text, and it cannot know that an ordinary
/// file such as `~/Documents/passwords.txt` is private.
pub fn read_offered(
    path: &Path,
    data_dir: &Path,
    home: Option<&Path>,
) -> Result<Vec<u8>, CmdError> {
    let cannot = |e: std::io::Error| bad_path(format!("cannot read {}: {e}", path.display()));
    if !path.is_absolute() {
        return Err(bad_path(format!(
            "{} is not an absolute path",
            path.display()
        )));
    }
    if fs::symlink_metadata(path).map_err(cannot)?.is_symlink() {
        return Err(refused(path, "it is a symlink"));
    }
    let real = fs::canonicalize(path).map_err(cannot)?;
    if real.file_name().is_none_or(is_hidden) {
        return Err(refused(path, "hidden files often hold secrets"));
    }
    let private = home
        .and_then(private_folders)
        .ok_or_else(|| refused(path, "the home folder could not be read"))?;
    let shelf = identity(data_dir);
    for folder in path.ancestors().chain(real.ancestors()) {
        let Some(folder) = identity(folder) else {
            continue;
        };
        if Some(folder) == shelf {
            return Err(refused(path, "it is Shelf's own data"));
        }
        if private.contains(&folder) {
            return Err(refused(path, "apps keep keys and logins under there"));
        }
    }

    let expected = fs::symlink_metadata(&real).map_err(cannot)?;
    if !expected.is_file() {
        return Err(bad_path(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let file = File::open(&real).map_err(cannot)?;
    let opened = file.metadata().map_err(cannot)?;
    if (opened.dev(), opened.ino()) != (expected.dev(), expected.ino()) {
        return Err(refused(path, "it changed while being opened"));
    }
    read_open(file, path)
}

fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

/// What a file or folder is, whatever it is called. One folder can have several names: links, and
/// on macOS `/Users` is also `/System/Volumes/Data/Users`.
fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// `~/Library` and everything hidden at the top of the home folder, with links followed.
fn private_folders(home: &Path) -> Option<HashSet<(u64, u64)>> {
    let home = fs::canonicalize(home).ok()?;
    // A hidden link back to home or above would otherwise make every file private.
    let above: Vec<_> = home.ancestors().filter_map(identity).collect();
    let entries = fs::read_dir(&home).ok()?;
    Some(
        entries
            .flatten()
            .filter(|e| is_hidden(&e.file_name()) || e.file_name().eq_ignore_ascii_case("Library"))
            .filter_map(|e| identity(&e.path()))
            .filter(|found| !above.contains(found))
            .collect(),
    )
}

/// Writes `bytes` to `dest` in one step. Without `replace`, an existing file is never touched. Until
/// then they are beside it in a file whose name starts with `temp_prefix`.
fn write_file(
    dest: &Path,
    bytes: &[u8],
    mode: u32,
    replace: bool,
    temp_prefix: &str,
) -> std::io::Result<()> {
    let folder = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut temp = tempfile::Builder::new()
        .prefix(temp_prefix)
        .permissions(fs::Permissions::from_mode(mode))
        .tempfile_in(folder)?;
    temp.write_all(bytes)?;
    if replace {
        temp.persist(dest)
    } else {
        temp.persist_noclobber(dest)
    }
    .map(drop)
    .map_err(|e| e.error)
}

/// `shelf get --out`.
pub fn write_out(dest: &Path, bytes: &[u8], force: bool) -> Result<(), CmdError> {
    write_file(dest, bytes, 0o666, force, ".tmp").map_err(|e| {
        if e.kind() == ErrorKind::AlreadyExists {
            bad_path(format!(
                "{} already exists; add --force to replace it",
                dest.display()
            ))
        } else {
            CmdError::new(
                WireErrorCode::Internal,
                format!("cannot write {}: {e}", dest.display()),
            )
        }
    })
}

/// Writes a clip's bytes into `<data dir>/exports/` (0700, files 0600) and returns the path.
///
/// The name comes from the clip ID and type. Asking again returns the same file. If someone has
/// edited that file, it is left alone and the export gets a second name.
pub fn export(
    data_dir: &Path,
    id: ItemId,
    uti: &str,
    bytes: &[u8],
    now_ms: u64,
) -> Result<PathBuf, CmdError> {
    let failed = |e: std::io::Error| {
        CmdError::new(
            WireErrorCode::Internal,
            format!("cannot write to Shelf's exports folder: {e}"),
        )
    };
    let dir = data_dir.join(EXPORTS_DIR);
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(failed(e)),
        _ => {}
    }
    if !fs::symlink_metadata(&dir).map_err(failed)?.is_dir() {
        return Err(failed(std::io::Error::other("it is not a folder")));
    }
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(failed)?;

    let ext = extension(uti);
    let digest = hash_bytes(bytes).to_hex();
    for name in [
        format!("{id}.{ext}"),
        format!("{id}-{}.{ext}", &digest[..8]),
    ] {
        let path = dir.join(name);
        // Named after the clip from the start, so that erasing it finds what a killed process left.
        match write_file(&path, bytes, 0o600, false, &format!("{id}.")) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(failed(e)),
        }
        let ours = fs::symlink_metadata(&path)
            .is_ok_and(|m| m.is_file() && m.len() == u64::try_from(bytes.len()).unwrap_or(0));
        if ours && fs::read(&path).is_ok_and(|on_disk| on_disk == bytes) {
            // Its day starts now, also when it is asked for again.
            File::open(&path)
                .and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_millis(now_ms)))
                .map_err(failed)?;
            return Ok(path);
        }
    }
    Err(failed(std::io::Error::new(
        ErrorKind::AlreadyExists,
        format!("both names for clip {id} are taken by edited files"),
    )))
}

/// Removes exports older than a day and exports of clips that no longer exist.
///
/// Cheap when there are none. Call it after erasing clips and now and then while running.
pub fn sweep_exports(store: &ShelfStore, data_dir: &Path, now_ms: u64) {
    let now = UNIX_EPOCH + Duration::from_millis(now_ms);
    let Ok(entries) = fs::read_dir(data_dir.join(EXPORTS_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let expired = entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| {
            now.duration_since(at)
                .is_ok_and(|age| age > EXPORT_LIFETIME)
        });
        let name = entry.file_name();
        let clip = name
            .to_str()
            .and_then(|n| n.get(..36))
            .and_then(|id| ItemId::from_str(id).ok());
        let erased = clip.is_some_and(|id| {
            store
                .get_item(id)
                .is_ok_and(|item| item.is_none_or(|i| i.deleted_at_ms.is_some()))
        });
        if expired || erased {
            drop(fs::remove_file(entry.path()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_store::durable::write_atomic;

    #[test]
    fn mcp_reads_ordinary_files_and_refuses_private_ones() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let data = home.join("shelf-data");
        let plant = |relative: &str| {
            let path = root.path().join(relative);
            write_atomic(&path, b"content").unwrap();
            path
        };
        let link = |to: &str, from: &str| {
            let from = root.path().join(from);
            std::os::unix::fs::symlink(root.path().join(to), &from).unwrap();
            from
        };
        plant("home/.ssh/id_ed25519");
        plant("home/shelf-data/history.sqlite");
        // Dotfile managers keep the real folder elsewhere and link to it.
        plant("home/dotfiles/aws/credentials");
        link("home/dotfiles/aws", "home/.aws");
        // A link back to home must not make everything private.
        link("home", "home/.self");

        for allowed in [
            plant("tmp/shot.png"),
            plant("home/Desktop/shot.png"),
            // Agents work in folders like this one, inside a project rather than at the top of home.
            plant("home/code/app/.claude/worktrees/a/shot.png"),
            plant("home/code/Library/shot.png"),
        ] {
            assert_eq!(
                read_offered(&allowed, &data, Some(&home)).unwrap(),
                b"content",
                "{}",
                allowed.display()
            );
        }
        for private in [
            root.path().join("home/.ssh/id_ed25519"),
            root.path().join("home/Desktop/../.ssh/id_ed25519"),
            plant("home/Library/Keychains/login.keychain-db"),
            plant("home/code/app/.env"),
            root.path().join("home/shelf-data/history.sqlite"),
            root.path().join("home/.aws/credentials"),
            root.path().join("home/dotfiles/aws/credentials"),
            link("home/.ssh/id_ed25519", "tmp/picture.png"),
            link("home/.ssh", "tmp/folder").join("id_ed25519"),
        ] {
            let err = read_offered(&private, &data, Some(&home)).unwrap_err();
            assert_eq!(
                err.code,
                WireErrorCode::PolicyDenied,
                "{}",
                private.display()
            );
        }
        let shot = root.path().join("tmp/shot.png");
        assert!(read_offered(&shot, &data, None).is_err());
        assert!(read_offered(Path::new("tmp/shot.png"), &data, Some(&home)).is_err());
        assert!(read_offered(&root.path().join("tmp"), &data, Some(&home)).is_err());
    }

    /// `/System/Volumes/Data/Users/me` is `/Users/me` under a name that resolving symlinks keeps.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_second_name_for_the_home_folder_does_not_get_round_the_rule() {
        let home = tempfile::tempdir().unwrap();
        let real_home = fs::canonicalize(home.path()).unwrap();
        write_atomic(&real_home.join(".ssh/id_ed25519"), b"key").unwrap();
        let alias = Path::new("/System/Volumes/Data").join(real_home.strip_prefix("/").unwrap());
        assert!(alias.exists());
        let err = read_offered(
            &alias.join(".ssh/id_ed25519"),
            Path::new("/nowhere"),
            Some(home.path()),
        )
        .unwrap_err();
        assert_eq!(err.code, WireErrorCode::PolicyDenied);
    }

    const DOOMED_DIR: &str = "SHELF_TEST_DOOMED_DIR";

    fn doomed_id() -> ItemId {
        ItemId::from_unix_ms(1_766_586_000_000, [4; 10])
    }

    /// Does nothing by itself: the next test runs it in a process of its own and kills that.
    #[test]
    fn doomed_export() {
        if let Ok(dir) = std::env::var(DOOMED_DIR) {
            let bytes = vec![b'x'; 500 * 1024 * 1024];
            export(Path::new(&dir), doomed_id(), "public.png", &bytes, 1_000).unwrap();
        }
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "a real process to kill")]
    fn an_export_killed_half_way_is_named_after_its_clip() {
        let data = tempfile::tempdir().unwrap();
        let mut doomed = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "files::tests::doomed_export"])
            .env(DOOMED_DIR, data.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let written = || -> Vec<fs::DirEntry> {
            fs::read_dir(data.path().join(EXPORTS_DIR))
                .map(|entries| entries.flatten().collect())
                .unwrap_or_default()
        };
        while !written()
            .iter()
            .any(|file| file.metadata().is_ok_and(|meta| meta.len() > 1_000_000))
        {
            assert!(doomed.try_wait().unwrap().is_none(), "it finished first");
        }
        doomed.kill().unwrap();
        doomed.wait().unwrap();
        let left = written();
        assert_eq!(left.len(), 1);
        let name = left[0].file_name().into_string().unwrap();
        assert!(name.starts_with(&doomed_id().to_string()), "{name}");
        assert_ne!(name, format!("{}.png", doomed_id()));
    }

    #[test]
    fn exports_are_private_reused_and_never_replace_an_edited_file() {
        let data = tempfile::tempdir().unwrap();
        let id = ItemId::from_unix_ms(1_766_586_000_000, [4; 10]);
        let first = export(data.path(), id, "public.png", b"one", 1_000).unwrap();
        assert_eq!(
            first.file_name().unwrap().to_str().unwrap(),
            format!("{id}.png")
        );
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&first), 0o600);
        assert_eq!(mode(first.parent().unwrap()), 0o700);
        assert_eq!(
            export(data.path(), id, "public.png", b"one", 1_000).unwrap(),
            first
        );

        write_atomic(&first, b"edited by an agent").unwrap();
        let second = export(data.path(), id, "public.png", b"one", 1_000).unwrap();
        assert_ne!(second, first);
        assert_eq!(fs::read(&first).unwrap(), b"edited by an agent");
        assert_eq!(fs::read(&second).unwrap(), b"one");
    }
}
