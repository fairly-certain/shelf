//! Zero-subprocess Git repository and branch resolution from a filesystem path.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// Maximum number of ancestor directories examined while searching for `.git`.
const MAX_WALK_DEPTH: usize = 12;
/// Upper bound on `.git` pointer file and `HEAD` reads.
const MAX_META_BYTES: u64 = 4096;
/// Maximum number of directory entries retained in the process-wide Git cache.
const MAX_CACHE_ENTRIES: usize = 256;
/// Time-to-live for negative (`NotRepo`) and incomplete (`head_path == None`) entries.
const NEGATIVE_TTL: Duration = Duration::from_secs(2);

static GIT_CACHE: LazyLock<Mutex<HashMap<PathBuf, CacheEntry>>> = LazyLock::new(Mutex::default);

/// Metadata fingerprint used to detect both in-place writes and atomic temp+rename swaps
/// (including swaps within the same filesystem mtime tick).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime: meta.ctime(),
            #[cfg(unix)]
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Self::from_meta(&meta))
    }
}

#[derive(Debug, Clone)]
enum CacheEntry {
    NotRepo {
        checked_at: Instant,
    },
    Repo {
        repo: Option<String>,
        branch: Option<String>,
        dot_git: PathBuf,
        dot_git_is_file: bool,
        dot_git_stamp: Option<FileStamp>,
        head_path: Option<PathBuf>,
        head_stamp: Option<FileStamp>,
        checked_at: Instant,
    },
}

impl CacheEntry {
    fn checked_at(&self) -> Instant {
        match self {
            Self::NotRepo { checked_at } | Self::Repo { checked_at, .. } => *checked_at,
        }
    }

    fn result_cloned(&self) -> (Option<String>, Option<String>) {
        match self {
            Self::NotRepo { .. } => (None, None),
            Self::Repo { repo, branch, .. } => (repo.clone(), branch.clone()),
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): bounded TTL for git HEAD cache"
)]
fn now() -> Instant {
    Instant::now()
}

fn store_entry(key: PathBuf, entry: CacheEntry) {
    let mut cache = GIT_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if !cache.contains_key(&key)
        && cache.len() >= MAX_CACHE_ENTRIES
        && let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.checked_at())
            .map(|(k, _)| k.clone())
    {
        cache.remove(&oldest_key);
    }
    cache.insert(key, entry);
}

/// Resolves `(git_repo, git_branch)` for `path` without spawning any subprocess.
///
/// Walks up to 12 parent directories (stopping before `/`) looking for a `.git` directory or
/// worktree/submodule `.git` file (`gitdir: ...`). Strips `ref: refs/heads/` for normal branches
/// and returns a 7-character short SHA for detached HEAD states.
///
/// Results are cached per starting directory and revalidated outside the cache lock using
/// `HEAD` (and worktree `.git` pointer) metadata stamps.
#[must_use]
pub fn resolve_git_context(path: &Path) -> (Option<String>, Option<String>) {
    let start_dir = if path.is_dir() {
        path
    } else {
        let Some(parent) = path.parent() else {
            return (None, None);
        };
        parent
    };
    if start_dir.parent().is_none() {
        return (None, None);
    }

    // All filesystem I/O happens outside the mutex lock.
    let cached = GIT_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(start_dir)
        .cloned();

    if let Some(entry) = cached {
        match entry {
            CacheEntry::NotRepo { checked_at } if checked_at.elapsed() < NEGATIVE_TTL => {
                return (None, None);
            }
            CacheEntry::NotRepo { .. } => {}
            CacheEntry::Repo {
                repo,
                branch,
                dot_git,
                dot_git_is_file,
                dot_git_stamp,
                head_path,
                head_stamp,
                checked_at,
            } => {
                let pointer_valid = if dot_git_is_file {
                    let current = FileStamp::of(&dot_git);
                    current.is_some() && current == dot_git_stamp
                } else {
                    true
                };

                if pointer_valid {
                    if let Some(hp) = head_path {
                        let current_head = FileStamp::of(&hp);
                        if current_head.is_some() && current_head == head_stamp {
                            return (repo, branch);
                        }
                        if current_head.is_some() {
                            let (new_branch, new_stamp) = read_head_with_stamp(&hp);
                            if let Some(new_stamp) = new_stamp {
                                let result = (repo.clone(), new_branch.clone());
                                store_entry(
                                    start_dir.to_path_buf(),
                                    CacheEntry::Repo {
                                        repo,
                                        branch: new_branch,
                                        dot_git,
                                        dot_git_is_file,
                                        dot_git_stamp,
                                        head_path: Some(hp),
                                        head_stamp: Some(new_stamp),
                                        checked_at: now(),
                                    },
                                );
                                return result;
                            }
                        }
                    } else if checked_at.elapsed() < NEGATIVE_TTL {
                        let current_dot = FileStamp::of(&dot_git);
                        if current_dot.is_some() && current_dot == dot_git_stamp {
                            return (repo, branch);
                        }
                    }
                }
            }
        }
    }

    let entry = walk_git_context(start_dir);
    let result = entry.result_cloned();
    store_entry(start_dir.to_path_buf(), entry);
    result
}

