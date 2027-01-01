use super::*;
use clap::{Args, CommandFactory, Parser, Subcommand, value_parser};
use display::{ListFilters, View};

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
  kilnc submit --kind image --entrypoint build.sh --label kvm
  kilnc status 42
  kilnc diagnose 42
  kilnc --json list
  kilnc help submit"
)]
struct Cli {
    /// Read client configuration from FILE.
    #[arg(short, long, global = true, value_name = "FILE", help_heading = "Global options", value_hint = clap::ValueHint::FilePath)]
    config: Option<PathBuf>,

    /// Print JSON for list, status, cancel, diagnose, gc, workers, and health.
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
}

pub fn main() -> Result<()> {
    let args = Cli::parse();
    let Some(command) = args.command else {
        Cli::command().print_help()?;
        return Ok(());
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

fn run(client: &Client, command: CommandLine, json: bool) -> Result<()> {
    match command {
        CommandLine::Health => View::Health.print(client.get("/api/v1/health")?, json),
        CommandLine::Workers => View::Workers.print(client.get("/api/v1/workers")?, json),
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
            View::List(filters).print(client.get(&route)?, json)
        }
        CommandLine::Status { id, verbose } => View::Job {
            show_download_urls: verbose,
        }
        .print(client.status(id)?, json),
        CommandLine::Cancel { id } => View::Job {
            show_download_urls: true,
        }
        .print(client.cancel(id)?, json),
        CommandLine::Diagnose { id } => View::Diagnosis.print(client.diagnose(id)?, json),
        CommandLine::Gc { dry_run } => View::Gc.print(client.gc(dry_run)?, json),
        CommandLine::Attach { id, offset } => attach(client, id, offset),
        CommandLine::Download {
            id,
            output,
            artifact,
        } => download(client, id, &output, artifact.as_deref()),
        CommandLine::Submit(args) => submit(client, *args),
    }
}

fn attach(client: &Client, id: i64, mut offset: u64) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    loop {
        let (next, status) = client.logs(id, offset, &mut stdout)?;
        if next == offset {
            if is_terminal(&status) {
                break;
            }
            thread::sleep(Duration::from_millis(600));
        }
        offset = next;
    }
    Ok(())
}

fn download(client: &Client, id: i64, output: &Path, selected: Option<&str>) -> Result<()> {
    let status = client.status(id)?;
    ensure!(
        status["status"] == "success",
        "job did not complete successfully"
    );
    let files = status["artifacts"]
        .as_array()
        .context("missing artifact list")?;
    fs::create_dir_all(output)?;
    let mut count = 0;
    for file in files {
        if selected.is_none_or(|name| file["name"] == name) {
            println!("{}", client.download(id, file, output)?.display());
            count += 1;
        }
    }
    ensure!(count > 0, "artifact not found");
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

fn submit(client: &Client, args: SubmitArgs) -> Result<()> {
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
        if let Some(name) = resolve_job_name(
            explicit_name,
            inspected.pkgbase.as_deref(),
            &inspected.pkgnames,
            root,
            recipe_directory.as_deref(),
        ) {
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
        println!("{}", client.submit(&pkgbuild, spec)?);
        return Ok(());
    }

    // Non-arch-pkg job: no PKGBUILD or bwrap inspection required
    let root = if args.pkgbuild.is_dir() {
        args.pkgbuild.canonicalize()?
    } else {
        std::env::current_dir()?
    };
    if let Some(name) = explicit_name {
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
    println!("{}", client.submit_spec(spec)?);
    Ok(())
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
}
