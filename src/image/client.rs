use clap::{Args, Subcommand, value_parser};
use kiln_build_protocol::{
    Artifact, BuildError, Capability, ErrorCode, FailureCode, Job, JobState, LogPage,
    PROTOCOL_VERSION, RecipeRef,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
    time::Duration,
};

pub const EXIT_OK: u8 = 0;
pub const EXIT_REQUEST: u8 = 2;
pub const EXIT_AUTH: u8 = 3;
pub const EXIT_CONFLICT: u8 = 4;
pub const EXIT_JOB_STATE: u8 = 5;
pub const EXIT_INTEGRITY: u8 = 6;
pub const EXIT_NETWORK: u8 = 7;

const STREAM_BUFFER_BYTES: usize = 128 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const CONTROL_TIMEOUT_SECS: u64 = 30;
const DOWNLOAD_TIMEOUT_SECS: u64 = 3600;
const FOLLOW_POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Args)]
#[command(
    about = "Submit, inspect, cancel, follow logs, and download artifacts from the Kiln image build service.",
    after_help = "Configuration (strictly separate from package builder settings):
  Priority: CLI flags > environment variables > image config file.
  Environment variables:
    KILN_IMAGE_URL          Image controller origin (e.g. https://image.example.org)
    KILN_IMAGE_TOKEN        Client Bearer token (prefer KILN_IMAGE_TOKEN_FILE)
    KILN_IMAGE_TOKEN_FILE   Path to file containing the client Bearer token
    KILN_IMAGE_CONFIG       Path to image client TOML config file
  Default config search:
    $XDG_CONFIG_HOME/kiln-image/client.toml (or ~/.config/kiln-image/client.toml)
    /etc/kiln-image/client.toml
    [image] table in $XDG_CONFIG_HOME/kiln-builder/client.toml or /etc/kiln-builder/client.toml

Exit codes (consistent across table and --json output):
  0  Success
  2  Invalid arguments, configuration error, or 4xx admission/request rejection
  3  Authentication or authorization failure (HTTP 401/403)
  4  Resource not found, state conflict (HTTP 404/409), or destination already exists
  5  Job ended in failed/cancelled state or is not downloadable
  6  Download protocol or integrity verification failure (size/SHA-256 mismatch)
  7  Network, transport, or 5xx server error

Examples:
  kilnc image submit --recipe arch-minimal@1 --arch x86_64 --format iso --package tree
  kilnc image status 1
  kilnc image logs 1 --cursor 0 --follow
  kilnc image cancel 1
  kilnc image download 1 -o ./arch-minimal-x86_64.iso"
)]
pub struct ImageArgs {
    /// Image controller base URL (overrides KILN_IMAGE_URL and config).
    #[arg(long, visible_alias = "image-url", global = true, value_name = "URL")]
    pub url: Option<String>,

    /// Image controller client Bearer token (prefer --token-file or KILN_IMAGE_TOKEN_FILE).
    #[arg(
        long,
        visible_alias = "image-token",
        global = true,
        value_name = "TOKEN"
    )]
    pub token: Option<String>,

    /// Read image controller client Bearer token from FILE.
    #[arg(
        long,
        visible_alias = "image-token-file",
        global = true,
        value_name = "FILE",
        value_hint = clap::ValueHint::FilePath
    )]
    pub token_file: Option<PathBuf>,

    /// Read dedicated image client configuration from FILE.
    #[arg(
        long,
        global = true,
        value_name = "FILE",
        value_hint = clap::ValueHint::FilePath
    )]
    pub image_config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: ImageCommand,
}

#[derive(Args)]
pub struct ImageSubmitArgs {
    /// Recipe identifier, either <id>@<revision> or <id> paired with --recipe-version.
    #[arg(long, value_name = "RECIPE", default_value = "arch-minimal@1")]
    pub recipe: String,

    /// Explicit recipe revision (alternative to the @revision suffix on --recipe).
    #[arg(long, visible_alias = "revision", value_name = "REVISION")]
    pub recipe_version: Option<String>,

    /// Target architecture.
    #[arg(long, value_name = "ARCH", default_value = "x86_64")]
    pub arch: String,

    /// Target image format.
    #[arg(long, value_name = "FORMAT", default_value = "iso")]
    pub format: String,

    /// Extra approved package to install in the image. Repeat for multiple packages.
    #[arg(short = 'p', long = "package", value_name = "PKG")]
    pub packages: Vec<String>,

    /// Optional Idempotency-Key header (1-128 chars).
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

#[derive(Subcommand)]
pub enum ImageCommand {
    /// Submit an image build job to the image controller.
    #[command(after_help = "Examples:
  kilnc image submit --recipe arch-minimal@1 --package tree
  kilnc image submit --recipe arch-minimal --recipe-version 1 --arch x86_64 --format iso --json")]
    Submit(ImageSubmitArgs),

    /// Show image build job status, recipe/target summary, failure details, and artifacts.
    #[command(after_help = "Example: kilnc image status 1 --json")]
    Status {
        /// Image job ID returned by `kilnc image submit`.
        #[arg(value_name = "JOB_ID", value_parser = value_parser!(u64).range(1..))]
        job_id: u64,
    },

    /// Read or follow image build logs using a byte cursor.
    #[command(after_help = "Examples:
  kilnc image logs 1
  kilnc image logs 1 --cursor 1024 --json
  kilnc image logs 1 --follow")]
    Logs {
        /// Image job ID returned by `kilnc image submit`.
        #[arg(value_name = "JOB_ID", value_parser = value_parser!(u64).range(1..))]
        job_id: u64,

        /// Starting byte cursor (offset) in the attempt log.
        #[arg(
            long,
            visible_alias = "after",
            value_name = "BYTES",
            default_value_t = 0
        )]
        cursor: u64,

        /// Specific attempt generation to read. Defaults to the latest/active attempt.
        #[arg(long, visible_alias = "generation", value_name = "GEN", value_parser = value_parser!(u32).range(1..))]
        attempt: Option<u32>,

        /// Stream logs until the job reaches a terminal state (or the chosen attempt seals).
        #[arg(short, long)]
        follow: bool,
    },

    /// Request cancellation of a queued or running image build job.
    #[command(after_help = "Example: kilnc image cancel 1 --json")]
    Cancel {
        /// Image job ID returned by `kilnc image submit`.
        #[arg(value_name = "JOB_ID", value_parser = value_parser!(u64).range(1..))]
        job_id: u64,
    },

    /// Stream-download and verify a published image artifact with Range/If-Range resume.
    #[command(after_help = "Examples:
  kilnc image download 1 -o ./arch-minimal-x86_64.iso
  kilnc image download 1 --artifact arch-minimal-x86_64.iso -o ./out --json
  kilnc image download 1 -o ./arch-minimal-x86_64.iso --force")]
    Download {
        /// Image job ID returned by `kilnc image submit`.
        #[arg(value_name = "JOB_ID", value_parser = value_parser!(u64).range(1..))]
        job_id: u64,

        /// Artifact filename (optional when the manifest has a single artifact).
        #[arg(short = 'a', long, value_name = "NAME")]
        artifact: Option<String>,

        /// Destination file path or existing output directory.
        #[arg(short = 'o', long, value_name = "PATH", value_hint = clap::ValueHint::AnyPath)]
        output: Option<PathBuf>,

        /// Atomically replace an existing destination file after verification succeeds.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone)]
struct SecretToken(String);

impl SecretToken {
    fn new(raw: String) -> std::result::Result<Self, CliError> {
        if raw.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_CONFIG",
                "image Bearer token must not contain control characters",
            ));
        }
        Ok(Self(raw))
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl std::fmt::Display for SecretToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug)]
struct CliError {
    exit_code: u8,
    code: String,
    message: String,
    field: Option<String>,
    http_status: Option<u16>,
    details: Option<V>,
}

impl CliError {
    fn local(exit_code: u8, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            code: code.into(),
            message: message.into(),
            field: None,
            http_status: None,
            details: None,
        }
    }

    fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    fn with_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    fn with_details(mut self, details: V) -> Self {
        self.details = Some(details);
        self
    }

    fn from_http(status: u16, body: &[u8]) -> Self {
        if let Ok(err) = serde_json::from_slice::<BuildError>(body) {
            let code_str = error_code_str(err.code).to_owned();
            let exit_code = exit_code_for_http(status, Some(err.code));
            Self {
                exit_code,
                code: code_str,
                message: err.message,
                field: err.field,
                http_status: Some(status),
                details: None,
            }
        } else {
            let code = match status {
                401 => "UNAUTHENTICATED",
                403 => "FORBIDDEN",
                404 => "NOT_FOUND",
                409 => "CONFLICT",
                413 => "PAYLOAD_TOO_LARGE",
                416 => "RANGE_NOT_SATISFIABLE",
                400..=499 => "INVALID_REQUEST",
                _ => "SERVER_ERROR",
            };
            Self {
                exit_code: exit_code_for_http(status, None),
                code: code.to_owned(),
                message: format!("image controller returned HTTP {status}"),
                field: None,
                http_status: Some(status),
                details: None,
            }
        }
    }

    fn print(&self, as_json: bool) {
        if as_json {
            let mut obj = serde_json::Map::new();
            obj.insert("code".into(), json!(self.code));
            obj.insert("message".into(), json!(self.message));
            if let Some(field) = &self.field {
                obj.insert("field".into(), json!(field));
            }
            if let Some(status) = self.http_status {
                obj.insert("http_status".into(), json!(status));
            }
            obj.insert("exit_code".into(), json!(self.exit_code));
            if let Some(details) = &self.details {
                obj.insert("details".into(), details.clone());
            }
            let payload = json!({ "error": V::Object(obj) });
            let _ = serde_json::to_writer_pretty(io::stderr().lock(), &payload);
            let _ = writeln!(io::stderr());
            return;
        }
        let mut meta = Vec::new();
        if let Some(status) = self.http_status {
            meta.push(format!("HTTP {status}"));
        }
        if let Some(field) = &self.field {
            meta.push(format!("field {field}"));
        }
        if meta.is_empty() {
            eprintln!("Error [{}]: {}", self.code, self.message);
        } else {
            eprintln!(
                "Error [{}] ({}): {}",
                self.code,
                meta.join(", "),
                self.message
            );
        }
    }
}

