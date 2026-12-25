//! Honest caller attestation, bounded Git provenance collection (strictly in `shelf-cli`, never
//! in desktop capture), content-fingerprinted staleness checks (`Fresh` even when `HEAD` moved if
//! bytes match), and read-time secret / credential-URL warnings.

use std::path::{Path, PathBuf};
use std::process::Command;

use shelf_protocol::{
    ActorAttestation, ActorKind, ActorMeta, ClipProvenance, SourceRef, SourceRefKind,
    StalenessVerdict,
};

/// Maximum file size read when verifying a `FileSha256` or `GitBlobOid` fingerprint.
const MAX_VERIFY_BYTES: u64 = 16 * 1024 * 1024;

/// Detects honest actor metadata for a CLI or MCP call.
///
/// Order:
/// 1. Explicit `--agent` / MCP `agent` override -> `SelfDeclared`.
/// 2. Known harness environment variables (`T3CODE_THREAD_ID`, `CLAUDE_CODE_SESSION_ID`,
///    `CODEX_THREAD_ID`, `AI_AGENT`) -> `HarnessClaimed`.
/// 3. MCP surface without explicit override -> `SelfDeclared`.
/// 4. Local human CLI -> `Observed`.
#[must_use]
pub fn detect_actor(
    agent_name: &str,
    explicit_agent_flag: bool,
    is_mcp: bool,
    bundle_id: Option<String>,
) -> ActorMeta {
    if explicit_agent_flag {
        return ActorMeta {
            kind: ActorKind::Agent,
            attestation: ActorAttestation::SelfDeclared,
            name: non_empty(agent_name),
            bundle_id,
        };
    }
    if let Some(harness) = detect_harness_label() {
        let name = if agent_name == "cli" || agent_name == "mcp" || agent_name.trim().is_empty() {
            harness
        } else {
            agent_name.to_owned()
        };
        return ActorMeta {
            kind: ActorKind::Agent,
            attestation: ActorAttestation::HarnessClaimed,
            name: Some(name),
            bundle_id,
        };
    }
    if is_mcp {
        return ActorMeta {
            kind: ActorKind::Agent,
            attestation: ActorAttestation::SelfDeclared,
            name: non_empty(agent_name),
            bundle_id,
        };
    }
    ActorMeta {
        kind: ActorKind::Human,
        attestation: ActorAttestation::Observed,
        name: non_empty(agent_name),
        bundle_id,
    }
}

/// Detects harness thread/session identifier from well-known environment variables.
#[must_use]
pub fn detect_thread_id() -> Option<String> {
    for var in [
        "T3CODE_THREAD_ID",
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
    ] {
        if let Ok(val) = std::env::var(var)
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_owned());
        }
    }
    None
}

