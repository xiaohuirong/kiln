use crate::*;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub(crate) const DEFAULT_PER_PACKAGE_TIMEOUT_SECS: u64 = 30;
pub(crate) const DEFAULT_TOTAL_TIMEOUT_SECS: u64 = 120;
pub(crate) const MAX_RAW_LOG_BYTES: usize = 256 * 1024;
pub(crate) const MAX_SUMMARY_MESSAGES: usize = 64;
pub(crate) const MAX_MESSAGE_BYTES: usize = 512;
/// Target byte budget for the full `{"namcap": ...}` socket frame (well under the 16 KiB frame limit).
pub(crate) const MAX_SUMMARY_FRAME_BYTES: usize = 12 * 1024;
/// Maximum serialized byte size of the `namcap` summary accepted by the server.
pub(crate) const MAX_SUMMARY_SERVER_BYTES: usize = 16 * 1024;

const MAX_READ_BYTES_PER_PACKAGE: usize = 4 * 1024 * 1024;
const MAX_LINE_PARSE_BYTES: usize = 16 * 1024;
const MAX_SUMMARY_COUNT: u64 = 1_000_000;
const TMPFS_SIZE_BYTES: u64 = 256 * 1024 * 1024;
const PRLIMIT_AS_BYTES: u64 = 1024 * 1024 * 1024;
const PRLIMIT_FSIZE_BYTES: u64 = 256 * 1024 * 1024;
const PRLIMIT_NOFILE: u64 = 1024;
const DEFAULT_NAMCAP_BINARY: &str = "/usr/bin/namcap";
const CONTAINER_CUSTOM_BINARY: &str = "/opt/kiln-namcap/namcap";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NamcapMode {
    #[default]
    Off,
    Warn,
    Strict,
}

impl NamcapMode {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "off" => Ok(Self::Off),
            "warn" => Ok(Self::Warn),
            "strict" => Ok(Self::Strict),
            _ => bail!("invalid namcap mode {value:?} (expected off, warn, or strict)"),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Warn => "warn",
            Self::Strict => "strict",
        }
    }
}

impl std::fmt::Display for NamcapMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamcapStatus {
    Passed,
    Warnings,
    Failed,
    Skipped,
    Timeout,
    Error,
}

impl NamcapStatus {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "passed" => Ok(Self::Passed),
            "warnings" => Ok(Self::Warnings),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            "timeout" => Ok(Self::Timeout),
            "error" => Ok(Self::Error),
            _ => bail!("invalid namcap status {value:?}"),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Warnings => "warnings",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Timeout => "timeout",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NamcapLevel {
    Error,
    Warning,
    Info,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NamcapPaths {
    pub binary: PathBuf,
    pub pacman_db: PathBuf,
    pub pacman_conf: PathBuf,
    pub makepkg_conf: PathBuf,
    pub ld_so_cache: PathBuf,
    pub pacman_d: Option<PathBuf>,
    pub makepkg_conf_d: Option<PathBuf>,
    pub per_package_timeout_secs: u64,
    pub total_timeout_secs: u64,
}

#[derive(Debug)]
pub(crate) struct NamcapRunResult {
    pub summary: V,
    pub strict_error: Option<String>,
}

pub(crate) fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn sanitize_message_text(text: &str) -> String {
    let stripped = diagnosis::strip_ansi(&text.replace('\r', " "));
    let replaced: String = stripped
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_message(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let ellipsis = "...";
    let body_budget = max_bytes.saturating_sub(ellipsis.len());
    let prefix = truncate_utf8_bytes(text, body_budget);
    (format!("{prefix}{ellipsis}"), true)
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
}

fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.is_symlink() && m.is_dir())
}

fn is_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.is_symlink() && m.is_file())
}

fn effective_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut fields = rest.split_whitespace();
            let _real = fields.next()?;
            return fields.next()?.parse().ok();
        }
    }
    None
}

fn classify_line(line: &str) -> Option<NamcapLevel> {
    let trimmed = line.trim();
    if trimmed.starts_with("E:") {
        return Some(NamcapLevel::Error);
    }
    if trimmed.starts_with("W:") {
        return Some(NamcapLevel::Warning);
    }
    if trimmed.starts_with("I:") {
        return Some(NamcapLevel::Info);
    }
    if let Some((prefix, rest)) = trimmed.split_once(' ')
        && !prefix.is_empty()
        && !prefix.ends_with(':')
    {
        let rest = rest.trim_start();
        if rest.starts_with("E:") {
            return Some(NamcapLevel::Error);
        }
        if rest.starts_with("W:") {
            return Some(NamcapLevel::Warning);
        }
        if rest.starts_with("I:") {
            return Some(NamcapLevel::Info);
        }
    }
    None
}

fn is_internal_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("Traceback (most recent call last):")
        || trimmed.starts_with("Error: ")
        || trimmed.starts_with("bwrap:")
        || trimmed.starts_with("prlimit:")
}

fn sanitize_notice_text(text: &str) -> String {
    // Never emit strings that trigger generic timeout/transport diagnosis heuristics in warn logs.
    text.replace("timed out", "reached time limit")
        .replace("Timed out", "Reached time limit")
        .replace("exit status: 124", "time budget status")
        .replace("timeout:", "time-budget:")
        .replace("Timeout:", "Time-budget:")
}