fn error_code_str(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::InvalidRequest => "INVALID_REQUEST",
        ErrorCode::UnsupportedVersion => "UNSUPPORTED_VERSION",
        ErrorCode::UnsupportedTarget => "UNSUPPORTED_TARGET",
        ErrorCode::UnknownRecipe => "UNKNOWN_RECIPE",
        ErrorCode::UnknownPackage => "UNKNOWN_PACKAGE",
        ErrorCode::PackageGroup => "PACKAGE_GROUP",
        ErrorCode::LeaseLost => "LEASE_LOST",
        ErrorCode::Conflict => "CONFLICT",
        ErrorCode::Unauthenticated => "UNAUTHENTICATED",
        ErrorCode::Forbidden => "FORBIDDEN",
        ErrorCode::NotFound => "NOT_FOUND",
        ErrorCode::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
        ErrorCode::RangeNotSatisfiable => "RANGE_NOT_SATISFIABLE",
    }
}

fn failure_code_str(code: FailureCode) -> &'static str {
    match code {
        FailureCode::BackendFailed => "BACKEND_FAILED",
        FailureCode::TransportFailed => "TRANSPORT_FAILED",
        FailureCode::LeaseLost => "LEASE_LOST",
    }
}

fn exit_code_for_http(status: u16, code: Option<ErrorCode>) -> u8 {
    match (status, code) {
        (401 | 403, _) | (_, Some(ErrorCode::Unauthenticated | ErrorCode::Forbidden)) => EXIT_AUTH,
        (404 | 409, _)
        | (_, Some(ErrorCode::NotFound | ErrorCode::Conflict | ErrorCode::LeaseLost)) => {
            EXIT_CONFLICT
        }
        (400..=499, _) => EXIT_REQUEST,
        _ => EXIT_NETWORK,
    }
}

#[derive(Debug, Default)]
struct ImageFileConfig {
    url: Option<String>,
    token: Option<SecretToken>,
}

fn read_token_file(path: &Path) -> std::result::Result<SecretToken, CliError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "INVALID_CONFIG",
            format!("reading image token file {}: {err}", path.display()),
        )
    })?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_CONFIG",
            format!("image token file {} is empty", path.display()),
        ));
    }
    SecretToken::new(trimmed.to_owned())
}

fn parse_image_table(
    table: &toml::map::Map<String, toml::Value>,
    config_path: &Path,
    scope: &str,
) -> std::result::Result<ImageFileConfig, CliError> {
    for key in table.keys() {
        if !matches!(key.as_str(), "url" | "token" | "token_file") {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_CONFIG",
                format!(
                    "unknown key '{key}' in {scope} ({}); expected url, token, or token_file",
                    config_path.display()
                ),
            ));
        }
    }
    let url = match table.get("url") {
        Some(toml::Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_CONFIG",
                format!("{scope}.url in {} must be a string", config_path.display()),
            ));
        }
        None => None,
    };
    let inline = match table.get("token") {
        Some(toml::Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_CONFIG",
                format!(
                    "{scope}.token in {} must be a string",
                    config_path.display()
                ),
            ));
        }
        None => None,
    };
    let token_file = match table.get("token_file") {
        Some(toml::Value::String(s)) => Some(PathBuf::from(s)),
        Some(_) => {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_CONFIG",
                format!(
                    "{scope}.token_file in {} must be a string",
                    config_path.display()
                ),
            ));
        }
        None => None,
    };
    if inline.is_some() && token_file.is_some() {
        return Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_CONFIG",
            format!(
                "specify at most one of token or token_file in {scope} ({})",
                config_path.display()
            ),
        ));
    }
    let token = if let Some(raw) = inline {
        if raw.is_empty() {
            None
        } else {
            Some(SecretToken::new(raw)?)
        }
    } else if let Some(rel) = token_file {
        let resolved = if rel.is_relative() {
            config_path
                .parent()
                .map_or_else(|| rel.clone(), |dir| dir.join(&rel))
        } else {
            rel
        };
        Some(read_token_file(&resolved)?)
    } else {
        None
    };
    Ok(ImageFileConfig { url, token })
}

fn load_image_config_file(
    path: &Path,
    image_table_only: bool,
) -> std::result::Result<Option<ImageFileConfig>, CliError> {
    let contents = fs::read_to_string(path).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "INVALID_CONFIG",
            format!("reading image config {}: {err}", path.display()),
        )
    })?;
    let root = contents.parse::<toml::Table>().map_err(|err| {
        // Never print TOML source lines, which may contain credentials.
        let detail = if let Some(span) = err.span() {
            let line = contents.as_bytes()[..span.start.min(contents.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1;
            format!("invalid TOML in {} at line {line}", path.display())
        } else {
            format!("invalid TOML in {}", path.display())
        };
        CliError::local(EXIT_REQUEST, "INVALID_CONFIG", detail)
    })?;
    if let Some(sub) = root.get("image") {
        let table = sub.as_table().ok_or_else(|| {
            CliError::local(
                EXIT_REQUEST,
                "INVALID_CONFIG",
                format!("[image] in {} must be a table", path.display()),
            )
        })?;
        return parse_image_table(table, path, "[image]").map(Some);
    }
    if image_table_only {
        return Ok(None);
    }
    // Never reuse legacy package-builder top-level `url`/`key`/`key_file`.
    if root.contains_key("key") || root.contains_key("key_file") {
        return Ok(None);
    }
    parse_image_table(&root, path, "image config").map(Some)
}

fn xdg_config_root() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .map(|home| home.join(".config"))
        })
}

fn default_candidate_readable(path: &Path) -> bool {
    match path.symlink_metadata() {
        Ok(_) => fs::File::open(path).is_ok(),
        Err(_) => false,
    }
}

fn load_default_image_config() -> std::result::Result<ImageFileConfig, CliError> {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(dir) = xdg_config_root() {
        candidates.push((dir.join("kiln-image/client.toml"), false));
    }
    candidates.push((PathBuf::from("/etc/kiln-image/client.toml"), false));
    if let Some(dir) = xdg_config_root() {
        candidates.push((dir.join("kiln-builder/client.toml"), true));
    }
    candidates.push((PathBuf::from("/etc/kiln-builder/client.toml"), true));

    for (path, image_only) in candidates {
        if default_candidate_readable(&path)
            && let Some(cfg) = load_image_config_file(&path, image_only)?
        {
            return Ok(cfg);
        }
    }
    Ok(ImageFileConfig::default())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn validate_controller_url(raw: &str) -> std::result::Result<String, CliError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed.len() > 1024
        || trimmed.contains(['@', '?', '#'])
        || trimmed.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_CONFIG",
            "invalid image controller URL",
        ));
    }
    let rest = if let Some(rest) = trimmed.strip_prefix("https://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else {
        return Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_CONFIG",
            "image controller URL must use http:// or https://",
        ));
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_CONFIG",
            "image controller URL is missing host",
        ));
    }
    Ok(trimmed.to_owned())
}

type HttpHeaders = BTreeMap<String, String>;
type RawHttpResponse = (u16, HttpHeaders, Vec<u8>);

#[derive(Clone)]
struct ImageClient {
    base_url: String,
    token: Option<SecretToken>,
}