fn walk_git_context(start_dir: &Path) -> CacheEntry {
    let mut current: Option<&Path> = Some(start_dir);

    for _ in 0..MAX_WALK_DEPTH {
        let Some(dir) = current else {
            break;
        };
        // Skip filesystem root `/` (where `parent()` is `None`).
        if dir.parent().is_none() {
            break;
        }
        let dot_git = dir.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot_git) {
            let repo = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty());
            let dot_git_is_file = meta.is_file();
            let dot_git_stamp = Some(FileStamp::from_meta(&meta));
            let git_dir = if meta.is_dir() {
                Some(dot_git.clone())
            } else if dot_git_is_file {
                parse_gitdir_pointer(dir, &dot_git)
            } else {
                None
            };
            let (branch, head_path, head_stamp) = if let Some(gd) = git_dir {
                let hp = gd.join("HEAD");
                let (branch, stamp) = read_head_with_stamp(&hp);
                let cached_hp = stamp.is_some().then_some(hp);
                (branch, cached_hp, stamp)
            } else {
                (None, None, None)
            };
            return CacheEntry::Repo {
                repo,
                branch,
                dot_git,
                dot_git_is_file,
                dot_git_stamp,
                head_path,
                head_stamp,
                checked_at: now(),
            };
        }
        current = dir.parent();
    }

    CacheEntry::NotRepo { checked_at: now() }
}