pub(crate) fn resolve_paths(cfg: &V, arch: &str, profile: &str) -> Result<NamcapPaths> {
    let namcap_cfg = cfg.get("namcap");
    let opt_abs = |key: &str| -> Result<Option<PathBuf>> {
        let Some(val) = namcap_cfg.and_then(|t| t.get(key)) else {
            return Ok(None);
        };
        let raw = val
            .as_str()
            .with_context(|| format!("namcap.{key} must be a string"))?;
        let path = PathBuf::from(raw);
        ensure!(path.is_absolute(), "namcap.{key} must be an absolute path");
        Ok(Some(path))
    };

    let binary = opt_abs("binary")?.unwrap_or_else(|| PathBuf::from(DEFAULT_NAMCAP_BINARY));
    let per_package_timeout_secs = namcap_cfg
        .and_then(|t| t.get("per_package_timeout_seconds"))
        .and_then(V::as_u64)
        .unwrap_or(DEFAULT_PER_PACKAGE_TIMEOUT_SECS)
        .clamp(1, 300);
    let total_timeout_secs = namcap_cfg
        .and_then(|t| t.get("total_timeout_seconds"))
        .and_then(V::as_u64)
        .unwrap_or(DEFAULT_TOTAL_TIMEOUT_SECS)
        .clamp(1, 600);

    let explicit_db = opt_abs("pacman_db")?;
    let explicit_pacman_conf = opt_abs("pacman_conf")?;
    let explicit_makepkg_conf = opt_abs("makepkg_conf")?;
    let is_host_arch = arch == std::env::consts::ARCH;

    let mut chroot_root: Option<PathBuf> = None;
    let mut policy_pacman_conf: Option<PathBuf> = None;
    let mut policy_makepkg_conf: Option<PathBuf> = None;

    if remote::uses_devtools(cfg) {
        if let Ok((chroots_dir, p_conf, m_conf)) = native::policy_chroot_paths(arch) {
            policy_pacman_conf = Some(p_conf);
            policy_makepkg_conf = Some(m_conf);
            let profile_root = chroots_dir.join(profile).join("root");
            let flat_root = chroots_dir.join("root");
            let profile_db = profile_root.join("var/lib/pacman");
            if is_host_arch
                && !is_symlink(&profile_db)
                && !is_non_symlink_dir(&profile_db)
                && is_non_symlink_dir(&flat_root.join("var/lib/pacman"))
            {
                chroot_root = Some(flat_root);
            } else {
                // Keep profile_root path for clear error diagnostics if DB is missing.
                chroot_root = Some(profile_root);
            }
        }
    } else if let Some(rootfs) = cfg["rootfs"].as_str() {
        chroot_root = Some(PathBuf::from(rootfs));
    }

    let pacman_db = if let Some(db) = explicit_db {
        ensure!(
            is_non_symlink_dir(&db),
            "configured namcap pacman_db must be a non-symlink directory: {}",
            db.display()
        );
        db
    } else if let Some(ref root) = chroot_root {
        let candidate = root.join("var/lib/pacman");
        ensure!(
            !is_symlink(&candidate),
            "refusing symlink pacman DB at {}",
            candidate.display()
        );
        if is_non_symlink_dir(&candidate) {
            candidate
        } else if is_host_arch && is_non_symlink_dir(Path::new("/var/lib/pacman")) {
            PathBuf::from("/var/lib/pacman")
        } else {
            bail!(
                "target {arch} pacman DB not found at {}; refusing to fall back to host pacman DB",
                candidate.display()
            );
        }
    } else if is_host_arch && is_non_symlink_dir(Path::new("/var/lib/pacman")) {
        PathBuf::from("/var/lib/pacman")
    } else {
        bail!(
            "target {arch} pacman DB not found at /var/lib/kiln-chroots/{profile}/root/var/lib/pacman; refusing to fall back to host pacman DB"
        );
    };

    let pick_file = |explicit: Option<PathBuf>,
                     chroot_rel: &str,
                     policy_default: Option<PathBuf>,
                     host_default: &str,
                     label: &str|
     -> Result<PathBuf> {
        if let Some(p) = explicit {
            ensure!(
                is_non_symlink_file(&p),
                "configured namcap {label} must be a non-symlink regular file: {}",
                p.display()
            );
            return Ok(p);
        }
        if let Some(ref root) = chroot_root {
            let candidate = root.join(chroot_rel);
            ensure!(
                !is_symlink(&candidate),
                "refusing symlink namcap {label} at {}",
                candidate.display()
            );
            if is_non_symlink_file(&candidate) {
                return Ok(candidate);
            }
        }
        if let Some(p) = policy_default {
            ensure!(
                !is_symlink(&p),
                "refusing symlink namcap {label} at {}",
                p.display()
            );
            if is_non_symlink_file(&p) {
                return Ok(p);
            }
        }
        let host = PathBuf::from(host_default);
        if is_host_arch && is_non_symlink_file(&host) {
            return Ok(host);
        }
        bail!("namcap {label} not found for {arch}/{profile}")
    };

    let pacman_conf = pick_file(
        explicit_pacman_conf,
        "etc/pacman.conf",
        policy_pacman_conf,
        "/etc/pacman.conf",
        "pacman.conf",
    )?;
    let makepkg_conf = pick_file(
        explicit_makepkg_conf,
        "etc/makepkg.conf",
        policy_makepkg_conf,
        "/etc/makepkg.conf",
        "makepkg.conf",
    )?;
    let ld_so_cache = if let Some(ref root) = chroot_root {
        let candidate = root.join("etc/ld.so.cache");
        ensure!(
            !is_symlink(&candidate),
            "refusing symlink ld.so.cache at {}",
            candidate.display()
        );
        if is_non_symlink_file(&candidate) {
            candidate
        } else if is_host_arch && is_non_symlink_file(Path::new("/etc/ld.so.cache")) {
            PathBuf::from("/etc/ld.so.cache")
        } else {
            bail!(
                "target {arch} ld.so.cache not found at {}; refusing to fall back to host ld.so.cache",
                candidate.display()
            );
        }
    } else if is_host_arch && is_non_symlink_file(Path::new("/etc/ld.so.cache")) {
        PathBuf::from("/etc/ld.so.cache")
    } else {
        bail!("target {arch} ld.so.cache not found; refusing to fall back to host ld.so.cache");
    };

    let pick_dir = |chroot_rel: &str, host_default: &str| -> Result<Option<PathBuf>> {
        if let Some(ref root) = chroot_root {
            let candidate = root.join(chroot_rel);
            ensure!(
                !is_symlink(&candidate),
                "refusing symlink namcap directory at {}",
                candidate.display()
            );
            if is_non_symlink_dir(&candidate) {
                return Ok(Some(candidate));
            }
        }
        if is_host_arch {
            let host = PathBuf::from(host_default);
            if is_non_symlink_dir(&host) {
                return Ok(Some(host));
            }
        }
        Ok(None)
    };

    let pacman_d = pick_dir("etc/pacman.d", "/etc/pacman.d")?;
    let makepkg_conf_d = pick_dir("etc/makepkg.conf.d", "/etc/makepkg.conf.d")?;

    Ok(NamcapPaths {
        binary,
        pacman_db,
        pacman_conf,
        makepkg_conf,
        ld_so_cache,
        pacman_d,
        makepkg_conf_d,
        per_package_timeout_secs,
        total_timeout_secs,
    })
}