impl ImageClient {
    fn from_args(
        args: &ImageArgs,
        global_config: Option<&Path>,
    ) -> std::result::Result<Self, CliError> {
        let explicit_cfg = args
            .image_config
            .clone()
            .or_else(|| non_empty_env("KILN_IMAGE_CONFIG").map(PathBuf::from))
            .or_else(|| global_config.map(Path::to_path_buf));

        let file_cfg = if let Some(path) = explicit_cfg {
            load_image_config_file(&path, false)?.unwrap_or_default()
        } else {
            load_default_image_config()?
        };

        let raw_url = args
            .url
            .clone()
            .filter(|v| !v.is_empty())
            .or_else(|| non_empty_env("KILN_IMAGE_URL"))
            .or(file_cfg.url)
            .ok_or_else(|| {
                CliError::local(
                    EXIT_REQUEST,
                    "INVALID_CONFIG",
                    "missing image controller URL; set --url, KILN_IMAGE_URL, or image config",
                )
            })?;
        let base_url = validate_controller_url(&raw_url)?;

        if args.token.is_some() && args.token_file.is_some() {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_CONFIG",
                "specify at most one of --token or --token-file",
            ));
        }

        let token = if let Some(raw) = &args.token {
            if raw.is_empty() {
                None
            } else {
                Some(SecretToken::new(raw.clone())?)
            }
        } else if let Some(path) = &args.token_file {
            Some(read_token_file(path)?)
        } else {
            let env_token = non_empty_env("KILN_IMAGE_TOKEN");
            let env_file = non_empty_env("KILN_IMAGE_TOKEN_FILE");
            if env_token.is_some() && env_file.is_some() {
                return Err(CliError::local(
                    EXIT_REQUEST,
                    "INVALID_CONFIG",
                    "specify at most one of KILN_IMAGE_TOKEN or KILN_IMAGE_TOKEN_FILE",
                ));
            }
            if let Some(raw) = env_token {
                Some(SecretToken::new(raw)?)
            } else if let Some(path) = env_file {
                Some(read_token_file(Path::new(&path))?)
            } else {
                file_cfg.token
            }
        };

        Ok(Self { base_url, token })
    }

    fn endpoint(&self, route: &str) -> String {
        format!("{}/api/build/v1/{route}", self.base_url)
    }

    fn spawn_curl(
        &self,
        method: &str,
        route: &str,
        headers: &[(&str, String)],
        json_body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> std::result::Result<(std::process::Child, Option<tempfile::NamedTempFile>), CliError> {
        for (name, value) in headers {
            if name.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
                || value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            {
                return Err(CliError::local(
                    EXIT_REQUEST,
                    "INVALID_REQUEST",
                    format!("invalid HTTP header {name}"),
                ));
            }
        }

        let mut cmd = Command::new("curl");
        cmd.args([
            "--disable",
            "--globoff",
            "--silent",
            "--show-error",
            "--proto",
            "=http,https",
            "--connect-timeout",
            "10",
            "--max-time",
            &timeout_secs.to_string(),
            "--include",
            "--suppress-connect-headers",
            "--request",
            method,
            "--output",
            "-",
            "--url",
            &self.endpoint(route),
        ]);

        for (name, value) in headers {
            cmd.args(["--header", &format!("{name}: {value}")]);
        }

        let body_file = if let Some(bytes) = json_body {
            let mut file = tempfile::Builder::new()
                .prefix(".kilnc-image-req-")
                .tempfile()
                .map_err(|err| {
                    CliError::local(
                        EXIT_REQUEST,
                        "LOCAL_IO",
                        format!("creating temporary request file: {err}"),
                    )
                })?;
            file.write_all(bytes).map_err(|err| {
                CliError::local(
                    EXIT_REQUEST,
                    "LOCAL_IO",
                    format!("writing temporary request body: {err}"),
                )
            })?;
            file.flush().map_err(|err| {
                CliError::local(
                    EXIT_REQUEST,
                    "LOCAL_IO",
                    format!("flushing temporary request body: {err}"),
                )
            })?;
            let path_str = file.path().to_str().ok_or_else(|| {
                CliError::local(
                    EXIT_REQUEST,
                    "LOCAL_IO",
                    "temporary request path is not valid UTF-8",
                )
            })?;
            cmd.args([
                "--header",
                "Content-Type: application/json",
                "--data-binary",
                &format!("@{path_str}"),
            ]);
            Some(file)
        } else {
            None
        };

        if self.token.is_some() {
            cmd.args(["--config", "-"]).stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| {
            CliError::local(
                EXIT_NETWORK,
                "TRANSPORT_ERROR",
                format!("failed to invoke curl: {err}"),
            )
        })?;

        if let Some(secret) = &self.token {
            let mut stdin = child.stdin.take().ok_or_else(|| {
                CliError::local(
                    EXIT_NETWORK,
                    "TRANSPORT_ERROR",
                    "missing curl credential pipe",
                )
            })?;
            let escaped = escape_curl_config(secret.expose());
            let write_res = writeln!(stdin, "header = \"Authorization: Bearer {escaped}\"");
            drop(stdin);
            if let Err(err) = write_res {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::local(
                    EXIT_NETWORK,
                    "TRANSPORT_ERROR",
                    format!("writing curl credentials: {err}"),
                ));
            }
        }

        Ok((child, body_file))
    }

    fn request_json_raw(
        &self,
        method: &str,
        route: &str,
        headers: &[(&str, String)],
        json_body: Option<&[u8]>,
    ) -> std::result::Result<RawHttpResponse, CliError> {
        let (mut child, _body_file) =
            self.spawn_curl(method, route, headers, json_body, CONTROL_TIMEOUT_SECS)?;
        let stdout = child.stdout.take().ok_or_else(|| {
            CliError::local(EXIT_NETWORK, "TRANSPORT_ERROR", "missing curl stdout pipe")
        })?;
        let mut reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, stdout);
        let parsed_headers = parse_http_headers(&mut reader);
        let mut body = Vec::new();
        let read_res = match &parsed_headers {
            Ok(_) => (&mut reader)
                .take((MAX_JSON_BODY_BYTES + 1) as u64)
                .read_to_end(&mut body),
            Err(_) => Ok(0),
        };
        drop(reader);

        let stderr_text = read_bounded_stderr(&mut child, self.token.as_ref());
        let exit = child.wait().map_err(|err| {
            CliError::local(
                EXIT_NETWORK,
                "TRANSPORT_ERROR",
                format!("waiting for curl: {err}"),
            )
        })?;

        let (status, resp_headers) = match parsed_headers {
            Ok(parsed) => parsed,
            Err(err) => {
                if !exit.success() {
                    let detail = if stderr_text.is_empty() {
                        format!("image HTTP connection failed ({exit})")
                    } else {
                        format!("image HTTP connection failed: {stderr_text}")
                    };
                    return Err(CliError::local(EXIT_NETWORK, "TRANSPORT_ERROR", detail));
                }
                return Err(err);
            }
        };

        if let Err(err) = read_res {
            return Err(CliError::local(
                EXIT_NETWORK,
                "TRANSPORT_ERROR",
                format!("reading image HTTP response: {err}"),
            ));
        }
        if !exit.success() {
            let detail = if stderr_text.is_empty() {
                format!("image HTTP transfer failed ({exit})")
            } else {
                format!("image HTTP transfer failed: {stderr_text}")
            };
            return Err(CliError::local(EXIT_NETWORK, "TRANSPORT_ERROR", detail));
        }
        if body.len() > MAX_JSON_BODY_BYTES {
            return Err(CliError::local(
                EXIT_NETWORK,
                "INVALID_RESPONSE",
                "image controller JSON response exceeded size limit",
            ));
        }
        Ok((status, resp_headers, body))
    }

    fn resolve_recipe(&self, id: &str, revision: &str) -> std::result::Result<RecipeRef, CliError> {
        let route = format!("recipes/{id}/revisions/{revision}");
        let (status, _, body) = self.request_json_raw("GET", &route, &[], None)?;
        if status == 200 {
            return serde_json::from_slice::<RecipeRef>(&body).map_err(|err| {
                CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    format!("invalid recipe response JSON: {err}"),
                )
            });
        }
        if status == 404 {
            return Err(CliError::local(
                EXIT_REQUEST,
                "UNKNOWN_RECIPE",
                format!("unknown immutable recipe {id}@{revision}"),
            )
            .with_status(404)
            .with_field("/recipe"));
        }
        Err(CliError::from_http(status, &body))
    }

    fn submit(
        &self,
        request_body: &V,
        idempotency_key: Option<&str>,
    ) -> std::result::Result<Job, CliError> {
        let bytes = serde_json::to_vec(request_body).map_err(|err| {
            CliError::local(
                EXIT_REQUEST,
                "INVALID_REQUEST",
                format!("serializing build request: {err}"),
            )
        })?;
        let mut headers = Vec::new();
        if let Some(key) = idempotency_key {
            headers.push(("Idempotency-Key", key.to_owned()));
        }
        let (status, _, body) = self.request_json_raw("POST", "jobs", &headers, Some(&bytes))?;
        if status == 202 || status == 200 {
            return serde_json::from_slice::<Job>(&body).map_err(|err| {
                CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    format!("invalid submit job response JSON: {err}"),
                )
            });
        }
        Err(CliError::from_http(status, &body))
    }

    fn status(&self, job_id: u64) -> std::result::Result<Job, CliError> {
        let (status, _, body) =
            self.request_json_raw("GET", &format!("jobs/{job_id}"), &[], None)?;
        if status == 200 {
            return serde_json::from_slice::<Job>(&body).map_err(|err| {
                CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    format!("invalid job status JSON: {err}"),
                )
            });
        }
        Err(CliError::from_http(status, &body))
    }

    fn cancel(&self, job_id: u64) -> std::result::Result<Job, CliError> {
        let (status, _, body) =
            self.request_json_raw("POST", &format!("jobs/{job_id}/cancel"), &[], None)?;
        if status == 200 {
            return serde_json::from_slice::<Job>(&body).map_err(|err| {
                CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    format!("invalid cancel response JSON: {err}"),
                )
            });
        }
        Err(CliError::from_http(status, &body))
    }

    fn logs_page(
        &self,
        job_id: u64,
        generation: u32,
        cursor: u64,
    ) -> std::result::Result<LogPage, CliError> {
        let route = format!("jobs/{job_id}/attempts/{generation}/logs?cursor={cursor}");
        let (status, _, body) = self.request_json_raw("GET", &route, &[], None)?;
        if status == 200 {
            return serde_json::from_slice::<LogPage>(&body).map_err(|err| {
                CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    format!("invalid log page JSON: {err}"),
                )
            });
        }
        Err(CliError::from_http(status, &body))
    }
}

