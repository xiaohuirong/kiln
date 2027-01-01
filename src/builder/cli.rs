use super::*;
use clap::{Args, CommandFactory, Parser, Subcommand, value_parser};
use display::{ListFilters, View};
use std::process::ExitCode;
use std::time::Instant;

const MAX_WAIT_TIMEOUT_SECS: u64 = 365 * 24 * 3600;
const MAX_WAIT_TIMEOUT_MS: u64 = MAX_WAIT_TIMEOUT_SECS * 1_000;

#[derive(Debug)]
struct ExitError {
    code: u8,
    message: Option<String>,
}

impl std::fmt::Display for ExitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(msg) = &self.message {
            f.write_str(msg)
        } else {
            write!(f, "exit code {}", self.code)
        }
    }
}

impl std::error::Error for ExitError {}

fn exit_error(code: u8, message: impl Into<String>) -> anyhow::Error {
    ExitError {
        code,
        message: Some(message.into()),
    }
    .into()
}

fn parse_wait_timeout(input: &str) -> std::result::Result<Duration, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(
            "expected a positive duration in seconds or with ms/s/m/h units (e.g. 60, 30s, 5m, 1m30s)"
                .into(),
        );
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs: u64 = trimmed
            .parse()
            .map_err(|_| "timeout value is out of range".to_owned())?;
        if secs == 0 {
            return Err("timeout must be greater than zero".into());
        }
        if secs > MAX_WAIT_TIMEOUT_SECS {
            return Err(format!(
                "timeout exceeds maximum of 365d ({MAX_WAIT_TIMEOUT_SECS}s)"
            ));
        }
        return Ok(Duration::from_secs(secs));
    }
    let bytes = trimmed.as_bytes();
    let mut index = 0usize;
    let mut total_ms = 0u64;
    while index < bytes.len() {
        let num_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == num_start {
            return Err(format!(
                "invalid duration {input:?}; expected seconds or units like 500ms, 30s, 5m, 1h, 1m30s"
            ));
        }
        let value: u64 = trimmed[num_start..index]
            .parse()
            .map_err(|_| "timeout value is out of range".to_owned())?;
        let unit_start = index;
        while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
            index += 1;
        }
        let unit = &trimmed[unit_start..index];
        let factor_ms: u64 = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            _ => {
                return Err(format!(
                    "unsupported duration unit {unit:?} in {input:?}; expected ms, s, m, or h"
                ));
            }
        };
        let part_ms = value
            .checked_mul(factor_ms)
            .ok_or_else(|| "timeout value is out of range".to_owned())?;
        total_ms = total_ms
            .checked_add(part_ms)
            .ok_or_else(|| "timeout value is out of range".to_owned())?;
        if total_ms > MAX_WAIT_TIMEOUT_MS {
            return Err(format!(
                "timeout exceeds maximum of 365d ({MAX_WAIT_TIMEOUT_SECS}s)"
            ));
        }
    }
    if total_ms == 0 {
        return Err("timeout must be greater than zero".into());
    }
    Ok(Duration::from_millis(total_ms))
}

#[derive(Parser)]
#[command(
    name = "kilnc",
    version,
    about = "Submit and manage builds on a Kiln build server.",
    after_help = "Configuration:
  The client reads $XDG_CONFIG_HOME/kiln-builder/client.toml (or
  ~/.config/kiln-builder/client.toml), then /etc/kiln-builder/client.toml.
  Set url and either key_file or key (an inline string) in the TOML file.
  A relative key_file is resolved next to that file.

Examples:
  kilnc workers
  kilnc submit
  kilnc submit --json
  kilnc submit --kind image --entrypoint build.sh --label kvm
  kilnc status 42
  kilnc logs 42 --tail 100
  kilnc wait 42 43 --timeout 5m
  kilnc diagnose 42
  kilnc --json list
  kilnc help submit"
)]
struct Cli {
    /// Read client configuration from FILE.
    #[arg(short, long, global = true, value_name = "FILE", help_heading = "Global options", value_hint = clap::ValueHint::FilePath)]
    config: Option<PathBuf>,

    /// Print JSON for submit, status, list, cancel, logs, wait, download, diagnose, gc, workers, and health.
    #[arg(long, global = true, help_heading = "Global options")]
    json: bool,

    #[command(subcommand)]
    command: Option<CommandLine>,
}

#[derive(Subcommand)]
enum CommandLine {
    /// Submit a build job (PKGBUILD or custom/image kind) and print the new job ID.
    #[command(after_help = "Examples:
  kilnc submit
  kilnc submit --json
  kilnc submit --wait --wait-timeout 10m
  kilnc submit --pkgbuild ./packages/demo --arch aarch64 \\
    --name demo-release --tag release --tag nightly \\
    --dep ./libfoo-2-1-aarch64.pkg.tar.zst \\
    --dep https://mirror.example.org/libbar-1-1-any.pkg.tar.zst
  kilnc submit --pkgbuild ./PKGBUILD --arch aarch64 \\
    --source demorepo --revision COMMIT --directory packages/demo
  kilnc submit --kind image --arch x86_64 --entrypoint build.sh --label kvm --tag vm")]
    Submit(Box<SubmitArgs>),