pub(crate) fn build_command(
    paths: &NamcapPaths,
    artifact_path: &Path,
    timeout_secs: u64,
) -> Result<Command> {
    let meta = artifact_path
        .symlink_metadata()
        .with_context(|| format!("stat artifact {}", artifact_path.display()))?;
    ensure!(
        !meta.is_symlink() && meta.is_file(),
        "refusing symlink or non-regular artifact: {}",
        artifact_path.display()
    );
    let name = filename(artifact_path)?;
    ensure!(
        allowed_artifact_name(name, "arch-pkg"),
        "invalid Arch package filename for namcap: {name}"
    );
    let container_artifact = format!("/artifact/{name}");
    let timeout_str = timeout_secs.max(1).to_string();

    let mut cmd = Command::new("/usr/bin/prlimit");
    cmd.env_clear()
        .env("PATH", "/usr/bin")
        .args([
            &format!("--as={PRLIMIT_AS_BYTES}"),
            &format!("--fsize={PRLIMIT_FSIZE_BYTES}"),
            &format!("--nofile={PRLIMIT_NOFILE}"),
            "--",
            "/usr/bin/timeout",
            "-k",
            "5",
            &timeout_str,
            "/usr/bin/bwrap",
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--setenv",
            "PATH",
            "/usr/bin",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib",
            "/lib64",
            "--ro-bind",
        ])
        .arg(&paths.pacman_db)
        .args(["/var/lib/pacman", "--ro-bind"])
        .arg(&paths.pacman_conf)
        .args(["/etc/pacman.conf", "--ro-bind"])
        .arg(&paths.makepkg_conf)
        .args(["/etc/makepkg.conf", "--ro-bind"])
        .arg(&paths.ld_so_cache)
        .arg("/etc/ld.so.cache");

    if let Some(ref pacman_d) = paths.pacman_d {
        cmd.arg("--ro-bind").arg(pacman_d).arg("/etc/pacman.d");
    }
    if let Some(ref makepkg_conf_d) = paths.makepkg_conf_d {
        cmd.arg("--ro-bind")
            .arg(makepkg_conf_d)
            .arg("/etc/makepkg.conf.d");
    }

    cmd.args([
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--size",
        &TMPFS_SIZE_BYTES.to_string(),
        "--tmpfs",
        "/tmp",
        "--ro-bind",
    ])
    .arg(artifact_path)
    .arg(&container_artifact);

    let container_binary = if paths.binary.starts_with("/usr/") {
        paths.binary.to_string_lossy().into_owned()
    } else {
        cmd.arg("--ro-bind")
            .arg(&paths.binary)
            .arg(CONTAINER_CUSTOM_BINARY);
        CONTAINER_CUSTOM_BINARY.to_owned()
    };

    cmd.arg(&container_binary)
        .arg("--")
        .arg(&container_artifact);
    cmd.process_group(0);
    Ok(cmd)
}

