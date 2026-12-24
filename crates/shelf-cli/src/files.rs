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
            "will not read {}: {why}. If you made it, copy it to a temp folder first",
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
/// The rule: an absolute path to a regular file, not itself a symlink, in the home folder, or in a
/// temp folder and the user's own. That leaves out the rest of the disk: `/etc`, `/proc`, `/run`.
/// Within those two, still refused are:
///
/// - Shelf's own folder,
/// - `~/Library`, `~/snap` and every hidden folder at the top of the home folder, where apps keep
///   their logins,
/// - what a link in one of those hidden folders leads to, because dotfile managers keep the real
///   `~/.netrc` or `~/.config/gh/hosts.yml` in an ordinary folder. See [`linked_from`],
/// - folders called `.ssh`, `.config` and the like wherever they are ([`KEEPS_LOGINS`]),
/// - what belongs to a Git or Mercurial repository, because remotes and hooks hold tokens. The
///   checked-out files are fine,
/// - names that start with a dot (`.env`) or `krb5cc` (Kerberos tickets, which live in `/tmp`).
///
/// The path is judged as written, with symlinks resolved, and once more by the name the system gives
/// the file that was really opened. Files and folders are compared by identity. So a link into
/// `~/.ssh`, a `~/.ssh` that is itself a link and a folder swapped during the call all fail to get
/// round it.
///
/// It does not stop an agent that has its own shell or file tools, which can read those files and
/// send the text, and it cannot know that an ordinary file such as `~/Documents/passwords.txt`, or
/// a copy of a key in `~/backup`, is private. Other hidden folders inside a project are readable,
/// because agents work in some of them.
pub fn read_offered(
    path: &Path,
    data_dir: &Path,
    home: Option<&Path>,
) -> Result<Vec<u8>, CmdError> {
    use rustix::fs::{Mode, OFlags};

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
    let places = home
        .and_then(|home| Places::new(home, data_dir))
        .ok_or_else(|| refused(path, "the home folder could not be read"))?;
    let owner = fs::metadata(&real).map_err(cannot)?.uid();
    if let Some(why) = places.private(path).or_else(|| places.closed(&real, owner)) {
        return Err(refused(path, why));
    }

    // `NONBLOCK` because opening a named pipe would otherwise wait for a writer.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file =
        File::from(rustix::fs::open(&real, flags, Mode::empty()).map_err(|e| cannot(e.into()))?);
    let opened = file.metadata().map_err(cannot)?;
    if !opened.is_file() {
        return Err(bad_path(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if let Some(why) = places.closed(&opened_path(&file).map_err(cannot)?, opened.uid()) {
        return Err(refused(path, why));
    }
    read_open(file, path)
}

/// Where the system says an open file is.
fn opened_path(file: &File) -> std::io::Result<PathBuf> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::ffi::OsStringExt;
        let path = rustix::fs::getpath(file)?;
        Ok(std::ffi::OsString::from_vec(path.into_bytes()).into())
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        use std::os::fd::AsRawFd;
        fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }
}

fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

/// Folders that hold keys and logins wherever they are, such as in a dotfiles repository or a copy
/// of an old home folder.
const KEEPS_LOGINS: [&str; 6] = [".ssh", ".aws", ".gnupg", ".kube", ".docker", ".config"];

fn keeps_logins(folder: &Path) -> bool {
    folder
        .file_name()
        .is_some_and(|name| KEEPS_LOGINS.iter().any(|n| name.eq_ignore_ascii_case(n)))
}

/// Whether this folder is a repository itself, not the checkout of one. A bare one can have any
/// name, so it is known by what Git itself looks for.
fn is_repository(folder: &Path) -> bool {
    folder
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".hg"))
        || (folder.join("HEAD").exists()
            && folder.join("objects").is_dir()
            && folder.join("refs").is_dir())
}

/// Adds what the links in an app's folder lead to. Two levels are enough for `~/.aws/credentials`
/// and `~/.config/gh/hosts.yml`, and take well under a tenth of a second. Links to folders count
/// only on the first (`~/.config/gh`): further in, tools link to the projects they work on.
fn linked_from(folder: &Path, further_in: bool, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_symlink() && (!further_in || path.is_file()) => found.push(path),
            Ok(kind) if kind.is_dir() && !further_in => linked_from(&path, true, found),
            _ => {}
        }
    }
}

/// What a file or folder is, whatever it is called. One folder can have several names: links, and
/// on macOS `/Users` is also `/System/Volumes/Data/Users`.
fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// The folders [`read_offered`] goes by.
struct Places {
    home: Option<(u64, u64)>,
    temp: HashSet<(u64, u64)>,
    /// Where apps keep keys and logins, with links followed.
    private: HashSet<(u64, u64)>,
    shelf: Option<(u64, u64)>,
}