    /// Show a job's status, assigned worker, and artifacts.
    #[command(after_help = "Example: kilnc status 42")]
    Status {
        /// Job ID returned by submit.
        #[arg(value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,

        /// Show full artifact download URLs, including their access tokens.
        #[arg(long)]
        verbose: bool,
    },

    /// List recent jobs, newest first.
    #[command(after_help = "Examples:
  kilnc list --status failed --arch aarch64 --limit 20
  kilnc list --tag release --before 42
  kilnc list --json")]
    List {
        /// Show jobs older than ID. Use the cursor printed below the previous page.
        #[arg(long, value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        before: Option<i64>,

        /// Filter by job status.
        #[arg(
            long,
            value_name = "STATUS",
            value_parser = ["queued", "running", "cancelling", "success", "failed", "cancelled", "interrupted"]
        )]
        status: Option<String>,

        /// Filter by target architecture (e.g. x86_64, aarch64).
        #[arg(long, value_name = "ARCH")]
        arch: Option<String>,

        /// Filter by display tag. Repeat to require multiple tags.
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,

        /// Maximum number of jobs to return [default: 50, range: 1–100].
        #[arg(long, value_name = "N", value_parser = value_parser!(u64).range(1..=100))]
        limit: Option<u64>,
    },

    /// Request cancellation of a queued or running job.
    #[command(after_help = "Example: kilnc cancel 42")]
    Cancel {
        /// Job ID returned by submit.
        #[arg(value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,
    },

    /// Show the tail of a job's log (non-blocking), or follow until the job ends.
    #[command(after_help = "Examples:
  kilnc logs 42
  kilnc logs 42 --tail 50
  kilnc logs 42 --tail 200 --json
  kilnc logs 42 -f
  kilnc logs 42 --tail 100 --follow")]
    Logs {
        /// Job ID returned by submit.
        #[arg(value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,

        /// Number of lines from the end of the log to show.
        #[arg(long, value_name = "LINES", default_value_t = 200)]
        tail: u64,

        /// Follow log output seamlessly from the snapshot offset until the job finishes.
        #[arg(short, long)]
        follow: bool,
    },

    /// Wait silently for one or more jobs to reach a terminal state.
    #[command(after_help = "Notes:
  Pressing Ctrl-C exits local waiting only and does not cancel remote jobs.

Exit codes:
  0    All jobs succeeded
  1    One or more jobs finished in a non-success state (failed, cancelled, interrupted)
  2    Invalid arguments, unknown job ID, or server query error
  124  Timed out waiting for jobs to finish

Examples:
  kilnc wait 42
  kilnc wait 42 43 --timeout 5m
  kilnc wait 42 43 --timeout 120 --json")]
    Wait {
        /// One or more job IDs returned by submit.
        #[arg(value_name = "ID", required = true, num_args = 1.., value_parser = value_parser!(i64).range(1..))]
        ids: Vec<i64>,

        /// Maximum time to wait (seconds, or duration like 500ms, 30s, 5m, 1h, 1m30s).
        #[arg(long, value_name = "DURATION", value_parser = parse_wait_timeout)]
        timeout: Option<Duration>,
    },

    /// Follow a job's log until the job ends.
    #[command(after_help = "Example: kilnc attach 42 --offset 4096")]
    Attach {
        /// Job ID returned by submit.
        #[arg(value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,

        /// Start reading at this byte offset.
        #[arg(long, value_name = "BYTES", default_value_t = 0)]
        offset: u64,
    },

    /// Download and verify artifacts from a successful job.
    #[command(after_help = "Examples:
  kilnc download 42 --output ./out
  kilnc download 42 --output ./out --json
  kilnc download 42 --artifact demo-1-1-aarch64.pkg.tar.zst")]
    Download {
        /// Job ID returned by submit.
        #[arg(value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,

        /// Save artifacts in this directory.
        #[arg(long, value_name = "DIR", default_value = ".", value_hint = clap::ValueHint::DirPath)]
        output: PathBuf,

        /// Download only the artifact with this file name.
        #[arg(long, value_name = "NAME")]
        artifact: Option<String>,
    },

    /// Analyze a failed or completed job log for structured root causes.
    #[command(after_help = "Example: kilnc diagnose 42")]
    Diagnose {
        /// Job ID returned by submit.
        #[arg(value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,
    },

    /// Trigger garbage collection of old jobs and unreferenced blobs on the server.
    #[command(after_help = "Example: kilnc gc --dry-run")]
    Gc {
        /// Preview what would be removed without deleting files.
        #[arg(long)]
        dry_run: bool,
    },

    /// Show worker architectures, availability, and build profiles.
    #[command(after_help = "Example: kilnc -c ./client.toml workers")]
    Workers,

    /// Check server availability and show the API version.
    #[command(after_help = "Example: kilnc health")]
    Health,
}

#[derive(Args)]
struct SubmitArgs {
    /// Job kind (arch-pkg, image, custom, etc.).
    #[arg(long, value_name = "KIND", default_value = "arch-pkg")]
    kind: String,

    /// Display name for the job. Defaults to PKGBUILD pkgbase/pkgname or directory name.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,

    /// Path to a PKGBUILD, or root directory for recipe/image inputs.
    #[arg(long, visible_alias = "dir", value_name = "PATH", default_value = "PKGBUILD", value_hint = clap::ValueHint::AnyPath)]
    pkgbuild: PathBuf,