fn escape_curl_config(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

fn read_bounded_stderr(child: &mut std::process::Child, token: Option<&SecretToken>) -> String {
    let Some(stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = stderr.take(8192).read_to_end(&mut buf);
    let mut text = String::from_utf8_lossy(&buf).trim().to_owned();
    if let Some(secret) = token
        && !secret.expose().is_empty()
    {
        text = text.replace(secret.expose(), "[REDACTED]");
    }
    text
}

fn read_line_bounded(
    reader: &mut impl BufRead,
    max_len: usize,
) -> std::result::Result<Option<String>, CliError> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().map_err(|err| {
            CliError::local(
                EXIT_NETWORK,
                "TRANSPORT_ERROR",
                format!("reading HTTP headers: {err}"),
            )
        })?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_len {
                return Err(CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    "HTTP response header line exceeded size limit",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        } else {
            let len = available.len();
            if buf.len() + len > max_len {
                return Err(CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    "HTTP response header line exceeded size limit",
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(len);
        }
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    let text = String::from_utf8(buf).map_err(|_| {
        CliError::local(
            EXIT_NETWORK,
            "INVALID_RESPONSE",
            "HTTP response header is not valid UTF-8",
        )
    })?;
    Ok(Some(text))
}

fn parse_http_headers(
    reader: &mut impl BufRead,
) -> std::result::Result<(u16, BTreeMap<String, String>), CliError> {
    let mut total_bytes = 0usize;
    loop {
        let status_line = read_line_bounded(reader, 8192)?.ok_or_else(|| {
            CliError::local(
                EXIT_NETWORK,
                "INVALID_RESPONSE",
                "empty HTTP response from image controller",
            )
        })?;
        total_bytes += status_line.len();
        if total_bytes > MAX_HEADER_BYTES {
            return Err(CliError::local(
                EXIT_NETWORK,
                "INVALID_RESPONSE",
                "HTTP response headers exceeded size limit",
            ));
        }
        let mut parts = status_line.split_whitespace();
        let proto = parts.next().unwrap_or("");
        let code_str = parts.next().unwrap_or("");
        let status: u16 = if proto.starts_with("HTTP/") {
            code_str.parse().map_err(|_| {
                CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    format!("malformed HTTP status line: {status_line:?}"),
                )
            })?
        } else {
            return Err(CliError::local(
                EXIT_NETWORK,
                "INVALID_RESPONSE",
                format!("unexpected HTTP status line: {status_line:?}"),
            ));
        };

        let mut headers = BTreeMap::new();
        loop {
            let line = read_line_bounded(reader, 8192)?.ok_or_else(|| {
                CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    "truncated HTTP response headers",
                )
            })?;
            total_bytes += line.len() + 2;
            if total_bytes > MAX_HEADER_BYTES {
                return Err(CliError::local(
                    EXIT_NETWORK,
                    "INVALID_RESPONSE",
                    "HTTP response headers exceeded size limit",
                ));
            }
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let key = name.trim().to_ascii_lowercase();
                let val = value.trim().to_owned();
                headers.insert(key, val);
            }
        }

        if (100..200).contains(&status) {
            continue;
        }
        return Ok((status, headers));
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedContentRange {
    Range { start: u64, end: u64, total: u64 },
    Unsatisfied { total: u64 },
}

fn parse_content_range(value: &str) -> Option<ParsedContentRange> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let total: u64 = total_part.trim().parse().ok()?;
    if range_part.trim() == "*" {
        return Some(ParsedContentRange::Unsatisfied { total });
    }
    let (start_s, end_s) = range_part.trim().split_once('-')?;
    let start: u64 = start_s.parse().ok()?;
    let end: u64 = end_s.parse().ok()?;
    if start <= end && end < total {
        Some(ParsedContentRange::Range { start, end, total })
    } else {
        None
    }
}

fn is_strong_etag(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() >= 2
        && trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && !trimmed[1..trimmed.len() - 1].contains('"')
}

fn parse_recipe_spec(
    recipe: &str,
    recipe_version: Option<&str>,
) -> std::result::Result<(String, String), CliError> {
    let (id, rev) = if let Some((id, rev)) = recipe.split_once('@') {
        if let Some(explicit) = recipe_version
            && explicit != rev
        {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_REQUEST",
                format!(
                    "conflicting recipe revisions: --recipe specifies {rev:?} but --recipe-version specifies {explicit:?}"
                ),
            )
            .with_field("/recipe/revision"));
        }
        (id.to_owned(), rev.to_owned())
    } else if let Some(explicit) = recipe_version {
        (recipe.to_owned(), explicit.to_owned())
    } else {
        return Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_REQUEST",
            "recipe revision required; pass --recipe <id>@<revision> or --recipe-version <revision>",
        )
        .with_field("/recipe/revision"));
    };

    for (field, label, val) in [
        ("/recipe/id", "recipe id", id.as_str()),
        ("/recipe/revision", "recipe revision", rev.as_str()),
    ] {
        if val.is_empty()
            || val.len() > 128
            || val.contains(['/', '\\', '?', '#', ' '])
            || val == "."
            || val == ".."
            || val.bytes().any(|b| b.is_ascii_control())
        {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_REQUEST",
                format!("invalid {label} {val:?}"),
            )
            .with_field(field));
        }
    }
    Ok((id, rev))
}

fn sanitize_cell(text: &str) -> String {
    if text.is_empty() {
        return "-".into();
    }
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn print_table<const N: usize>(
    out: &mut impl Write,
    headers: [&str; N],
    rows: &[[String; N]],
) -> io::Result<()> {
    let widths: [usize; N] = std::array::from_fn(|idx| {
        rows.iter()
            .map(|r| r[idx].chars().count())
            .fold(headers[idx].len(), usize::max)
    });
    let mut emit = |cols: [&str; N]| -> io::Result<()> {
        for (idx, field) in cols.into_iter().enumerate() {
            if idx + 1 == N {
                writeln!(out, "{field}")?;
            } else {
                write!(out, "{field:width$}  ", width = widths[idx])?;
            }
        }
        Ok(())
    };
    emit(headers)?;
    for row in rows {
        emit(std::array::from_fn(|idx| row[idx].as_str()))?;
    }
    Ok(())
}

fn job_status_str(state: &JobState) -> &'static str {
    match state {
        JobState::Queued {} => "queued",
        JobState::Running { .. } => "running",
        JobState::Cancelling { .. } => "cancelling",
        JobState::Succeeded { .. } => "succeeded",
        JobState::Failed { .. } => "failed",
        JobState::Cancelled { .. } => "cancelled",
    }
}

fn job_generation(state: &JobState) -> Option<u32> {
    match state {
        JobState::Queued {} => None,
        JobState::Running { generation }
        | JobState::Cancelling { generation }
        | JobState::Failed { generation, .. } => Some(generation.get()),
        JobState::Succeeded { manifest } => Some(manifest.attempt.generation.get()),
        JobState::Cancelled { generation } => generation.map(|g| g.get()),
    }
}

fn job_is_terminal(state: &JobState) -> bool {
    matches!(
        state,
        JobState::Succeeded { .. } | JobState::Failed { .. } | JobState::Cancelled { .. }
    )
}

fn capability_summary(cap: &Capability) -> String {
    match cap {
        Capability::ArchImage {
            arch,
            target_format,
            ..
        } => {
            let a = match arch {
                kiln_build_protocol::Architecture::X86_64 => "x86_64",
                kiln_build_protocol::Architecture::Aarch64 => "aarch64",
            };
            let f = match target_format {
                kiln_build_protocol::ImageFormat::Iso => "iso",
            };
            format!("arch_image ({a}/{f})")
        }
        Capability::ArchPackage {
            arch,
            target_format,
            ..
        } => {
            let a = match arch {
                kiln_build_protocol::Architecture::X86_64 => "x86_64",
                kiln_build_protocol::Architecture::Aarch64 => "aarch64",
            };
            let f = match target_format {
                kiln_build_protocol::PackageFormat::PkgTarZst => "pkg_tar_zst",
                kiln_build_protocol::PackageFormat::PkgTarXz => "pkg_tar_xz",
            };
            format!("arch_package ({a}/{f})")
        }
    }
}

fn job_to_json_summary(job: &Job) -> V {
    let status = job_status_str(&job.state);
    let generation = job_generation(&job.state);
    let (recipe, capability, artifacts, error) = match &job.state {
        JobState::Succeeded { manifest } => (
            json!(manifest.recipe),
            json!(manifest.capability),
            json!(manifest.artifacts),
            V::Null,
        ),
        JobState::Failed { error, .. } => (V::Null, V::Null, json!([]), json!(error)),
        _ => (V::Null, V::Null, json!([]), V::Null),
    };
    json!({
        "id": job.id.get(),
        "status": status,
        "generation": generation,
        "recipe": recipe,
        "capability": capability,
        "error": error,
        "artifacts": artifacts,
        "state": job.state,
    })
}

fn write_json_pretty(value: &V) -> std::result::Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "OUTPUT_ERROR",
            format!("writing JSON output: {err}"),
        )
    })?;
    writeln!(stdout).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "OUTPUT_ERROR",
            format!("writing JSON newline: {err}"),
        )
    })
}

fn write_json_line(value: &V) -> std::result::Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "OUTPUT_ERROR",
            format!("writing NDJSON line: {err}"),
        )
    })?;
    writeln!(stdout).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "OUTPUT_ERROR",
            format!("writing NDJSON newline: {err}"),
        )
    })?;
    stdout.flush().map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "OUTPUT_ERROR",
            format!("flushing NDJSON output: {err}"),
        )
    })
}