impl Places {
    fn new(home: &Path, data_dir: &Path) -> Option<Self> {
        let home = fs::canonicalize(home).ok()?;
        // A hidden link back to home or above would otherwise make every file private.
        let above: Vec<_> = home.ancestors().filter_map(identity).collect();
        let mut private = Vec::new();
        for entry in fs::read_dir(&home).ok()?.flatten() {
            let name = entry.file_name();
            if is_hidden(&name) {
                linked_from(&entry.path(), false, &mut private);
            } else if !name.eq_ignore_ascii_case("Library") && name != "snap" {
                continue;
            }
            private.push(entry.path());
        }
        let temp = [
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp"),
            std::env::temp_dir(),
        ];
        // A service account's home can be `/`.
        let whole_disk = identity(Path::new("/"));
        Some(Self {
            home: identity(&home).filter(|home| Some(*home) != whole_disk),
            temp: temp.iter().filter_map(|folder| identity(folder)).collect(),
            private: private
                .iter()
                .filter_map(|path| identity(path))
                .filter(|found| !above.contains(found))
                .collect(),
            shelf: identity(data_dir),
        })
    }

    /// Why a file at `path` is private, if it is.
    fn private(&self, path: &Path) -> Option<&'static str> {
        if path
            .file_name()
            .is_none_or(|name| is_hidden(name) || name.as_encoded_bytes().starts_with(b"krb5cc"))
        {
            return Some("files with such a name often hold secrets");
        }
        let mut checked_out = false;
        path.ancestors().find_map(|folder| {
            // A worktree can sit inside the bare repository it came from.
            checked_out = checked_out || folder.join(".git").exists();
            if !checked_out && is_repository(folder) {
                return Some("Git keeps tokens under there");
            }
            let found = identity(folder)?;
            if Some(found) == self.shelf {
                Some("it is Shelf's own data")
            } else if self.private.contains(&found) || keeps_logins(folder) {
                Some("apps keep keys and logins there")
            } else {
                None
            }
        })
    }

    /// Why a file whose real path is `path` may not be read, if it may not.
    fn closed(&self, path: &Path, owner: u32) -> Option<&'static str> {
        self.private(path).or_else(|| {
            let around: Vec<_> = path.ancestors().filter_map(identity).collect();
            if self.home.is_some_and(|home| around.contains(&home)) {
                None
            } else if !around.iter().any(|folder| self.temp.contains(folder)) {
                Some("it is outside the home and temp folders")
            } else if owner != rustix::process::geteuid().as_raw() {
                // Everyone shares `/tmp`.
                Some("it is someone else's")
            } else {
                None
            }
        })
    }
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
        plant("home/code/app/.git/config");
        link("home/code/app/.git", "home/code/app/gitdir");

        for allowed in [
            plant("tmp/shot.png"),
            plant("home/Desktop/shot.png"),
            // Agents work in folders like this one, inside a project rather than at the top of home.
            plant("home/code/app/.claude/worktrees/a/shot.png"),
            plant("home/code/Library/shot.png"),
            plant("home/code/app/github/snap/config"),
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
            root.path().join("home/code/app/.git/config"),
            root.path().join("home/code/app/gitdir/config"),
            plant("home/code/app/.git/modules/lib/config"),
            // macOS does not mind the case.
            plant("home/code/other/.GIT/config"),
            plant("home/snap/firefox/common/logins.json"),
            plant("tmp/krb5cc_1000"),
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

    /// Dotfile managers keep the real files in an ordinary folder and link to them one by one.
    #[test]
    fn mcp_refuses_the_real_file_behind_a_link_in_a_private_folder() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        for (real, link) in [
            ("dotfiles/netrc", ".netrc"),
            ("dotfiles/ssh/.ssh/id_ed25519", ".ssh/id_ed25519"),
            ("dotfiles/aws/credentials", ".aws/credentials"),
            ("dotfiles/gh/hosts.yml", ".config/gh/hosts.yml"),
            ("dotfiles/glab/config.yml", ".config/glab"),
            ("stow/tools/.config/gh/hosts.yml", ".config/gh2/hosts.yml"),
            // Nothing links to these, but the folder's name says enough.
            ("stow/tools/.config/hub", ".local/state/a/b/c/hub"),
            ("backup/.SSH/id_rsa", ".local/state/a/b/c/id_rsa"),
        ] {
            let (real, link) = (home.join(real), home.join(link));
            write_atomic(&real, b"key").unwrap();
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            let to = if link.ends_with("glab") {
                real.parent().unwrap()
            } else {
                &real
            };
            std::os::unix::fs::symlink(to, &link).unwrap();
            let err = read_offered(&real, Path::new("/no"), Some(&home)).unwrap_err();
            assert_eq!(err.code, WireErrorCode::PolicyDenied, "{}", real.display());
        }
        // Tools also link from deep inside their folders to the projects they work on.
        let project = home.join("code/app");
        write_atomic(&project.join("shot.png"), b"shot").unwrap();
        fs::create_dir_all(home.join(".cache/tool/runs")).unwrap();
        std::os::unix::fs::symlink(&project, home.join(".cache/tool/runs/app")).unwrap();
        assert!(read_offered(&project.join("shot.png"), Path::new("/no"), Some(&home)).is_ok());
    }

    #[test]
    fn mcp_knows_a_repository_by_what_is_in_it() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let plant = |relative: &str| {
            let path = home.join(relative);
            write_atomic(&path, b"content").unwrap();
            path
        };
        let read = |path: &Path| read_offered(path, Path::new("/no"), Some(&home));
        for repository in ["code/app/.bare", "repos/app", "code/app.git"] {
            plant(&format!("{repository}/HEAD"));
            plant(&format!("{repository}/refs/heads/main"));
            plant(&format!("{repository}/objects/pack/a.pack"));
            for private in ["config", "hooks/push"] {
                let file = plant(&format!("{repository}/{private}"));
                assert!(read(&file).is_err(), "{}", file.display());
            }
        }
        assert!(read(&plant("code/app/.hg/hgrc")).is_err());

        // A checkout may sit inside the repository it belongs to, or in a folder that is only
        // named like one.
        plant("code/app.git/feature/.git");
        for ordinary in ["code/app.git/feature/shots/a.png", "sites/me.git/a.png"] {
            assert!(read(&plant(ordinary)).is_ok(), "{ordinary}");
        }
    }

    /// These tests plant their files under the temp folder, which is itself allowed, so home and
    /// everywhere else need real files.
    #[test]
    fn mcp_reads_nothing_outside_the_home_and_temp_folders() {
        let nowhere = Path::new("/nowhere");
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(read_offered(&project.join("Cargo.toml"), nowhere, Some(project)).is_ok());

        let other_home = tempfile::tempdir().unwrap();
        let mut outside = vec![PathBuf::from("/etc/hosts")];
        if cfg!(target_os = "linux") {
            outside.push("/proc/self/environ".into());
            outside.push("/proc/self/root/proc/self/environ".into());
            outside.push("/sys/kernel/mm/transparent_hugepage/enabled".into());
        }
        // A service account's home can be `/`, which must not open the whole disk.
        for home in [other_home.path(), Path::new("/")] {
            for path in &outside {
                let err = read_offered(path, nowhere, Some(home)).unwrap_err();
                assert_eq!(err.code, WireErrorCode::PolicyDenied, "{}", path.display());
            }
        }
    }

    #[test]
    fn mcp_reads_only_the_users_own_files_from_a_shared_temp_folder() {
        let home = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(shared.path()).unwrap().join("shot.png");
        write_atomic(&path, b"shot").unwrap();
        let places = Places::new(home.path(), Path::new("/no")).unwrap();
        let me = fs::metadata(&path).unwrap().uid();
        assert_eq!(places.closed(&path, me), None);
        assert!(places.closed(&path, me + 1).is_some());
        // A container may leave root's files in a project.
        let places = Places::new(path.parent().unwrap(), Path::new("/no")).unwrap();
        assert_eq!(places.closed(&path, me + 1), None);
    }

    /// Swaps a folder with a link to `~/.ssh` as fast as it can while the file in it is read.
    #[test]
    fn swapping_a_folder_for_a_link_while_it_is_read_never_gets_a_private_file() {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root.path()).unwrap();
        let home = root.join("home");
        write_atomic(&home.join(".ssh/shot.png"), b"key").unwrap();
        write_atomic(&root.join("work/shot.png"), b"shot").unwrap();
        std::os::unix::fs::symlink(home.join(".ssh"), root.join("link")).unwrap();

        let done = AtomicBool::new(false);
        let (mut reads, mut leaks) = (0, 0);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let (a, b) = (root.join("work"), root.join("link"));
                    renameat_with(CWD, &a, CWD, &b, RenameFlags::EXCHANGE).unwrap();
                }
            });
            for _ in 0..5_000 {
                let got = read_offered(&root.join("work/shot.png"), Path::new("/no"), Some(&home));
                reads += usize::from(got.is_ok());
                leaks += usize::from(got.is_ok_and(|bytes| bytes == b"key"));
            }
            done.store(true, Ordering::Relaxed);
        });
        assert!(reads > 0);
        assert_eq!(leaks, 0);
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
        // On a busy machine it may have finished just before the kill. Then this is the export itself.
        assert!(name.starts_with(&doomed_id().to_string()), "{name}");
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