    /// Relative entrypoint path for non-arch-pkg jobs (e.g. build.sh).
    #[arg(long, value_name = "PATH")]
    entrypoint: Option<String>,

    /// Argument passed to a driver or entrypoint. Repeat for multiple arguments.
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    args: Vec<String>,

    /// Required worker label (e.g. native, kvm). Repeat for multiple labels.
    #[arg(long = "label", value_name = "LABEL")]
    labels: Vec<String>,

    /// Display/note tag for organizing and filtering jobs (not used for worker routing). Repeat for multiple tags.
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,

    /// Include an extra file relative to the PKGBUILD or working directory. Repeat for multiple files.
    #[arg(long = "file", value_name = "PATH")]
    files: Vec<String>,

    /// Target architecture. Defaults to the client architecture.
    #[arg(long, value_name = "ARCH", default_value = std::env::consts::ARCH)]
    arch: String,

    /// Build profile advertised by a worker. Defaults to extra-<ARCH>.
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,

    /// Build timeout in seconds [default: 3600, range: 1–86400]
    #[arg(long, value_name = "SECONDS", value_parser = value_parser!(u64).range(1..=86400))]
    timeout: Option<u64>,

    /// Package/file path, HTTP(S) URL, or NAME=URL. Repeat for multiple dependencies.
    #[arg(long = "dep", visible_alias = "dependency", value_name = "PACKAGE")]
    dependencies: Vec<String>,

    /// Server-configured Git source for recipe files. Requires --revision and --directory.
    #[arg(long, value_name = "NAME", requires_all = ["revision", "directory"])]
    source: Option<String>,

    /// Full Git commit hash for the recipe files.
    #[arg(long, value_name = "COMMIT", requires = "source")]
    revision: Option<String>,

    /// Directory containing the recipe files, relative to the repository root.
    #[arg(long, value_name = "PATH", requires = "source")]
    directory: Option<String>,

    /// Wait silently for the submitted job to reach a terminal state.
    #[arg(long)]
    wait: bool,

    /// Maximum time to wait when --wait is set (seconds, or duration like 30s, 5m, 1h).
    #[arg(long, value_name = "DURATION", requires = "wait", value_parser = parse_wait_timeout)]
    wait_timeout: Option<Duration>,
}

pub fn main() -> ExitCode {
    match try_main() {
        Ok(code) => code,
        Err(err) => {
            if let Some(exit) = err.downcast_ref::<ExitError>() {
                if let Some(msg) = &exit.message {
                    eprintln!("Error: {msg}");
                }
                ExitCode::from(exit.code)
            } else {
                eprintln!("Error: {err:?}");
                ExitCode::FAILURE
            }
        }
    }
}

fn try_main() -> Result<ExitCode> {
    let args = Cli::parse();
    let Some(command) = args.command else {
        Cli::command().print_help()?;
        return Ok(ExitCode::SUCCESS);
    };
    let path = match args.config {
        Some(path) => path,
        None => default_client_config()?,
    };
    let mut config = read_config(&path)?;
    config::validate_client_config(&config)?;
    resolve_relative_key_file(&mut config, &path, "key_file")?;
    run(&Client::from_config(&config)?, command, args.json)
}

fn default_client_config() -> Result<PathBuf> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .map(|home| home.join(".config"))
        });
    if let Some(path) = config_dir.map(|dir| dir.join("kiln-builder/client.toml")) {
        match path.symlink_metadata() {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e).with_context(|| format!("checking config {}", path.display())),
        }
    }
    Ok(PathBuf::from("/etc/kiln-builder/client.toml"))
}

fn url_dependency(value: &str) -> Option<V> {
    let pair = if http_url(value) {
        (None, value)
    } else {
        let (name, url) = value.split_once('=')?;
        (Some(name), url)
    };
    if !http_url(pair.1) {
        return None;
    }
    let name = pair.0.unwrap_or_else(|| {
        pair.1
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("")
    });
    Some(json!({"name":name,"url":pair.1}))
}