fn kill_process_group(pid: u32, signal: &str) {
    let pgid = format!("-{pid}");
    let _ = Command::new("/usr/bin/kill")
        .args([signal, &pgid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn terminate_process_group(child: &mut std::process::Child) {
    let pid = child.id();
    kill_process_group(pid, "-TERM");
    let grace_deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < grace_deadline {
        if child.try_wait().ok().flatten().is_some() {
            kill_process_group(pid, "-KILL");
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    kill_process_group(pid, "-KILL");
    let _ = child.kill();
    let _ = child.wait();
}

#[derive(Default)]
struct SummaryBuilder {
    error_count: u64,
    warning_count: u64,
    info_count: u64,
    errors: Vec<String>,
    diagnostics: Vec<String>,
    warnings: Vec<String>,
    infos: Vec<String>,
    truncated: bool,
    had_skipped: bool,
    had_timeout: bool,
    had_error: bool,
}

impl SummaryBuilder {
    fn push_finding(&mut self, level: NamcapLevel, line: &str) {
        let (clean, was_cut) = truncate_message(line, MAX_MESSAGE_BYTES);
        if was_cut {
            self.truncated = true;
        }
        match level {
            NamcapLevel::Error => {
                self.error_count = self.error_count.saturating_add(1);
                if self.errors.len() < MAX_SUMMARY_MESSAGES {
                    self.errors.push(clean);
                } else {
                    self.truncated = true;
                }
            }
            NamcapLevel::Warning => {
                self.warning_count = self.warning_count.saturating_add(1);
                if self.warnings.len() < MAX_SUMMARY_MESSAGES {
                    self.warnings.push(clean);
                } else {
                    self.truncated = true;
                }
            }
            NamcapLevel::Info => {
                self.info_count = self.info_count.saturating_add(1);
                if self.infos.len() < MAX_SUMMARY_MESSAGES {
                    self.infos.push(clean);
                } else {
                    self.truncated = true;
                }
            }
        }
    }

    fn push_diagnostic(&mut self, message: &str) {
        let sanitized = sanitize_message_text(&sanitize_notice_text(message));
        let (clean, was_cut) = truncate_message(&sanitized, MAX_MESSAGE_BYTES);
        if was_cut {
            self.truncated = true;
        }
        if !clean.is_empty() && !self.diagnostics.contains(&clean) {
            if self.diagnostics.len() < MAX_SUMMARY_MESSAGES {
                self.diagnostics.push(clean);
            } else {
                self.truncated = true;
            }
        }
    }

    fn status(&self) -> NamcapStatus {
        if self.had_skipped {
            NamcapStatus::Skipped
        } else if self.had_timeout {
            NamcapStatus::Timeout
        } else if self.had_error {
            NamcapStatus::Error
        } else if self.error_count > 0 {
            NamcapStatus::Failed
        } else if self.warning_count > 0 {
            NamcapStatus::Warnings
        } else {
            NamcapStatus::Passed
        }
    }

    fn build(self, mode: NamcapMode) -> V {
        let status = self.status();
        let mut truncated = self.truncated;
        let mut messages: Vec<String> = Vec::new();
        // Priority order: E: findings first, then execution diagnostics, then W:, then I:.
        let ordered = self
            .errors
            .into_iter()
            .chain(self.diagnostics)
            .chain(self.warnings)
            .chain(self.infos);

        for candidate in ordered {
            if messages.len() >= MAX_SUMMARY_MESSAGES {
                truncated = true;
                break;
            }
            messages.push(candidate);
            let probe = json!({
                "namcap": {
                    "mode": mode.as_str(),
                    "status": status.as_str(),
                    "error_count": self.error_count,
                    "warning_count": self.warning_count,
                    "info_count": self.info_count,
                    "truncated": true,
                    "messages": &messages,
                }
            });
            let wire_len = serde_json::to_vec(&probe).map_or(usize::MAX, |v| v.len());
            if wire_len > MAX_SUMMARY_FRAME_BYTES {
                messages.pop();
                truncated = true;
                break;
            }
        }

        json!({
            "mode": mode.as_str(),
            "status": status.as_str(),
            "error_count": self.error_count,
            "warning_count": self.warning_count,
            "info_count": self.info_count,
            "truncated": truncated,
            "messages": messages,
        })
    }
}

struct LogCap<F> {
    emit: F,
    written: usize,
    truncated: bool,
}

impl<F: FnMut(&str)> LogCap<F> {
    fn new(emit: F) -> Self {
        Self {
            emit,
            written: 0,
            truncated: false,
        }
    }

    fn write_raw(&mut self, text: &str) {
        if text.is_empty() || self.truncated {
            return;
        }
        let remaining = MAX_RAW_LOG_BYTES.saturating_sub(self.written);
        if text.len() <= remaining {
            (self.emit)(text);
            self.written += text.len();
        } else {
            let slice = truncate_utf8_bytes(text, remaining);
            if !slice.is_empty() {
                (self.emit)(slice);
                self.written += slice.len();
            }
            self.truncated = true;
            (self.emit)("\n==> namcap raw output truncated at 256 KiB limit\n");
        }
    }

    fn write_meta(&mut self, text: &str) {
        (self.emit)(text);
    }
}

fn split_complete_utf8(carry: &mut Vec<u8>, chunk: &[u8]) -> String {
    let mut combined = Vec::with_capacity(carry.len() + chunk.len());
    combined.extend_from_slice(carry);
    combined.extend_from_slice(chunk);
    carry.clear();

    // Retain any trailing incomplete multi-byte UTF-8 sequence (at most 3 bytes) for the next read.
    let len = combined.len();
    let start = len.saturating_sub(3);
    for i in (start..len).rev() {
        let b = combined[i];
        if b & 0b1000_0000 == 0 {
            break;
        }
        if b & 0b1100_0000 == 0b1100_0000 {
            let expected_len = if b & 0b1110_0000 == 0b1100_0000 {
                2
            } else if b & 0b1111_0000 == 0b1110_0000 {
                3
            } else if b & 0b1111_1000 == 0b1111_0000 {
                4
            } else {
                break;
            };
            if len - i < expected_len {
                carry.extend_from_slice(&combined[i..]);
                combined.truncate(i);
            }
            break;
        }
    }
    String::from_utf8_lossy(&combined).into_owned()
}

fn process_parsed_line(line: &str, builder: &mut SummaryBuilder) {
    let clean = sanitize_message_text(line);
    if clean.is_empty() {
        return;
    }
    if let Some(level) = classify_line(&clean) {
        builder.push_finding(level, &clean);
    } else if is_internal_error_line(&clean) {
        builder.had_error = true;
        builder.push_diagnostic(&clean);
    }
}

enum PackageRunOutcome {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

fn run_single_package<F: FnMut(&str)>(
    paths: &NamcapPaths,
    artifact_path: &Path,
    timeout_secs: u64,
    cancel: Option<&AtomicBool>,
    log: &mut LogCap<F>,
    builder: &mut SummaryBuilder,
) -> Result<PackageRunOutcome> {
    let mut cmd = build_command(paths, artifact_path, timeout_secs)?;
    let (mut reader, writer) = UnixStream::pair()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer.try_clone()?)))
        .stderr(Stdio::from(OwnedFd::from(writer)))
        .spawn()
        .context("failed to spawn namcap sandbox")?;
    drop(cmd);

    let child_pid = child.id();
    // Give GNU timeout a small cushion before Rust-side hard deadline fires,
    // ensuring exit status 124 is observed when possible while still guaranteeing hard termination.
    let hard_deadline = Instant::now() + Duration::from_secs(timeout_secs) + Duration::from_secs(3);
    let mut buf = [0u8; 4096];
    let mut carry = Vec::new();
    let mut line_buf = String::new();
    let mut total_read = 0usize;
    let mut timed_out = false;
    let mut cancelled = false;

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            cancelled = true;
            break;
        }
        let now = Instant::now();
        if now >= hard_deadline {
            timed_out = true;
            break;
        }
        let slice_wait = hard_deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(200));
        let _ = reader.set_read_timeout(Some(slice_wait));
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total_read = total_read.saturating_add(n);
                let text = split_complete_utf8(&mut carry, &buf[..n]);
                log.write_raw(&text);
                for ch in text.chars() {
                    if ch == '\n' {
                        process_parsed_line(&line_buf, builder);
                        line_buf.clear();
                    } else if line_buf.len() < MAX_LINE_PARSE_BYTES {
                        line_buf.push(ch);
                    } else {
                        builder.truncated = true;
                    }
                }
                if total_read >= MAX_READ_BYTES_PER_PACKAGE {
                    builder.truncated = true;
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                if child.try_wait()?.is_some() {
                    break;
                }
            }
            Err(e) => {
                terminate_process_group(&mut child);
                return Err(e.into());
            }
        }
    }

    if !carry.is_empty() {
        let tail = String::from_utf8_lossy(&carry);
        log.write_raw(&tail);
        for ch in tail.chars() {
            if ch == '\n' {
                process_parsed_line(&line_buf, builder);
                line_buf.clear();
            } else if line_buf.len() < MAX_LINE_PARSE_BYTES {
                line_buf.push(ch);
            }
        }
    }
    if !line_buf.is_empty() {
        process_parsed_line(&line_buf, builder);
    }

    if cancelled {
        terminate_process_group(&mut child);
        return Ok(PackageRunOutcome::Cancelled);
    }
    if timed_out {
        terminate_process_group(&mut child);
        return Ok(PackageRunOutcome::TimedOut);
    }

    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            terminate_process_group(&mut child);
            return Ok(PackageRunOutcome::Cancelled);
        }
        if Instant::now() >= hard_deadline {
            terminate_process_group(&mut child);
            return Ok(PackageRunOutcome::TimedOut);
        }
        thread::sleep(Duration::from_millis(20));
    };
    // Defensive cleanup of any straggler descendants in the process group.
    kill_process_group(child_pid, "-KILL");
    Ok(PackageRunOutcome::Exited(status))
}

pub(crate) fn run_for_directory(
    cfg: &V,
    arch: &str,
    profile: &str,
    artifact_dir: &Path,
    mode: NamcapMode,
    cancel: Option<&AtomicBool>,
    emit_log: impl FnMut(&str),
) -> Result<NamcapRunResult> {
    ensure!(mode != NamcapMode::Off, "namcap mode is off");
    let mut log = LogCap::new(emit_log);
    log.write_meta("\n==> [kiln:stage=namcap]\n");
    let result = check_packages(cfg, arch, profile, artifact_dir, mode, cancel, &mut log);
    log.write_meta("\n==> [kiln:stage=namcap:end]\n");
    result
}