fn cmd_submit(
    client: &ImageClient,
    args: &ImageSubmitArgs,
    as_json: bool,
) -> std::result::Result<u8, CliError> {
    let idempotency_key = args.idempotency_key.as_deref();
    if let Some(key) = idempotency_key
        && (key.is_empty() || key.len() > 128)
    {
        return Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_REQUEST",
            "idempotency key must be 1-128 characters",
        ));
    }
    let (recipe_id, recipe_rev) = parse_recipe_spec(&args.recipe, args.recipe_version.as_deref())?;
    let recipe_ref = client.resolve_recipe(&recipe_id, &recipe_rev)?;
    let target = json!({
        "backend": "arch_image",
        "arch": args.arch,
        "target_format": args.format,
        "packages": args.packages,
    });
    let request_body = json!({
        "version": PROTOCOL_VERSION,
        "recipe": recipe_ref,
        "target": target,
    });
    let job = client.submit(&request_body, idempotency_key)?;
    if as_json {
        let payload = json!({
            "id": job.id.get(),
            "status": job_status_str(&job.state),
            "state": job.state,
            "recipe": recipe_ref,
            "target": target,
        });
        write_json_pretty(&payload)?;
    } else {
        let mut stdout = io::stdout().lock();
        let pkg_cell = if args.packages.is_empty() {
            "-".to_owned()
        } else {
            sanitize_cell(&args.packages.join(", "))
        };
        let row = [
            job.id.get().to_string(),
            job_status_str(&job.state).to_owned(),
            sanitize_cell(&format!("{}@{}", recipe_ref.id, recipe_ref.revision)),
            sanitize_cell(&format!("{}/{}", args.arch, args.format)),
            pkg_cell,
        ];
        print_table(
            &mut stdout,
            ["JOB", "STATUS", "RECIPE", "TARGET", "PACKAGES"],
            &[row],
        )
        .map_err(|err| CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string()))?;
    }
    Ok(EXIT_OK)
}

fn cmd_status(
    client: &ImageClient,
    job_id: u64,
    as_json: bool,
) -> std::result::Result<u8, CliError> {
    let job = client.status(job_id)?;
    if as_json {
        write_json_pretty(&job_to_json_summary(&job))?;
        return Ok(EXIT_OK);
    }
    let mut stdout = io::stdout().lock();
    let status = job_status_str(&job.state).to_owned();
    let generation = job_generation(&job.state)
        .map(|g| g.to_string())
        .unwrap_or_else(|| "-".into());
    let (recipe_cell, target_cell, error_cell, artifacts) = match &job.state {
        JobState::Succeeded { manifest } => (
            sanitize_cell(&format!(
                "{}@{} (schema {})",
                manifest.recipe.id, manifest.recipe.revision, manifest.recipe.schema
            )),
            sanitize_cell(&capability_summary(&manifest.capability)),
            "-".into(),
            manifest.artifacts.as_slice(),
        ),
        JobState::Failed { error, .. } => (
            "-".into(),
            "-".into(),
            sanitize_cell(&format!(
                "{}: {}",
                failure_code_str(error.code),
                error.message
            )),
            &[][..],
        ),
        _ => ("-".into(), "-".into(), "-".into(), &[][..]),
    };
    print_table(
        &mut stdout,
        ["JOB", "STATUS", "ATTEMPT", "RECIPE", "TARGET", "ERROR"],
        &[[
            job.id.get().to_string(),
            status,
            generation,
            recipe_cell,
            target_cell,
            error_cell,
        ]],
    )
    .map_err(|err| CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string()))?;

    if !artifacts.is_empty() {
        writeln!(stdout)
            .map_err(|err| CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string()))?;
        let rows: Vec<[String; 3]> = artifacts
            .iter()
            .map(|a| {
                [
                    sanitize_cell(&a.name),
                    a.bytes.get().to_string(),
                    a.sha256.as_str().to_owned(),
                ]
            })
            .collect();
        print_table(&mut stdout, ["ARTIFACT", "BYTES", "SHA256"], &rows)
            .map_err(|err| CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string()))?;
    }
    Ok(EXIT_OK)
}

fn cmd_cancel(
    client: &ImageClient,
    job_id: u64,
    as_json: bool,
) -> std::result::Result<u8, CliError> {
    let job = client.cancel(job_id)?;
    if as_json {
        write_json_pretty(&job_to_json_summary(&job))?;
    } else {
        let mut stdout = io::stdout().lock();
        let gen_cell = job_generation(&job.state)
            .map(|g| g.to_string())
            .unwrap_or_else(|| "-".into());
        print_table(
            &mut stdout,
            ["JOB", "STATUS", "ATTEMPT"],
            &[[
                job.id.get().to_string(),
                job_status_str(&job.state).to_owned(),
                gen_cell,
            ]],
        )
        .map_err(|err| CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string()))?;
    }
    Ok(EXIT_OK)
}

fn cmd_logs(
    client: &ImageClient,
    job_id: u64,
    start_cursor: u64,
    explicit_attempt: Option<u32>,
    follow: bool,
    as_json: bool,
) -> std::result::Result<u8, CliError> {
    if !follow {
        return cmd_logs_once(client, job_id, start_cursor, explicit_attempt, as_json);
    }
    cmd_logs_follow(client, job_id, start_cursor, explicit_attempt, as_json)
}

fn cmd_logs_once(
    client: &ImageClient,
    job_id: u64,
    start_cursor: u64,
    explicit_attempt: Option<u32>,
    as_json: bool,
) -> std::result::Result<u8, CliError> {
    let job = client.status(job_id)?;
    let status_str = job_status_str(&job.state);
    let generation = match explicit_attempt.or_else(|| job_generation(&job.state)) {
        Some(generation_id) => generation_id,
        None => {
            if as_json {
                write_json_pretty(&json!({
                    "job_id": job_id,
                    "generation": V::Null,
                    "cursor": start_cursor,
                    "next_cursor": start_cursor,
                    "text": "",
                    "sealed": job_is_terminal(&job.state),
                    "status": status_str,
                }))?;
            }
            return Ok(EXIT_OK);
        }
    };

    let mut cursor = start_cursor;
    let mut accumulated = String::new();
    let mut sealed;
    let mut stdout = io::stdout().lock();

    loop {
        let page = client.logs_page(job_id, generation, cursor)?;
        if page.next_cursor < cursor {
            return Err(CliError::local(
                EXIT_NETWORK,
                "INVALID_RESPONSE",
                "server returned a regressing log cursor",
            ));
        }
        sealed = page.sealed;
        if !page.text.is_empty() {
            if as_json {
                accumulated.push_str(&page.text);
            } else {
                stdout.write_all(page.text.as_bytes()).map_err(|err| {
                    CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string())
                })?;
                stdout.flush().map_err(|err| {
                    CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string())
                })?;
            }
            cursor = page.next_cursor;
        } else {
            cursor = page.next_cursor;
            break;
        }
    }
    drop(stdout);

    if as_json {
        write_json_pretty(&json!({
            "job_id": job_id,
            "generation": generation,
            "cursor": start_cursor,
            "next_cursor": cursor,
            "text": accumulated,
            "sealed": sealed,
            "status": status_str,
        }))?;
    }
    Ok(EXIT_OK)
}

fn cmd_logs_follow(
    client: &ImageClient,
    job_id: u64,
    start_cursor: u64,
    explicit_attempt: Option<u32>,
    as_json: bool,
) -> std::result::Result<u8, CliError> {
    let mut current_attempt = explicit_attempt;
    let mut cursor = start_cursor;

    // Wait for an attempt to start if the job is currently queued.
    let mut latest_job = client.status(job_id)?;
    while current_attempt.is_none() {
        if let Some(generation_id) = job_generation(&latest_job.state) {
            current_attempt = Some(generation_id);
            break;
        }
        if job_is_terminal(&latest_job.state) {
            let status_str = job_status_str(&latest_job.state);
            if as_json {
                write_json_line(&json!({
                    "event": "end",
                    "job_id": job_id,
                    "generation": V::Null,
                    "next_cursor": cursor,
                    "sealed": true,
                    "status": status_str,
                }))?;
            }
            return Ok(if matches!(latest_job.state, JobState::Succeeded { .. }) {
                EXIT_OK
            } else {
                EXIT_JOB_STATE
            });
        }
        thread::sleep(FOLLOW_POLL_INTERVAL);
        latest_job = client.status(job_id)?;
    }

    let mut generation = current_attempt.unwrap();

    loop {
        let page = client.logs_page(job_id, generation, cursor)?;
        if page.next_cursor < cursor {
            return Err(CliError::local(
                EXIT_NETWORK,
                "INVALID_RESPONSE",
                "server returned a regressing log cursor",
            ));
        }
        if !page.text.is_empty() {
            if as_json {
                write_json_line(&json!({
                    "event": "chunk",
                    "job_id": job_id,
                    "generation": generation,
                    "cursor": cursor,
                    "next_cursor": page.next_cursor,
                    "text": page.text,
                    "sealed": page.sealed,
                }))?;
            } else {
                let mut stdout = io::stdout().lock();
                stdout.write_all(page.text.as_bytes()).map_err(|err| {
                    CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string())
                })?;
                stdout.flush().map_err(|err| {
                    CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string())
                })?;
            }
            cursor = page.next_cursor;
            continue;
        }

        if page.sealed {
            latest_job = client.status(job_id)?;
            if explicit_attempt.is_some() || job_is_terminal(&latest_job.state) {
                let status_str = job_status_str(&latest_job.state);
                if as_json {
                    write_json_line(&json!({
                        "event": "end",
                        "job_id": job_id,
                        "generation": generation,
                        "next_cursor": cursor,
                        "sealed": true,
                        "status": status_str,
                    }))?;
                }
                return Ok(if matches!(latest_job.state, JobState::Succeeded { .. }) {
                    EXIT_OK
                } else if job_is_terminal(&latest_job.state) {
                    EXIT_JOB_STATE
                } else {
                    EXIT_OK
                });
            }
            // Job is still non-terminal (retrying on a new generation).
            if let Some(next_gen) = job_generation(&latest_job.state)
                && next_gen > generation
            {
                generation = next_gen;
                cursor = 0;
                continue;
            }
        }
        thread::sleep(FOLLOW_POLL_INTERVAL);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartMeta {
    job_id: u64,
    artifact: String,
    etag: String,
    bytes: u64,
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn safe_artifact_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && !name.bytes().any(|b| b.is_ascii_control())
}

