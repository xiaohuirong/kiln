use crate::*;

fn run(cmd: &mut Command, log: &fs::File) -> Result<()> {
    writeln!(&*log, "$ {cmd:?}")?;
    let s = cmd
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .status()?;
    ensure!(s.success(), "command failed: {s}");
    Ok(())
}

impl App {
    pub fn releases(&self) -> Result<V> {
        let root = self.state.join("mirror");
        let mut ids = vec![];
        let mut current = None;
        if root.is_dir() {
            let target = fs::read_link(root.join("current")).ok();
            for p in entries(&root)? {
                if !p.is_dir() || p.is_symlink() {
                    continue;
                }
                if let Some((i, t)) = filename(&p)?.split_once('-')
                    && t.parse::<u128>().is_ok()
                    && let Ok(id) = i.parse::<i64>()
                {
                    ids.push(id);
                    if target.as_ref() == Some(&p) {
                        current = Some(id)
                    }
                }
            }
        }
        ids.sort_unstable();
        Ok(json!({"current":current,"available":ids}))
    }
    pub fn reconcile(&self) -> Result<()> {
        for entry in self
            .active_packages()?
            .as_object()
            .into_iter()
            .flat_map(|p| p.values())
        {
            self.db()?.execute(
                "update jobs set published=1 where id=?",
                [entry["job"].as_i64()],
            )?;
        }
        if let Some(id) = self.releases()?["current"].as_i64() {
            self.db()?
                .execute("update jobs set published=1 where id=?", [id])?;
        }
        Ok(())
    }
    pub fn activate(&self, id: i64) -> Result<V> {
        let _lock = self
            .publish_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("publisher unavailable"))?;
        let root = self.state.join("mirror");
        ensure!(self.jobs(id)?["published"] == true, "job was not published");
        let release = entries(&root)?
            .into_iter()
            .rev()
            .find(|p| {
                !p.is_symlink()
                    && p.is_dir()
                    && filename(p).is_ok_and(|s| {
                        s.strip_prefix(&format!("{id}-"))
                            .is_some_and(|t| t.parse::<u128>().is_ok())
                    })
            })
            .context("release missing")?;
        self.validate_release(&release)?;
        self.switch(&release)?;
        self.releases()
    }
    pub fn switch(&self, release: &Path) -> Result<()> {
        let base = self.state.join("mirror");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let link = base.join(format!("next-{stamp}"));
        std::os::unix::fs::symlink(release, &link)?;
        fs::rename(link, base.join("current"))?;
        fs::File::open(base)?.sync_all()?;
        Ok(())
    }
    pub fn validate_release(&self, dir: &Path) -> Result<()> {
        if !self.arch_build() {
            return Ok(());
        }
        let db = dir.join(format!("{}.db", self.name));
        let key = self.config["signing_key"].as_str().context("missing key")?;
        let verify = |p: &Path| -> Result<()> {
            let output = Command::new("gpg")
                .args(["--batch", "--status-fd", "1", "--verify"])
                .arg(format!("{}.sig", p.display()))
                .arg(p)
                .output()?;
            ensure!(output.status.success(), "bad signature: {}", p.display());
            if key.len() >= 40 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
                ensure!(
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|l| l.starts_with("[GNUPG:] VALIDSIG ")
                            && l.split_whitespace().any(|w| w.eq_ignore_ascii_case(key))),
                    "signer mismatch"
                );
            }
            Ok(())
        };
        verify(&db)?;
        let meta = Command::new("bsdtar")
            .arg("-xOf")
            .arg(&db)
            .arg("*/desc")
            .output()?;
        ensure!(meta.status.success(), "unreadable package index");
        let content = String::from_utf8(meta.stdout)?;
        let mut count = 0;
        for part in content.split("%FILENAME%\n").skip(1) {
            let n = part.lines().next().context("filename missing")?;
            ensure!(valid(n), "unsafe filename");
            let p = dir.join(n);
            ensure!(!p.is_symlink() && p.is_file(), "missing package {n}");
            let digest = part
                .split_once("%SHA256SUM%\n")
                .and_then(|(_, s)| s.lines().next())
                .context("checksum missing")?;
            ensure!(build::checksum(&p)? == digest, "corrupt package {n}");
            verify(&p)?;
            count += 1;
        }
        ensure!(count > 0, "empty index");
        Ok(())
    }
}

