use crate::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
const LIMIT: u64 = 16 * 1024 * 1024 * 1024;
pub(crate) fn frame(w: &mut impl Write, v: V) -> Result<()> {
    let data = serde_json::to_vec(&v)?;
    w.write_all(&(u32::try_from(data.len())?).to_be_bytes())?;
    w.write_all(&data)?;
    Ok(())
}
pub(crate) fn read(r: &mut impl Read) -> Result<V> {
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    ensure!(len < 16384, "frame too long");
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}
pub(crate) fn send(w: &mut impl Write, dir: &Path, prefix: &str, packages: bool) -> Result<()> {
    for p in entries(dir)? {
        let file = filename(&p)?;
        if packages && !build::package(file) {
            continue;
        }
        let meta = p.symlink_metadata()?;
        ensure!(!meta.is_symlink(), "symlink in worker transfer");
        let path = format!("{prefix}{file}");
        if meta.is_dir() && !packages {
            send(w, &p, &format!("{path}/"), false)?;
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
        if packages {
            ensure!(
                valid(name) && build::package(name),
                "unexpected worker output"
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
            "incomplete file"
        );
        if !packages {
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
pub fn uses_devtools(cfg: &V) -> bool {
    matches!(cfg["executor"].as_str(), Some("devtools" | "qemu-user"))
}
fn worker_arch(cfg: &V) -> &'static str {
    if cfg["executor"] == "qemu-user" {
        "aarch64"
    } else {
        std::env::consts::ARCH
    }
}
fn worker_sample(cfg: &V) -> V {
    let mut sample = nodes::sample();
    sample["arch"] = json!(worker_arch(cfg));
    sample["executor"] = json!(cfg["executor"].as_str().unwrap_or("sandbox"));
    sample
}
pub fn status(cfg: &V) -> Result<V> {
    if cfg.get("socket").is_none() {
        if cfg["executor"] == "qemu-user" {
            native::qemu_user_ready()?;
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
            native::qemu_user_ready()?;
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
    if cfg["executor"] == "qemu-user" {
        native::qemu_user_ready()?;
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
    ensure!(
        header["protocol"] == 1 && header["arch"] == worker_arch(&cfg),
        "worker protocol or architecture mismatch"
    );
    receive(&mut input, &path, false)?;
    let target_arch = worker_arch(&cfg);
    let app = App {
        root: work.clone(),
        source_state: path.clone(),
        state: path,
        arch: target_arch.into(),
        config: cfg,
        token: String::new(),
        reader: String::new(),
        name: "worker".into(),
        publish_lock: Default::default(),
        source_locks: Default::default(),
    };
    let native = uses_devtools(&app.config);
    let default = format!("extra-{}", app.arch);
    let profile = header["profile"].as_str().unwrap_or(&default);
    ensure!(
        profile == default || native && app.allowed("profiles", profile),
        "worker profile not enabled"
    );
    if native {
        fs::write(app.state.join("profile"), profile)?;
    }
    if lilac::options(&recipe(&work)?["yaml"])? {
        eprintln!("Kiln: GOPROXY for build copy");
        lilac::apply_proxy(&work)?;
    }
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
    if native {
        let action = if app.config["executor"] == "qemu-user" {
            "native-build-aarch64"
        } else {
            "native-build"
        };
        let helper = app.config["native_helper"]
            .as_str()
            .unwrap_or("/usr/local/bin/kiln");
        ensure!(
            Path::new(helper).is_absolute(),
            "native_helper must be absolute"
        );
        cmd.current_dir(&work)
            .args(["/usr/bin/sudo", "-n", helper, action]);
    } else {
        let root = app.config["rootfs"].as_str().context("missing rootfs")?;
        app.sandbox(&mut cmd, Path::new(root), &work, &deps)?;
    }
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    eprintln!("kiln-worker v1 {} host={}", app.arch, hostname.trim());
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
        frame(output, json!({"ready":true}))?;
    } else {
        let status = cmd.stdout(Stdio::from(std::io::stderr())).status()?;
        ensure!(status.success(), "worker failed {status}");
    }
    send(output, &work, "", true)?;
    frame(output, V::Null)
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
