use crate::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
const LIMIT: u64 = 16 * 1024 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 16 * 1024;
const LOG_CHUNK_BYTES: usize = 2048;

fn write_log_frames(w: &mut impl Write, mut text: &str) -> Result<()> {
    while !text.is_empty() {
        // JSON escape sequences can expand single-byte characters to six bytes.
        let chunk = namcap::truncate_utf8_bytes(text, LOG_CHUNK_BYTES);
        let data = serde_json::to_vec(&json!({"log": chunk}))?;
        ensure!(data.len() < MAX_FRAME_BYTES, "log frame too long");
        write_frame(w, &data)?;
        text = &text[chunk.len()..];
    }
    Ok(())
}

pub(crate) fn frame(w: &mut impl Write, v: V) -> Result<()> {
    write_frame(w, &serde_json::to_vec(&v)?)
}

fn write_frame(w: &mut impl Write, data: &[u8]) -> Result<()> {
    w.write_all(&(u32::try_from(data.len())?).to_be_bytes())?;
    w.write_all(data)?;
    Ok(())
}
pub(crate) fn read(r: &mut impl Read) -> Result<V> {
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    ensure!(len < MAX_FRAME_BYTES, "frame too long");
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}
pub(crate) fn send(w: &mut impl Write, dir: &Path, prefix: &str, packages: bool) -> Result<()> {
    send_kind(
        w,
        dir,
        prefix,
        if packages { Some("arch-pkg") } else { None },
    )
}
pub(crate) fn send_kind(
    w: &mut impl Write,
    dir: &Path,
    prefix: &str,
    artifact_kind: Option<&str>,
) -> Result<()> {
    for p in entries(dir)? {
        let file = filename(&p)?;
        if let Some(kind) = artifact_kind
            && !allowed_artifact_name(file, kind)
        {
            continue;
        }
        let meta = p.symlink_metadata()?;
        ensure!(!meta.is_symlink(), "symlink in worker transfer");
        let path = format!("{prefix}{file}");
        if meta.is_dir() && artifact_kind.is_none() {
            send_kind(w, &p, &format!("{path}/"), None)?;
            continue;
        }
        ensure!(meta.is_file(), "worker requires regular files");
        frame(
            w,
            json!({"path":path,"len":meta.len(),"mode":meta.permissions().mode()&0o777}),
        )?;
        ensure!(
            std::io::copy(&mut fs::File::open(p)?, w)? == meta.len(),
            "file changed"
        );
    }
    Ok(())
}
pub(crate) fn receive(r: &mut impl Read, dir: &Path, packages: bool) -> Result<()> {
    receive_kind(r, dir, if packages { Some("arch-pkg") } else { None })
}
pub(crate) fn receive_kind(
    r: &mut impl Read,
    dir: &Path,
    artifact_kind: Option<&str>,
) -> Result<()> {
    let mut left = LIMIT;
    for _ in 0..100000 {
        let h = read(r)?;
        if h.is_null() {
            return Ok(());
        }
        let name = h["path"].as_str().context("missing path")?;
        ensure!(
            name.split('/')
                .all(|s| !s.is_empty() && s != "." && s != ".."),
            "unsafe path"
        );
        if let Some(kind) = artifact_kind {
            ensure!(
                allowed_artifact_name(name, kind),
                "unexpected worker output {name} for kind {kind}"
            );
        } else {
            ensure!(
                name.starts_with("work/") || name.starts_with("deps/"),
                "invalid worker input"
            );
        }
        let size = h["len"].as_u64().context("missing size")?;
        ensure!(size <= left, "worker input exceeds limit");
        left -= size;
        let p = dir.join(name);
        fs::create_dir_all(p.parent().unwrap())?;
        let mut file = fs::File::create_new(&p)?;
        ensure!(
            std::io::copy(&mut r.take(size), &mut file)? == size,
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "incomplete file")
        );
        if artifact_kind.is_none() {
            file.set_permissions(fs::Permissions::from_mode(
                0o600 | (h["mode"].as_u64().unwrap_or(0) as u32 & 0o111),
            ))?
        }
    }
    bail!("too many files")
}
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Mutex;
fn socket(cfg: &V) -> Result<UnixStream> {
    Ok(UnixStream::connect(
        cfg["socket"].as_str().context("missing socket")?,
    )?)
}
pub(crate) fn resolve_native_helper(cfg: &V) -> Result<String> {
    if let Some(helper) = cfg["native_helper"].as_str() {
        ensure!(
            Path::new(helper).is_absolute(),
            "native_helper must be absolute"
        );
        return Ok(helper.to_owned());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Ok(canon) = fs::canonicalize(&exe)
        && canon.is_absolute()
    {
        return Ok(canon.to_string_lossy().into_owned());
    }
    for candidate in ["/usr/bin/kiln", "/usr/local/bin/kiln"] {
        if Path::new(candidate).is_file() {
            return Ok(candidate.to_owned());
        }
    }
    Ok("/usr/bin/kiln".to_owned())
}

pub fn uses_devtools(cfg: &V) -> bool {
    matches!(cfg["executor"].as_str(), Some("devtools" | "qemu-user"))
}
pub fn worker_arch(cfg: &V) -> String {
    if let Some(arch) = cfg["arch"].as_str().filter(|a| valid(a)) {
        return arch.to_owned();
    }
    if cfg["executor"] == "qemu-user" {
        "aarch64".to_owned()
    } else {
        std::env::consts::ARCH.to_owned()
    }
}
pub fn worker_kinds(cfg: &V) -> Vec<String> {
    if let Some(kinds) = cfg["kinds"].as_array() {
        let list: Vec<String> = kinds
            .iter()
            .filter_map(V::as_str)
            .filter(|k| valid(k))
            .map(str::to_owned)
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    let mut kinds = Vec::new();
    if cfg["executor"].as_str() != Some("driver") {
        kinds.push("arch-pkg".to_owned());
    }
    if let Some(drivers) = cfg.get("drivers").and_then(V::as_object) {
        for kind in drivers.keys() {
            if valid(kind) && !kinds.contains(kind) {
                kinds.push(kind.clone());
            }
        }
    }
    if kinds.is_empty() {
        kinds.push("arch-pkg".to_owned());
    }
    kinds
}
pub fn worker_sample(cfg: &V) -> V {
    let mut sample = nodes::sample();
    sample["arch"] = json!(worker_arch(cfg));
    sample["executor"] = json!(cfg["executor"].as_str().unwrap_or("sandbox"));
    sample["kinds"] = json!(worker_kinds(cfg));
    if let Some(labels) = cfg.get("labels").filter(|v| v.is_array()) {
        sample["labels"] = labels.clone();
    }
    sample
}
pub fn status(cfg: &V) -> Result<V> {
    if cfg.get("socket").is_none() {
        if cfg["executor"] == "qemu-user" {
            native::qemu_user_ready_for(&worker_arch(cfg))?;
        }
        return Ok(worker_sample(cfg));
    }
    let mut s = socket(cfg)?;
    frame(&mut s, json!("status"))?;
    read(&mut s)
}
pub fn connect(cfg: &V) -> Result<()> {
    let mut s = socket(cfg)?;
    frame(&mut s, json!("build"))?;
    let mut input = s.try_clone()?;
    let upload = thread::spawn(move || -> Result<()> {
        std::io::copy(&mut std::io::stdin().lock(), &mut input)?;
        input.shutdown(std::net::Shutdown::Write)?;
        Ok(())
    });
    loop {
        let msg = read(&mut s)?;
        if let Some(line) = msg["log"].as_str() {
            eprint!("{line}");
            continue;
        }
        ensure!(
            msg["ready"] == true,
            "{}",
            msg["error"].as_str().unwrap_or("worker unavailable")
        );
        break;
    }
    upload
        .join()
        .map_err(|_| anyhow::anyhow!("upload failed"))??;
    std::io::copy(&mut s, &mut std::io::stdout().lock())?;
    Ok(())
}
fn check_load(cfg: &V, stats: &V) -> Result<()> {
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
fn handle(cfg: V, s: &mut UnixStream, slot: &Mutex<()>) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let action = read(s)?;
    let mut v = worker_sample(&cfg);
    let limit = check_load(&cfg, &v).and_then(|()| {
        if cfg["executor"] == "qemu-user" {
            native::qemu_user_ready_for(&worker_arch(&cfg))?;
        }
        Ok(())
    });
    if action == "status" {
        v["cancel"] = json!(true);
        v["daemon_pid"] = json!(std::process::id());
        v["busy"] = json!(slot.try_lock().is_err());
        if let Err(e) = limit {
            v["blocked"] = json!(e.to_string())
        }
        return frame(s, v);
    }
    ensure!(action == "build", "unknown request");
    let _guard = slot
        .try_lock()
        .map_err(|_| anyhow::anyhow!("worker busy"))?;
    limit?;
    eprintln!("accepted build pid={}", std::process::id());
    let control = s.try_clone()?;
    execute_worker(cfg, s.try_clone()?, s, Some(control))
}
pub fn worker(cfg: V) -> Result<()> {
    config::validate_worker_config(&cfg)?;
    if cfg["executor"] == "qemu-user" {
        native::qemu_user_ready_for(&worker_arch(&cfg))?;
    }
    let Some(path) = cfg.get("socket") else {
        return execute_worker(
            cfg,
            std::io::stdin().lock(),
            &mut std::io::stdout().lock(),
            None,
        );
    };
    let path = Path::new(path.as_str().context("invalid socket")?);
    ensure!(path.is_absolute(), "expected absolute socket path");
    let lock = fs::File::options()
        .create(true)
        .append(true)
        .open(path.with_extension("sock.lock"))?;
    lock.try_lock().context("worker already running")?;
    if path.exists() {
        use std::os::unix::fs::FileTypeExt;
        ensure!(
            path.symlink_metadata()?.file_type().is_socket(),
            "not a socket"
        );
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(if cfg["group_socket"] == true {
            0o660
        } else {
            0o600
        }),
    )?;
    let slot = Arc::new(Mutex::new(()));
    eprintln!("kiln worker listening on {}", path.display());
    for stream in listener.incoming() {
        let mut s = stream?;
        let slot = slot.clone();
        let cfg = cfg.clone();
        thread::Builder::new().spawn(move || {
            if let Err(e) = handle(cfg, &mut s, &slot) {
                eprintln!("worker: {e:#}");
                let _ = frame(&mut s, json!({"error":format!("{e:#}")}));
            }
        })?;
    }
    Ok(())
}
fn execute_worker(
    cfg: V,
    mut input: impl Read,
    output: &mut impl Write,
    control: Option<UnixStream>,
) -> Result<()> {
    let path = std::env::temp_dir().join(format!(
        "kiln-worker-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let _tmp = Temp(path.clone());
    let work = path.join("work");
    let deps = path.join("deps");
    fs::create_dir(&work)?;
    fs::create_dir(&deps)?;

    let header = read(&mut input)?;
    let proto = header["protocol"].as_u64().unwrap_or(0);
    let target_arch = worker_arch(&cfg);
    ensure!(
        matches!(proto, 1 | 2) && header["arch"] == target_arch,
        "worker protocol or architecture mismatch"
    );
    let kind = header["kind"].as_str().unwrap_or("arch-pkg");
    ensure!(valid(kind), "invalid job kind");
    let namcap_mode = match header.get("namcap").filter(|v| !v.is_null()) {
        Some(val) => {
            let text = val.as_str().context("invalid namcap mode")?;
            namcap::NamcapMode::parse(text)?
        }
        None => namcap::NamcapMode::Off,
    };
    if kind != "arch-pkg" {
        ensure!(
            namcap_mode == namcap::NamcapMode::Off,
            "namcap is only supported for arch-pkg jobs"
        );
    }
    receive(&mut input, &path, false)?;
    let out_dir = path.join("out");
    fs::create_dir(&out_dir)?;
    let app = App {
        root: work.clone(),
        source_state: path.clone(),
        state: path,
        config_path: PathBuf::new(),
        arch: target_arch,
        config: cfg,
        token: String::new(),
        agent: String::new(),
        reader: String::new(),
        name: "worker".into(),
        publish_lock: Default::default(),
        source_locks: Default::default(),
    };
    let native = uses_devtools(&app.config);
    let mut cmd = if !native && app.config["light"] == true {
        let mut c = Command::new("/usr/bin/prlimit");
        c.args(["--cpu=15", "--", "/usr/bin/timeout"]);
        c
    } else {
        Command::new("/usr/bin/timeout")
    };
    cmd.args([
        "-k",
        "15",
        &app.config["timeout"]
            .as_u64()
            .unwrap_or(3600)
            .min(header["timeout"].as_u64().unwrap_or(u64::MAX))
            .max(1)
            .to_string(),
    ]);
    let default_profile = format!("extra-{}", app.arch);
    let active_profile = header["profile"].as_str().unwrap_or(&default_profile);
    let artifact_dir: &Path = if kind == "arch-pkg" {
        let profile = active_profile;
        ensure!(
            profile == default_profile || native && app.allowed("profiles", profile),
            "worker profile not enabled"
        );
        if native {
            fs::write(app.state.join("profile"), profile)?;
            if let Some(id) = app.config["id"].as_str().filter(|id| valid(id)) {
                fs::write(app.state.join("copy"), format!("kiln-{id}"))?;
            }
        }
        if lilac::options(&recipe(&work)?["yaml"])? {
            eprintln!("Kiln: GOPROXY for build copy");
            lilac::apply_proxy(&work)?;
        }
        if native {
            let action = if app.config["executor"] == "qemu-user" {
                "native-build-aarch64"
            } else {
                "native-build"
            };
            let helper = resolve_native_helper(&app.config)?;
            cmd.current_dir(&work)
                .args(["/usr/bin/sudo", "-n", &helper, action]);
        } else {
            let root = app.config["rootfs"].as_str().context("missing rootfs")?;
            app.sandbox(&mut cmd, Path::new(root), &work, &deps)?;
        }
        &work
    } else {
        prepare_driver_command(
            &app.config,
            kind,
            &app.arch,
            &header,
            &work,
            &deps,
            &out_dir,
            &mut cmd,
        )?;
        &out_dir
    };
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    eprintln!(
        "kiln-worker v{proto} kind={kind} {} host={}",
        app.arch,
        hostname.trim()
    );
    cmd.stdin(Stdio::null());
    if let Some(mut control) = control {
        let cancellable = header["cancel"] == true;
        if cancellable {
            control.set_read_timeout(Some(Duration::from_millis(250)))?;
        }
        let (mut reader, writer) = UnixStream::pair()?;
        use std::os::fd::OwnedFd;
        let mut child = cmd
            .stdout(OwnedFd::from(writer.try_clone()?))
            .stderr(OwnedFd::from(writer))
            .spawn()?;
        drop(cmd);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancellation = cancellable.then(|| {
            let done = done.clone();
            let pid = child.id().to_string();
            thread::spawn(move || {
                let mut byte = [0; 1];
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    match control.read(&mut byte) {
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) => {}
                        _ => {
                            if !done.load(std::sync::atomic::Ordering::Relaxed) {
                                let _ =
                                    Command::new("/usr/bin/kill").args(["-TERM", &pid]).status();
                            }
                            break;
                        }
                    }
                }
            })
        });
        let mut buf = [0; 2048];
        let mut connected = true;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if connected
                && frame(output, json!({"log":String::from_utf8_lossy(&buf[..n])})).is_err()
            {
                connected = false
            }
        }
        let status = child.wait();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(cancellation) = cancellation {
            let _ = cancellation.join();
        }
        let status = status?;
        ensure!(status.success(), "worker failed {status}");
        if kind == "arch-pkg" && namcap_mode != namcap::NamcapMode::Off {
            let emit_frame_log = |text: &str| {
                if connected && write_log_frames(output, text).is_err() {
                    connected = false;
                }
            };
            let namcap_res = namcap::run_for_directory(
                &app.config,
                &app.arch,
                active_profile,
                artifact_dir,
                namcap_mode,
                None,
                emit_frame_log,
            )?;
            if connected {
                frame(output, json!({"namcap": namcap_res.summary}))?;
            }
            if let Some(err) = namcap_res.strict_error {
                bail!("{err}");
            }
        }
        frame(output, json!({"ready":true}))?;
    } else {
        let status = cmd.stdout(Stdio::from(std::io::stderr())).status()?;
        ensure!(status.success(), "worker failed {status}");
        if kind == "arch-pkg" && namcap_mode != namcap::NamcapMode::Off {
            let namcap_res = namcap::run_for_directory(
                &app.config,
                &app.arch,
                active_profile,
                artifact_dir,
                namcap_mode,
                None,
                |text| eprint!("{text}"),
            )?;
            if let Some(err) = namcap_res.strict_error {
                bail!("{err}");
            }
        }
    }
    send_kind(output, artifact_dir, "", Some(kind))?;
    frame(output, V::Null)
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_driver_command(
    cfg: &V,
    kind: &str,
    arch: &str,
    header: &V,
    work: &Path,
    deps: &Path,
    out_dir: &Path,
    cmd: &mut Command,
) -> Result<()> {
    cmd.current_dir(work)
        .env("KILN_KIND", kind)
        .env("KILN_ARCH", arch)
        .env("KILN_WORK_DIR", work)
        .env("KILN_DEPS_DIR", deps)
        .env("KILN_OUT_DIR", out_dir);
    if let Some(args_val) = header.get("args") {
        cmd.env("KILN_ARGS", args_val.to_string());
    }
    if let Some(env_map) = header.get("env").and_then(V::as_object) {
        for (k, v) in env_map {
            if !k.is_empty()
                && k.len() <= 64
                && k.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                && !k.starts_with("KILN_")
                && !matches!(
                    k.as_str(),
                    "PATH" | "LD_PRELOAD" | "LD_LIBRARY_PATH" | "HOME"
                )
                && let Some(val) = v.as_str()
                && val.len() <= 4096
            {
                cmd.env(k, val);
            }
        }
    }
    if let Some(driver) = cfg["drivers"][kind].as_str() {
        ensure!(
            Path::new(driver).is_absolute() && Path::new(driver).is_file(),
            "configured driver for kind '{kind}' is missing or not absolute: {driver}"
        );
        cmd.arg(driver);
        if let Some(ep) = header["entrypoint"].as_str() {
            cmd.env("KILN_ENTRYPOINT", ep);
        }
        for arg in header["args"].as_array().into_iter().flatten() {
            if let Some(s) = arg.as_str() {
                cmd.arg(s);
            }
        }
        return Ok(());
    }
    ensure!(
        cfg["allow_custom_entrypoint"] == true,
        "worker has no driver configured for kind '{kind}'"
    );
    let ep = header["entrypoint"]
        .as_str()
        .context("custom job requires entrypoint when no driver is configured")?;
    ensure!(
        !ep.is_empty()
            && !ep.starts_with('/')
            && ep
                .split('/')
                .all(|part| !part.is_empty() && !matches!(part, "." | ".." | ".git")),
        "invalid entrypoint path"
    );
    let ep_path = work.join(ep);
    ensure!(
        ep_path.symlink_metadata()?.is_file(),
        "entrypoint file not found: {ep}"
    );
    cmd.arg(&ep_path);
    for arg in header["args"].as_array().into_iter().flatten() {
        if let Some(s) = arg.as_str() {
            cmd.arg(s);
        }
    }
    Ok(())
}
#[derive(Debug)]
pub struct TransportError;
impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SSH transport exited with status 255")
    }
}
impl std::error::Error for TransportError {}