impl App {
    pub fn publish(&self, id: i64) -> Result<V> {
        let _lock = self
            .publish_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("publisher unavailable"))?;
        self.publish_job(id, true)
    }

    pub fn start_publisher(self: &Arc<Self>) -> Result<()> {
        if self.config["publish"] == "manual" {
            return Ok(());
        }
        let app = self.clone();
        let log = app.service_log(logs::Component::Publisher)?;
        thread::spawn(move || {
            loop {
                if let Err(e) = app.publish_pending(&log) {
                    let _ = writeln!(&log, "{}", json!({"error":format!("{e:#}")}));
                }
                thread::sleep(Duration::from_secs(1));
            }
        });
        Ok(())
    }

    fn publish_pending(&self, log: &fs::File) -> Result<()> {
        let db = self.db()?;
        let mut q = db.prepare("select j.id from jobs j join managed_jobs m on j.id=m.job
            where m.automatic=1 and j.status='success' and j.published=0 and m.publish_after<=unixepoch()
            order by j.id limit 100")?;
        let ids = q
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            let _lock = self
                .publish_lock
                .lock()
                .map_err(|_| anyhow::anyhow!("publisher unavailable"))?;
            match self.publish_job(id, false) {
                Ok(v) => {
                    db.execute(
                        "update managed_jobs set publish_error=null where job=?",
                        [id],
                    )?;
                    writeln!(&*log, "{}", json!({"job":id,"release":v}))?;
                }
                Err(e) => {
                    let error = format!("{e:#}");
                    if db.execute("update managed_jobs set publish_error=?1 where job=?2 and publish_error is not ?1", params![error,id])? > 0 {
                        writeln!(&*log, "{}", json!({"job":id,"error":error}))?;
                    }
                    db.execute(
                        "update managed_jobs set publish_after=unixepoch()+15 where job=?",
                        [id],
                    )?;
                }
            }
        }
        Ok(())
    }

    fn check_runtime_inputs(&self, id: i64, manual: bool) -> Result<()> {
        let db = self.db()?;
        let mut q = db.prepare(
            "select d.id,d.artifacts,i.base,i.package,m.batch,(select batch from managed_jobs where job=i.job)
             from job_inputs i join jobs d on d.id=i.dependency left join managed_jobs m on m.job=d.id
             where i.job=? and i.runtime=1 order by d.id"
        )?;
        let mut rows = q.query([id])?;
        while let Some(r) = rows.next()? {
            let dep: i64 = r.get(0)?;
            let files: V = serde_json::from_str(&r.get::<_, String>(1)?)?;
            let base: String = r.get(2)?;
            let package: String = r.get(3)?;
            let batch: Option<i64> = r.get(4)?;
            let current: Option<i64> = r.get(5)?;
            let available = || -> Result<bool> {
                let published = self.active_packages()?;
                let issued = published[&base]["files"].as_array();
                let artifacts = files.as_array().context("invalid dependency manifest")?;
                for artifact in artifacts.iter().filter(|a| {
                    a["source"] == base && (a["pkgname"] == package || !self.arch_build())
                }) {
                    let Some(name) = artifact["file"].as_str().filter(|name| valid(name)) else {
                        continue;
                    };
                    let in_index = match issued {
                        Some(files) => files.iter().any(|file| {
                            file["file"] == artifact["file"] && file["sha256"] == artifact["sha256"]
                        }),
                        None => self.legacy_index_contains(name)?,
                    };
                    if in_index {
                        let file = self.state.join("mirror/current").join(name);
                        if file.symlink_metadata().is_ok_and(|m| m.is_file())
                            && build::checksum(&file).is_ok_and(|hash| artifact["sha256"] == hash)
                        {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            };
            if !available()? {
                if manual && batch.is_some() && batch == current {
                    self.publish_job(dep, true)?;
                }
                ensure!(
                    available()?,
                    "runtime dependency {base}/{package} from job {dep} awaits publication"
                );
            }
        }
        Ok(())
    }

    pub fn current_release(&self) -> Result<V> {
        Ok(json!({"current":self.releases()?["current"],"packages":self.active_packages()?}))
    }

    fn legacy_index_contains(&self, filename: &str) -> Result<bool> {
        let current = self.state.join("mirror/current");
        if !current.join(filename).is_file() {
            return Ok(false);
        }
        if !self.arch_build() {
            return Ok(true);
        }
        let report = Command::new("bsdtar")
            .arg("-xOf")
            .arg(current.join(format!("{}.db", self.name)))
            .arg("*/desc")
            .output()?;
        ensure!(report.status.success(), "unreadable active package index");
        Ok(String::from_utf8(report.stdout)?
            .split("%FILENAME%\n")
            .skip(1)
            .any(|fields| fields.lines().next() == Some(filename)))
    }

    fn active_packages(&self) -> Result<V> {
        let path = self.state.join("mirror/current/.kiln-release");
        match fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(e) => Err(e.into()),
        }
    }

    fn publish_job(&self, id: i64, manual: bool) -> Result<V> {
        let job = self.jobs(id)?;
        ensure!(job["trial"] != true, "trial builds cannot be published");
        ensure!(job["status"] == "success", "build not successful");
        let base = self.state.join("mirror");
        fs::create_dir_all(&base)?;
        let url = format!("/mirror/{}/{}/", self.name, self.arch);
        if job["published"] == true {
            return Ok(json!({"path":url}));
        }
        self.check_runtime_inputs(id, manual)?;
        if self.arch_build() {
            ensure!(
                self.config["signing_key"]
                    .as_str()
                    .is_some_and(|k| !k.is_empty()),
                "signing_key required"
            );
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let mut current = self.active_packages()?;
        let artifacts = job["artifacts"].as_array().context("missing artifacts")?;
        for a in artifacts {
            let pkg = a["source"].as_str().context("missing package base")?;
            ensure!(
                current[pkg]["job"]
                    .as_i64()
                    .is_none_or(|previous| previous <= id),
                "package {pkg} already has a newer published build"
            );
        }
        let stage = base.join(format!("{id}-{stamp}.tmp"));
        let _cleanup = Staging(stage.clone());
        fs::create_dir(&stage).context("incomplete release, inspect staging directory")?;
        let log = fs::OpenOptions::new()
            .append(true)
            .open(self.job(id).join("log"))?;
        if base.join("current").exists() {
            for p in entries(&base.join("current"))? {
                let n = filename(&p)?;
                if !p.is_symlink() && p.is_file() {
                    fs::copy(&p, stage.join(n))?;
                }
            }
        }
        let mut packages = vec![];
        for a in artifacts {
            let n = a["file"].as_str().context("invalid file")?;
            let p = stage.join(n);
            if self.arch_build() && p.exists() {
                ensure!(
                    a["sha256"] == build::checksum(&p)?,
                    "same package filename with different content"
                );
            }
            fs::copy(self.artifact_file(id, a)?, &p)?;
            ensure!(
                a["sha256"] == build::checksum(&p)?,
                "artifact checksum changed"
            );
            if self.arch_build() {
                let key = self.config["signing_key"]
                    .as_str()
                    .context("signing_key required")?;
                run(
                    Command::new("gpg")
                        .args(["--batch", "--yes", "--detach-sign", "-u", key])
                        .arg(&p),
                    &log,
                )?;
                run(
                    Command::new("gpg")
                        .args(["--batch", "--verify"])
                        .arg(stage.join(format!("{n}.sig")))
                        .arg(&p),
                    &log,
                )?;
                packages.push(n);
            }
        }
        if self.arch_build() {
            let db = format!("{}.db.tar.gz", self.name);
            let mut cmd = Command::new("repo-add");
            cmd.current_dir(&stage).args([
                "-s",
                "-k",
                self.config["signing_key"].as_str().unwrap(),
            ]);
            if stage.join(&db).exists() {
                cmd.arg("-v");
            }
            run(cmd.arg(&db).args(packages), &log)?;
            run(
                Command::new("gpg").current_dir(&stage).args([
                    "--batch",
                    "--verify",
                    &format!("{db}.sig"),
                    &db,
                ]),
                &log,
            )?;
        }
        let release = base.join(format!("{id}-{stamp}"));
        for a in artifacts {
            let pkg = a["source"].as_str().context("missing package base")?;
            current[pkg] = json!({"job":id,"files":artifacts.iter().filter(|entry| entry["source"]==pkg).collect::<Vec<_>>()});
        }
        fs::write(stage.join(".kiln-release"), current.to_string())?;
        self.validate_release(&stage)?;
        fs::rename(&stage, &release)?;
        self.switch(&release)?;
        self.db()?
            .execute("update jobs set published=1 where id=?", [id])?;
        Ok(json!({"path":url}))
    }
}

struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
