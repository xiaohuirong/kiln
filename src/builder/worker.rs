use super::server::{Service, Worker, worker_matches};
use super::*;
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};

fn status(worker: &Worker) -> Result<V> {
    let mut stream = UnixStream::connect(&worker.socket).context("connect Worker socket")?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    remote::frame(&mut stream, json!("status"))?;
    let status = remote::read(&mut stream)?;
    ensure!(
        matches!(status["protocol"].as_u64(), Some(1 | 2)) && status["arch"] == worker.arch,
        "Worker architecture or protocol mismatch"
    );
    Ok(status)
}

pub(super) fn inspect_arch_package(
    path: &Path,
    expected_arch: &str,
    expected_version: Option<&str>,
    sha256: &str,
    size: u64,
    warn: impl Fn(&str),
) -> Result<V> {
    let name = filename(path)?;
    ensure!(
        allowed_artifact_name(name, "arch-pkg") && path.symlink_metadata()?.is_file(),
        "invalid Worker output"
    );
    let parsed = pkginfo::read(path).with_context(|| format!("invalid Arch package {name}"))?;
    let arch = parsed
        .fields
        .get("arch")
        .and_then(V::as_str)
        .context("missing package architecture")?;
    ensure!(
        arch == "any" || arch == expected_arch,
        "artifact architecture mismatch"
    );
    let pkgname = parsed
        .fields
        .get("pkgname")
        .and_then(V::as_str)
        .context("invalid package name")?;
    let pkgver = parsed
        .fields
        .get("pkgver")
        .and_then(V::as_str)
        .context("missing package version")?;
    if let Some(expected) = expected_version {
        ensure!(
            recipes::pkgbuild::expected_version(expected)
                == recipes::pkgbuild::expected_version(pkgver),
            "{pkgname}: expected package version {expected}, built {pkgver}"
        );
    }
    for message in &parsed.warnings {
        warn(&format!("==> WARNING: {name}: .PKGINFO {message}"));
    }
    Ok(json!({
        "name": name,
        "pkgname": pkgname,
        "pkgver": pkgver,
        "arch": arch,
        "kind": "arch-pkg",
        "media_type": artifact_media_type(name),
        "sha256": sha256,
        "size": size,
        "pkginfo": V::Object(parsed.fields),
    }))
}

