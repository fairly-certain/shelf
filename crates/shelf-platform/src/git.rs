//! Zero-subprocess Git repository and branch resolution from a filesystem path.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Maximum number of ancestor directories examined while searching for `.git`.
const MAX_WALK_DEPTH: usize = 12;
/// Upper bound on `.git` pointer file and `HEAD` reads.
const MAX_META_BYTES: u64 = 4096;

/// Resolves `(git_repo, git_branch)` for `path` without spawning any subprocess.
///
/// Walks up to 12 parent directories (stopping before `/`) looking for a `.git` directory or
/// worktree/submodule `.git` file (`gitdir: ...`). Strips `ref: refs/heads/` for normal branches
/// and returns a 7-character short SHA for detached HEAD states.
#[must_use]
pub fn resolve_git_context(path: &Path) -> (Option<String>, Option<String>) {
    let mut current: Option<&Path> = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };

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
            let git_dir = if meta.is_dir() {
                Some(dot_git)
            } else if meta.is_file() {
                parse_gitdir_pointer(dir, &dot_git)
            } else {
                None
            };
            let branch = git_dir.and_then(|gd| read_head_branch(&gd.join("HEAD")));
            return (repo, branch);
        }
        current = dir.parent();
    }

    (None, None)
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

fn read_head_branch(head_path: &Path) -> Option<String> {
    let content = read_capped(head_path)?;
    parse_head_contents(&content)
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
}