fn select_artifact<'a>(
    artifacts: &'a [Artifact],
    requested: Option<&str>,
) -> std::result::Result<&'a Artifact, CliError> {
    if artifacts.is_empty() {
        return Err(CliError::local(
            EXIT_CONFLICT,
            "NOT_FOUND",
            "job manifest contains no downloadable artifacts",
        ));
    }
    if let Some(name) = requested {
        if !safe_artifact_filename(name) {
            return Err(CliError::local(
                EXIT_REQUEST,
                "INVALID_REQUEST",
                format!("invalid artifact name {name:?}"),
            ));
        }
        artifacts.iter().find(|a| a.name == name).ok_or_else(|| {
            let names: Vec<&str> = artifacts.iter().map(|a| a.name.as_str()).collect();
            CliError::local(
                EXIT_CONFLICT,
                "NOT_FOUND",
                format!(
                    "artifact {name:?} not found in job manifest (available: {})",
                    names.join(", ")
                ),
            )
        })
    } else if artifacts.len() == 1 {
        let only = &artifacts[0];
        if !safe_artifact_filename(&only.name) {
            return Err(CliError::local(
                EXIT_INTEGRITY,
                "INVALID_RESPONSE",
                format!("manifest contains unsafe artifact name {:?}", only.name),
            ));
        }
        Ok(only)
    } else {
        let names: Vec<&str> = artifacts.iter().map(|a| a.name.as_str()).collect();
        Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_REQUEST",
            format!(
                "multiple artifacts available ({}); specify one with --artifact <NAME>",
                names.join(", ")
            ),
        ))
    }
}

fn resolve_destination(
    output: Option<&Path>,
    artifact_name: &str,
) -> std::result::Result<PathBuf, CliError> {
    let Some(path) = output else {
        return Ok(PathBuf::from(artifact_name));
    };
    let trailing_sep = path.to_str().is_some_and(|s| s.ends_with('/'));
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(path.join(artifact_name)),
        Ok(_) if trailing_sep => Err(CliError::local(
            EXIT_REQUEST,
            "INVALID_REQUEST",
            format!("output path {} is not a directory", path.display()),
        )),
        Ok(_) => Ok(path.to_path_buf()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if trailing_sep {
                Ok(path.join(artifact_name))
            } else {
                Ok(path.to_path_buf())
            }
        }
        Err(err) => Err(CliError::local(
            EXIT_REQUEST,
            "LOCAL_IO",
            format!("checking output path {}: {err}", path.display()),
        )),
    }
}

fn hash_file_streaming(path: &Path) -> std::result::Result<(u64, String), CliError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            CliError::local(
                EXIT_INTEGRITY,
                "LOCAL_IO",
                format!("opening {} for SHA-256 verification: {err}", path.display()),
            )
        })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            CliError::local(
                EXIT_INTEGRITY,
                "LOCAL_IO",
                format!("reading {} for SHA-256 verification: {err}", path.display()),
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hex::encode(hasher.finalize())))
}

fn read_part_meta(path: &Path) -> Option<PartMeta> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let mut buf = Vec::new();
    file.take(4096).read_to_end(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn write_part_meta(path: &Path, meta: &PartMeta) -> std::result::Result<(), CliError> {
    let bytes = serde_json::to_vec(meta).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "LOCAL_IO",
            format!("serializing partial metadata: {err}"),
        )
    })?;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            CliError::local(
                EXIT_REQUEST,
                "LOCAL_IO",
                format!("writing partial metadata {}: {err}", path.display()),
            )
        })?;
    file.write_all(&bytes).map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "LOCAL_IO",
            format!("writing partial metadata {}: {err}", path.display()),
        )
    })?;
    Ok(())
}

fn unlink_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

fn publish_verified_part(
    part_path: &Path,
    meta_path: &Path,
    dest: &Path,
    force: bool,
) -> std::result::Result<(), CliError> {
    if force {
        fs::rename(part_path, dest).map_err(|err| {
            CliError::local(
                EXIT_INTEGRITY,
                "LOCAL_IO",
                format!(
                    "atomically replacing {} from {}: {err}",
                    dest.display(),
                    part_path.display()
                ),
            )
        })?;
        unlink_if_exists(meta_path);
        return Ok(());
    }

    match fs::hard_link(part_path, dest) {
        Ok(()) => {
            unlink_if_exists(part_path);
            unlink_if_exists(meta_path);
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(CliError::local(
            EXIT_CONFLICT,
            "ALREADY_EXISTS",
            format!(
                "destination {} already exists; pass --force to overwrite",
                dest.display()
            ),
        )),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::EPERM | libc::EXDEV | libc::EOPNOTSUPP)
            ) =>
        {
            if dest.symlink_metadata().is_ok() {
                return Err(CliError::local(
                    EXIT_CONFLICT,
                    "ALREADY_EXISTS",
                    format!(
                        "destination {} already exists; pass --force to overwrite",
                        dest.display()
                    ),
                ));
            }
            fs::rename(part_path, dest).map_err(|rename_err| {
                CliError::local(
                    EXIT_INTEGRITY,
                    "LOCAL_IO",
                    format!("moving verified file to {}: {rename_err}", dest.display()),
                )
            })?;
            unlink_if_exists(meta_path);
            Ok(())
        }
        Err(err) => Err(CliError::local(
            EXIT_INTEGRITY,
            "LOCAL_IO",
            format!("publishing verified artifact to {}: {err}", dest.display()),
        )),
    }
}

enum TransferOutcome {
    Complete {
        resumed: bool,
        restarted: bool,
        resume_offset: u64,
        computed_sha256: Option<String>,
    },
    RetryFreshAfter416,
}

