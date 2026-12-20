use super::*;

mod cli;
mod client;
mod display;
pub use cli::main as client_main;
mod server;
mod worker;

use client::Client;

const MIB: u64 = 1024 * 1024;
const INPUT_LIMIT: u64 = 16 * 1024 * MIB;

fn take_config(args: &mut Vec<String>) -> Result<Option<PathBuf>> {
    let is_flag = |arg: &String| arg == "-c" || arg == "--config";
    let Some(index) = args.iter().position(is_flag) else {
        return Ok(None);
    };
    let path = args
        .get(index + 1)
        .filter(|path| !path.is_empty() && !path.starts_with('-'))
        .context("expected a file after -c")?;
    let path = PathBuf::from(path);
    args.drain(index..=index + 1);
    ensure!(!args.iter().any(is_flag), "-c may only be specified once");
    Ok(Some(path))
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn package_name(name: &str) -> bool {
    name.len() <= 255 && valid(name) && build::package(name)
}

fn recipe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.chars().any(|c| c.is_control() || c == '\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && !matches!(part, "." | ".." | ".git"))
        && !matches!(path.split('/').next(), Some("PKGBUILD" | "pkg" | "src"))
}

fn recipe_file(root: &Path, name: &str) -> Result<(PathBuf, fs::Metadata)> {
    ensure!(recipe_path(name), "invalid recipe input path {name:?}");
    let mut path = root.to_owned();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = path
            .symlink_metadata()
            .with_context(|| format!("reading recipe input {name:?}"))?;
        if parts.peek().is_none() {
            ensure!(
                meta.is_file(),
                "recipe input must be a regular file: {name:?}"
            );
            return Ok((path, meta));
        }
        ensure!(
            meta.is_dir(),
            "recipe input parent must be a directory: {name:?}"
        );
    }
    unreachable!("recipe path has at least one component")
}

fn staged_recipe_files(root: &Path) -> Result<Vec<String>> {
    let mut dirs = vec![root.to_owned()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for path in entries(&dir)? {
            let name = filename(&path)?;
            if matches!(name, ".git" | "src" | "pkg" | "__pycache__") {
                continue;
            }
            let relative = path
                .strip_prefix(root)?
                .to_str()
                .context("invalid recipe filename")?;
            if matches!(
                relative,
                "PKGBUILD" | ".SRCINFO" | "lilac.py" | "lilac.yaml"
            ) {
                continue;
            }
            let kind = path.symlink_metadata()?.file_type();
            if kind.is_dir() {
                dirs.push(path);
            } else {
                ensure!(
                    kind.is_file() && recipe_path(relative),
                    "invalid recipe input {relative:?}"
                );
                files.push(relative.to_owned());
            }
        }
    }
    files.sort();
    Ok(files)
}

fn http_url(url: &str) -> bool {
    url.len() <= 8192
        && !url
            .bytes()
            .any(|c| c.is_ascii_whitespace() || c.is_ascii_control() || c == b'\\')
        && url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .and_then(|rest| rest.split(['/', '?', '#']).next())
            .is_some_and(|authority| !authority.is_empty() && !authority.contains('@'))
}

fn configured_key(config: &V) -> Result<String> {
    let key = match (config.get("key"), config.get("key_file")) {
        (Some(_), Some(_)) => bail!("specify only one of key or key_file"),
        (Some(key), None) => key.as_str().context("key must be a string")?.to_owned(),
        (None, Some(_)) => {
            let path = config_path(config, "key_file")?;
            fs::read_to_string(path)
                .with_context(|| format!("reading key file {}", path.display()))?
                .trim_end_matches(['\r', '\n'])
                .to_owned()
        }
        (None, None) => bail!("specify key or key_file"),
    };
    ensure!(
        key.len() >= 32
            && key.len() <= 256
            && key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._~-".contains(&c)),
        "invalid builder key (expected 32–256 URL-safe ASCII characters)"
    );
    Ok(key)
}

fn config_path<'a>(value: &'a V, field: &str) -> Result<&'a Path> {
    let path = Path::new(
        value[field]
            .as_str()
            .with_context(|| format!("missing {field}"))?,
    );
    ensure!(!path.as_os_str().is_empty(), "missing {field}");
    Ok(path)
}

