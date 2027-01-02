use super::*;
use std::collections::BTreeSet;
use std::os::fd::OwnedFd;
use std::os::unix::{
    fs::{DirBuilderExt, PermissionsExt},
    net::UnixStream,
};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        remote::cleanup_temp_dir(&self.0, "agent");
    }
}

struct AgentInfo {
    id: String,
    arch: String,
    profiles: Vec<String>,
    kinds: Vec<String>,
    labels: Vec<String>,
    weight: u64,
}

struct AgentState {
    active_job: Mutex<Option<i64>>,
    cancel_requested: AtomicBool,
    paused: AtomicBool,
    needs_reregister: AtomicBool,
}

fn default_worker_id() -> String {
    let raw = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-' | '@') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches(['.', '-']);
    if trimmed.is_empty() {
        "worker".to_owned()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn check_light_load(cfg: &V, stats: &V) -> Result<()> {
    if cfg["light"] == true {
        ensure!(
            stats["temp"].as_f64().is_some_and(|v| v < 68.),
            "temperature high or unknown"
        );
        ensure!(
            stats["load"].as_f64().is_some_and(|v| v < 1.5),
            "load high or unknown"
        );
        ensure!(
            stats["available"].as_u64().is_some_and(|v| v > 768),
            "low memory"
        );
    }
    Ok(())
}

fn build_status(cfg: &V, busy: bool) -> V {
    let mut sample = remote::worker_sample(cfg);
    sample["busy"] = json!(busy);
    sample["daemon_pid"] = json!(std::process::id());
    if let Err(e) = check_light_load(cfg, &sample) {
        sample["blocked"] = json!(e.to_string());
    } else if cfg["executor"] == "qemu-user"
        && let Err(e) = native::qemu_user_ready_for(&remote::worker_arch(cfg))
    {
        sample["blocked"] = json!(e.to_string());
    }
    sample
}

fn register(client: &Client, info: &AgentInfo, cfg: &V, busy: bool) -> Result<u64> {
    let payload = json!({
        "id": info.id,
        "arch": info.arch,
        "profiles": info.profiles,
        "kinds": info.kinds,
        "labels": info.labels,
        "weight": info.weight,
        "status": build_status(cfg, busy),
    });
    let (status, resp) = client.post_status("/api/v1/worker/register", &payload)?;
    ensure!(
        (200..300).contains(&status),
        "worker register failed (HTTP {status}): {}",
        resp["error"]["message"]
            .as_str()
            .unwrap_or("request failed")
    );
    Ok(resp["lease_seconds"].as_u64().unwrap_or(90))
}

pub fn run(cfg: V) -> Result<()> {
    config::validate_worker_config(&cfg)?;
    let server = cfg["server"]
        .as_str()
        .context("missing server URL in worker config for agent mode")?;
    let key = configured_key(&cfg)?;
    let client = Client::from_url_and_key(server, key)?;

    let arch = remote::worker_arch(&cfg);
    ensure!(valid(&arch), "invalid worker arch {arch}");
    if cfg["executor"] == "qemu-user" {
        native::qemu_user_ready_for(&arch)?;
    }

    let id = match cfg.get("id") {
        Some(v) => v
            .as_str()
            .filter(|s| valid(s) && s.len() <= 128)
            .context("invalid worker id")?
            .to_owned(),
        None => default_worker_id(),
    };
    let mut profiles = BTreeSet::from([format!("extra-{arch}")]);
    if let Some(extra) = cfg.get("profiles") {
        for item in extra.as_array().context("profiles must be a list")? {
            let p = item
                .as_str()
                .filter(|s| valid(s))
                .context("invalid profile")?;
            profiles.insert(p.to_owned());
        }
    }
    let kinds = remote::worker_kinds(&cfg);
    let labels = match cfg.get("labels") {
        Some(val) => parse_labels(val)?,
        None => Vec::new(),
    };
    let weight = cfg["weight"].as_u64().unwrap_or(100).clamp(1, 10000);
    let poll_seconds = cfg["poll_seconds"].as_u64().unwrap_or(3).clamp(1, 60);

    let info = Arc::new(AgentInfo {
        id: id.clone(),
        arch: arch.clone(),
        profiles: profiles.into_iter().collect(),
        kinds: kinds.clone(),
        labels: labels.clone(),
        weight,
    });
    let state = Arc::new(AgentState {
        active_job: Mutex::new(None),
        cancel_requested: AtomicBool::new(false),
        paused: AtomicBool::new(false),
        needs_reregister: AtomicBool::new(false),
    });

    let lease_seconds = register(&client, &info, &cfg, false)?;
    let heartbeat_seconds = cfg["heartbeat_seconds"]
        .as_u64()
        .unwrap_or_else(|| (lease_seconds / 3).clamp(5, 30))
        .clamp(5, 300);

    eprintln!(
        "kilnd agent '{}' online (arch={}, kinds={:?}, labels={:?}, lease={}s, heartbeat={}s)",
        info.id, info.arch, info.kinds, info.labels, lease_seconds, heartbeat_seconds
    );

    // Background heartbeat thread
    {
        let hb_client = client.clone();
        let hb_info = info.clone();
        let hb_cfg = cfg.clone();
        let hb_state = state.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(heartbeat_seconds));
                let active = hb_state.active_job.lock().ok().and_then(|g| *g);
                let active_jobs: Vec<i64> = active.into_iter().collect();
                let payload = json!({
                    "id": hb_info.id,
                    "status": build_status(&hb_cfg, active.is_some()),
                    "active_jobs": active_jobs,
                });
                match hb_client.post_status("/api/v1/worker/heartbeat", &payload) {
                    Ok((200..=299, resp)) => {
                        hb_state
                            .paused
                            .store(resp["paused"] == true, Ordering::Relaxed);
                        if let Some(current) = active
                            && resp["cancel_jobs"]
                                .as_array()
                                .is_some_and(|arr| arr.iter().any(|v| v.as_i64() == Some(current)))
                        {
                            hb_state.cancel_requested.store(true, Ordering::SeqCst);
                        }
                    }
                    Ok((404, _)) => {
                        eprintln!("kilnd agent: server forgot worker registration; re-registering");
                        if let Err(e) = register(&hb_client, &hb_info, &hb_cfg, active.is_some()) {
                            eprintln!("kilnd agent: re-register failed: {e:#}");
                            hb_state.needs_reregister.store(true, Ordering::SeqCst);
                        }
                    }
                    Ok((code, resp)) => {
                        eprintln!(
                            "kilnd agent heartbeat HTTP {code}: {}",
                            resp["error"]["message"].as_str().unwrap_or("")
                        );
                    }
                    Err(e) => {
                        eprintln!("kilnd agent heartbeat error: {e:#}");
                    }
                }
            }
        });
    }

    // Main poll & execute loop
    loop {
        if state.needs_reregister.swap(false, Ordering::SeqCst)
            && let Err(e) = register(&client, &info, &cfg, false)
        {
            eprintln!("kilnd agent re-register failed: {e:#}");
            state.needs_reregister.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_secs(poll_seconds));
            continue;
        }
        if state.paused.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_secs(poll_seconds));
            continue;
        }
        let sample = build_status(&cfg, false);
        if sample["blocked"].is_string() {
            thread::sleep(Duration::from_secs(poll_seconds));
            continue;
        }
        let claimed = match client.post_status("/api/v1/worker/claim", &json!({"id": info.id})) {
            Ok((200..=299, resp)) => resp.get("job").filter(|j| j.is_object()).cloned(),
            Ok((404, _)) => {
                state.needs_reregister.store(true, Ordering::SeqCst);
                None
            }
            Ok((code, resp)) => {
                eprintln!(
                    "kilnd agent claim HTTP {code}: {}",
                    resp["error"]["message"].as_str().unwrap_or("")
                );
                None
            }
            Err(e) => {
                eprintln!("kilnd agent claim error: {e:#}");
                None
            }
        };
        let Some(job) = claimed else {
            thread::sleep(Duration::from_secs(poll_seconds));
            continue;
        };
        let Some(job_id) = job["id"].as_i64() else {
            thread::sleep(Duration::from_secs(poll_seconds));
            continue;
        };
        if let Ok(mut guard) = state.active_job.lock() {
            *guard = Some(job_id);
        }
        state.cancel_requested.store(false, Ordering::SeqCst);

        eprintln!(
            "kilnd agent '{}' claimed job #{job_id} (kind={})",
            info.id,
            job["kind"].as_str().unwrap_or("arch-pkg")
        );
        let outcome = execute_remote_job(&client, &cfg, &info, &job, &state);
        if let Err(e) = outcome {
            eprintln!("kilnd agent job #{job_id} completion error: {e:#}");
        }

        if let Ok(mut guard) = state.active_job.lock() {
            *guard = None;
        }
        state.cancel_requested.store(false, Ordering::SeqCst);
    }
}