#[allow(clippy::too_many_arguments)]
fn stream_artifact_attempt(
    client: &ImageClient,
    job_id: u64,
    artifact: &Artifact,
    expected_etag: &str,
    part_path: &Path,
    meta_path: &Path,
    resume_spec: Option<(u64, String)>,
    allow_416_retry: bool,
) -> std::result::Result<TransferOutcome, CliError> {
    let expected_bytes = artifact.bytes.get();
    let route = format!("jobs/{job_id}/artifacts/{}", artifact.name);
    let mut headers: Vec<(&str, String)> = Vec::new();
    if let Some((offset, ref etag)) = resume_spec {
        headers.push(("Range", format!("bytes={offset}-")));
        headers.push(("If-Range", etag.clone()));
    }

    let (mut child, _body_file) =
        client.spawn_curl("GET", &route, &headers, None, DOWNLOAD_TIMEOUT_SECS)?;
    let stdout = child.stdout.take().ok_or_else(|| {
        CliError::local(EXIT_NETWORK, "TRANSPORT_ERROR", "missing curl stdout pipe")
    })?;
    let mut reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, stdout);

    let parsed = parse_http_headers(&mut reader);
    let (status, resp_headers) = match parsed {
        Ok(val) => val,
        Err(err) => {
            drop(reader);
            let stderr_text = read_bounded_stderr(&mut child, client.token.as_ref());
            let exit = child.wait().ok();
            if exit.is_some_and(|s| !s.success()) {
                let detail = if stderr_text.is_empty() {
                    "artifact download connection failed".to_owned()
                } else {
                    format!("artifact download connection failed: {stderr_text}")
                };
                return Err(CliError::local(EXIT_NETWORK, "TRANSPORT_ERROR", detail));
            }
            return Err(err);
        }
    };

    if status == 416 {
        let mut err_body = Vec::new();
        let _ = (&mut reader)
            .take(MAX_ERROR_BODY_BYTES as u64)
            .read_to_end(&mut err_body);
        drop(reader);
        let _ = child.wait();
        if resume_spec.is_some() && allow_416_retry {
            unlink_if_exists(part_path);
            unlink_if_exists(meta_path);
            return Ok(TransferOutcome::RetryFreshAfter416);
        }
        return Err(CliError::from_http(416, &err_body));
    }

    if status != 200 && status != 206 {
        let mut err_body = Vec::new();
        let _ = (&mut reader)
            .take(MAX_ERROR_BODY_BYTES as u64)
            .read_to_end(&mut err_body);
        drop(reader);
        let _ = child.wait();
        return Err(CliError::from_http(status, &err_body));
    }

    let resp_etag = resp_headers
        .get("etag")
        .filter(|v| is_strong_etag(v))
        .cloned()
        .unwrap_or_else(|| expected_etag.to_owned());

    let content_length = match resp_headers.get("content-length") {
        Some(raw) => Some(raw.parse::<u64>().map_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
            CliError::local(
                EXIT_INTEGRITY,
                "INVALID_RESPONSE",
                format!("invalid Content-Length header {raw:?}"),
            )
        })?),
        None => None,
    };

    let (mut file, expected_chunk_len, resumed, restarted, resume_offset, mut full_hasher) =
        if status == 206 {
            let Some((offset, _)) = &resume_spec else {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::local(
                    EXIT_INTEGRITY,
                    "INVALID_RESPONSE",
                    "received unexpected HTTP 206 without sending Range",
                ));
            };
            let cr_raw = resp_headers.get("content-range").ok_or_else(|| {
                let _ = child.kill();
                let _ = child.wait();
                CliError::local(
                    EXIT_INTEGRITY,
                    "INVALID_RESPONSE",
                    "HTTP 206 response missing Content-Range header",
                )
            })?;
            let Some(ParsedContentRange::Range { start, end, total }) = parse_content_range(cr_raw)
            else {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::local(
                    EXIT_INTEGRITY,
                    "INVALID_RESPONSE",
                    format!("malformed Content-Range header {cr_raw:?}"),
                ));
            };
            if start != *offset || total != expected_bytes || end + 1 != expected_bytes {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::local(
                    EXIT_INTEGRITY,
                    "INVALID_RESPONSE",
                    format!(
                        "unexpected Content-Range {cr_raw:?}; expected bytes {offset}-{}/{expected_bytes}",
                        expected_bytes - 1
                    ),
                ));
            }
            let chunk_len = end - start + 1;
            if let Some(cl) = content_length
                && cl != chunk_len
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::local(
                    EXIT_INTEGRITY,
                    "INVALID_RESPONSE",
                    format!(
                        "HTTP 206 Content-Length {cl} does not match Content-Range length {chunk_len}"
                    ),
                ));
            }
            let mut f = OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(part_path)
                .map_err(|err| {
                    let _ = child.kill();
                    let _ = child.wait();
                    CliError::local(
                        EXIT_REQUEST,
                        "LOCAL_IO",
                        format!("opening {} for resume: {err}", part_path.display()),
                    )
                })?;
            f.set_len(start).map_err(|err| {
                let _ = child.kill();
                let _ = child.wait();
                CliError::local(
                    EXIT_REQUEST,
                    "LOCAL_IO",
                    format!("positioning {} for resume: {err}", part_path.display()),
                )
            })?;
            f.seek(SeekFrom::Start(start)).map_err(|err| {
                let _ = child.kill();
                let _ = child.wait();
                CliError::local(
                    EXIT_REQUEST,
                    "LOCAL_IO",
                    format!("seeking {} for resume: {err}", part_path.display()),
                )
            })?;
            write_part_meta(
                meta_path,
                &PartMeta {
                    job_id,
                    artifact: artifact.name.clone(),
                    etag: resp_etag,
                    bytes: expected_bytes,
                },
            )?;
            (f, chunk_len, true, false, *offset, None)
        } else {
            // HTTP 200 OK: full representation (fresh download OR If-Range mismatch).
            // Must truncate .part to offset 0 so stale bytes are never spliced.
            if let Some(cl) = content_length
                && cl != expected_bytes
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CliError::local(
                    EXIT_INTEGRITY,
                    "INTEGRITY_MISMATCH",
                    format!(
                        "server Content-Length {cl} differs from manifest byte length {expected_bytes}"
                    ),
                ));
            }
            let f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(part_path)
                .map_err(|err| {
                    let _ = child.kill();
                    let _ = child.wait();
                    CliError::local(
                        EXIT_REQUEST,
                        "LOCAL_IO",
                        format!("creating staging file {}: {err}", part_path.display()),
                    )
                })?;
            write_part_meta(
                meta_path,
                &PartMeta {
                    job_id,
                    artifact: artifact.name.clone(),
                    etag: resp_etag,
                    bytes: expected_bytes,
                },
            )?;
            (
                f,
                expected_bytes,
                false,
                resume_spec.is_some(),
                0u64,
                Some(Sha256::new()),
            )
        };

    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let mut written = 0u64;
    let stream_res: std::result::Result<(), CliError> = loop {
        match reader.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                written = written.saturating_add(n as u64);
                if written > expected_chunk_len {
                    break Err(CliError::local(
                        EXIT_INTEGRITY,
                        "INTEGRITY_MISMATCH",
                        format!(
                            "download stream exceeded expected byte length ({expected_chunk_len})"
                        ),
                    ));
                }
                if let Err(err) = file.write_all(&buf[..n]) {
                    break Err(CliError::local(
                        EXIT_REQUEST,
                        "LOCAL_IO",
                        format!("writing staging file {}: {err}", part_path.display()),
                    ));
                }
                if let Some(hasher) = &mut full_hasher {
                    hasher.update(&buf[..n]);
                }
            }
            Err(err) => {
                break Err(CliError::local(
                    EXIT_NETWORK,
                    "TRANSPORT_ERROR",
                    format!("reading artifact stream: {err}"),
                ));
            }
        }
    };

    if stream_res.is_err() {
        let _ = child.kill();
    }
    drop(reader);
    let stderr_text = read_bounded_stderr(&mut child, client.token.as_ref());
    let exit = child.wait().map_err(|err| {
        CliError::local(
            EXIT_NETWORK,
            "TRANSPORT_ERROR",
            format!("waiting for curl download: {err}"),
        )
    })?;
    stream_res?;

    file.flush().map_err(|err| {
        CliError::local(
            EXIT_REQUEST,
            "LOCAL_IO",
            format!("flushing staging file {}: {err}", part_path.display()),
        )
    })?;
    drop(file);

    if !exit.success() {
        let detail = if stderr_text.is_empty() {
            format!("artifact transfer interrupted ({exit})")
        } else {
            format!("artifact transfer interrupted: {stderr_text}")
        };
        return Err(CliError::local(EXIT_NETWORK, "TRANSPORT_ERROR", detail));
    }

    if written != expected_chunk_len {
        return Err(CliError::local(
            EXIT_INTEGRITY,
            "INTEGRITY_MISMATCH",
            format!(
                "short artifact transfer: received {written} bytes, expected {expected_chunk_len}"
            ),
        ));
    }

    let computed_sha256 = full_hasher.map(|h| hex::encode(h.finalize()));
    Ok(TransferOutcome::Complete {
        resumed,
        restarted,
        resume_offset,
        computed_sha256,
    })
}

fn cmd_download(
    client: &ImageClient,
    job_id: u64,
    artifact_name: Option<&str>,
    output: Option<&Path>,
    force: bool,
    as_json: bool,
) -> std::result::Result<u8, CliError> {
    let job = client.status(job_id)?;
    let manifest = match &job.state {
        JobState::Succeeded { manifest } => manifest,
        other => {
            return Err(CliError::local(
                EXIT_JOB_STATE,
                "JOB_NOT_DOWNLOADABLE",
                format!(
                    "job {job_id} is in state {}; artifacts are only downloadable after succeeded",
                    job_status_str(other)
                ),
            ));
        }
    };
    let artifact = select_artifact(&manifest.artifacts, artifact_name)?;
    let expected_bytes = artifact.bytes.get();
    let expected_sha256 = artifact.sha256.as_str();
    let expected_etag = format!("\"{expected_sha256}\"");

    let dest = resolve_destination(output, &artifact.name)?;
    match dest.symlink_metadata() {
        Ok(meta) => {
            if meta.is_dir() {
                return Err(CliError::local(
                    EXIT_REQUEST,
                    "INVALID_REQUEST",
                    format!("destination {} is a directory", dest.display()),
                ));
            }
            if !force {
                return Err(CliError::local(
                    EXIT_CONFLICT,
                    "ALREADY_EXISTS",
                    format!(
                        "destination {} already exists; pass --force to overwrite",
                        dest.display()
                    ),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::local(
                EXIT_REQUEST,
                "LOCAL_IO",
                format!("checking destination {}: {err}", dest.display()),
            ));
        }
    }

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            CliError::local(
                EXIT_REQUEST,
                "LOCAL_IO",
                format!("creating parent directory {}: {err}", parent.display()),
            )
        })?;
    }

    let part_path = append_suffix(&dest, ".part");
    let meta_path = append_suffix(&dest, ".part.meta");

    // Inspect any existing `.part` file for safe resume.
    let mut resume_spec: Option<(u64, String)> = None;
    let mut already_complete = false;
    match part_path.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(CliError::local(
                    EXIT_REQUEST,
                    "INVALID_REQUEST",
                    format!("refusing non-regular staging path {}", part_path.display()),
                ));
            }
            let part_len = meta.len();
            if part_len == expected_bytes {
                let (actual_len, actual_sha) = hash_file_streaming(&part_path)?;
                if actual_len == expected_bytes && actual_sha == expected_sha256 {
                    already_complete = true;
                } else {
                    unlink_if_exists(&part_path);
                    unlink_if_exists(&meta_path);
                }
            } else if part_len > 0 && part_len < expected_bytes {
                let stored_etag = read_part_meta(&meta_path)
                    .filter(|m| m.artifact == artifact.name && is_strong_etag(&m.etag))
                    .map(|m| m.etag)
                    .unwrap_or_else(|| expected_etag.clone());
                resume_spec = Some((part_len, stored_etag));
            } else if part_len > expected_bytes {
                unlink_if_exists(&part_path);
                unlink_if_exists(&meta_path);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::local(
                EXIT_REQUEST,
                "LOCAL_IO",
                format!("checking staging file {}: {err}", part_path.display()),
            ));
        }
    }

    let (resumed, restarted, resume_offset) = if already_complete {
        (true, false, expected_bytes)
    } else {
        let outcome = match stream_artifact_attempt(
            client,
            job_id,
            artifact,
            &expected_etag,
            &part_path,
            &meta_path,
            resume_spec,
            true,
        )? {
            TransferOutcome::Complete {
                resumed,
                restarted,
                resume_offset,
                computed_sha256,
            } => (resumed, restarted, resume_offset, computed_sha256),
            TransferOutcome::RetryFreshAfter416 => {
                match stream_artifact_attempt(
                    client,
                    job_id,
                    artifact,
                    &expected_etag,
                    &part_path,
                    &meta_path,
                    None,
                    false,
                )? {
                    TransferOutcome::Complete {
                        computed_sha256, ..
                    } => (false, true, 0, computed_sha256),
                    TransferOutcome::RetryFreshAfter416 => {
                        return Err(CliError::local(
                            EXIT_INTEGRITY,
                            "RANGE_NOT_SATISFIABLE",
                            "artifact download returned HTTP 416 on a full request",
                        ));
                    }
                }
            }
        };

        let (resumed, restarted, resume_offset, streamed_sha) = outcome;
        let actual_len = part_path
            .symlink_metadata()
            .map_err(|err| {
                CliError::local(
                    EXIT_INTEGRITY,
                    "LOCAL_IO",
                    format!("inspecting staging file {}: {err}", part_path.display()),
                )
            })?
            .len();
        if actual_len != expected_bytes {
            unlink_if_exists(&part_path);
            unlink_if_exists(&meta_path);
            return Err(CliError::local(
                EXIT_INTEGRITY,
                "INTEGRITY_MISMATCH",
                format!("downloaded size {actual_len} differs from manifest size {expected_bytes}"),
            ));
        }

        let actual_sha256 = match streamed_sha {
            Some(sha) => sha,
            None => {
                let (hashed_len, sha) = hash_file_streaming(&part_path)?;
                if hashed_len != expected_bytes {
                    unlink_if_exists(&part_path);
                    unlink_if_exists(&meta_path);
                    return Err(CliError::local(
                        EXIT_INTEGRITY,
                        "INTEGRITY_MISMATCH",
                        format!(
                            "verified size {hashed_len} differs from manifest size {expected_bytes}"
                        ),
                    ));
                }
                sha
            }
        };

        if actual_sha256 != expected_sha256 {
            unlink_if_exists(&part_path);
            unlink_if_exists(&meta_path);
            return Err(CliError::local(
                EXIT_INTEGRITY,
                "INTEGRITY_MISMATCH",
                format!(
                    "SHA-256 mismatch for {}: expected {expected_sha256}, got {actual_sha256}",
                    artifact.name
                ),
            )
            .with_details(json!({
                "expected_sha256": expected_sha256,
                "actual_sha256": actual_sha256,
                "expected_bytes": expected_bytes,
                "actual_bytes": actual_len,
            })));
        }
        (resumed, restarted, resume_offset)
    };

    publish_verified_part(&part_path, &meta_path, &dest, force)?;

    if as_json {
        write_json_pretty(&json!({
            "job_id": job_id,
            "artifact": artifact.name,
            "path": dest.display().to_string(),
            "bytes": expected_bytes,
            "sha256": expected_sha256,
            "resumed": resumed,
            "restarted": restarted,
            "resume_offset": resume_offset,
            "already_complete": already_complete,
        }))?;
    } else {
        let mut stdout = io::stdout().lock();
        let mode = if already_complete {
            "verified-existing-part"
        } else if resumed {
            "resumed"
        } else if restarted {
            "restarted-full"
        } else {
            "full"
        };
        print_table(
            &mut stdout,
            ["PATH", "BYTES", "SHA256", "MODE"],
            &[[
                sanitize_cell(&dest.display().to_string()),
                expected_bytes.to_string(),
                expected_sha256.to_owned(),
                mode.to_owned(),
            ]],
        )
        .map_err(|err| CliError::local(EXIT_REQUEST, "OUTPUT_ERROR", err.to_string()))?;
    }
    Ok(EXIT_OK)
}