struct Temporary(PathBuf);
impl Temporary {
    fn new(dir: &Path) -> Result<(Self, fs::File)> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        for attempt in 0..100 {
            let file = dir.join(format!(".kiln-{}-{stamp}-{attempt}", std::process::id()));
            use std::os::unix::fs::OpenOptionsExt;
            match fs::File::options()
                .write(true)
                .read(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)
            {
                Ok(handle) => return Ok((Self(file), handle)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        bail!("cannot create temporary file")
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn is_terminal(state: &str) -> bool {
    matches!(state, "success" | "failed" | "cancelled" | "interrupted")
}

pub fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).collect::<Vec<_>>();
    let config = take_config(&mut args)?;
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    if matches!(args.as_slice(), ["--help" | "-h"] | [_, "--help" | "-h"]) {
        println!("kilnd [-c FILE] [serve | worker | worker-status] | keygen FILE");
        println!("Default server config: /etc/kiln-builder/server.toml");
        return Ok(());
    }
    let selected = |positional: Option<&str>, default: &str| -> Result<PathBuf> {
        ensure!(
            config.is_none() || positional.is_none(),
            "specify one config file"
        );
        Ok(config
            .clone()
            .unwrap_or_else(|| PathBuf::from(positional.unwrap_or(default))))
    };
    match args.as_slice() {
        ["native-build"] if config.is_none() => native::build(false),
        ["native-build-aarch64"] if config.is_none() => native::build(true),
        [] | ["serve", ..] if args.len() <= 2 => server::serve(read_config(&selected(
            args.get(1).copied(),
            "/etc/kiln-builder/server.toml",
        )?)?),
        ["worker", ..] if args.len() <= 2 => remote::worker(read_config(&selected(
            args.get(1).copied(),
            "/etc/kiln-builder/worker.toml",
        )?)?),
        ["worker-status", ..] if args.len() <= 2 => {
            let config = read_config(&selected(
                args.get(1).copied(),
                "/etc/kiln-builder/worker.toml",
            )?)?;
            println!("{}", remote::status(&config)?);
            Ok(())
        }
        ["keygen", path] if config.is_none() => {
            use std::os::unix::fs::OpenOptionsExt;
            let mut bytes = [0; 32];
            fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
            let mut file = fs::File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            writeln!(
                file,
                "{}",
                bytes.iter().map(|v| format!("{v:02x}")).collect::<String>()
            )?;
            Ok(())
        }
        _ => bail!("kilnd [-c FILE] [serve | worker | worker-status] | keygen FILE"),
    }
}

pub fn validate_client(config: &V) -> Result<()> {
    Client::from_config(config)?;
    if let Some(source) = config.get("recipe_source") {
        ensure!(
            source.as_str().is_some_and(valid),
            "invalid builder recipe_source"
        );
    }
    if let Some(path) = config.get("recipe_path") {
        ensure!(
            path.as_str().is_some_and(|p| p.split('/').all(valid)),
            "invalid builder recipe_path"
        );
    }
    Ok(())
}

impl App {
    pub fn builder_status(&self) -> Result<V> {
        let client = Client::from_config(&self.config["builder_service"])?;
        let response = client.get("/api/v1/workers")?;
        let workers = response["workers"]
            .as_array()
            .context("invalid builder workers response")?;
        let matching = workers
            .iter()
            .filter(|worker| worker["arch"] == self.arch)
            .collect::<Vec<_>>();
        let sample = matching.iter().find_map(|worker| {
            let state = &worker["status"];
            (state["online"] == true && state["blocked"].is_null()).then_some(state)
        });
        let mut result = sample.cloned().unwrap_or_else(
            || json!({"online":false,"error":"no available Worker for this architecture"}),
        );
        result["executor"] = json!("builder-service");
        result["workers"] = json!(matching);
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn service_build(
        &self,
        id: i64,
        package: &str,
        work: &Path,
        deps: &Path,
        profile: &str,
        timeout: u64,
        log: &fs::File,
        input: &V,
    ) -> Result<()> {
        let config = &self.config["builder_service"];
        let client = Client::from_config(config)?;
        let files = staged_recipe_files(work)?;
        if !files.is_empty() {
            client.require_feature("recipe_files")?;
        }
        if input.get("git_sources").is_some() {
            client.require_feature("git_sources")?;
        }
        let mut dependencies = Vec::new();
        for dep in entries(deps)? {
            ensure!(!self.job(id).join("cancel").exists(), "cancelled");
            dependencies.push(client.file_dependency(&dep)?);
        }
        let mut spec = json!({"arch":self.arch,"profile":profile,"timeout_seconds":timeout,"dependencies":dependencies});
        if let Some(pins) = input.get("git_sources") {
            spec["git_sources"] = pins.clone();
            spec["expected_version"] = input["version"].clone();
        }
        if !files.is_empty() {
            let mut uploaded = Vec::new();
            for path in files {
                ensure!(!self.job(id).join("cancel").exists(), "cancelled");
                uploaded.push(client.upload_recipe_file(work, &path)?);
            }
            spec["files"] = json!(uploaded);
        }
        if let Some(source) = config["recipe_source"].as_str() {
            let job = self.jobs(id)?;
            let revision = job["revision"]
                .as_str()
                .context("builder recipe_source requires a Git snapshot")?;
            let folder = config["recipe_path"]
                .as_str()
                .or(self.config["git_path"].as_str())
                .unwrap_or("packages");
            spec["recipe"] = json!({"source":source,"revision":revision,"directory":format!("{folder}/{package}")});
        }
        ensure!(!self.job(id).join("cancel").exists(), "cancelled");
        let external = client.submit(&work.join("PKGBUILD"), spec)?;
        let saved = self.db().and_then(|db| {
            Ok(db.execute(
                "insert into external_builds(job,package,external) values(?,?,?)",
                params![id, package, external],
            )?)
        });
        if let Err(e) = saved {
            let _ = client.cancel(external);
            return Err(e);
        }
        writeln!(&*log, "==> Builder service job #{external}")?;
        let mut offset = 0;
        let mut cancelled = false;
        loop {
            if !cancelled && self.job(id).join("cancel").exists() {
                let status = client.status(external)?;
                if status["status"]
                    .as_str()
                    .is_some_and(|status| !is_terminal(status))
                {
                    client.cancel(external)?;
                }
                cancelled = true;
            }
            let (next, status) = client.logs(external, offset, &mut &*log)?;
            if next == offset {
                if is_terminal(&status) {
                    let job = client.status(external)?;
                    ensure!(
                        !cancelled && status == "success",
                        "remote build {external} {status}: {}",
                        job["error"].as_str().unwrap_or("")
                    );
                    for artifact in job["artifacts"]
                        .as_array()
                        .context("invalid builder artifact manifest")?
                    {
                        client.download(external, artifact, work)?;
                    }
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(600));
            }
            offset = next;
        }
    }
}