impl App {
    pub fn ssh_command(&self, cmd: &mut Command, node: &str, action: &str) -> Result<()> {
        ensure!(valid(node), "invalid SSH node");
        let worker = if self.config["user_worker"] == true {
            r#"exec "$HOME/.local/lib/kiln/kiln" worker "$HOME/.config/kiln/worker.toml""#
        } else {
            "if [ -x /usr/local/bin/kiln ]; then exec /usr/local/bin/kiln worker /etc/kiln/worker.toml; else exec /usr/bin/kiln worker /etc/kiln/worker.toml; fi"
        };
        cmd.args([
            "/usr/bin/ssh",
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=15",
            node,
            &worker.replace(" worker ", &format!(" {action} ")),
        ]);
        Ok(())
    }
    pub fn remote(
        &self,
        id: i64,
        node: &str,
        work: &Path,
        out: &Path,
        cmd: &mut Command,
        log: &fs::File,
    ) -> Result<()> {
        let spool = work.parent().unwrap().parent().unwrap().join("spool");
        fs::create_dir(&spool)?;
        let _tmp = Temp(spool.clone());
        let input = spool.join("input");
        let output = spool.join("output");
        let mut file = fs::File::create(&input)?;
        let info = recipe(work)?;
        let profile = lilac::profile(&self.config, &info["yaml"], &self.arch)?;
        let timeout = lilac::timeout(
            &info["yaml"],
            self.config["timeout"].as_u64().unwrap_or(3600),
        )?;
        frame(
            &mut file,
            json!({"protocol":1,"arch":self.arch,"profile":profile,"timeout":timeout}),
        )?;
        send(&mut file, work, "work/", false)?;
        send(&mut file, out, "deps/", true)?;
        frame(&mut file, V::Null)?;
        drop(file);
        if node == "local" {
            cmd.arg(std::env::current_exe()?)
                .arg(if self.config["daemon_worker"] == true {
                    "worker-connect"
                } else {
                    "worker"
                })
                .arg(
                    self.config["worker_config"]
                        .as_str()
                        .context("worker_config required")?,
                );
        } else {
            self.ssh_command(
                cmd,
                node,
                if self.config["daemon_worker"] == true {
                    "worker-connect"
                } else {
                    "worker"
                },
            )?;
        }
        writeln!(&*log, "worker: {node} / {}", self.arch)?;
        let mut child = cmd
            .stdin(fs::File::open(input)?)
            .stdout(fs::File::create(&output)?)
            .stderr(log.try_clone()?)
            .spawn()?;
        if let Err(error) = self.monitor(id, &mut child) {
            if node != "local"
                && error
                    .downcast_ref::<executor::ProcessExit>()
                    .is_some_and(|s| s.0.code() == Some(255))
            {
                return Err(error.context(TransportError));
            }
            return Err(error);
        }
        receive(&mut fs::File::open(output)?, work, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_control_char_heavy_logs_within_16kib_socket_frame_limit() -> Result<()> {
        // 4000 ESC bytes expand 6x in JSON (\u001b = 6 bytes) to 24,000+ bytes if unsplit.
        let payload = "\x1b".repeat(4000) + "中文🚀" + &"\x01\x00\x07".repeat(1200);
        let mut wire = Vec::new();
        write_log_frames(&mut wire, &payload)?;
        let mut frames = wire.as_slice();
        let mut reassembled = String::new();
        let mut frame_count = 0usize;
        while !frames.is_empty() {
            let decoded = read(&mut frames)?;
            reassembled.push_str(decoded["log"].as_str().unwrap());
            frame_count += 1;
        }
        assert!(frame_count >= 2);
        assert_eq!(reassembled, payload);
        Ok(())
    }
}