fn detect_harness_label() -> Option<String> {
    if has_env("T3CODE_THREAD_ID") {
        return Some("t3code".to_owned());
    }
    if has_env("CLAUDE_CODE_SESSION_ID") {
        return Some("claude-code".to_owned());
    }
    if has_env("CODEX_THREAD_ID") {
        return Some("codex".to_owned());
    }
    if let Ok(val) = std::env::var("AI_AGENT") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn has_env(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.trim().is_empty())
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Collects sync-safe Git provenance (`repo`, `branch`, `commit_short`, `dirty`, `thread_id`,
/// `file_name`, `source_ref`). Strictly confined to `shelf-cli` (never called on desktop capture).
///
/// Hashes `payload_bytes` directly in memory (never re-opens caller-supplied paths, preventing
/// TOCTOU symlink/FIFO reads). Skips `git` subprocess probing when `allow_git_probe` is `false`
/// (e.g. MCP callers passing arbitrary paths). Never stores absolute local paths in sync-safe
/// `source_ref.target`.
#[must_use]
pub fn collect_provenance(
    target_path: Option<&Path>,
    payload_bytes: Option<&[u8]>,
    in_reply_to: Option<shelf_protocol::ItemId>,
    allow_git_probe: bool,
) -> Option<ClipProvenance> {
    let cwd = std::env::current_dir().ok();
    let probe_dir = target_path
        .and_then(|p| if p.is_dir() { Some(p) } else { p.parent() })
        .filter(|p| !p.as_os_str().is_empty())
        .or(cwd.as_deref());

    let mut prov = ClipProvenance {
        thread_id: detect_thread_id(),
        in_reply_to,
        file_name: target_path
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned()),
        ..ClipProvenance::default()
    };

    if allow_git_probe
        && let Some(dir) = probe_dir
        && let Some(root) = git_stdout(dir, &["rev-parse", "--show-toplevel"])
    {
        let root_path = Path::new(&root);
        prov.repo = root_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty());
        prov.branch = git_stdout(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            .filter(|b| !b.is_empty() && b != "HEAD");
        prov.commit_short = git_stdout(dir, &["rev-parse", "--short=7", "HEAD"]);
        prov.dirty = git_stdout(dir, &["status", "--porcelain"]).map(|out| !out.is_empty());

        if let (Some(file), Some(bytes)) = (target_path, payload_bytes)
            && let Some(rel) = std::fs::canonicalize(file).ok().and_then(|abs| {
                std::fs::canonicalize(root_path)
                    .ok()
                    .and_then(|r| abs.strip_prefix(r).ok().map(Path::to_path_buf))
            })
            && let Some(rel_str) = rel.to_str()
            && !rel_str.is_empty()
        {
            prov.source_ref = Some(SourceRef {
                kind: SourceRefKind::GitBlobOid,
                target: rel_str.to_owned(),
                digest: git_blob_oid_hex(bytes),
            });
        }
    }

    (!prov.is_empty()).then_some(prov)
}

/// Walks ancestors of `path` (without spawning subprocesses) to locate a Git repository root
/// whose folder name matches `expected_repo` (when given).
#[must_use]
pub fn resolve_repo_root(path: &Path, expected_repo: Option<&str>) -> Option<PathBuf> {
    let start = if path.is_dir() { path } else { path.parent()? };
    for dir in start.ancestors() {
        if dir.join(".git").exists() {
            if let Some(want) = expected_repo
                && dir.file_name().and_then(|n| n.to_str()) != Some(want)
            {
                return None;
            }
            return Some(dir.to_path_buf());
        }
    }
    None
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(process): bounded git provenance query strictly inside shelf-cli"
)]
fn git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false"])
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Computes a read-time [`StalenessVerdict`] for `source_ref`.
///
/// Crucially, `GitBlobOid` hashes the file contents directly, so if `HEAD` moved without changing
/// the file's bytes the verdict stays [`StalenessVerdict::Fresh`]. Relative targets without a
/// verified `base_dir` return [`StalenessVerdict::Unverifiable`] rather than resolving against an
/// arbitrary caller `cwd`.
#[must_use]
pub fn verify_source_ref(source_ref: &SourceRef, base_dir: Option<&Path>) -> StalenessVerdict {
    if source_ref.kind == SourceRefKind::Url || source_ref.target.trim().is_empty() {
        return StalenessVerdict::Unverifiable;
    }
    let raw = Path::new(&source_ref.target);
    let path: PathBuf = if raw.is_absolute() {
        raw.to_path_buf()
    } else if let Some(base) = base_dir {
        base.join(raw)
    } else {
        return StalenessVerdict::Unverifiable;
    };
    match std::fs::metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return StalenessVerdict::Missing,
        Err(_) => return StalenessVerdict::Unverifiable,
        Ok(meta) if !meta.is_file() || meta.len() > MAX_VERIFY_BYTES => {
            return StalenessVerdict::Unverifiable;
        }
        Ok(_) => {}
    }
    let current = match source_ref.kind {
        SourceRefKind::GitBlobOid => file_git_blob_oid(&path),
        SourceRefKind::FileSha256 => file_sha256_hex(&path),
        SourceRefKind::Url => None,
    };
    match current {
        Some(digest) if digest.eq_ignore_ascii_case(&source_ref.digest) => StalenessVerdict::Fresh,
        Some(_) => StalenessVerdict::Stale,
        None => StalenessVerdict::Unverifiable,
    }
}

/// Computes Git's blob object ID (`sha1("blob <len>\0" || bytes)`) without spawning a subprocess.
#[must_use]
pub fn git_blob_oid_hex(bytes: &[u8]) -> String {
    let header = format!("blob {}\0", bytes.len());
    let mut sha = Sha1::new();
    sha.update(header.as_bytes());
    sha.update(bytes);
    to_hex(&sha.finish())
}