fn send_log(client: &Client, job_id: i64, worker_id: &str, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    const CHUNK: usize = 512 * 1024;
    for chunk in bytes.chunks(CHUNK) {
        if let Err(e) = client.append_log(job_id, worker_id, chunk) {
            eprintln!("kilnd agent log append #{job_id}: {e:#}");
            break;
        }
    }
}

fn fetch_dep_url(url: &str, target: &Path, cancel: &AtomicBool) -> Result<()> {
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
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("build cancelled");
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn execute_remote_job(
    client: &Client,
    cfg: &V,
    info: &AgentInfo,
    job: &V,
    state: &AgentState,
) -> Result<()> {
    let job_id = job["id"].as_i64().context("missing job id")?;
    let kind = job["kind"].as_str().unwrap_or("arch-pkg");
    let default_profile = format!("extra-{}", info.arch);
    let profile = job["profile"].as_str().unwrap_or(&default_profile);
    let spec = &job["spec"];
    let timeout = job["timeout_seconds"]
        .as_u64()
        .unwrap_or(3600)
        .min(cfg["timeout"].as_u64().unwrap_or(3600))
        .max(1);
    let namcap_mode = job["namcap_mode"]
        .as_str()
        .or_else(|| spec["namcap"].as_str())
        .map(namcap::NamcapMode::parse)
        .transpose()?
        .unwrap_or(namcap::NamcapMode::Off);
    let mut namcap_summary: Option<V> = None;

    let run_result = (|| -> Result<Vec<V>> {
        let root = std::env::temp_dir().join(format!(
            "kiln-agent-{}-{job_id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let _guard = TempDir(root.clone());
        let work = root.join("work");
        let deps = root.join("deps");
        let out_dir = root.join("out");
        fs::create_dir(&work)?;
        fs::create_dir(&deps)?;
        fs::create_dir(&out_dir)?;

        send_log(client, job_id, &info.id, b"==> [kiln:stage=prepare]\n");
        ensure!(
            !state.cancel_requested.load(Ordering::SeqCst),
            "build cancelled"
        );

        if let Some(sha) = spec["pkgbuild"].as_str() {
            client.download_blob(sha, &work.join("PKGBUILD"))?;
        } else if kind == "arch-pkg" {
            bail!("missing PKGBUILD digest");
        }

        for file in spec["files"].as_array().into_iter().flatten() {
            ensure!(
                !state.cancel_requested.load(Ordering::SeqCst),
                "build cancelled"
            );
            let rel = file["path"].as_str().context("missing file path")?;
            ensure!(
                if kind == "arch-pkg" {
                    recipe_path(rel)
                } else {
                    entrypoint_path(rel)
                },
                "invalid file path {rel}"
            );
            let sha = file["sha256"].as_str().context("missing file sha256")?;
            let dst = work.join(rel);
            client.download_blob(sha, &dst)?;
            let mode = if file["executable"] == true {
                0o700
            } else {
                0o600
            };
            fs::set_permissions(&dst, fs::Permissions::from_mode(mode))?;
        }

        if kind == "arch-pkg"
            && let Some(pins) = spec.get("git_sources")
        {
            recipes::pkgbuild::apply_pins(&work.join("PKGBUILD"), pins)?;
            for pin in pins.as_array().into_iter().flatten() {
                let msg = format!("==> Git source {} at {}\n", pin["ref"], pin["commit"]);
                send_log(client, job_id, &info.id, msg.as_bytes());
            }
        }

        for entry in spec["dependencies"].as_array().into_iter().flatten() {
            ensure!(
                !state.cancel_requested.load(Ordering::SeqCst),
                "build cancelled"
            );
            let name = entry["name"].as_str().context("missing dependency name")?;
            if kind == "arch-pkg" {
                ensure!(package_name(name), "invalid dependency filename {name}");
            } else {
                ensure!(
                    name.len() <= 255 && valid(name),
                    "invalid dependency filename {name}"
                );
            }
            let dst = deps.join(name);
            if let Some(url) = entry["url"].as_str() {
                ensure!(http_url(url), "invalid dependency URL");
                send_log(
                    client,
                    job_id,
                    &info.id,
                    format!("==> Downloading dependency {name}\n").as_bytes(),
                );
                fetch_dep_url(url, &dst, &state.cancel_requested)?;
                if let Some(expected) = entry["sha256"].as_str() {
                    ensure!(
                        build::checksum(&dst)? == expected,
                        "dependency {name} checksum mismatch"
                    );
                }
            } else {
                let sha = entry["sha256"]
                    .as_str()
                    .context("missing dependency sha256")?;
                client.download_blob(sha, &dst)?;
            }
        }

        ensure!(
            !state.cancel_requested.load(Ordering::SeqCst),
            "build cancelled"
        );
        send_log(client, job_id, &info.id, b"==> [kiln:stage=build]\n");

        let app = App {
            root: work.clone(),
            source_state: root.clone(),
            state: root.clone(),
            config_path: PathBuf::new(),
            arch: info.arch.clone(),
            config: cfg.clone(),
            token: String::new(),
            agent: String::new(),
            reader: String::new(),
            name: info.id.clone(),
            publish_lock: Default::default(),
            source_locks: Default::default(),
        };
        let native = remote::uses_devtools(&app.config);
        let mut cmd = if !native && app.config["light"] == true {
            let mut c = Command::new("/usr/bin/prlimit");
            c.args(["--cpu=15", "--", "/usr/bin/timeout"]);
            c
        } else {
            Command::new("/usr/bin/timeout")
        };
        cmd.args(["-k", "15", &timeout.to_string()]);

        let artifact_dir: &Path = if kind == "arch-pkg" {
            ensure!(
                profile == default_profile || (native && app.allowed("profiles", profile)),
                "worker profile '{profile}' not enabled"
            );
            if native {
                fs::write(app.state.join("profile"), profile)?;
            }
            if lilac::options(&recipe(&work)?["yaml"])? {
                send_log(client, job_id, &info.id, b"Kiln: GOPROXY for build copy\n");
                lilac::apply_proxy(&work)?;
            }
            if native {
                let action = if app.config["executor"] == "qemu-user" {
                    "native-build-aarch64"
                } else {
                    "native-build"
                };
                let helper = remote::resolve_native_helper(&app.config)?;
                cmd.current_dir(&work)
                    .args(["/usr/bin/sudo", "-n", &helper, action]);
            } else {
                let rootfs = app.config["rootfs"].as_str().context("missing rootfs")?;
                app.sandbox(&mut cmd, Path::new(rootfs), &work, &deps)?;
            }
            &work
        } else {
            let mut header = json!({
                "kind": kind,
                "arch": info.arch,
            });
            for field in ["entrypoint", "args", "env"] {
                if let Some(val) = spec.get(field) {
                    header[field] = val.clone();
                }
            }
            remote::prepare_driver_command(
                &app.config,
                kind,
                &info.arch,
                &header,
                &work,
                &deps,
                &out_dir,
                &mut cmd,
            )?;
            &out_dir
        };

        let (mut reader, writer) = UnixStream::pair()?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(OwnedFd::from(writer.try_clone()?))
            .stderr(OwnedFd::from(writer))
            .spawn()
            .context("failed to spawn build process")?;
        drop(cmd);

        let log_client = client.clone();
        let log_worker = info.id.clone();
        let reader_handle = thread::spawn(move || {
            let _ = reader.set_read_timeout(Some(Duration::from_millis(400)));
            let mut buf = [0u8; 4096];
            let mut pending = Vec::new();
            let mut last_flush = std::time::Instant::now();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        pending.extend_from_slice(&buf[..n]);
                        if pending.len() >= 16384
                            || last_flush.elapsed() >= Duration::from_millis(500)
                        {
                            send_log(&log_client, job_id, &log_worker, &pending);
                            pending.clear();
                            last_flush = std::time::Instant::now();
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
                        if !pending.is_empty() && last_flush.elapsed() >= Duration::from_millis(400)
                        {
                            send_log(&log_client, job_id, &log_worker, &pending);
                            pending.clear();
                            last_flush = std::time::Instant::now();
                        }
                    }
                    Err(_) => break,
                }
            }
            if !pending.is_empty() {
                send_log(&log_client, job_id, &log_worker, &pending);
            }
        });

        let mut cancelled = false;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if !cancelled && state.cancel_requested.load(Ordering::SeqCst) {
                cancelled = true;
                send_log(
                    client,
                    job_id,
                    &info.id,
                    b"\n==> Cancellation received; terminating build...\n",
                );
                let _ = Command::new("/usr/bin/kill")
                    .args(["-TERM", &child.id().to_string()])
                    .status();
            }
            thread::sleep(Duration::from_millis(200));
        };
        let _ = reader_handle.join();
        ensure!(!cancelled, "build cancelled");
        ensure!(status.success(), "worker build failed ({status})");

        if kind == "arch-pkg" && namcap_mode != namcap::NamcapMode::Off {
            let namcap_res = namcap::run_for_directory(
                cfg,
                &info.arch,
                profile,
                artifact_dir,
                namcap_mode,
                Some(&state.cancel_requested),
                |text| send_log(client, job_id, &info.id, text.as_bytes()),
            )?;
            namcap_summary = Some(namcap_res.summary);
            if let Some(err) = namcap_res.strict_error {
                bail!("{err}");
            }
        }

        send_log(client, job_id, &info.id, b"==> [kiln:stage=upload]\n");
        let mut uploaded = Vec::new();
        for path in entries(artifact_dir)? {
            let name = filename(&path)?;
            if !allowed_artifact_name(name, kind) {
                continue;
            }
            if !path.symlink_metadata()?.is_file() {
                continue;
            }
            let receipt = client.upload_artifact(job_id, &info.id, name, &path)?;
            uploaded.push(receipt);
        }
        ensure!(
            !uploaded.is_empty(),
            if kind == "arch-pkg" {
                "Worker produced no packages"
            } else {
                "Worker produced no artifacts"
            }
        );
        Ok(uploaded)
    })();

    let mut payload = match run_result {
        Ok(artifacts) => json!({
            "worker": info.id,
            "status": "success",
            "error": V::Null,
            "artifacts": artifacts,
        }),
        Err(_) if state.cancel_requested.load(Ordering::SeqCst) => json!({
            "worker": info.id,
            "status": "cancelled",
            "error": V::Null,
            "artifacts": [],
        }),
        Err(e) => {
            let msg = format!("{e:#}");
            send_log(client, job_id, &info.id, format!("==> {msg}\n").as_bytes());
            json!({
                "worker": info.id,
                "status": "failed",
                "error": msg,
                "artifacts": [],
            })
        }
    };
    if let Some(summary) = namcap_summary
        && payload["status"] != "cancelled"
    {
        payload["namcap"] = summary;
    }
    let _ = client.post(&format!("/api/v1/jobs/{job_id}/complete"), &payload)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn agent_tempdir_drop_cleans_0111_pkg_directory() -> Result<()> {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "kiln-agent-0111-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("work/pkg/inner"))?;
        fs::write(root.join("work/pkg/inner/file"), b"data")?;
        fs::set_permissions(
            root.join("work/pkg/inner"),
            fs::Permissions::from_mode(0o000),
        )?;
        fs::set_permissions(root.join("work/pkg"), fs::Permissions::from_mode(0o111))?;

        {
            let _guard = TempDir(root.clone());
        }
        assert!(!root.exists(), "agent TempDir failed to clean 0111 tree");
        Ok(())
    }
}
