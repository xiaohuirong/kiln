use super::*;
use clap::{Args, CommandFactory, Parser, Subcommand, value_parser};
use display::View;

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
  kilnc status 42
  kilnc --json list
  kilnc help submit"
)]
struct Cli {
    /// Read client configuration from FILE.
    #[arg(short, long, global = true, value_name = "FILE", help_heading = "Global options", value_hint = clap::ValueHint::FilePath)]
    config: Option<PathBuf>,

    /// Print JSON for list, status, cancel, workers, and health.
    #[arg(long, global = true, help_heading = "Global options")]
    json: bool,

    #[command(subcommand)]
    command: Option<CommandLine>,
}

#[derive(Subcommand)]
enum CommandLine {
    /// Submit a PKGBUILD and print the new job ID.
    #[command(after_help = "Examples:
  kilnc submit
  kilnc submit --pkgbuild ./packages/demo --arch aarch64 \\
    --dep ./libfoo-2-1-aarch64.pkg.tar.zst \\
    --dep https://mirror.example.org/libbar-1-1-any.pkg.tar.zst
  kilnc submit --pkgbuild ./PKGBUILD --arch aarch64 \\
    --source demorepo --revision COMMIT --directory packages/demo")]
    Submit(SubmitArgs),

    /// Show a job's status, assigned worker, and artifacts.
    #[command(after_help = "Example: kilnc status 42")]
    Status {
        /// Job ID returned by submit.
        #[arg(value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        id: i64,
    },

    /// List recent jobs, newest first.
    #[command(after_help = "Examples:
  kilnc list --before 42
  kilnc list --json")]
    List {
        /// Show jobs older than ID. Use the cursor printed below the previous page.
        #[arg(long, value_name = "ID", value_parser = value_parser!(i64).range(1..))]
        before: Option<i64>,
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

    /// Show worker architectures, availability, and build profiles.
    #[command(after_help = "Example: kilnc -c ./client.toml workers")]
    Workers,

    /// Check server availability and show the API version.
    #[command(after_help = "Example: kilnc health")]
    Health,
}

#[derive(Args)]
struct SubmitArgs {
    /// Path to a PKGBUILD or its directory.
    #[arg(long, value_name = "PATH", default_value = "PKGBUILD", value_hint = clap::ValueHint::AnyPath)]
    pkgbuild: PathBuf,

    /// Include an extra file relative to the PKGBUILD. Repeat for multiple files.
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

    /// Package path, HTTP(S) URL, or NAME=URL. Repeat for multiple packages.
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
    if config.get("key_file").is_some() {
        let key_file = config_path(&config, "key_file")?;
        if key_file.is_relative() {
            config["key_file"] = json!(path.parent().unwrap_or(Path::new(".")).join(key_file));
        }
    }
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
        CommandLine::List { before } => {
            let route = before.map_or_else(
                || "/api/v1/jobs".to_owned(),
                |id| format!("/api/v1/jobs?before={id}"),
            );
            View::List.print(client.get(&route)?, json)
        }
        CommandLine::Status { id } => View::Job.print(client.status(id)?, json),
        CommandLine::Cancel { id } => View::Job.print(client.cancel(id)?, json),
        CommandLine::Attach { id, offset } => attach(client, id, offset),
        CommandLine::Download {
            id,
            output,
            artifact,
        } => download(client, id, &output, artifact.as_deref()),
        CommandLine::Submit(args) => submit(client, args),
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

fn submit(client: &Client, args: SubmitArgs) -> Result<()> {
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
    let files = local_sources(&pkgbuild, &args.arch, &args.files, args.source.is_some())?;
    if !files.is_empty() {
        client.require_feature("recipe_files")?;
    }
    let mut spec = json!({"arch":args.arch});
    if let Some(profile) = args.profile {
        spec["profile"] = json!(profile);
    }
    if let Some(timeout) = args.timeout {
        spec["timeout_seconds"] = json!(timeout);
    }
    if let Some(source) = args.source {
        spec["recipe"] =
            json!({"source":source,"revision":args.revision,"directory":args.directory});
    }
    let mut dependencies = Vec::new();
    for value in args.dependencies {
        dependencies.push(match url_dependency(&value) {
            Some(dep) => dep,
            None => client.file_dependency(Path::new(&value))?,
        });
    }
    if !files.is_empty() {
        spec["files"] = json!(
            files
                .iter()
                .map(|name| client.upload_recipe_file(root, name))
                .collect::<Result<Vec<_>>>()?
        );
    }
    spec["dependencies"] = json!(dependencies);
    println!("{}", client.submit(&pkgbuild, spec)?);
    Ok(())
}

fn local_sources(
    pkgbuild: &Path,
    arch: &str,
    extra: &[String],
    recipe_snapshot: bool,
) -> Result<std::collections::BTreeSet<String>> {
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
    for &[kind, value] in records {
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
    Ok(names)
}