pub fn run_cli(args: ImageArgs, global_config: Option<&Path>, as_json: bool) -> ExitCode {
    let result = (|| -> std::result::Result<u8, CliError> {
        let client = ImageClient::from_args(&args, global_config)?;
        match args.command {
            ImageCommand::Submit(submit_args) => cmd_submit(&client, &submit_args, as_json),
            ImageCommand::Status { job_id } => cmd_status(&client, job_id, as_json),
            ImageCommand::Logs {
                job_id,
                cursor,
                attempt,
                follow,
            } => cmd_logs(&client, job_id, cursor, attempt, follow, as_json),
            ImageCommand::Cancel { job_id } => cmd_cancel(&client, job_id, as_json),
            ImageCommand::Download {
                job_id,
                artifact,
                output,
                force,
            } => cmd_download(
                &client,
                job_id,
                artifact.as_deref(),
                output.as_deref(),
                force,
                as_json,
            ),
        }
    })();

    match result {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            err.print(as_json);
            ExitCode::from(err.exit_code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn secret_token_never_leaks_in_debug_or_display() {
        let secret = SecretToken::new("super-secret-bearer-token-1234567890".into()).unwrap();
        let dbg = format!("{secret:?}");
        let disp = format!("{secret}");
        assert_eq!(dbg, "[REDACTED]");
        assert_eq!(disp, "[REDACTED]");
        assert!(!dbg.contains("super-secret"));
        assert!(!disp.contains("super-secret"));
        assert!(SecretToken::new("bad\ntoken".into()).is_err());
        assert!(SecretToken::new("bad\rtoken".into()).is_err());
    }

    #[test]
    fn parses_recipe_specs_and_rejects_conflicts() {
        assert_eq!(
            parse_recipe_spec("arch-minimal@1", None).unwrap(),
            ("arch-minimal".into(), "1".into())
        );
        assert_eq!(
            parse_recipe_spec("arch-minimal", Some("1")).unwrap(),
            ("arch-minimal".into(), "1".into())
        );
        assert_eq!(
            parse_recipe_spec("arch-minimal@1", Some("1")).unwrap(),
            ("arch-minimal".into(), "1".into())
        );
        assert!(parse_recipe_spec("arch-minimal@1", Some("2")).is_err());
        assert!(parse_recipe_spec("arch-minimal", None).is_err());
        assert!(parse_recipe_spec("../bad@1", None).is_err());
        assert!(parse_recipe_spec("arch-minimal@../1", None).is_err());
    }

    #[test]
    fn parses_http_headers_including_100_continue_and_http2() {
        let raw = concat!(
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 206 Partial Content\r\n",
            "Content-Length: 4\r\n",
            "Content-Range: bytes 6-9/10\r\n",
            "ETag: \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\r\n",
            "\r\n",
            "6789"
        );
        let mut cursor = BufReader::new(Cursor::new(raw.as_bytes()));
        let (status, headers) = parse_http_headers(&mut cursor).unwrap();
        assert_eq!(status, 206);
        assert_eq!(headers["content-length"], "4");
        assert_eq!(headers["content-range"], "bytes 6-9/10");
        assert!(is_strong_etag(&headers["etag"]));
        let mut body = String::new();
        cursor.read_to_string(&mut body).unwrap();
        assert_eq!(body, "6789");

        let h2 = "HTTP/2 200\r\ncontent-length: 2\r\n\r\nok";
        let mut cursor = BufReader::new(Cursor::new(h2.as_bytes()));
        let (status, headers) = parse_http_headers(&mut cursor).unwrap();
        assert_eq!(status, 200);
        assert_eq!(headers["content-length"], "2");
        let mut body = String::new();
        cursor.read_to_string(&mut body).unwrap();
        assert_eq!(body, "ok");
    }

    #[test]
    fn parses_content_range_values() {
        assert_eq!(
            parse_content_range("bytes 10-99/100"),
            Some(ParsedContentRange::Range {
                start: 10,
                end: 99,
                total: 100
            })
        );
        assert_eq!(
            parse_content_range("bytes */100"),
            Some(ParsedContentRange::Unsatisfied { total: 100 })
        );
        assert_eq!(parse_content_range("bytes 100-99/100"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_content_range("items 0-5/10"), None);
    }

    #[test]
    fn image_config_never_reads_legacy_package_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_cfg = dir.path().join("client.toml");
        fs::write(
            &pkg_cfg,
            "url = \"http://127.0.0.1:8790\"\nkey = \"legacy-package-key\"\n",
        )
        .unwrap();
        assert!(load_image_config_file(&pkg_cfg, false).unwrap().is_none());

        let combined_cfg = dir.path().join("combined.toml");
        let token_file = dir.path().join("img.token");
        fs::write(&token_file, "image-token-value-for-unit-test-only\n").unwrap();
        fs::write(
            &combined_cfg,
            concat!(
                "url = \"http://127.0.0.1:8790\"\n",
                "key = \"legacy-package-key\"\n",
                "[image]\n",
                "url = \"http://127.0.0.1:7196\"\n",
                "token_file = \"img.token\"\n",
            ),
        )
        .unwrap();
        let parsed = load_image_config_file(&combined_cfg, true)
            .unwrap()
            .unwrap();
        assert_eq!(parsed.url.as_deref(), Some("http://127.0.0.1:7196"));
        assert_eq!(
            parsed.token.as_ref().unwrap().expose(),
            "image-token-value-for-unit-test-only"
        );
    }

    #[test]
    fn maps_http_errors_to_stable_exit_codes() {
        assert_eq!(
            exit_code_for_http(400, Some(ErrorCode::UnsupportedTarget)),
            EXIT_REQUEST
        );
        assert_eq!(
            exit_code_for_http(401, Some(ErrorCode::Unauthenticated)),
            EXIT_AUTH
        );
        assert_eq!(
            exit_code_for_http(403, Some(ErrorCode::Forbidden)),
            EXIT_AUTH
        );
        assert_eq!(
            exit_code_for_http(404, Some(ErrorCode::NotFound)),
            EXIT_CONFLICT
        );
        assert_eq!(
            exit_code_for_http(409, Some(ErrorCode::Conflict)),
            EXIT_CONFLICT
        );
        assert_eq!(exit_code_for_http(502, None), EXIT_NETWORK);
    }
}
