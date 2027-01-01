use super::*;

mod agent;
mod cli;
mod client;
mod display;
pub use cli::main as client_main;
mod pkginfo;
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

fn entrypoint_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.starts_with('/')
        && !path.chars().any(|c| c.is_control() || c == '\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && !matches!(part, "." | ".." | ".git"))
}

fn recipe_path(path: &str) -> bool {
    entrypoint_path(path) && !matches!(path.split('/').next(), Some("PKGBUILD" | "pkg" | "src"))
}

fn input_file_for_kind(root: &Path, name: &str, kind: &str) -> Result<(PathBuf, fs::Metadata)> {
    if kind == "arch-pkg" {
        ensure!(recipe_path(name), "invalid recipe input path {name:?}");
    } else {
        ensure!(entrypoint_path(name), "invalid input file path {name:?}");
    }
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
    unreachable!("input path has at least one component")
}

fn recipe_file(root: &Path, name: &str) -> Result<(PathBuf, fs::Metadata)> {
    input_file_for_kind(root, name, "arch-pkg")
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

fn configured_key_pair(config: &V, key_field: &str, file_field: &str) -> Result<String> {
    let key = match (config.get(key_field), config.get(file_field)) {
        (Some(_), Some(_)) => bail!("specify only one of {key_field} or {file_field}"),
        (Some(key), None) => key
            .as_str()
            .with_context(|| format!("{key_field} must be a string"))?
            .to_owned(),
        (None, Some(_)) => {
            let path = config_path(config, file_field)?;
            fs::read_to_string(path)
                .with_context(|| format!("reading key file {}", path.display()))?
                .trim_end_matches(['\r', '\n'])
                .to_owned()
        }
        (None, None) => bail!("specify {key_field} or {file_field}"),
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

fn configured_key(config: &V) -> Result<String> {
    configured_key_pair(config, "key", "key_file")
}

fn resolve_relative_key_file(config: &mut V, config_file: &Path, field: &str) -> Result<()> {
    if config.get(field).is_some() {
        let key_file = config_path(config, field)?;
        if key_file.is_relative() {
            config[field] = json!(
                config_file
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join(key_file)
            );
        }
    }
    Ok(())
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

fn parse_labels(value: &V) -> Result<Vec<String>> {
    let list = value
        .as_array()
        .filter(|arr| arr.len() <= 32)
        .context("labels must be an array of at most 32 strings")?;
    let mut set = std::collections::BTreeSet::new();
    for item in list {
        let label = item
            .as_str()
            .filter(|s| valid(s) && s.len() <= 64)
            .context("invalid label")?;
        set.insert(label.to_owned());
    }
    Ok(set.into_iter().collect())
}

fn parse_job_name(value: &str) -> Result<String> {
    let trimmed = value.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control),
        "invalid job name"
    );
    Ok(trimmed.to_owned())
}

fn valid_tag(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:=".contains(&b))
}

fn normalize_tags<'a>(items: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut tags = Vec::new();
    for (index, raw) in items.into_iter().enumerate() {
        ensure!(index < 32, "tags must contain at most 32 entries");
        let tag = raw.trim();
        ensure!(valid_tag(tag), "invalid tag {raw:?}");
        if seen.insert(tag.to_owned()) {
            tags.push(tag.to_owned());
        }
    }
    Ok(tags)
}

fn parse_tags(value: &V) -> Result<Vec<String>> {
    let list = value
        .as_array()
        .filter(|arr| arr.len() <= 32)
        .context("tags must be an array of at most 32 strings")?;
    let mut raw = Vec::with_capacity(list.len());
    for item in list {
        raw.push(item.as_str().context("invalid tag")?);
    }
    normalize_tags(raw)
}

fn valid_job_status(value: &str) -> bool {
    matches!(
        value,
        "queued" | "running" | "cancelling" | "success" | "failed" | "cancelled" | "interrupted"
    )
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            ensure!(i + 2 < bytes.len(), "invalid percent-encoding");
            let hex_str =
                std::str::from_utf8(&bytes[i + 1..i + 3]).context("invalid percent-encoding")?;
            let byte = u8::from_str_radix(hex_str, 16).context("invalid percent-encoding")?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("invalid UTF-8 in query parameter")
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
        println!(
            "kilnd [-c FILE] [serve | worker | worker-status | agent | doctor | gc] | keygen FILE"
        );
        println!("Default server config: /etc/kiln-builder/server.toml");
        println!("Default worker/agent config: /etc/kiln-builder/worker.toml");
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
        [] | ["serve", ..] if args.len() <= 2 => {
            let path = selected(args.get(1).copied(), "/etc/kiln-builder/server.toml")?;
            let mut cfg = read_config(&path)?;
            resolve_relative_key_file(&mut cfg, &path, "key_file")?;
            resolve_relative_key_file(&mut cfg, &path, "worker_key_file")?;
            server::serve(cfg)
        }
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
        ["agent", ..] if args.len() <= 2 => {
            let path = selected(args.get(1).copied(), "/etc/kiln-builder/worker.toml")?;
            let mut cfg = read_config(&path)?;
            resolve_relative_key_file(&mut cfg, &path, "key_file")?;
            agent::run(cfg)
        }
        ["doctor", rest @ ..] => {
            let mut is_worker = false;
            let mut as_json = false;
            let mut positional = None;
            for arg in rest {
                match *arg {
                    "--worker" => is_worker = true,
                    "--json" => as_json = true,
                    other if !other.starts_with('-') => {
                        ensure!(positional.is_none(), "unexpected argument {other}");
                        positional = Some(other);
                    }
                    other => bail!("unknown doctor flag {other}"),
                }
            }
            let default = if is_worker {
                "/etc/kiln-builder/worker.toml"
            } else {
                "/etc/kiln-builder/server.toml"
            };
            let cfg = read_config(&selected(positional, default)?)?;
            let report = config::doctor_builder(&cfg, is_worker);
            config::print_doctor(&report, as_json)?;
            ensure!(report["ok"] == true, "doctor found issues");
            Ok(())
        }
        ["gc", rest @ ..] => {
            let mut dry_run = false;
            let mut keep_jobs: Option<usize> = None;
            let mut blobs_days: Option<u64> = None;
            let mut positional = None;
            let mut iter = rest.iter().copied();
            while let Some(arg) = iter.next() {
                match arg {
                    "--dry-run" => dry_run = true,
                    "--keep-jobs" => {
                        let val = iter.next().context("expected a number after --keep-jobs")?;
                        keep_jobs = Some(val.parse().context("invalid --keep-jobs")?);
                    }
                    "--blobs-days" => {
                        let val = iter
                            .next()
                            .context("expected a number after --blobs-days")?;
                        blobs_days = Some(val.parse().context("invalid --blobs-days")?);
                    }
                    other if !other.starts_with('-') => {
                        ensure!(positional.is_none(), "unexpected argument {other}");
                        positional = Some(other);
                    }
                    other => bail!("unknown gc flag {other}"),
                }
            }
            let cfg = read_config(&selected(positional, "/etc/kiln-builder/server.toml")?)?;
            config::validate_builder_server_config(&cfg)?;
            let storage = config_path(&cfg, "storage")?;
            let db_path = cfg["database"]
                .as_str()
                .map_or_else(|| storage.join("builder.db"), PathBuf::from);
            let keep = keep_jobs.unwrap_or_else(|| {
                cfg["retention"]["jobs_per_package"].as_u64().unwrap_or(100) as usize
            });
            let days =
                blobs_days.unwrap_or_else(|| cfg["retention"]["blobs_days"].as_u64().unwrap_or(14));
            let report = gc::gc_builder_storage(storage, &db_path, keep, days, dry_run)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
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
        _ => bail!(
            "kilnd [-c FILE] [serve | worker | worker-status | agent | doctor | gc] | keygen FILE"
        ),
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
    if let Some(labels) = config.get("labels") {
        parse_labels(labels)?;
    }
    if let Some(kind) = config.get("kind") {
        ensure!(kind.as_str().is_some_and(valid), "invalid builder kind");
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
            (worker["paused"] != true && state["online"] == true && state["blocked"].is_null())
                .then_some(state)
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
        if let Ok(name) = parse_job_name(package) {
            spec["name"] = json!(name);
        }
        if let Some(labels) = config.get("labels") {
            spec["labels"] = labels.clone();
        }
        if let Some(kind) = config["kind"].as_str() {
            spec["kind"] = json!(kind);
        }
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