/// Computes standard SHA-256 hex digest without adding dependencies or spawning subprocesses.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut sha = Sha256::new();
    sha.update(bytes);
    to_hex(&sha.finish())
}

fn file_git_blob_oid(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_VERIFY_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(git_blob_oid_hex(&bytes))
}

fn file_sha256_hex(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_VERIFY_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(sha256_hex(&bytes))
}

/// Read-time warning scan for secrets and credential-bearing URLs.
///
/// NEVER mutates bytes or locks a clip permanently in SQLite — returns non-blocking labels only.
#[must_use]
pub fn scan_secret_warnings(text: Option<&str>, source_url: Option<&str>) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut push = |label: &str| {
        if !warnings.iter().any(|w: &String| w == label) {
            warnings.push(label.to_owned());
        }
    };

    if let Some(url) = source_url {
        check_url_warnings(url, &mut push);
    }
    if let Some(body) = text {
        if body
            .lines()
            .any(|line| line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----"))
        {
            push("warning: looks like a private key block");
        }
        if has_aws_key(body) {
            push("warning: looks like an AWS access key");
        }
        if body.contains("ghp_") || body.contains("gho_") || body.contains("github_pat_") {
            push("warning: looks like a GitHub token");
        }
        if body.contains("xoxb-") || body.contains("xoxp-") {
            push("warning: looks like a Slack token");
        }
        if has_sk_token(body) {
            push("warning: looks like an API key (sk- prefix)");
        }
        for token in body.split_whitespace() {
            if token.contains("://") {
                check_url_warnings(token, &mut push);
            }
        }
    }
    warnings
}

fn check_url_warnings(url: &str, push: &mut impl FnMut(&str)) {
    let Some((_, rest)) = url.split_once("://") else {
        return;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some((userinfo, _)) = authority.split_once('@')
        && userinfo.contains(':')
    {
        push("warning: URL contains embedded credentials");
    }
    const SENSITIVE_KEYS: &[&str] = &[
        "token",
        "access_token",
        "api_key",
        "apikey",
        "secret",
        "password",
        "auth",
        "sig",
        "x-amz-signature",
    ];
    let has_sensitive_param = |segment: &str| {
        segment.split('&').any(|pair| {
            pair.split_once('=').is_some_and(|(k, v)| {
                !v.is_empty()
                    && SENSITIVE_KEYS
                        .iter()
                        .any(|s| k.trim().eq_ignore_ascii_case(s))
            })
        })
    };
    let (before_frag, frag) = match rest.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (rest, None),
    };
    let query_hit = before_frag
        .split_once('?')
        .is_some_and(|(_, q)| has_sensitive_param(q));
    let frag_hit = frag.is_some_and(has_sensitive_param);
    if query_hit || frag_hit {
        push("warning: URL contains a sensitive query parameter");
    }
}

fn has_aws_key(text: &str) -> bool {
    text.as_bytes().windows(20).any(|w| {
        (w.starts_with(b"AKIA") || w.starts_with(b"ASIA"))
            && w[4..]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    })
}

fn has_sk_token(text: &str) -> bool {
    const KNOWN_PREFIXES: &[&str] = &["sk-ant-", "sk-proj-", "sk-live-", "sk-test-", "sk-svcacct-"];
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|tok| {
            if KNOWN_PREFIXES.iter().any(|p| tok.starts_with(p)) && tok.len() >= 20 {
                return true;
            }
            if let Some(tail) = tok.strip_prefix("sk-")
                && tail.len() >= 24
                && !tail.contains('-')
            {
                let has_digit = tail.bytes().any(|b| b.is_ascii_digit());
                let has_alpha = tail.bytes().any(|b| b.is_ascii_alphabetic());
                return has_digit && has_alpha;
            }
            false
        })
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