fn check_packages(
    cfg: &V,
    arch: &str,
    profile: &str,
    artifact_dir: &Path,
    mode: NamcapMode,
    cancel: Option<&AtomicBool>,
    log: &mut LogCap<impl FnMut(&str)>,
) -> Result<NamcapRunResult> {
    let mut builder = SummaryBuilder::default();
    // Gather .pkg.tar.* entries and refuse symlinks or non-regular files before running namcap.
    let mut packages = Vec::new();
    for path in entries(artifact_dir)? {
        let name = filename(&path)?;
        if !allowed_artifact_name(name, "arch-pkg") {
            continue;
        }
        let meta = path.symlink_metadata()?;
        ensure!(
            !meta.is_symlink() && meta.is_file(),
            "refusing symlink or non-regular package artifact: {name}"
        );
        packages.push(path);
    }

    if packages.is_empty() {
        builder.had_error = true;
        builder.push_diagnostic("no Arch package artifacts found for namcap check");
        log.write_meta("==> namcap notice: no Arch package artifacts found\n");
        let summary = builder.build(mode);
        let strict_error = (mode == NamcapMode::Strict)
            .then(|| "namcap check failed: no Arch package artifacts found".to_owned());
        return Ok(NamcapRunResult {
            summary,
            strict_error,
        });
    }

    // Refuse running namcap as root.
    if effective_uid() == Some(0) {
        let msg = "refusing to execute namcap as root";
        builder.had_error = true;
        builder.push_diagnostic(msg);
        log.write_meta(&format!("==> namcap error: {msg}\n"));
        let summary = builder.build(mode);
        let strict_error =
            (mode == NamcapMode::Strict).then(|| format!("namcap check failed: {msg}"));
        return Ok(NamcapRunResult {
            summary,
            strict_error,
        });
    }

    // Resolve paths and verify required host binaries.
    let paths = match resolve_paths(cfg, arch, profile) {
        Ok(paths) => paths,
        Err(e) => {
            let msg = sanitize_notice_text(&format!("{e:#}"));
            builder.had_error = true;
            builder.push_diagnostic(&msg);
            log.write_meta(&format!("==> namcap error: {msg}\n"));
            let summary = builder.build(mode);
            let strict_error =
                (mode == NamcapMode::Strict).then(|| format!("namcap check failed: {msg}"));
            return Ok(NamcapRunResult {
                summary,
                strict_error,
            });
        }
    };

    if !paths.binary.is_file() {
        let msg = format!("namcap binary not found: {}", paths.binary.display());
        builder.had_skipped = true;
        builder.push_diagnostic(&msg);
        log.write_meta(&format!("==> namcap notice: {msg} (mode={mode})\n"));
        let summary = builder.build(mode);
        let strict_error =
            (mode == NamcapMode::Strict).then(|| format!("namcap check failed: {msg}"));
        return Ok(NamcapRunResult {
            summary,
            strict_error,
        });
    }

    for tool in ["/usr/bin/bwrap", "/usr/bin/prlimit", "/usr/bin/timeout"] {
        if !Path::new(tool).is_file() {
            let msg = format!("required namcap sandbox tool not found: {tool}");
            builder.had_error = true;
            builder.push_diagnostic(&msg);
            log.write_meta(&format!("==> namcap error: {msg}\n"));
            let summary = builder.build(mode);
            let strict_error =
                (mode == NamcapMode::Strict).then(|| format!("namcap check failed: {msg}"));
            return Ok(NamcapRunResult {
                summary,
                strict_error,
            });
        }
    }

    let total_deadline = Instant::now() + Duration::from_secs(paths.total_timeout_secs);
    for pkg in &packages {
        let pkg_name = filename(pkg)?;
        let now = Instant::now();
        if now >= total_deadline {
            let msg = format!(
                "{pkg_name}: namcap job time budget ({}s) exhausted before checking remaining package",
                paths.total_timeout_secs
            );
            builder.had_timeout = true;
            builder.push_diagnostic(&msg);
            log.write_meta(&format!("==> namcap notice: {msg}\n"));
            break;
        }
        let remaining_total = total_deadline
            .saturating_duration_since(now)
            .as_secs()
            .max(1);
        let pkg_timeout = paths.per_package_timeout_secs.min(remaining_total);

        log.write_meta(&format!("==> namcap checking {pkg_name}\n"));
        match run_single_package(
            pkg_paths(&paths),
            pkg,
            pkg_timeout,
            cancel,
            log,
            &mut builder,
        ) {
            Ok(PackageRunOutcome::Cancelled) => bail!("build cancelled"),
            Ok(PackageRunOutcome::TimedOut) => {
                let msg =
                    format!("{pkg_name}: namcap check reached the {pkg_timeout}s time budget");
                builder.had_timeout = true;
                builder.push_diagnostic(&msg);
                log.write_meta(&format!("==> namcap notice: {msg}\n"));
            }
            Ok(PackageRunOutcome::Exited(status)) => {
                if status.code() == Some(124) {
                    let msg =
                        format!("{pkg_name}: namcap check reached the {pkg_timeout}s time budget");
                    builder.had_timeout = true;
                    builder.push_diagnostic(&msg);
                    log.write_meta(&format!("==> namcap notice: {msg}\n"));
                } else if !status.success() {
                    let detail = match (status.code(), status.signal()) {
                        (Some(code), _) => {
                            format!("{pkg_name}: namcap exited with code {code}")
                        }
                        (None, Some(sig)) => {
                            format!("{pkg_name}: namcap terminated by signal {sig}")
                        }
                        _ => format!("{pkg_name}: namcap execution failed"),
                    };
                    builder.had_error = true;
                    builder.push_diagnostic(&detail);
                    log.write_meta(&format!("==> namcap notice: {detail}\n"));
                }
            }
            Err(e) => {
                let detail =
                    sanitize_notice_text(&format!("{pkg_name}: namcap sandbox error: {e:#}"));
                builder.had_error = true;
                builder.push_diagnostic(&detail);
                log.write_meta(&format!("==> namcap notice: {detail}\n"));
            }
        }
    }

    if log.truncated {
        builder.truncated = true;
    }

    let status = builder.status();
    let error_count = builder.error_count;
    let warning_count = builder.warning_count;
    let info_count = builder.info_count;
    let summary = builder.build(mode);

    log.write_meta(&format!(
        "==> namcap finished (mode={mode}, status={}, errors={error_count}, warnings={warning_count}, info={info_count})\n",
        status.as_str()
    ));

    let strict_error = if mode == NamcapMode::Strict && !strict_passed(&summary) {
        let reason = match status {
            NamcapStatus::Failed => {
                format!("namcap check failed: {error_count} error(s) detected")
            }
            NamcapStatus::Timeout => "namcap check failed: exceeded namcap time budget".to_owned(),
            NamcapStatus::Skipped => "namcap check failed: namcap tool unavailable".to_owned(),
            NamcapStatus::Error => {
                let first = summary["messages"]
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(V::as_str)
                    .unwrap_or("execution or parse error");
                format!("namcap check failed: {first}")
            }
            NamcapStatus::Passed | NamcapStatus::Warnings => {
                "namcap check failed: unexpected strict status".to_owned()
            }
        };
        Some(reason)
    } else {
        None
    };

    Ok(NamcapRunResult {
        summary,
        strict_error,
    })
}