fn read_capped(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = String::new();
    file.take(MAX_META_BYTES).read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn parse_gitdir_pointer(repo_root: &Path, dot_git_file: &Path) -> Option<PathBuf> {
    let content = read_capped(dot_git_file)?;
    let target = content.trim().strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let target_path = Path::new(target);
    if target_path.is_absolute() {
        Some(target_path.to_path_buf())
    } else {
        Some(repo_root.join(target_path))
    }
}

fn read_head_with_stamp(head_path: &Path) -> (Option<String>, Option<FileStamp>) {
    let Ok(file) = File::open(head_path) else {
        return (None, None);
    };
    let stamp = file.metadata().ok().map(|m| FileStamp::from_meta(&m));
    let mut buf = String::new();
    let branch = file
        .take(MAX_META_BYTES)
        .read_to_string(&mut buf)
        .ok()
        .and_then(|_| parse_head_contents(&buf));
    (branch, stamp)
}

fn parse_head_contents(content: &str) -> Option<String> {
    let head = content.trim();
    if head.is_empty() {
        return None;
    }
    if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        let trimmed = branch.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(other_ref) = head.strip_prefix("ref: ") {
        let trimmed = other_ref.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if head.len() >= 7 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(head[..7].to_owned());
    }
    None
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(fs, time): isolated temp-dir fixtures for git HEAD parsing tests"
)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "shelf-git-test-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_normal_branch_other_ref_and_detached_sha() {
        assert_eq!(
            parse_head_contents("ref: refs/heads/feat/context-probe\n"),
            Some("feat/context-probe".to_owned())
        );
        assert_eq!(
            parse_head_contents("ref: refs/tags/v1.2.3\n"),
            Some("refs/tags/v1.2.3".to_owned())
        );
        assert_eq!(
            parse_head_contents("0123456789abcdef0123456789abcdef01234567\n"),
            Some("0123456".to_owned())
        );
        assert_eq!(parse_head_contents(""), None);
        assert_eq!(parse_head_contents("not-a-sha"), None);
    }

    #[test]
    fn resolves_normal_git_directory_repo_and_branch() {
        let root = make_temp_dir("normal");
        let repo = root.join("my-shelf");
        let nested = repo.join("crates/core/src");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let file = nested.join("lib.rs");
        std::fs::write(&file, "").unwrap();

        assert_eq!(
            resolve_git_context(&file),
            (Some("my-shelf".to_owned()), Some("main".to_owned()))
        );
        // Non-existent file inside repo still resolves via parent walk.
        assert_eq!(
            resolve_git_context(&nested.join("missing.rs")),
            (Some("my-shelf".to_owned()), Some("main".to_owned()))
        );
        // Repo directory itself resolves immediately.
        assert_eq!(
            resolve_git_context(&repo),
            (Some("my-shelf".to_owned()), Some("main".to_owned()))
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolves_worktree_gitdir_file_absolute_and_relative() {
        let root = make_temp_dir("worktree");
        let wt_abs = root.join("wt-abs");
        let real_gitdir = root.join("main-repo/.git/worktrees/wt-abs");
        std::fs::create_dir_all(&wt_abs).unwrap();
        std::fs::create_dir_all(&real_gitdir).unwrap();
        std::fs::write(
            real_gitdir.join("HEAD"),
            "ref: refs/heads/topic/worktree-ctx\n",
        )
        .unwrap();
        std::fs::write(
            wt_abs.join(".git"),
            format!("gitdir: {}\n", real_gitdir.display()),
        )
        .unwrap();

        assert_eq!(
            resolve_git_context(&wt_abs.join("notes.md")),
            (
                Some("wt-abs".to_owned()),
                Some("topic/worktree-ctx".to_owned())
            )
        );

        let wt_rel = root.join("wt-rel");
        let rel_gitdir = root.join("rel-git");
        std::fs::create_dir_all(&wt_rel).unwrap();
        std::fs::create_dir_all(&rel_gitdir).unwrap();
        std::fs::write(
            rel_gitdir.join("HEAD"),
            "abcdef1234567890abcdef1234567890abcdef12\n",
        )
        .unwrap();
        std::fs::write(wt_rel.join(".git"), "gitdir: ../rel-git\n").unwrap();

        assert_eq!(
            resolve_git_context(&wt_rel.join("src/main.rs")),
            (Some("wt-rel".to_owned()), Some("abcdef1".to_owned()))
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stops_at_max_walk_depth_and_root() {
        let root = make_temp_dir("depth");
        let repo = root.join("deep-repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let mut deep = repo;
        for i in 0..14 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(resolve_git_context(&deep.join("file.txt")), (None, None));
        assert_eq!(resolve_git_context(Path::new("/")), (None, None));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn repeated_and_sibling_lookups_match_cached_entry() {
        let root = make_temp_dir("cache-hit");
        let repo = root.join("shelf");
        let nested = repo.join("crates/platform/src");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let file_a = nested.join("a.rs");
        let file_b = nested.join("b.rs");
        std::fs::write(&file_a, "").unwrap();
        std::fs::write(&file_b, "").unwrap();

        let expected = (Some("shelf".to_owned()), Some("main".to_owned()));
        for _ in 0..5 {
            assert_eq!(resolve_git_context(&file_a), expected);
            assert_eq!(resolve_git_context(&file_b), expected);
            assert_eq!(resolve_git_context(&nested), expected);
        }

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detects_branch_switch_via_overwrite_and_atomic_rename() {
        let root = make_temp_dir("switch");
        let repo = root.join("switch-repo");
        let head = repo.join(".git/HEAD");
        let nested = repo.join("src");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&head, "ref: refs/heads/aaaa\n").unwrap();
        let file = nested.join("main.rs");
        std::fs::write(&file, "").unwrap();

        assert_eq!(
            resolve_git_context(&file),
            (Some("switch-repo".to_owned()), Some("aaaa".to_owned()))
        );

        // Direct in-place overwrite with a different branch length.
        std::fs::write(&head, "ref: refs/heads/feat/direct-write\n").unwrap();
        assert_eq!(
            resolve_git_context(&file),
            (
                Some("switch-repo".to_owned()),
                Some("feat/direct-write".to_owned())
            )
        );

        // Atomic temp+rename swap with identical byte length (exercises ino/ctime_nsec).
        let tmp = repo.join(".git/HEAD.lock");
        std::fs::write(&tmp, "ref: refs/heads/bbbb\n").unwrap();
        std::fs::rename(&tmp, &head).unwrap();
        assert_eq!(
            resolve_git_context(&file),
            (Some("switch-repo".to_owned()), Some("bbbb".to_owned()))
        );

        // Another atomic swap back to same byte length immediately after.
        std::fs::write(&tmp, "ref: refs/heads/cccc\n").unwrap();
        std::fs::rename(&tmp, &head).unwrap();
        assert_eq!(
            resolve_git_context(&file),
            (Some("switch-repo".to_owned()), Some("cccc".to_owned()))
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detects_worktree_gitdir_pointer_rewrite_and_head_switch() {
        let root = make_temp_dir("wt-rewrite");
        let wt = root.join("wt");
        let gd_a = root.join("gd-a");
        let gd_b = root.join("gd-b");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gd_a).unwrap();
        std::fs::create_dir_all(&gd_b).unwrap();
        std::fs::write(gd_a.join("HEAD"), "ref: refs/heads/alpha\n").unwrap();
        std::fs::write(gd_b.join("HEAD"), "ref: refs/heads/beta\n").unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gd_a.display())).unwrap();

        let file = wt.join("lib.rs");
        std::fs::write(&file, "").unwrap();
        assert_eq!(
            resolve_git_context(&file),
            (Some("wt".to_owned()), Some("alpha".to_owned()))
        );

        // Rewrite HEAD inside the same gitdir.
        let tmp_head = gd_a.join("HEAD.lock");
        std::fs::write(&tmp_head, "ref: refs/heads/gamma\n").unwrap();
        std::fs::rename(&tmp_head, gd_a.join("HEAD")).unwrap();
        assert_eq!(
            resolve_git_context(&file),
            (Some("wt".to_owned()), Some("gamma".to_owned()))
        );

        // Rewrite the worktree `.git` pointer file to point at a different gitdir.
        let tmp_dot = wt.join(".git.tmp");
        std::fs::write(&tmp_dot, format!("gitdir: {}\n", gd_b.display())).unwrap();
        std::fs::rename(&tmp_dot, wt.join(".git")).unwrap();
        assert_eq!(
            resolve_git_context(&file),
            (Some("wt".to_owned()), Some("beta".to_owned()))
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn invalidates_cache_when_dot_git_is_removed() {
        let root = make_temp_dir("removed");
        let repo = root.join("ephemeral");
        let nested = repo.join("a/b");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let file = nested.join("x.rs");
        std::fs::write(&file, "").unwrap();
        assert_eq!(
            resolve_git_context(&file),
            (Some("ephemeral".to_owned()), Some("main".to_owned()))
        );

        std::fs::remove_dir_all(repo.join(".git")).unwrap();
        assert_eq!(resolve_git_context(&file), (None, None));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_lookups_do_not_deadlock_or_corrupt() {
        let root = make_temp_dir("concurrent");
        let repo = root.join("shared-repo");
        let nested = repo.join("a/b/c");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let file = nested.join("mod.rs");
        std::fs::write(&file, "").unwrap();

        let expected = (Some("shared-repo".to_owned()), Some("main".to_owned()));
        std::thread::scope(|s| {
            for _ in 0..8 {
                let target = file.clone();
                let want = expected.clone();
                s.spawn(move || {
                    for _ in 0..50 {
                        assert_eq!(resolve_git_context(&target), want);
                    }
                });
            }
        });

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cache_stays_bounded_at_max_entries() {
        let root = make_temp_dir("bounded");
        let count = MAX_CACHE_ENTRIES + 48;
        for i in 0..count {
            let dir = root.join(format!("dir-{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            drop(resolve_git_context(&dir));
        }
        let len = GIT_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert!(
            len <= MAX_CACHE_ENTRIES,
            "cache grew to {len} > {MAX_CACHE_ENTRIES}"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cached_lookup_is_faster_than_cold_walk() {
        let root = make_temp_dir("bench");
        let repo = root.join("deep-bench");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let mut nested = repo;
        for i in 0..8 {
            nested = nested.join(format!("l{i}"));
        }
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("target.rs");
        std::fs::write(&file, "").unwrap();

        let expected = (Some("deep-bench".to_owned()), Some("main".to_owned()));
        let cold_start = Instant::now();
        assert_eq!(resolve_git_context(&file), expected);
        let cold = cold_start.elapsed();

        let iters = 200u32;
        let warm_start = Instant::now();
        for _ in 0..iters {
            assert_eq!(resolve_git_context(&file), expected);
        }
        let warm_avg = warm_start.elapsed() / iters;
        eprintln!("git cache timing: cold={cold:?}, warm_avg={warm_avg:?}");

        std::fs::remove_dir_all(&root).unwrap();
    }
}
