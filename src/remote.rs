use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
const LIMIT: u64 = 16 * 1024 * 1024 * 1024;
fn frame(w: &mut impl Write, v: V) -> Result<()> {
    let data = serde_json::to_vec(&v)?;
    w.write_all(&(u32::try_from(data.len())?).to_be_bytes())?;
    w.write_all(&data)?;
    Ok(())
}
fn read(r: &mut impl Read) -> Result<V> {
    let mut size = [0; 4];
    r.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    ensure!(len < 16384, "frame too long");
    let mut data = vec![0; len];
    r.read_exact(&mut data)?;
    Ok(serde_json::from_slice(&data)?)
}
fn send(w: &mut impl Write, dir: &Path, prefix: &str, packages: bool) -> Result<()> {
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
fn receive(r: &mut impl Read, dir: &Path, packages: bool) -> Result<()> {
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
pub fn worker(cfg: V) -> Result<()> {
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
    let mut input = std::io::stdin().lock();
    let header = read(&mut input)?;
    ensure!(
        header["protocol"] == 1 && header["arch"] == std::env::consts::ARCH,
        "worker protocol or architecture mismatch"
    );
    receive(&mut input, &path, false)?;
    let app = App {
        root: work.clone(),
        state: path,
        arch: std::env::consts::ARCH.into(),
        config: cfg,
        token: String::new(),
        reader: String::new(),
        name: "worker".into(),
    };
    let root = app.config["rootfs"].as_str().context("missing rootfs")?;
    let mut cmd = Command::new("/usr/bin/timeout");
    cmd.args([
        "-k",
        "15",
        &app.config["timeout"].as_u64().unwrap_or(3600).to_string(),
    ]);
    app.sandbox(&mut cmd, Path::new(root), &work, &deps)?;
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    eprintln!("kiln-worker v1 {} host={}", app.arch, hostname.trim());
    let s = cmd
        .stdout(Stdio::from(std::io::stderr()))
        .stdin(Stdio::null())
        .status()?;
    ensure!(s.success(), "worker failed {s}");
    let mut output = std::io::stdout().lock();
    send(&mut output, &work, "", true)?;
    frame(&mut output, V::Null)
}
impl App {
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
        frame(&mut file, json!({"protocol":1,"arch":self.arch}))?;
        send(&mut file, work, "work/", false)?;
        send(&mut file, out, "deps/", true)?;
        frame(&mut file, V::Null)?;
        drop(file);
        if node == "local" {
            cmd.arg(std::env::current_exe()?).arg("worker").arg(
                self.config["worker_config"]
                    .as_str()
                    .context("worker_config required")?,
            );
        } else {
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
                worker,
            ]);
        }
        writeln!(&*log, "worker: {node} / {}", self.arch)?;
        let mut child = cmd
            .stdin(fs::File::open(input)?)
            .stdout(fs::File::create(&output)?)
            .stderr(log.try_clone()?)
            .spawn()?;
        self.monitor(id, &mut child)?;
        receive(&mut fs::File::open(output)?, work, true)
    }
}