pub(super) fn run_once(service: &Service, worker: &Worker) -> Result<bool> {
    let status = status(worker).unwrap_or_else(|e| json!({"online":false,"error":e.to_string()}));
    service.sample(worker, status.clone());
    if service.is_static_paused(&worker.id) {
        return Ok(false);
    }
    if status["online"] != true || status["busy"] == true || !status["blocked"].is_null() {
        return Ok(false);
    }
    let mut db = service.db()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let candidates: Vec<(i64, String, String, String, String, String)> = {
        let mut stmt = tx.prepare(
            "select id, kind, profile, labels, spec, namcap_mode from builder_jobs
             where status='queued' and arch=?1 order by id asc limit 200",
        )?;
        let rows = stmt.query_map([&worker.arch], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let chosen = candidates
        .into_iter()
        .find(|(_, kind, profile, labels_raw, _, _)| {
            let labels: Vec<String> = serde_json::from_str(labels_raw).unwrap_or_default();
            worker_matches(
                &worker.arch,
                profile,
                kind,
                &labels,
                &worker.arch,
                &worker.profiles,
                &worker.kinds,
                &worker.labels,
            )
        });
    let Some((job, kind, profile, _labels_raw, spec, namcap_mode_raw)) = chosen else {
        return Ok(false);
    };
    let namcap_mode =
        namcap::NamcapMode::parse(&namcap_mode_raw).unwrap_or(namcap::NamcapMode::Off);
    let changed = tx.execute(
        "update builder_jobs set status='running', started=unixepoch(), worker=?1
         where id=?2 and status='queued'",
        params![worker.id, job],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    tx.commit()?;
    let mut busy = status.clone();
    busy["busy"] = json!(true);
    service.sample(worker, busy);
    let dir = service.job_dir(job);
    let mut namcap_summary: Option<V> = None;
    let result = (|| -> Result<V> {
        fs::create_dir_all(&dir)?;
        let log = fs::File::options()
            .append(true)
            .create(true)
            .open(dir.join("build.log"))?;
        writeln!(&log, "==> Worker {} ({})", worker.id, worker.arch)?;
        let spec: V = serde_json::from_str(&spec)?;
        let result = execute(
            service,
            worker,
            job,
            &kind,
            &profile,
            &spec,
            namcap_mode,
            &mut namcap_summary,
            &log,
        );
        if let Err(e) = &result {
            writeln!(&log, "==> {e:#}")?;
        }
        result
    })();
    let (state, error, artifacts) = match result {
        Ok(files) => ("success", None, files),
        Err(e) => ("failed", Some(format!("{e:#}")), json!([])),
    };
    let namcap_json = namcap_summary.as_ref().map(V::to_string);
    db.execute(
        "update builder_jobs set status=case status when 'cancelling' then 'cancelled' else ?1 end,
          error=case status when 'cancelling' then null else ?2 end,
          artifacts=case status when 'cancelling' then '[]' else ?3 end,
          namcap=case status when 'cancelling' then null else ?4 end,
          finished=unixepoch(), lease_until=null where id=?5",
        params![state, error, artifacts.to_string(), namcap_json, job],
    )?;
    for path in [dir.join("work"), dir.join("deps"), dir.join("recipe.git")] {
        if path.exists() {
            let _ = fs::remove_dir_all(path);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn execute(
    service: &Service,
    worker: &Worker,
    id: i64,
    kind: &str,
    profile: &str,
    spec: &V,
    namcap_mode: namcap::NamcapMode,
    namcap_summary: &mut Option<V>,
    log: &fs::File,
) -> Result<V> {
    ensure!(!service.cancelled(id)?, "build cancelled");
    writeln!(&*log, "==> [kiln:stage=prepare]")?;
    let dir = service.job_dir(id);
    let work = dir.join("work");
    let deps = dir.join("deps");
    fs::create_dir_all(&work)?;
    fs::create_dir_all(&deps)?;
    let mut budget = INPUT_LIMIT;
    if let Some(origin) = spec.get("recipe") {
        writeln!(
            &*log,
            "==> Fetching recipe files from {} at {}",
            origin["source"], origin["revision"]
        )?;
        budget -= fetch_recipe(service, origin, &dir, &work)?;
    }
    if let Some(pkgbuild_hash) = spec["pkgbuild"].as_str() {
        let pkgbuild = service.blob(pkgbuild_hash);
        let pkgbuild_path = work.join("PKGBUILD");
        budget -= fs::copy(pkgbuild, &pkgbuild_path)?;
    } else if kind == "arch-pkg" {
        bail!("missing PKGBUILD digest");
    }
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
    if kind == "arch-pkg"
        && let Some(pins) = spec.get("git_sources")
    {
        recipes::pkgbuild::apply_pins(&work.join("PKGBUILD"), pins)?;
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
    fs::create_dir_all(&output)?;
    let timeout = spec["timeout_seconds"].as_u64().unwrap_or(3600);
    writeln!(&*log, "==> [kiln:stage=build]")?;
    let mut raw_namcap: Option<V> = None;
    let transfer_res = transfer(
        service,
        worker,
        id,
        kind,
        profile,
        spec,
        namcap_mode,
        &work,
        &deps,
        &output,
        timeout,
        &mut raw_namcap,
        log,
    );
    if let Some(raw) = raw_namcap {
        match namcap::validate_summary(&raw, namcap_mode) {
            Ok(valid) => *namcap_summary = Some(valid),
            Err(e) => {
                transfer_res?;
                bail!("invalid worker namcap summary: {e:#}");
            }
        }
    }
    transfer_res?;
    if kind == "arch-pkg" && namcap_mode != namcap::NamcapMode::Off {
        match namcap_summary.as_ref() {
            Some(summary) => {
                if namcap_mode == namcap::NamcapMode::Strict && !namcap::strict_passed(summary) {
                    bail!("namcap check failed: worker reported non-passing strict summary");
                }
            }
            None => {
                if namcap_mode == namcap::NamcapMode::Strict {
                    *namcap_summary = Some(namcap::skipped_summary(
                        namcap_mode,
                        "worker did not report a namcap summary",
                    ));
                    bail!("namcap check failed: worker did not report a namcap summary");
                }
                *namcap_summary = Some(namcap::skipped_summary(
                    namcap_mode,
                    "worker did not report a namcap summary",
                ));
            }
        }
        writeln!(&*log, "==> [kiln:stage=verify]")?;
    }
    let mut artifacts = Vec::new();
    for path in entries(&output)? {
        let name = filename(&path)?;
        ensure!(
            allowed_artifact_name(name, kind) && path.symlink_metadata()?.is_file(),
            "invalid Worker output"
        );
        let sha = build::checksum(&path)?;
        let size = path.metadata()?.len();
        if kind == "arch-pkg" {
            artifacts.push(inspect_arch_package(
                &path,
                &worker.arch,
                spec["expected_version"].as_str(),
                &sha,
                size,
                |message| {
                    let _ = writeln!(&*log, "{message}");
                },
            )?);
        } else {
            artifacts.push(json!({
                "name": name,
                "arch": worker.arch,
                "kind": kind,
                "media_type": artifact_media_type(name),
                "sha256": sha,
                "size": size,
            }));
        }
    }
    ensure!(
        !artifacts.is_empty(),
        if kind == "arch-pkg" {
            "Worker returned no packages"
        } else {
            "Worker returned no artifacts"
        }
    );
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
    if repo.exists() {
        let _ = fs::remove_dir_all(&repo);
    }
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
    kind: &str,
    profile: &str,
    spec: &V,
    namcap_mode: namcap::NamcapMode,
    work: &Path,
    deps: &Path,
    output: &Path,
    timeout: u64,
    namcap_out: &mut Option<V>,
    log: &fs::File,
) -> Result<()> {
    let mut stream = UnixStream::connect(&worker.socket).context("connect Worker socket")?;
    let namcap_budget = if kind == "arch-pkg" && namcap_mode != namcap::NamcapMode::Off {
        namcap::DEFAULT_TOTAL_TIMEOUT_SECS + 30
    } else {
        0
    };
    stream.set_read_timeout(Some(Duration::from_secs(timeout + 60 + namcap_budget)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    remote::frame(&mut stream, json!("build"))?;
    let mut header = if kind == "arch-pkg" {
        json!({"protocol":1,"arch":worker.arch,"profile":profile,"timeout":timeout,"cancel":true})
    } else {
        json!({"protocol":2,"arch":worker.arch,"kind":kind,"profile":profile,"timeout":timeout,"cancel":true})
    };
    if kind == "arch-pkg" && namcap_mode != namcap::NamcapMode::Off {
        header["namcap"] = json!(namcap_mode.as_str());
    }
    if kind != "arch-pkg" {
        for field in ["entrypoint", "args", "env"] {
            if let Some(val) = spec.get(field) {
                header[field] = val.clone();
            }
        }
    }
    remote::frame(&mut stream, header)?;
    remote::send_kind(&mut stream, work, "work/", None)?;
    if kind == "arch-pkg" {
        remote::send_kind(&mut stream, deps, "deps/", Some("arch-pkg"))?;
    } else {
        remote::send_kind(&mut stream, deps, "deps/", None)?;
    }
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
                let message = remote::read(&mut stream).map_err(|error| {
                    if error.is::<std::io::Error>() {
                        error.context("read Worker socket frame")
                    } else {
                        error
                    }
                })?;
                if let Some(line) = message["log"].as_str() {
                    (&*log).write_all(line.as_bytes())?;
                } else if let Some(summary) = message.get("namcap") {
                    *namcap_out = Some(summary.clone());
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
            if namcap_mode != namcap::NamcapMode::Off {
                writeln!(&*log, "==> [kiln:stage=transfer]")?;
            }
            remote::receive_kind(&mut stream, output, Some(kind)).map_err(|error| {
                if error.is::<std::io::Error>() {
                    error.context("read Worker socket frame")
                } else {
                    error
                }
            })
        })();
        done.store(true, Ordering::Relaxed);
        result
    })
}
