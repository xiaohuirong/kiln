use super::server::{Service, Worker};
use super::*;
use rusqlite::OptionalExtension;
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};

fn status(worker: &Worker) -> Result<V> {
    let mut stream = UnixStream::connect(&worker.socket).context("connect Worker socket")?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    remote::frame(&mut stream, json!("status"))?;
    let status = remote::read(&mut stream)?;
    ensure!(
        status["protocol"] == 1 && status["arch"] == worker.arch,
        "Worker architecture or protocol mismatch"
    );
    Ok(status)
}

pub(super) fn run_once(service: &Service, worker: &Worker) -> Result<bool> {
    let status = status(worker).unwrap_or_else(|e| json!({"online":false,"error":e.to_string()}));
    service.sample(worker, status.clone());
    if status["online"] != true || status["busy"] == true || !status["blocked"].is_null() {
        return Ok(false);
    }
    let db = service.db()?;
    let profiles = json!(worker.profiles).to_string();
    let job: Option<(i64, String, String)> = db
        .query_row(
            "update builder_jobs set status='running',started=unixepoch(),worker=?1
         where id=(select min(id) from builder_jobs where status='queued' and arch=?2
         and profile in (select value from json_each(?3))) returning id,profile,spec",
            params![worker.id, worker.arch, profiles],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((job, profile, spec)) = job else {
        return Ok(false);
    };
    let mut busy = status.clone();
    busy["busy"] = json!(true);
    service.sample(worker, busy);
    let dir = service.job_dir(job);
    let result = (|| -> Result<V> {
        fs::create_dir_all(&dir)?;
        let log = fs::File::options()
            .append(true)
            .create_new(true)
            .open(dir.join("build.log"))?;
        writeln!(&log, "==> Worker {} ({})", worker.id, worker.arch)?;
        let spec: V = serde_json::from_str(&spec)?;
        let result = execute(service, worker, job, &profile, &spec, &log);
        if let Err(e) = &result {
            writeln!(&log, "==> {e:#}")?;
        }
        result
    })();
    let (state, error, artifacts) = match result {
        Ok(files) => ("success", None, files),
        Err(e) => ("failed", Some(format!("{e:#}")), json!([])),
    };
    db.execute(
        "update builder_jobs set status=case status when 'cancelling' then 'cancelled' else ?1 end,
          error=case status when 'cancelling' then null else ?2 end,
          artifacts=case status when 'cancelling' then '[]' else ?3 end,finished=unixepoch() where id=?4",
        params![state,error,artifacts.to_string(),job]
    )?;
    for path in [dir.join("work"), dir.join("deps"), dir.join("recipe.git")] {
        if path.exists() {
            let _ = fs::remove_dir_all(path);
        }
    }
    Ok(true)
}

fn execute(
    service: &Service,
    worker: &Worker,
    id: i64,
    profile: &str,
    spec: &V,
    log: &fs::File,
) -> Result<V> {
    ensure!(!service.cancelled(id)?, "build cancelled");
    let dir = service.job_dir(id);
    let work = dir.join("work");
    let deps = dir.join("deps");
    fs::create_dir(&work)?;
    fs::create_dir(&deps)?;
    let mut budget = INPUT_LIMIT;
    if let Some(origin) = spec.get("recipe") {
        writeln!(
            &*log,
            "==> Fetching recipe files from {} at {}",
            origin["source"], origin["revision"]
        )?;
        budget -= fetch_recipe(service, origin, &dir, &work)?;
    }
    let pkgbuild = service.blob(
        spec["pkgbuild"]
            .as_str()
            .context("missing PKGBUILD digest")?,
    );
    let pkgbuild_path = work.join("PKGBUILD");
    budget -= fs::copy(pkgbuild, &pkgbuild_path)?;
    for file in spec["files"].as_array().into_iter().flatten() {
        ensure!(!service.cancelled(id)?, "build cancelled");
        let name = file["path"].as_str().context("missing recipe file path")?;
        let hash = file["sha256"]
            .as_str()
            .context("missing recipe file digest")?;
        let blob = service.blob(hash);
        let size = blob.metadata()?.len();
        ensure!(
            size <= budget.min(service.limit),
            "recipe files exceed input limit"
        );
        let path = work.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        ensure!(fs::copy(blob, &path)? == size, "recipe blob changed");
        let mode = if file["executable"] == true {
            0o700
        } else {
            0o600
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        budget -= size;
    }
    if let Some(pins) = spec.get("git_sources") {
        recipes::pkgbuild::apply_pins(&pkgbuild_path, pins)?;
        for pin in pins.as_array().into_iter().flatten() {
            writeln!(&*log, "==> Git source {} at {}", pin["ref"], pin["commit"])?;
        }
    }
    for entry in spec["dependencies"].as_array().into_iter().flatten() {
        ensure!(!service.cancelled(id)?, "build cancelled");
        let name = entry["name"].as_str().context("missing dependency name")?;
        let dst = deps.join(name);
        let limit = service.limit.min(budget);
        if let Some(url) = entry["url"].as_str() {
            writeln!(&*log, "==> Downloading dependency {name}")?;
            fetch_dependency(service, id, url, &dst, limit)?;
        } else {
            let blob = service.blob(
                entry["sha256"]
                    .as_str()
                    .context("missing dependency hash")?,
            );
            ensure!(
                blob.metadata()?.len() <= limit,
                "dependency exceeds size limit"
            );
            fs::copy(blob, &dst)?;
        }
        let length = dst.metadata()?.len();
        ensure!(
            (1..=limit).contains(&length),
            "dependency exceeds size limit"
        );
        budget -= length;
        if let Some(expected) = entry["sha256"].as_str() {
            ensure!(
                build::checksum(&dst)? == expected,
                "dependency {name} checksum mismatch"
            );
        }
    }
    ensure!(!service.cancelled(id)?, "build cancelled");
    let output = dir.join("artifacts");
    fs::create_dir(&output)?;
    let timeout = spec["timeout_seconds"].as_u64().unwrap_or(3600);
    transfer(
        service, worker, id, profile, &work, &deps, &output, timeout, log,
    )?;
    let mut artifacts = Vec::new();
    for path in entries(&output)? {
        let name = filename(&path)?;
        ensure!(
            package_name(name) && path.symlink_metadata()?.is_file(),
            "invalid Worker output"
        );
        let info = Command::new("bsdtar")
            .arg("-xOf")
            .arg(&path)
            .arg(".PKGINFO")
            .output()?;
        ensure!(info.status.success(), "invalid Arch package {name}");
        let data = String::from_utf8(info.stdout)?;
        let field = |prefix| data.lines().find_map(|line| line.strip_prefix(prefix));
        let arch = field("arch = ").context("missing package architecture")?;
        ensure!(
            arch == "any" || arch == worker.arch,
            "artifact architecture mismatch"
        );
        let pkgname = field("pkgname = ")
            .filter(|n| valid(n))
            .context("invalid package name")?;
        let pkgver = field("pkgver = ").context("missing package version")?;
        if let Some(expected) = spec["expected_version"].as_str() {
            ensure!(
                recipes::pkgbuild::expected_version(expected)
                    == recipes::pkgbuild::expected_version(pkgver),
                "{pkgname}: expected package version {expected}, built {pkgver}"
            );
        }
        artifacts.push(
            json!({"name":name,"pkgname":pkgname,"pkgver":pkgver,"arch":arch,
                              "sha256":build::checksum(&path)?,"size":path.metadata()?.len()}),
        );
    }
    ensure!(!artifacts.is_empty(), "Worker returned no packages");
    Ok(json!(artifacts))
}

fn fetch_dependency(
    service: &Service,
    id: i64,
    url: &str,
    target: &Path,
    limit: u64,
) -> Result<()> {
    ensure!(limit > 0, "dependency size limit exhausted");
    let mut child = Command::new("curl")
        .args([
            "--disable",
            "--globoff",
            "--silent",
            "--show-error",
            "--fail",
            "--location",
            "--max-redirs",
            "5",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-time",
            "180",
            "--connect-timeout",
            "15",
            "--max-filesize",
            &limit.to_string(),
            "--output",
        ])
        .arg(target)
        .arg("--url")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "dependency download failed ({status})");
            return Ok(());
        }
        if service.cancelled(id)? {
            child.kill()?;
            child.wait()?;
            bail!("build cancelled");
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn fetch_recipe(service: &Service, origin: &V, job: &Path, work: &Path) -> Result<u64> {
    let repo = job.join("recipe.git");
    fs::create_dir(&repo)?;
    let git = |args: &[&str]| -> Result<Vec<u8>> {
        let result = Command::new("timeout")
            .args(["120", "git", "-c", "core.hooksPath=/dev/null"])
            .current_dir(&repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()?;
        ensure!(
            result.status.success(),
            "recipe git {} failed ({})",
            args[0],
            result.status
        );
        Ok(result.stdout)
    };
    let source = &service.sources[origin["source"].as_str().context("missing recipe source")?];
    let revision = origin["revision"]
        .as_str()
        .context("missing recipe revision")?;
    let dir = origin["directory"]
        .as_str()
        .context("missing recipe directory")?;
    git(&["init", "--bare", "-q"])?;
    git(&["fetch", "--no-tags", "--depth=1", "--", source, revision])?;
    let fetched = String::from_utf8(git(&["rev-parse", "FETCH_HEAD"])?)?;
    ensure!(
        fetched.trim().eq_ignore_ascii_case(revision),
        "recipe revision mismatch"
    );
    let tree = String::from_utf8(git(&["ls-tree", "-r", "-z", "FETCH_HEAD", "--", dir])?)?;
    let mut count = 0;
    let mut bytes = 0;
    for entry in tree.split_terminator('\0') {
        count += 1;
        ensure!(count <= 4096, "too many recipe files");
        let (fields, name) = entry.split_once('\t').context("invalid recipe tree")?;
        let rel = name
            .strip_prefix(dir)
            .and_then(|n| n.strip_prefix('/'))
            .context("invalid recipe path")?;
        if matches!(rel, "PKGBUILD" | "lilac.yaml" | "lilac.py" | ".SRCINFO") {
            continue;
        }
        ensure!(rel.split('/').all(valid), "unsupported recipe file path");
        let mut fields = fields.split_whitespace();
        let mode = fields.next().context("missing recipe file mode")?;
        ensure!(
            matches!(mode, "100644" | "100755") && fields.next() == Some("blob"),
            "recipe file must be regular"
        );
        let sha = fields.next().context("missing recipe blob id")?;
        let size = String::from_utf8(git(&["cat-file", "-s", sha])?)?
            .trim()
            .parse::<u64>()?;
        bytes += size;
        ensure!(bytes <= 256 * MIB, "recipe files exceed size limit");
        let path = work.join(rel);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, git(&["cat-file", "blob", sha])?)?;
        if mode == "100755" {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
    }
    ensure!(count > 0, "recipe directory not found");
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
fn transfer(
    service: &Service,
    worker: &Worker,
    id: i64,
    profile: &str,
    work: &Path,
    deps: &Path,
    output: &Path,
    timeout: u64,
    log: &fs::File,
) -> Result<()> {
    let mut stream = UnixStream::connect(&worker.socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(timeout + 60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    remote::frame(&mut stream, json!("build"))?;
    remote::frame(
        &mut stream,
        json!({"protocol":1,"arch":worker.arch,"profile":profile,"timeout":timeout,"cancel":true}),
    )?;
    remote::send(&mut stream, work, "work/", false)?;
    remote::send(&mut stream, deps, "deps/", true)?;
    remote::frame(&mut stream, V::Null)?;
    let mut control = stream.try_clone()?;
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if service.cancelled(id).unwrap_or(false) {
                    let _ = control.write_all(&[1]);
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
        });
        let result = (|| -> Result<()> {
            loop {
                let message = remote::read(&mut stream)?;
                if let Some(line) = message["log"].as_str() {
                    (&*log).write_all(line.as_bytes())?;
                } else if message["ready"] == true {
                    break;
                } else {
                    bail!(
                        "{}",
                        message["error"]
                            .as_str()
                            .unwrap_or("invalid Worker response")
                    );
                }
            }
            remote::receive(&mut stream, output, true)
        })();
        done.store(true, Ordering::Relaxed);
        result
    })
}