fn pkg_paths(paths: &NamcapPaths) -> &NamcapPaths {
    paths
}

pub(crate) fn strict_passed(summary: &V) -> bool {
    summary["mode"].as_str() == Some("strict")
        && matches!(summary["status"].as_str(), Some("passed" | "warnings"))
        && summary["error_count"].as_u64() == Some(0)
}

pub(crate) fn skipped_summary(mode: NamcapMode, reason: &str) -> V {
    let mut builder = SummaryBuilder {
        had_skipped: true,
        ..Default::default()
    };
    builder.push_diagnostic(reason);
    builder.build(mode)
}

/// Strictly validate a worker-reported `namcap` summary against schema, enums, counts, and size budgets.
pub(crate) fn validate_summary(value: &V, expected_mode: NamcapMode) -> Result<V> {
    ensure!(
        expected_mode != NamcapMode::Off,
        "unexpected namcap summary when namcap mode is off"
    );
    let encoded_len = serde_json::to_vec(value)?.len();
    ensure!(
        encoded_len <= MAX_SUMMARY_SERVER_BYTES,
        "namcap summary exceeds {MAX_SUMMARY_SERVER_BYTES}-byte limit"
    );
    let obj = value
        .as_object()
        .context("namcap summary must be a JSON object")?;
    const ALLOWED_KEYS: [&str; 7] = [
        "mode",
        "status",
        "error_count",
        "warning_count",
        "info_count",
        "truncated",
        "messages",
    ];
    for key in obj.keys() {
        ensure!(
            ALLOWED_KEYS.contains(&key.as_str()),
            "unexpected field {key:?} in namcap summary"
        );
    }
    for key in ALLOWED_KEYS {
        ensure!(
            obj.contains_key(key),
            "missing required field {key:?} in namcap summary"
        );
    }

    let mode_str = obj["mode"]
        .as_str()
        .context("namcap.mode must be a string")?;
    let mode = NamcapMode::parse(mode_str)?;
    ensure!(
        mode == expected_mode,
        "namcap.mode {mode} does not match job mode {expected_mode}"
    );

    let status_str = obj["status"]
        .as_str()
        .context("namcap.status must be a string")?;
    let status = NamcapStatus::parse(status_str)?;

    let count = |field: &str| -> Result<u64> {
        let n = obj[field]
            .as_u64()
            .with_context(|| format!("namcap.{field} must be a non-negative integer"))?;
        ensure!(
            n <= MAX_SUMMARY_COUNT,
            "namcap.{field} exceeds maximum bound"
        );
        Ok(n)
    };
    let error_count = count("error_count")?;
    let warning_count = count("warning_count")?;
    let info_count = count("info_count")?;
    let truncated = obj["truncated"]
        .as_bool()
        .context("namcap.truncated must be a boolean")?;

    match status {
        NamcapStatus::Passed => ensure!(
            error_count == 0 && warning_count == 0,
            "namcap status 'passed' requires zero errors and zero warnings"
        ),
        NamcapStatus::Warnings => ensure!(
            error_count == 0 && warning_count > 0,
            "namcap status 'warnings' requires zero errors and at least one warning"
        ),
        NamcapStatus::Failed => ensure!(
            error_count > 0,
            "namcap status 'failed' requires error_count > 0"
        ),
        NamcapStatus::Skipped | NamcapStatus::Timeout | NamcapStatus::Error => {}
    }

    let raw_messages = obj["messages"]
        .as_array()
        .context("namcap.messages must be an array")?;
    ensure!(
        raw_messages.len() <= MAX_SUMMARY_MESSAGES,
        "namcap.messages exceeds limit of {MAX_SUMMARY_MESSAGES} entries"
    );
    let mut messages = Vec::with_capacity(raw_messages.len());
    for item in raw_messages {
        let text = item
            .as_str()
            .context("namcap.messages entries must be strings")?;
        ensure!(
            !text.is_empty() && text.len() <= MAX_MESSAGE_BYTES,
            "namcap message must be 1..={MAX_MESSAGE_BYTES} bytes"
        );
        ensure!(
            !text.chars().any(char::is_control),
            "namcap message must not contain control characters"
        );
        messages.push(text.to_owned());
    }

    Ok(json!({
        "mode": mode.as_str(),
        "status": status.as_str(),
        "error_count": error_count,
        "warning_count": warning_count,
        "info_count": info_count,
        "truncated": truncated,
        "messages": messages,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn mode_ordering_and_whitelist_parsing() -> Result<()> {
        assert!(NamcapMode::Off < NamcapMode::Warn);
        assert!(NamcapMode::Warn < NamcapMode::Strict);
        assert_eq!(NamcapMode::parse("off")?, NamcapMode::Off);
        assert_eq!(NamcapMode::parse("warn")?, NamcapMode::Warn);
        assert_eq!(NamcapMode::parse("strict")?, NamcapMode::Strict);
        for bad in ["", "OFF", "error", "all", "warn;rm", "1"] {
            assert!(NamcapMode::parse(bad).is_err(), "should reject {bad:?}");
        }
        Ok(())
    }

    #[test]
    fn parses_lines_and_prioritizes_errors_within_socket_frame_budget() {
        let mut builder = SummaryBuilder::default();
        // Feed 40 infos, 40 warnings, and 20 errors (all with exit 0 semantics).
        for i in 0..40 {
            process_parsed_line(
                &format!("demo I: info message {i} {}", "x".repeat(300)),
                &mut builder,
            );
        }
        for i in 0..40 {
            process_parsed_line(
                &format!("demo W: warning message {i} {}", "y".repeat(300)),
                &mut builder,
            );
        }
        for i in 0..20 {
            process_parsed_line(
                &format!(
                    "\x1b[91mdemo E:\x1b[0m critical error {i} {}",
                    "z".repeat(300)
                ),
                &mut builder,
            );
        }
        // Line whose warning text happens to mention "E:" must still be counted as W:
        process_parsed_line("demo W: text mentions E: something", &mut builder);

        let summary = builder.build(NamcapMode::Strict);
        assert_eq!(summary["status"], "failed");
        assert_eq!(summary["error_count"], 20);
        assert_eq!(summary["warning_count"], 41);
        assert_eq!(summary["info_count"], 40);
        assert_eq!(summary["truncated"], true);

        let msgs = summary["messages"].as_array().unwrap();
        assert!(!msgs.is_empty() && msgs.len() <= MAX_SUMMARY_MESSAGES);
        // First 20 messages must all be E: errors (E: prioritized over W:/I:).
        let e_count = msgs
            .iter()
            .filter(|m| m.as_str().unwrap().contains("E:"))
            .count();
        assert_eq!(
            e_count, 20,
            "all 20 E: findings should be prioritized first"
        );
        for m in &msgs[..20] {
            assert!(m.as_str().unwrap().contains("E:"), "expected E: first: {m}");
        }
        let wire = serde_json::to_vec(&json!({"namcap": summary})).unwrap();
        assert!(
            wire.len() <= MAX_SUMMARY_FRAME_BYTES && wire.len() < 16384,
            "wire frame {} bytes exceeded budget",
            wire.len()
        );
    }

    #[test]
    fn detects_python_traceback_and_namcap_error_lines_without_e_prefix() {
        let mut builder = SummaryBuilder::default();
        process_parsed_line("Traceback (most recent call last):", &mut builder);
        process_parsed_line(
            "  File \"/usr/bin/namcap\", line 1, in <module>",
            &mut builder,
        );
        let summary = builder.build(NamcapMode::Strict);
        assert_eq!(summary["status"], "error");
        assert_eq!(summary["error_count"], 0);
        assert!(!strict_passed(&summary));

        let mut builder2 = SummaryBuilder::default();
        process_parsed_line(
            "Error: /artifact/bad.pkg.tar.zst is empty or is not a valid package",
            &mut builder2,
        );
        let summary2 = builder2.build(NamcapMode::Strict);
        assert_eq!(summary2["status"], "error");
        assert!(!strict_passed(&summary2));
    }

    #[test]
    fn truncates_raw_log_at_256kib_on_utf8_char_boundary() {
        let mut emitted = String::new();
        let mut cap = LogCap::new(|chunk: &str| emitted.push_str(chunk));
        // 3-byte Chinese chars (e.g. '汉') to land right across the 256 KiB boundary.
        let line = "demo W: 中文测试数据🚀\n";
        while !cap.truncated {
            cap.write_raw(line);
        }
        assert!(cap.truncated);
        assert!(cap.written <= MAX_RAW_LOG_BYTES);
        assert!(cap.written >= MAX_RAW_LOG_BYTES - 4);
        assert!(!emitted.contains('\u{FFFD}'));
        assert!(emitted.contains("truncated at 256 KiB limit"));
    }

    #[test]
    fn builds_isolated_sandbox_command_and_rejects_symlinks_and_cross_arch_host_fallback()
    -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "kiln-namcap-cmd-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir_all(&dir)?;
        let arm_chroot = dir.join("arm-chroot");
        fs::create_dir_all(arm_chroot.join("var/lib/pacman"))?;
        fs::create_dir_all(arm_chroot.join("etc/pacman.d"))?;
        fs::create_dir_all(arm_chroot.join("etc/makepkg.conf.d"))?;
        fs::write(arm_chroot.join("etc/pacman.conf"), "[options]\n")?;
        fs::write(arm_chroot.join("etc/makepkg.conf"), "CARCH=aarch64\n")?;
        fs::write(arm_chroot.join("etc/ld.so.cache"), b"fake-arm-ld-cache")?;

        let pkg = dir.join("demo-1-1-aarch64.pkg.tar.zst");
        fs::write(&pkg, b"dummy")?;
        let link = dir.join("link-1-1-aarch64.pkg.tar.zst");
        symlink(&pkg, &link)?;

        let cfg = json!({
            "executor": "sandbox",
            "rootfs": arm_chroot.to_string_lossy(),
        });
        let paths = resolve_paths(&cfg, "aarch64", "extra-aarch64")?;
        assert_eq!(paths.pacman_db, arm_chroot.join("var/lib/pacman"));
        assert_eq!(paths.pacman_conf, arm_chroot.join("etc/pacman.conf"));
        assert_eq!(paths.makepkg_conf, arm_chroot.join("etc/makepkg.conf"));
        assert_eq!(paths.ld_so_cache, arm_chroot.join("etc/ld.so.cache"));

        // Reject symlink artifact before executing namcap.
        let err = build_command(&paths, &link, 30).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err:#}");

        let cmd = build_command(&paths, &pkg, 30)?;
        assert_eq!(cmd.get_program(), "/usr/bin/prlimit");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for required in [
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--size",
            &TMPFS_SIZE_BYTES.to_string(),
            "--tmpfs",
            "/usr/bin/bwrap",
            "/usr/bin/timeout",
            "/usr/bin/namcap",
            "--",
            "/artifact/demo-1-1-aarch64.pkg.tar.zst",
        ] {
            assert!(
                args.iter().any(|a| a == required),
                "missing sandbox arg {required:?} in {args:?}"
            );
        }
        // Verify ARM chroot pacman DB and ld.so.cache are bound read-only inside bwrap.
        let bind_pos = args.windows(3).position(|w| {
            w[0] == "--ro-bind"
                && w[1] == arm_chroot.join("var/lib/pacman").to_string_lossy()
                && w[2] == "/var/lib/pacman"
        });
        assert!(
            bind_pos.is_some(),
            "ARM pacman DB ro-bind missing: {args:?}"
        );
        let ld_cache_pos = args.windows(3).position(|w| {
            w[0] == "--ro-bind"
                && w[1] == arm_chroot.join("etc/ld.so.cache").to_string_lossy()
                && w[2] == "/etc/ld.so.cache"
        });
        assert!(
            ld_cache_pos.is_some(),
            "ARM ld.so.cache ro-bind missing: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--share-net"),
            "must stay offline"
        );

        let cross_arch = if std::env::consts::ARCH == "aarch64" {
            "x86_64"
        } else {
            "aarch64"
        };

        // Cross-arch without ARM pacman DB must refuse fallback to host /var/lib/pacman.
        let missing_arm_cfg = json!({
            "executor": "sandbox",
            "rootfs": dir.join("missing-arm-rootfs").to_string_lossy(),
        });
        let err = resolve_paths(&missing_arm_cfg, cross_arch, &format!("extra-{cross_arch}"))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("refusing to fall back to host pacman DB"),
            "{err:#}"
        );

        // Cross-arch with pacman DB/configs but missing ld.so.cache must refuse host fallback.
        let no_cache_chroot = dir.join("arm-no-ldcache");
        fs::create_dir_all(no_cache_chroot.join("var/lib/pacman"))?;
        fs::create_dir_all(no_cache_chroot.join("etc"))?;
        fs::write(no_cache_chroot.join("etc/pacman.conf"), "[options]\n")?;
        fs::write(no_cache_chroot.join("etc/makepkg.conf"), "CARCH=aarch64\n")?;
        let no_cache_cfg = json!({
            "executor": "sandbox",
            "rootfs": no_cache_chroot.to_string_lossy(),
        });
        let err =
            resolve_paths(&no_cache_cfg, cross_arch, &format!("extra-{cross_arch}")).unwrap_err();
        assert!(
            err.to_string()
                .contains("refusing to fall back to host ld.so.cache"),
            "{err:#}"
        );

        // Cross-arch with ld.so.cache but without etc/pacman.d or etc/makepkg.conf.d must NOT
        // fall back to host /etc/pacman.d or /etc/makepkg.conf.d.
        fs::write(no_cache_chroot.join("etc/ld.so.cache"), b"arm-cache")?;
        let cross_paths = resolve_paths(&no_cache_cfg, cross_arch, &format!("extra-{cross_arch}"))?;
        assert_eq!(cross_paths.pacman_d, None);
        assert_eq!(cross_paths.makepkg_conf_d, None);

        // Symlink pacman_db and target ld.so.cache must be rejected.
        let db_link = dir.join("pacman-db-symlink");
        symlink(arm_chroot.join("var/lib/pacman"), &db_link)?;
        let symlink_db_cfg = json!({
            "executor": "sandbox",
            "rootfs": arm_chroot.to_string_lossy(),
            "namcap": {
                "pacman_db": db_link.to_string_lossy(),
            }
        });
        let err =
            resolve_paths(&symlink_db_cfg, cross_arch, &format!("extra-{cross_arch}")).unwrap_err();
        assert!(err.to_string().contains("non-symlink directory"), "{err:#}");

        let cache_link = no_cache_chroot.join("etc/ld.so.cache");
        fs::remove_file(&cache_link)?;
        symlink(arm_chroot.join("etc/ld.so.cache"), &cache_link)?;
        let err =
            resolve_paths(&no_cache_cfg, cross_arch, &format!("extra-{cross_arch}")).unwrap_err();
        assert!(
            err.to_string().contains("refusing symlink ld.so.cache"),
            "{err:#}"
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn server_validator_rejects_malformed_and_oversized_summaries() -> Result<()> {
        let valid = json!({
            "mode": "strict",
            "status": "passed",
            "error_count": 0,
            "warning_count": 0,
            "info_count": 1,
            "truncated": false,
            "messages": ["demo I: info"],
        });
        assert_eq!(validate_summary(&valid, NamcapMode::Strict)?, valid);
        assert!(strict_passed(&valid));

        let cases = [
            // Mode mismatch
            (valid.clone(), NamcapMode::Warn, "does not match"),
            // Unexpected summary when off
            (valid.clone(), NamcapMode::Off, "namcap mode is off"),
            // Extra field
            (
                json!({
                    "mode": "warn", "status": "passed", "error_count": 0,
                    "warning_count": 0, "info_count": 0, "truncated": false,
                    "messages": [], "forged": true
                }),
                NamcapMode::Warn,
                "unexpected field",
            ),
            // Invalid status enum
            (
                json!({
                    "mode": "warn", "status": "ok", "error_count": 0,
                    "warning_count": 0, "info_count": 0, "truncated": false,
                    "messages": []
                }),
                NamcapMode::Warn,
                "invalid namcap status",
            ),
            // Contradictory passed with errors
            (
                json!({
                    "mode": "strict", "status": "passed", "error_count": 1,
                    "warning_count": 0, "info_count": 0, "truncated": false,
                    "messages": ["demo E: bad"]
                }),
                NamcapMode::Strict,
                "requires zero errors",
            ),
            // Too many messages (> 64)
            (
                json!({
                    "mode": "warn", "status": "warnings", "error_count": 0,
                    "warning_count": 65, "info_count": 0, "truncated": false,
                    "messages": vec!["demo W: warn"; 65]
                }),
                NamcapMode::Warn,
                "exceeds limit of 64",
            ),
            // Oversized message (> 512 bytes)
            (
                json!({
                    "mode": "warn", "status": "warnings", "error_count": 0,
                    "warning_count": 1, "info_count": 0, "truncated": false,
                    "messages": ["x".repeat(513)]
                }),
                NamcapMode::Warn,
                "1..=512 bytes",
            ),
            // Total JSON > 16 KiB
            (
                json!({
                    "mode": "warn", "status": "warnings", "error_count": 0,
                    "warning_count": 64, "info_count": 0, "truncated": false,
                    "messages": vec!["x".repeat(400); 64]
                }),
                NamcapMode::Warn,
                "16384-byte limit",
            ),
            // Control characters (OSC 52, NUL, CR/LF, tab, C1 CSI) rejected on server
            (
                json!({
                    "mode": "warn", "status": "warnings", "error_count": 0,
                    "warning_count": 1, "info_count": 0, "truncated": false,
                    "messages": ["demo W: \x1b]52;c;Zm9v\x07bad"]
                }),
                NamcapMode::Warn,
                "control characters",
            ),
            (
                json!({
                    "mode": "warn", "status": "warnings", "error_count": 0,
                    "warning_count": 1, "info_count": 0, "truncated": false,
                    "messages": ["demo W: nul\x00byte"]
                }),
                NamcapMode::Warn,
                "control characters",
            ),
            (
                json!({
                    "mode": "warn", "status": "warnings", "error_count": 0,
                    "warning_count": 1, "info_count": 0, "truncated": false,
                    "messages": ["demo W: cr\r\nlf"]
                }),
                NamcapMode::Warn,
                "control characters",
            ),
            (
                json!({
                    "mode": "warn", "status": "warnings", "error_count": 0,
                    "warning_count": 1, "info_count": 0, "truncated": false,
                    "messages": ["demo W: c1\u{009b}31mred"]
                }),
                NamcapMode::Warn,
                "control characters",
            ),
        ];
        for (payload, expected_mode, expected_err) in cases {
            let err = validate_summary(&payload, expected_mode).unwrap_err();
            assert!(
                err.to_string().contains(expected_err),
                "expected {expected_err:?}, got {err:#}"
            );
        }

        // Worker-side sanitization removes ANSI/OSC and collapses remaining control chars.
        let mut builder = SummaryBuilder::default();
        process_parsed_line(
            "demo W: \x1b]52;c;c2VjcmV0\x07msg\x00with\ttab\rand\u{009b}31mC1",
            &mut builder,
        );
        let sanitized = builder.build(NamcapMode::Warn);
        let msg = sanitized["messages"][0].as_str().unwrap();
        assert!(
            !msg.chars().any(char::is_control),
            "leaked control: {msg:?}"
        );
        assert_eq!(msg, "demo W: msg with tab and 31mC1");
        assert_eq!(validate_summary(&sanitized, NamcapMode::Warn)?, sanitized);
        Ok(())
    }
}