fn run(client: &Client, command: CommandLine, json: bool) -> Result<ExitCode> {
    match command {
        CommandLine::Health => {
            View::Health.print(client.get("/api/v1/health")?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Workers => {
            View::Workers.print(client.get("/api/v1/workers")?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::List {
            before,
            status,
            arch,
            tags,
            limit,
        } => {
            if let Some(arch) = &arch {
                ensure!(valid(arch), "invalid arch {arch}");
            }
            let tags = normalize_tags(tags.iter().map(String::as_str))?;
            let filters = ListFilters {
                status,
                arch,
                tags,
                limit,
            };
            let route = list_route(before, &filters);
            View::List(filters).print(client.get(&route)?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Status { id, verbose } => {
            View::Job {
                show_download_urls: verbose,
            }
            .print(client.status(id)?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Cancel { id } => {
            View::Job {
                show_download_urls: true,
            }
            .print(client.cancel(id)?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Diagnose { id } => {
            View::Diagnosis.print(client.diagnose(id)?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Gc { dry_run } => {
            View::Gc.print(client.gc(dry_run)?, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Logs { id, tail, follow } => {
            logs(client, id, tail, follow, json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Wait { ids, timeout } => wait_cmd(client, &ids, timeout, json),
        CommandLine::Attach { id, offset } => {
            attach(client, id, offset)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Download {
            id,
            output,
            artifact,
        } => {
            download(client, id, &output, artifact.as_deref(), json)?;
            Ok(ExitCode::SUCCESS)
        }
        CommandLine::Submit(args) => submit(client, *args, json),
    }
}

fn attach(client: &Client, id: i64, offset: u64) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    attach_from(client, id, offset, &mut stdout)
}

fn attach_from(client: &Client, id: i64, mut offset: u64, stdout: &mut impl Write) -> Result<()> {
    loop {
        let (next, status) = client.logs(id, offset, stdout)?;
        if next == offset {
            if is_terminal(&status) {
                break;
            }
            thread::sleep(Duration::from_millis(300));
        }
        offset = next;
    }
    Ok(())
}

fn logs(client: &Client, id: i64, tail: u64, follow: bool, as_json: bool) -> Result<()> {
    if follow && as_json {
        return Err(exit_error(2, "--json cannot be combined with --follow"));
    }
    client.require_feature("log_tail")?;
    let mut stdout = std::io::stdout().lock();
    if as_json {
        let page = client.logs_tail_page(id, tail)?;
        serde_json::to_writer_pretty(&mut stdout, &page)?;
        writeln!(stdout)?;
        return Ok(());
    }
    let (next_offset, _) = client.logs_tail(id, tail, &mut stdout)?;
    if follow {
        attach_from(client, id, next_offset, &mut stdout)?;
    }
    Ok(())
}

struct WaitOutcome {
    jobs: Vec<V>,
    unfinished: Vec<i64>,
    timed_out: bool,
}

fn wait_jobs(client: &Client, ids: &[i64], timeout: Option<Duration>) -> Result<WaitOutcome> {
    let mut unique_ids = Vec::with_capacity(ids.len());
    for &id in ids {
        if !unique_ids.contains(&id) {
            unique_ids.push(id);
        }
    }
    let deadline = match timeout {
        Some(d) => Some(
            Instant::now()
                .checked_add(d)
                .ok_or_else(|| exit_error(2, "timeout duration overflows system clock"))?,
        ),
        None => None,
    };
    let mut states: Vec<(i64, Option<V>)> = unique_ids.into_iter().map(|id| (id, None)).collect();
    loop {
        let mut pending = Vec::new();
        for (id, slot) in &mut states {
            let done = slot
                .as_ref()
                .and_then(|j| j["status"].as_str())
                .is_some_and(is_terminal);
            if done {
                continue;
            }
            let job = client
                .status(*id)
                .map_err(|e| exit_error(2, format!("querying job {id}: {e:#}")))?;
            let terminal = job["status"].as_str().is_some_and(is_terminal);
            *slot = Some(job);
            if !terminal {
                pending.push(*id);
            }
        }
        if pending.is_empty() {
            return Ok(WaitOutcome {
                jobs: states
                    .into_iter()
                    .map(|(_, job)| job.expect("all jobs fetched"))
                    .collect(),
                unfinished: Vec::new(),
                timed_out: false,
            });
        }
        if let Some(deadline) = deadline {
            let now = Instant::now();
            if now >= deadline {
                return Ok(WaitOutcome {
                    jobs: states
                        .into_iter()
                        .map(|(_, job)| job.expect("all jobs fetched"))
                        .collect(),
                    unfinished: pending,
                    timed_out: true,
                });
            }
            thread::sleep(Duration::from_millis(300).min(deadline.saturating_duration_since(now)));
        } else {
            thread::sleep(Duration::from_millis(300));
        }
    }
}

fn enrich_wait_job(mut job: V) -> V {
    if job.get("duration_seconds").is_none()
        && let Some(obj) = job.as_object_mut()
    {
        let dur = match (
            obj.get("started").and_then(V::as_u64),
            obj.get("finished").and_then(V::as_u64),
        ) {
            (Some(started), Some(finished)) => json!(finished.saturating_sub(started)),
            _ => V::Null,
        };
        obj.insert("duration_seconds".into(), dur);
    }
    job
}

fn build_wait_payload(outcome: WaitOutcome) -> (V, bool) {
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut cancelled = 0usize;
    let mut interrupted = 0usize;
    let mut pending = 0usize;
    let enriched: Vec<V> = outcome
        .jobs
        .into_iter()
        .map(|job| {
            match job["status"].as_str() {
                Some("success") => succeeded += 1,
                Some("failed") => failed += 1,
                Some("cancelled") => cancelled += 1,
                Some("interrupted") => interrupted += 1,
                _ => pending += 1,
            }
            enrich_wait_job(job)
        })
        .collect();
    let total = enriched.len();
    let ok = !outcome.timed_out && succeeded == total;
    let payload = json!({
        "ok": ok,
        "timed_out": outcome.timed_out,
        "unfinished": outcome.unfinished,
        "jobs": enriched,
        "summary": {
            "total": total,
            "succeeded": succeeded,
            "failed": failed,
            "cancelled": cancelled,
            "interrupted": interrupted,
            "pending": pending,
        },
    });
    (payload, ok)
}

fn format_id_list(ids: &[i64]) -> String {
    ids.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn wait_cmd(
    client: &Client,
    ids: &[i64],
    timeout: Option<Duration>,
    as_json: bool,
) -> Result<ExitCode> {
    let outcome = wait_jobs(client, ids, timeout)?;
    let timed_out = outcome.timed_out;
    let unfinished = outcome.unfinished.clone();
    let (payload, ok) = build_wait_payload(outcome);
    if timed_out {
        if as_json {
            View::Wait.print(payload, true)?;
        }
        return Err(exit_error(
            124,
            format!(
                "timed out waiting for unfinished job(s): {}",
                format_id_list(&unfinished)
            ),
        ));
    }
    View::Wait.print(payload, as_json)?;
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn download(
    client: &Client,
    id: i64,
    output: &Path,
    selected: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let status = client.status(id)?;
    ensure!(
        status["status"] == "success",
        "job did not complete successfully"
    );
    let files = status["artifacts"]
        .as_array()
        .context("missing artifact list")?;
    let matching = files
        .iter()
        .filter(|file| selected.is_none_or(|name| file["name"] == name))
        .collect::<Vec<_>>();
    ensure!(!matching.is_empty(), "artifact not found");
    fs::create_dir_all(output)?;
    let mut downloaded = Vec::with_capacity(matching.len());
    for (index, file) in matching.iter().enumerate() {
        let name = file["name"].as_str().unwrap_or("<unknown>");
        let path = client.download(id, file, output).with_context(|| {
            if index > 0 {
                format!(
                    "downloading artifact {name} ({index} of {} already saved)",
                    matching.len()
                )
            } else {
                format!("downloading artifact {name}")
            }
        })?;
        if as_json {
            let mut item = json!({
                "name": file["name"],
                "path": path.display().to_string(),
                "size": file["size"],
                "sha256": file["sha256"],
            });
            if let Some(kind) = file["kind"].as_str() {
                item["kind"] = json!(kind);
            }
            if let Some(media_type) = file["media_type"].as_str() {
                item["media_type"] = json!(media_type);
            }
            if let Some(arch) = file["arch"].as_str() {
                item["arch"] = json!(arch);
            }
            downloaded.push(item);
        } else {
            println!("{}", path.display());
        }
    }
    if as_json {
        let payload = json!({
            "id": id,
            "output": output.display().to_string(),
            "artifacts": downloaded,
        });
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &payload)?;
        writeln!(stdout)?;
    }
    Ok(())
}

fn list_route(before: Option<i64>, filters: &ListFilters) -> String {
    let mut query = Vec::new();
    if let Some(status) = &filters.status {
        query.push(format!("status={}", percent_encode(status)));
    }
    if let Some(arch) = &filters.arch {
        query.push(format!("arch={}", percent_encode(arch)));
    }
    for tag in &filters.tags {
        query.push(format!("tag={}", percent_encode(tag)));
    }
    if let Some(before) = before {
        query.push(format!("before={before}"));
    }
    if let Some(limit) = filters.limit {
        query.push(format!("limit={limit}"));
    }
    if query.is_empty() {
        "/api/v1/jobs".to_owned()
    } else {
        format!("/api/v1/jobs?{}", query.join("&"))
    }
}

fn fallback_job_name(local_dir: &Path, recipe_directory: Option<&str>) -> Option<String> {
    recipe_directory
        .and_then(|dir| {
            dir.trim_end_matches('/')
                .rsplit('/')
                .find(|part| !part.is_empty())
        })
        .and_then(|name| parse_job_name(name).ok())
        .or_else(|| {
            local_dir
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| parse_job_name(name).ok())
        })
}

fn resolve_job_name(
    explicit: Option<String>,
    pkgbase: Option<&str>,
    pkgnames: &[String],
    local_dir: &Path,
    recipe_directory: Option<&str>,
) -> Option<String> {
    explicit
        .or_else(|| pkgbase.and_then(|value| parse_job_name(value).ok()))
        .or_else(|| pkgnames.iter().find_map(|value| parse_job_name(value).ok()))
        .or_else(|| fallback_job_name(local_dir, recipe_directory))
}

struct PkgbuildMetadata {
    files: std::collections::BTreeSet<String>,
    pkgbase: Option<String>,
    pkgnames: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn finish_submit(
    client: &Client,
    accepted: V,
    arch: &str,
    kind: &str,
    name: Option<&str>,
    tags: &[String],
    wait: bool,
    wait_timeout: Option<Duration>,
    as_json: bool,
) -> Result<ExitCode> {
    let id = accepted["id"]
        .as_i64()
        .filter(|i| *i > 0)
        .context("builder did not return a job ID")?;
    let url = accepted["url"].as_str().unwrap_or("").to_owned();
    if wait {
        let outcome = wait_jobs(client, &[id], wait_timeout)?;
        let timed_out = outcome.timed_out;
        let unfinished = outcome.unfinished.clone();
        if timed_out {
            if as_json {
                let mut job = enrich_wait_job(
                    outcome
                        .jobs
                        .into_iter()
                        .next()
                        .context("missing waited job")?,
                );
                if let Some(obj) = job.as_object_mut() {
                    if !url.is_empty() && !obj.contains_key("url") {
                        obj.insert("url".into(), json!(url));
                    }
                    obj.insert("timed_out".into(), json!(true));
                }
                let mut stdout = std::io::stdout().lock();
                serde_json::to_writer_pretty(&mut stdout, &job)?;
                writeln!(stdout)?;
            }
            return Err(exit_error(
                124,
                format!(
                    "timed out waiting for unfinished job(s): {}",
                    format_id_list(&unfinished)
                ),
            ));
        }
        let job = outcome
            .jobs
            .into_iter()
            .next()
            .context("missing waited job")?;
        let ok = job["status"] == "success";
        if as_json {
            let mut job = enrich_wait_job(job);
            if let Some(obj) = job.as_object_mut()
                && !url.is_empty()
                && !obj.contains_key("url")
            {
                obj.insert("url".into(), json!(url));
            }
            let mut stdout = std::io::stdout().lock();
            serde_json::to_writer_pretty(&mut stdout, &job)?;
            writeln!(stdout)?;
        } else {
            let (payload, _) = build_wait_payload(WaitOutcome {
                jobs: vec![job],
                unfinished: Vec::new(),
                timed_out: false,
            });
            View::Wait.print(payload, false)?;
        }
        return Ok(if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }
    if as_json {
        let name_val = match accepted.get("name") {
            Some(v) => v.clone(),
            None => name.map_or(V::Null, |value| json!(value)),
        };
        let tags_val = match accepted.get("tags") {
            Some(v) if v.is_array() => v.clone(),
            _ => json!(tags),
        };
        let payload = json!({
            "id": id,
            "arch": accepted["arch"].as_str().unwrap_or(arch),
            "kind": accepted["kind"].as_str().unwrap_or(kind),
            "status": accepted["status"].as_str().unwrap_or("queued"),
            "url": url,
            "name": name_val,
            "tags": tags_val,
        });
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &payload)?;
        writeln!(stdout)?;
    } else {
        println!("{id}");
    }
    Ok(ExitCode::SUCCESS)
}

fn submit(client: &Client, args: SubmitArgs, as_json: bool) -> Result<ExitCode> {
    ensure!(valid(&args.kind), "invalid job kind {}", args.kind);
    let explicit_name = args.name.as_deref().map(parse_job_name).transpose()?;
    let tags = normalize_tags(args.tags.iter().map(String::as_str))?;
    let mut spec = json!({"arch": args.arch});
    if args.kind != "arch-pkg" {
        client.require_feature("job_kinds")?;
        spec["kind"] = json!(args.kind);
    }
    if let Some(profile) = args.profile {
        spec["profile"] = json!(profile);
    }
    if let Some(timeout) = args.timeout {
        spec["timeout_seconds"] = json!(timeout);
    }
    if !args.labels.is_empty() {
        spec["labels"] = json!(args.labels);
    }
    if !tags.is_empty() {
        spec["tags"] = json!(tags);
    }
    if !args.args.is_empty() {
        spec["args"] = json!(args.args);
    }
    let recipe_directory = args.directory.clone();
    if let Some(source) = args.source {
        spec["recipe"] =
            json!({"source":source,"revision":args.revision,"directory":args.directory});
    }
    let mut dependencies = Vec::new();
    for value in args.dependencies {
        dependencies.push(match url_dependency(&value) {
            Some(dep) => dep,
            None => client.file_dependency_for_kind(Path::new(&value), &args.kind)?,
        });
    }
    spec["dependencies"] = json!(dependencies);

    if args.kind == "arch-pkg" {
        let mut pkgbuild = args.pkgbuild;
        if pkgbuild.is_dir() {
            pkgbuild.push("PKGBUILD");
        }
        ensure!(
            pkgbuild.symlink_metadata()?.is_file(),
            "PKGBUILD must be a regular file"
        );
        let pkgbuild = pkgbuild.canonicalize()?;
        let root = pkgbuild.parent().context("missing PKGBUILD directory")?;
        let inspected = inspect_pkgbuild(
            &pkgbuild,
            &args.arch,
            &args.files,
            spec.get("recipe").is_some(),
        )?;
        let resolved_name = resolve_job_name(
            explicit_name,
            inspected.pkgbase.as_deref(),
            &inspected.pkgnames,
            root,
            recipe_directory.as_deref(),
        );
        if let Some(name) = &resolved_name {
            spec["name"] = json!(name);
        }
        if !inspected.files.is_empty() {
            client.require_feature("recipe_files")?;
            spec["files"] = json!(
                inspected
                    .files
                    .iter()
                    .map(|name| client.upload_recipe_file(root, name))
                    .collect::<Result<Vec<_>>>()?
            );
        }
        let accepted = client.submit_response(&pkgbuild, spec)?;
        return finish_submit(
            client,
            accepted,
            &args.arch,
            &args.kind,
            resolved_name.as_deref(),
            &tags,
            args.wait,
            args.wait_timeout,
            as_json,
        );
    }

    // Non-arch-pkg job: no PKGBUILD or bwrap inspection required
    let root = if args.pkgbuild.is_dir() {
        args.pkgbuild.canonicalize()?
    } else {
        std::env::current_dir()?
    };
    if let Some(name) = &explicit_name {
        spec["name"] = json!(name);
    }
    let mut upload_set = std::collections::BTreeSet::new();
    for path in &args.files {
        input_file_for_kind(&root, path, &args.kind)?;
        upload_set.insert(path.clone());
    }
    if let Some(ep) = &args.entrypoint {
        ensure!(entrypoint_path(ep), "invalid entrypoint path {ep:?}");
        spec["entrypoint"] = json!(ep);
        if input_file_for_kind(&root, ep, &args.kind).is_ok() {
            upload_set.insert(ep.clone());
        }
    }
    if !upload_set.is_empty() {
        let mut uploaded = Vec::new();
        for name in &upload_set {
            let mut entry = client.upload_input_file(&root, name, &args.kind)?;
            if args.entrypoint.as_deref() == Some(name.as_str()) {
                entry["executable"] = json!(true);
            }
            uploaded.push(entry);
        }
        spec["files"] = json!(uploaded);
    }
    let accepted = client.submit_spec_response(spec)?;
    finish_submit(
        client,
        accepted,
        &args.arch,
        &args.kind,
        explicit_name.as_deref(),
        &tags,
        args.wait,
        args.wait_timeout,
        as_json,
    )
}

fn inspect_pkgbuild(
    pkgbuild: &Path,
    arch: &str,
    extra: &[String],
    recipe_snapshot: bool,
) -> Result<PkgbuildMetadata> {
    use crate::recipes::pkgbuild::INFO_SCRIPT;
    let root = pkgbuild.parent().context("missing PKGBUILD directory")?;
    let recipe = Path::new("/recipe").join(pkgbuild.file_name().context("missing PKGBUILD name")?);
    let output = Command::new("timeout")
        .args([
            "15",
            "bwrap",
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--setenv",
            "PATH",
            "/usr/bin",
            "--setenv",
            "HOME",
            "/tmp",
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
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(root)
        .args([
            "/recipe",
            "--chdir",
            "/recipe",
            "/usr/bin/bash",
            "--noprofile",
            "--norc",
            "-c",
            INFO_SCRIPT,
            "kilnc",
            arch,
            arch,
        ])
        .arg(recipe)
        .stdin(Stdio::null())
        .output()
        .context("inspecting PKGBUILD with bubblewrap")?;
    ensure!(
        output.status.success(),
        "could not inspect PKGBUILD: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let data = String::from_utf8(output.stdout)?;
    let records = data.split_terminator('\0').collect::<Vec<_>>();
    let (records, remainder) = records.as_chunks::<2>();
    ensure!(
        remainder.is_empty() && records.last() == Some(&["end", "yes"]),
        "incomplete PKGBUILD metadata"
    );
    let mut names = std::collections::BTreeSet::new();
    let mut pkgbase = None;
    let mut pkgnames = Vec::new();
    for &[kind, value] in records {
        match kind {
            "pkgbase" => {
                if pkgbase.is_none() && !value.trim().is_empty() {
                    pkgbase = Some(value.to_owned());
                }
                continue;
            }
            "pkgname" => {
                if !value.trim().is_empty() {
                    pkgnames.push(value.to_owned());
                }
                continue;
            }
            _ => {}
        }
        let name = match kind {
            "source" if !value.contains("://") && !value.contains("lp:") => {
                value.split_once("::").map_or_else(
                    || value.rsplit('/').next().unwrap_or(value),
                    |(name, _)| name,
                )
            }
            "file" => value,
            _ => continue,
        };
        match recipe_file(root, name) {
            Ok(_) => {
                names.insert(name.to_owned());
            }
            Err(error)
                if recipe_snapshot
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    for path in extra {
        recipe_file(root, path)?;
        names.insert(path.clone());
    }
    Ok(PkgbuildMetadata {
        files: names,
        pkgbase,
        pkgnames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_job_name_precedence_and_fallbacks() {
        let local = Path::new("/tmp/workspace/local-dir");
        // Explicit --name overrides everything.
        assert_eq!(
            resolve_job_name(
                Some("override".into()),
                Some("my-base"),
                &["first-pkg".into(), "second-pkg".into()],
                local,
                Some("packages/remote-dir"),
            )
            .as_deref(),
            Some("override")
        );
        // Split package prefers pkgbase over pkgname array.
        assert_eq!(
            resolve_job_name(
                None,
                Some("my-base"),
                &["first-pkg".into(), "second-pkg".into()],
                local,
                None,
            )
            .as_deref(),
            Some("my-base")
        );
        // Without pkgbase, picks first valid pkgname.
        assert_eq!(
            resolve_job_name(
                None,
                None,
                &["first-pkg".into(), "second-pkg".into()],
                local,
                None,
            )
            .as_deref(),
            Some("first-pkg")
        );
        // Without pkgbase or pkgname, falls back to remote recipe directory last segment.
        assert_eq!(
            resolve_job_name(None, None, &[], local, Some("packages/remote-dir/")).as_deref(),
            Some("remote-dir")
        );
        // Without remote directory, falls back to local directory name.
        assert_eq!(
            resolve_job_name(None, None, &[], local, None).as_deref(),
            Some("local-dir")
        );
    }

    #[test]
    fn builds_list_route_with_encoded_filters_and_pagination() {
        let empty = ListFilters::default();
        assert_eq!(list_route(None, &empty), "/api/v1/jobs");
        assert_eq!(list_route(Some(42), &empty), "/api/v1/jobs?before=42");

        let filters = ListFilters {
            status: Some("failed".into()),
            arch: Some("aarch64".into()),
            tags: vec!["env=prod".into(), "tier:core".into()],
            limit: Some(10),
        };
        assert_eq!(
            list_route(Some(99), &filters),
            "/api/v1/jobs?status=failed&arch=aarch64&tag=env%3Dprod&tag=tier%3Acore&before=99&limit=10"
        );
    }

    #[test]
    fn validates_names_and_deduplicates_tags_preserving_order() -> Result<()> {
        assert_eq!(parse_job_name("  demo-pkg  ")?, "demo-pkg");
        assert!(parse_job_name("   ").is_err());
        assert!(parse_job_name("bad\nname").is_err());
        assert!(parse_job_name(&"a".repeat(129)).is_err());

        let tags = normalize_tags([
            " release ",
            "nightly",
            "release",
            "env=prod",
            "tier:rc1",
            "v1.0_a-b",
            "nightly",
        ])?;
        assert_eq!(
            tags,
            vec!["release", "nightly", "env=prod", "tier:rc1", "v1.0_a-b"]
        );
        assert!(normalize_tags(["bad tag"]).is_err());
        assert!(normalize_tags(["team/core"]).is_err());
        assert!(normalize_tags(["a,b"]).is_err());
        assert!(normalize_tags(["bad\ntag"]).is_err());
        assert!(normalize_tags([""]).is_err());
        assert!(normalize_tags([&"t".repeat(65) as &str]).is_err());
        let too_many = (0..33).map(|i| format!("t{i}")).collect::<Vec<_>>();
        assert!(normalize_tags(too_many.iter().map(String::as_str)).is_err());
        Ok(())
    }

    #[test]
    fn parses_wait_timeout_seconds_and_durations() {
        assert_eq!(parse_wait_timeout("30"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_wait_timeout("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_wait_timeout("45s"), Ok(Duration::from_secs(45)));
        assert_eq!(parse_wait_timeout("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_wait_timeout("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(parse_wait_timeout("1m30s"), Ok(Duration::from_secs(90)));
        assert_eq!(
            parse_wait_timeout("1h2m3s4ms"),
            Ok(Duration::from_millis(3_723_004))
        );
        assert_eq!(
            parse_wait_timeout("31536000"),
            Ok(Duration::from_secs(MAX_WAIT_TIMEOUT_SECS))
        );
        assert_eq!(
            parse_wait_timeout("8760h"),
            Ok(Duration::from_secs(MAX_WAIT_TIMEOUT_SECS))
        );

        for invalid in [
            "",
            "0",
            "0s",
            "-5s",
            "abc",
            "5d",
            "10s5",
            "31536001",
            "31536001s",
            "8761h",
            "9223372036854775807",
            "18446744073709551615",
            "9223372036854775807s",
            "99999999999999999999h",
        ] {
            assert!(
                parse_wait_timeout(invalid).is_err(),
                "should reject {invalid:?}"
            );
        }
    }

    #[test]
    fn builds_wait_summary_and_preserves_future_job_fields() {
        let (payload, ok) = build_wait_payload(WaitOutcome {
            jobs: vec![
                json!({
                    "id": 1,
                    "name": "demo",
                    "tags": ["ci"],
                    "arch": "x86_64",
                    "kind": "arch-pkg",
                    "status": "success",
                    "started": 100,
                    "finished": 115,
                }),
                json!({
                    "id": 2,
                    "arch": "aarch64",
                    "kind": "image",
                    "status": "cancelled",
                    "started": null,
                    "finished": 120,
                }),
            ],
            unfinished: Vec::new(),
            timed_out: false,
        });
        assert!(!ok);
        assert_eq!(payload["ok"], false);
        assert_eq!(payload["timed_out"], false);
        assert_eq!(payload["unfinished"], json!([]));
        assert_eq!(payload["summary"]["total"], 2);
        assert_eq!(payload["summary"]["succeeded"], 1);
        assert_eq!(payload["summary"]["cancelled"], 1);
        assert_eq!(payload["summary"]["pending"], 0);
        assert_eq!(payload["jobs"][0]["name"], "demo");
        assert_eq!(payload["jobs"][0]["tags"], json!(["ci"]));
        assert_eq!(payload["jobs"][0]["duration_seconds"], 15);
        assert!(payload["jobs"][1]["duration_seconds"].is_null());

        let (timed_out_payload, timed_out_ok) = build_wait_payload(WaitOutcome {
            jobs: vec![
                json!({"id": 1, "arch": "x86_64", "status": "success", "started": 10, "finished": 20}),
                json!({"id": 3, "arch": "x86_64", "status": "running", "started": 15, "finished": null}),
            ],
            unfinished: vec![3],
            timed_out: true,
        });
        assert!(!timed_out_ok);
        assert_eq!(timed_out_payload["ok"], false);
        assert_eq!(timed_out_payload["timed_out"], true);
        assert_eq!(timed_out_payload["unfinished"], json!([3]));
        assert_eq!(timed_out_payload["summary"]["succeeded"], 1);
        assert_eq!(timed_out_payload["summary"]["pending"], 1);
    }
}