/// Minimal FIPS 180-1 SHA-1 solely for computing Git blob OIDs (`git hash-object`).
struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha1 {
    const fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                self.compress();
                self.buf_len = 0;
            }
        }
    }

    fn finish(mut self) -> [u8; 20] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            self.compress();
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        self.compress();
        let mut out = [0u8; 20];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    fn compress(&mut self) {
        let mut w = [0u32; 80];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            *slot = u32::from_be_bytes([
                self.buf[i * 4],
                self.buf[i * 4 + 1],
                self.buf[i * 4 + 2],
                self.buf[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdcu32),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }
}

/// Minimal FIPS 180-4 SHA-256 solely for `FileSha256` staleness verification.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    const fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                self.compress();
                self.buf_len = 0;
            }
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            self.compress();
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        self.compress();
        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    fn compress(&mut self) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            *slot = u32::from_be_bytes([
                self.buf[i * 4],
                self.buf[i * 4 + 1],
                self.buf[i * 4 + 2],
                self.buf[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_match_standard_vectors() {
        // Git empty blob OID = e69de29bb2d1d6434b8b29ae775ad8c2e48c5391
        assert_eq!(
            git_blob_oid_hex(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        // Git "what is up, doc?" blob OID
        assert_eq!(
            git_blob_oid_hex(b"what is up, doc?"),
            "bd9dbf5aae1a3862dd1526723246b20206e5fc37"
        );
        // SHA-256("abc")
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn staleness_is_fresh_when_file_bytes_match_even_if_head_moves() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.rs");
        shelf_store::durable::write_atomic(&file, b"fn main() {}\n").unwrap();
        let oid = git_blob_oid_hex(b"fn main() {}\n");
        let sref = SourceRef {
            kind: SourceRefKind::GitBlobOid,
            target: "note.rs".into(),
            digest: oid,
        };
        assert_eq!(
            verify_source_ref(&sref, Some(dir.path())),
            StalenessVerdict::Fresh
        );

        shelf_store::durable::write_atomic(&file, b"fn main() { println!(\"edited\"); }\n")
            .unwrap();
        assert_eq!(
            verify_source_ref(&sref, Some(dir.path())),
            StalenessVerdict::Stale
        );

        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            verify_source_ref(&sref, Some(dir.path())),
            StalenessVerdict::Missing
        );
        assert_eq!(
            verify_source_ref(
                &SourceRef {
                    kind: SourceRefKind::Url,
                    target: "https://example.com".into(),
                    digest: String::new(),
                },
                None
            ),
            StalenessVerdict::Unverifiable
        );
    }

    #[test]
    fn secret_scanner_warns_without_mutating_or_echoing_values() {
        let warnings = scan_secret_warnings(
            Some("https://admin:s3cr3t@example.com/api?token=hunter2\nAKIAIOSFODNN7EXAMPLE"),
            None,
        );
        assert!(warnings.iter().any(|w| w.contains("embedded credentials")));
        assert!(warnings.iter().any(|w| w.contains("sensitive query")));
        assert!(warnings.iter().any(|w| w.contains("AWS access key")));
        assert!(
            warnings
                .iter()
                .all(|w| !w.contains("hunter2") && !w.contains("s3cr3t"))
        );
        assert!(scan_secret_warnings(Some("ordinary text"), None).is_empty());
        // Query boundary precision + fragment token detection + tightened sk-/PEM checks.
        assert!(
            scan_secret_warnings(
                Some("https://example.com/?oauth=1&unauth=true&preauth=1"),
                None
            )
            .is_empty()
        );
        assert!(
            scan_secret_warnings(Some("https://example.com/cb#access_token=abc123"), None)
                .iter()
                .any(|w| w.contains("sensitive query"))
        );
        assert!(scan_secret_warnings(Some("sk-production-release-2026"), None).is_empty());
        assert!(
            scan_secret_warnings(
                Some("-----BEGIN DOC-----\nlater line PRIVATE KEY-----"),
                None
            )
            .is_empty()
        );
        assert_eq!(
            verify_source_ref(
                &SourceRef {
                    kind: SourceRefKind::GitBlobOid,
                    target: "src/main.rs".into(),
                    digest: "00".repeat(20),
                },
                None
            ),
            StalenessVerdict::Unverifiable
        );
    }

    #[test]
    fn explicit_agent_flag_is_self_declared() {
        let actor = detect_actor("codex", true, false, None);
        assert_eq!(actor.kind, ActorKind::Agent);
        assert_eq!(actor.attestation, ActorAttestation::SelfDeclared);
        assert_eq!(actor.name.as_deref(), Some("codex"));
    }
}
