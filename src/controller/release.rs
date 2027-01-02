use crate::*;

#[cfg(test)]
struct TestToolEnv {
    gnupghome: Option<PathBuf>,
    repo_add_path: Option<PathBuf>,
}

#[cfg(test)]
std::thread_local! {
    static TEST_TOOL_ENV: std::cell::RefCell<TestToolEnv> = const {
        std::cell::RefCell::new(TestToolEnv {
            gnupghome: None,
            repo_add_path: None,
        })
    };
}

#[cfg(test)]
fn tool_command(program: &str) -> Command {
    TEST_TOOL_ENV.with(|env| {
        let env = env.borrow();
        let mut cmd = if program == "repo-add"
            && let Some(path) = env.repo_add_path.as_ref()
        {
            Command::new(path)
        } else {
            Command::new(program)
        };
        if let Some(dir) = env.gnupghome.as_ref() {
            cmd.env("GNUPGHOME", dir);
        }
        cmd
    })
}

#[cfg(not(test))]
fn tool_command(program: &str) -> Command {
    Command::new(program)
}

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
                    if id > 0 {
                        ids.push(id);
                    }
                    if target.as_ref() == Some(&p) {
                        current = (id > 0).then_some(id);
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
            let output = tool_command("gpg")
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

    pub fn release_detail(&self) -> Result<V> {
        let root = self.state.join("mirror");
        let current_dir = root.join("current");
        let current_target = fs::read_link(&current_dir).ok();
        let active = self.active_packages()?;
        let url = format!("/mirror/{}/{}/", self.name, self.arch);

        let mut packages = Vec::new();
        if let Some(map) = active.as_object() {
            for (pkgbase, entry) in map {
                let job_id = entry["job"].as_i64();
                let files: Vec<V> = entry["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|f| {
                        let fname = f["file"].as_str().unwrap_or("");
                        let fpath = current_dir.join(fname);
                        let sig_exists =
                            !fname.is_empty() && current_dir.join(format!("{fname}.sig")).is_file();
                        let mut item = f.clone();
                        item["present"] = json!(!fname.is_empty() && fpath.is_file());
                        item["signed"] = json!(sig_exists);
                        item
                    })
                    .collect();
                packages.push(json!({
                    "pkgbase": pkgbase,
                    "job": job_id,
                    "files": files,
                }));
            }
        }

        let mut mirror_files = Vec::new();
        let mut total_bytes: u64 = 0;
        if current_dir.is_dir() {
            for path in entries(&current_dir)? {
                let Ok(name) = filename(&path) else { continue };
                if name.starts_with('.') || path.is_symlink() || !path.is_file() {
                    continue;
                }
                let size = path.metadata().map(|m| m.len()).unwrap_or(0);
                total_bytes += size;
                mirror_files.push(json!({
                    "name": name,
                    "size": size,
                    "is_db": name.contains(".db") || name.contains(".files"),
                    "is_sig": name.ends_with(".sig"),
                    "is_package": build::package(name),
                }));
            }
        }

        let db = self.db()?;
        let mut pending_publish = Vec::new();
        {
            let mut q = db.prepare(
                "select id,name,created,finished,artifacts from jobs
                 where status='success' and published=0 and id not in (select job from trials)
                 order by id desc limit 30",
            )?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let artifacts: V =
                    serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(json!([]));
                pending_publish.push(json!({
                    "id": r.get::<_, i64>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "created": r.get::<_, i64>(2)?,
                    "finished": r.get::<_, Option<i64>>(3)?,
                    "artifacts": artifacts,
                }));
            }
        }

        let mut generations = Vec::new();
        if root.is_dir() {
            let mut raw_gens = Vec::new();
            for p in entries(&root)? {
                if !p.is_dir() || p.is_symlink() {
                    continue;
                }
                let Ok(name) = filename(&p) else { continue };
                if let Some((i, t)) = name.split_once('-')
                    && let (Ok(id), Ok(ts_ns)) = (i.parse::<i64>(), t.parse::<u128>())
                {
                    let is_active = current_target.as_ref() == Some(&p);
                    let meta: V = fs::read(p.join(".kiln-release"))
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                        .unwrap_or_else(|| json!({}));
                    let pkg_count = meta.as_object().map_or(0, |m| m.len());
                    let gen_bytes: u64 = entries(&p)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|f| !f.is_symlink() && f.is_file())
                        .filter_map(|f| f.metadata().ok().map(|m| m.len()))
                        .sum();
                    let job_name: Option<String> = if id > 0 {
                        use rusqlite::OptionalExtension;
                        db.query_row("select name from jobs where id=?", [id], |r| r.get(0))
                            .optional()
                            .unwrap_or(None)
                    } else {
                        None
                    };
                    let job_published: bool = if id > 0 {
                        use rusqlite::OptionalExtension;
                        db.query_row("select published from jobs where id=?", [id], |r| r.get(0))
                            .optional()
                            .unwrap_or(None)
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    raw_gens.push((
                        ts_ns,
                        id,
                        json!({
                            "id": id,
                            "timestamp": (ts_ns / 1_000_000_000) as i64,
                            "active": is_active,
                            "activatable": id > 0 && job_published && !is_active,
                            "package": job_name,
                            "package_count": pkg_count,
                            "total_bytes": gen_bytes,
                        }),
                    ));
                }
            }
            raw_gens.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            generations = raw_gens.into_iter().map(|(_, _, v)| v).collect();
        }

        let current = self.releases()?["current"].clone();
        Ok(json!({
            "repo": self.name,
            "arch": self.arch,
            "mirror_url": url,
            "publish_mode": self.config["publish"].as_str().unwrap_or("auto"),
            "signing_key": self.config["signing_key"].as_str(),
            "current": current,
            "total_bytes": total_bytes,
            "packages": packages,
            "pending_publish": pending_publish,
            "generations": generations,
            "mirror_files": mirror_files,
        }))
    }

    pub fn unpublish_package(&self, pkgbase: &str) -> Result<V> {
        ensure!(valid(pkgbase), "invalid package name");
        let _lock = self
            .publish_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("publisher unavailable"))?;
        let mut current = self.active_packages()?;
        let removed_entry = current
            .as_object_mut()
            .context("invalid release metadata")?
            .remove(pkgbase)
            .with_context(|| format!("package {pkgbase} is not published"))?;
        let removed_job = removed_entry["job"].as_i64();
        let base = self.state.join("mirror");
        let cur_dir = base.join("current");
        ensure!(cur_dir.is_dir(), "no active release");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let stage = base.join(format!("0-{stamp}.tmp"));
        let _cleanup = Staging(stage.clone());
        fs::create_dir(&stage)?;
        let log = self.service_log(logs::Component::Publisher)?;
        let remaining_pkgs = self.copy_active_files(
            &cur_dir,
            &stage,
            &current,
            &std::collections::BTreeSet::new(),
        )?;
        if self.arch_build() && !remaining_pkgs.is_empty() {
            let key = self.config["signing_key"]
                .as_str()
                .filter(|k| !k.is_empty())
                .context("signing_key required")?;
            let db_file = format!("{}.db.tar.gz", self.name);
            run(
                tool_command("repo-add")
                    .current_dir(&stage)
                    .args(["-s", "-k", key, &db_file])
                    .args(&remaining_pkgs),
                &log,
            )?;
            self.validate_release(&stage)?;
        }
        fs::write(stage.join(".kiln-release"), current.to_string())?;
        let release = base.join(format!("0-{stamp}"));
        fs::rename(&stage, &release)?;
        self.switch(&release)?;
        let db = self.db()?;
        db.execute(
            "update managed_jobs set automatic=0 where job in (select id from jobs where name=?)",
            [pkgbase],
        )?;
        if let Some(job_id) = removed_job {
            db.execute("update jobs set published=0 where id=?", [job_id])?;
        }
        let _ = self.service_event(
            logs::Component::Publisher,
            json!({"event": "unpublish", "package": pkgbase, "job": removed_job}),
        );
        self.release_detail()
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
        let current = self.state.join("mirror/current");
        let path = current.join(".kiln-release");
        match fs::read(&path) {
            Ok(bytes) => {
                let parsed: V = serde_json::from_slice(&bytes)?;
                ensure!(parsed.is_object(), "invalid release metadata");
                return Ok(parsed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.legacy_db_packages(&current)
    }

    fn copy_active_files(
        &self,
        cur_dir: &Path,
        stage: &Path,
        manifest: &V,
        exclude_bases: &std::collections::BTreeSet<&str>,
    ) -> Result<std::collections::BTreeSet<String>> {
        let mut pkgs = std::collections::BTreeSet::new();
        let mut copied = std::collections::BTreeSet::new();
        if !cur_dir.is_dir() {
            return Ok(pkgs);
        }
        let map = manifest.as_object().context("invalid release metadata")?;
        for (pkgbase, entry) in map {
            if exclude_bases.contains(pkgbase.as_str()) {
                continue;
            }
            for item in entry["files"].as_array().into_iter().flatten() {
                let Some(name) = item["file"].as_str() else {
                    continue;
                };
                ensure!(valid(name), "unsafe filename in release metadata: {name}");
                if !copied.insert(name.to_owned()) {
                    continue;
                }
                let src = cur_dir.join(name);
                ensure!(
                    src.symlink_metadata().is_ok_and(|m| m.is_file()),
                    "missing active package file {name}"
                );
                fs::copy(&src, stage.join(name))?;
                if self.arch_build() {
                    let sig_name = format!("{name}.sig");
                    let sig_src = cur_dir.join(&sig_name);
                    ensure!(
                        sig_src.symlink_metadata().is_ok_and(|m| m.is_file()),
                        "missing active package signature {sig_name}"
                    );
                    fs::copy(&sig_src, stage.join(&sig_name))?;
                    if build::package(name) {
                        pkgs.insert(name.to_owned());
                    }
                }
            }
        }
        Ok(pkgs)
    }

    fn legacy_db_packages(&self, dir: &Path) -> Result<V> {
        if !self.arch_build() {
            return Ok(json!({}));
        }
        let db = dir.join(format!("{}.db", self.name));
        if !db.is_file() {
            return Ok(json!({}));
        }
        let out = Command::new("bsdtar")
            .arg("-xOf")
            .arg(&db)
            .arg("*/desc")
            .output()?;
        if !out.status.success() {
            return Ok(json!({}));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut grouped = std::collections::BTreeMap::<String, Vec<V>>::new();
        for block in text.split("%FILENAME%\n").skip(1) {
            let field = |tag: &str| {
                block
                    .split_once(tag)
                    .and_then(|(_, rest)| rest.lines().next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            let Some(file) = block.lines().next().map(str::trim).filter(|s| valid(s)) else {
                continue;
            };
            let pkgname = field("%NAME%\n").unwrap_or(file);
            let pkgbase = field("%BASE%\n").unwrap_or(pkgname);
            let pkgver = field("%VERSION%\n");
            let sha256 = field("%SHA256SUM%\n");
            let size = field("%CSIZE%\n")
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| dir.join(file).metadata().ok().map(|m| m.len()));
            grouped.entry(pkgbase.to_owned()).or_default().push(json!({
                "file": file,
                "pkgname": pkgname,
                "pkgver": pkgver,
                "size": size,
                "sha256": sha256,
                "source": pkgbase,
            }));
        }
        let mut map = serde_json::Map::new();
        for (base, files) in grouped {
            map.insert(base, json!({"job": V::Null, "files": files}));
        }
        Ok(V::Object(map))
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
        let mut replacing = std::collections::BTreeSet::new();
        for a in artifacts {
            let pkg = a["source"].as_str().context("missing package base")?;
            ensure!(
                current[pkg]["job"]
                    .as_i64()
                    .is_none_or(|previous| previous <= id),
                "package {pkg} already has a newer published build"
            );
            replacing.insert(pkg);
        }
        let stage = base.join(format!("{id}-{stamp}.tmp"));
        let _cleanup = Staging(stage.clone());
        fs::create_dir(&stage).context("incomplete release, inspect staging directory")?;
        let log = fs::OpenOptions::new()
            .append(true)
            .open(self.job(id).join("log"))?;
        let cur_dir = base.join("current");
        let mut packages = self.copy_active_files(&cur_dir, &stage, &current, &replacing)?;
        for a in artifacts {
            let n = a["file"].as_str().context("invalid file")?;
            ensure!(valid(n), "invalid file");
            let p = stage.join(n);
            if self.arch_build() {
                for existing in [&p, &cur_dir.join(n)] {
                    if existing.symlink_metadata().is_ok_and(|m| m.is_file()) {
                        ensure!(
                            a["sha256"] == build::checksum(existing)?,
                            "same package filename with different content"
                        );
                    }
                }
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
                    tool_command("gpg")
                        .args(["--batch", "--yes", "--detach-sign", "-u", key])
                        .arg(&p),
                    &log,
                )?;
                run(
                    tool_command("gpg")
                        .args(["--batch", "--verify"])
                        .arg(stage.join(format!("{n}.sig")))
                        .arg(&p),
                    &log,
                )?;
                if build::package(n) {
                    packages.insert(n.to_owned());
                }
            }
        }
        if self.arch_build() {
            ensure!(!packages.is_empty(), "no packages to publish");
            let db = format!("{}.db.tar.gz", self.name);
            let key = self.config["signing_key"]
                .as_str()
                .context("signing_key required")?;
            run(
                tool_command("repo-add")
                    .current_dir(&stage)
                    .args(["-s", "-k", key, &db])
                    .args(&packages),
                &log,
            )?;
            run(
                tool_command("gpg").current_dir(&stage).args([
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;

    struct TestDir(PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ToolEnvGuard;
    impl Drop for ToolEnvGuard {
        fn drop(&mut self) {
            let _ = tool_command("gpgconf")
                .args(["--kill", "gpg-agent"])
                .output();
            TEST_TOOL_ENV.with(|env| {
                let mut env = env.borrow_mut();
                env.gnupghome = None;
                env.repo_add_path = None;
            });
        }
    }

    const REPO_ADD_STUB: &str = r#"#!/usr/bin/env python3
import hashlib
import io
import os
import subprocess
import sys
import tarfile

args = sys.argv[1:]
sign = False
key = None
positional = []
i = 0
while i < len(args):
    arg = args[i]
    if arg in ("-s", "--sign"):
        sign = True
    elif arg in ("-k", "--key"):
        i += 1
        key = args[i]
    elif arg in ("-v", "--verify", "-q", "--quiet", "-R", "--remove", "-n", "--new", "-p", "--prevent-downgrade"):
        pass
    elif arg.startswith("-"):
        sys.exit(f"unsupported option: {arg}")
    else:
        positional.append(arg)
    i += 1

if len(positional) < 2:
    sys.exit("usage: repo-add [options] <db> <pkg>...")

db_path = positional[0]
pkg_paths = positional[1:]

entries = {}
for pkg_path in pkg_paths:
    proc = subprocess.run(
        ["bsdtar", "-xOf", pkg_path, ".PKGINFO"],
        check=True,
        capture_output=True,
        text=True,
    )
    meta = {}
    for line in proc.stdout.splitlines():
        if " = " in line:
            k, v = line.split(" = ", 1)
            meta.setdefault(k.strip(), v.strip())
    pkgname = meta["pkgname"]
    pkgbase = meta.get("pkgbase", pkgname)
    pkgver = meta["pkgver"]
    filename = os.path.basename(pkg_path)
    with open(pkg_path, "rb") as f:
        data = f.read()
    sha256 = hashlib.sha256(data).hexdigest()
    csize = len(data)
    desc = (
        f"%FILENAME%\n{filename}\n\n"
        f"%NAME%\n{pkgname}\n\n"
        f"%BASE%\n{pkgbase}\n\n"
        f"%VERSION%\n{pkgver}\n\n"
        f"%CSIZE%\n{csize}\n\n"
        f"%SHA256SUM%\n{sha256}\n\n"
    ).encode("utf-8")
    entries[pkgname] = (f"{pkgname}-{pkgver}/desc", desc)

def write_archive(path, items):
    with tarfile.open(path, "w:gz") as tf:
        for member_name, content in items:
            info = tarfile.TarInfo(name=member_name)
            info.size = len(content)
            info.mode = 0o644
            tf.addfile(info, io.BytesIO(content))

def symlink_force(target, link_path):
    if os.path.lexists(link_path):
        os.unlink(link_path)
    os.symlink(target, link_path)

write_archive(db_path, sorted(entries.values()))
if db_path.endswith(".db.tar.gz"):
    stem = db_path[: -len(".db.tar.gz")]
    db_link = f"{stem}.db"
    files_path = f"{stem}.files.tar.gz"
    files_link = f"{stem}.files"
else:
    db_link = None
    files_path = None
    files_link = None

if db_link:
    symlink_force(os.path.basename(db_path), db_link)
if files_path:
    write_archive(files_path, sorted(entries.values()))
    symlink_force(os.path.basename(files_path), files_link)

if sign:
    def gpg_sign(target_file):
        cmd = ["gpg", "--batch", "--yes", "--detach-sign"]
        if key:
            cmd.extend(["-u", key])
        cmd.append(target_file)
        subprocess.run(cmd, check=True)

    gpg_sign(db_path)
    if db_link:
        symlink_force(os.path.basename(f"{db_path}.sig"), f"{db_link}.sig")
    if files_path:
        gpg_sign(files_path)
        symlink_force(os.path.basename(f"{files_path}.sig"), f"{files_link}.sig")
"#;

    fn temp_dir(prefix: &str) -> Result<TestDir> {
        let dir = std::env::temp_dir().join(format!(
            "kiln-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir_all(&dir)?;
        Ok(TestDir(dir))
    }

    fn install_repo_add_stub(root: &Path) -> Result<PathBuf> {
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir)?;
        let stub = bin_dir.join("repo-add");
        fs::write(&stub, REPO_ADD_STUB)?;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;
        Ok(stub)
    }

    fn system_repo_add_available() -> bool {
        Command::new("repo-add")
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    fn setup_test_tools(root: &Path, force_stub: bool) -> Result<(ToolEnvGuard, String)> {
        let gnupg = root.join("gnupg");
        fs::create_dir_all(&gnupg)?;
        fs::set_permissions(&gnupg, fs::Permissions::from_mode(0o700))?;
        let repo_add_path = if force_stub || !system_repo_add_available() {
            Some(install_repo_add_stub(root)?)
        } else {
            None
        };
        TEST_TOOL_ENV.with(|env| {
            let mut env = env.borrow_mut();
            env.gnupghome = Some(gnupg.clone());
            env.repo_add_path = repo_add_path;
        });
        let guard = ToolEnvGuard;
        let keygen = tool_command("gpg")
            .args([
                "--batch",
                "--pinentry-mode",
                "loopback",
                "--passphrase",
                "",
                "--quick-generate-key",
                "Kiln Release Test <kiln@example.invalid>",
                "default",
                "default",
                "never",
            ])
            .output()?;
        ensure!(
            keygen.status.success(),
            "gpg keygen failed: {}",
            String::from_utf8_lossy(&keygen.stderr)
        );
        let list = tool_command("gpg")
            .args(["--batch", "--with-colons", "--list-secret-keys"])
            .output()?;
        ensure!(list.status.success(), "gpg list-secret-keys failed");
        let fpr = String::from_utf8_lossy(&list.stdout)
            .lines()
            .find_map(|line| {
                let mut fields = line.split(':');
                if fields.next() == Some("fpr") {
                    fields.nth(8).filter(|s| !s.is_empty()).map(str::to_owned)
                } else {
                    None
                }
            })
            .context("missing generated gpg fingerprint")?;
        Ok((guard, fpr))
    }

    fn init_test_app(root: &Path, signing_key: &str) -> Result<App> {
        let sources = root.join("sources");
        let state = root.join("state");
        fs::create_dir_all(&sources)?;
        fs::create_dir_all(&state)?;
        let app = App {
            root: sources,
            source_state: state.clone(),
            state,
            config_path: PathBuf::new(),
            config: json!({
                "builder": "arch",
                "signing_key": signing_key,
            }),
            token: String::new(),
            agent: String::new(),
            reader: String::new(),
            arch: "x86_64".into(),
            name: "testrepo".into(),
            publish_lock: Default::default(),
            source_locks: Default::default(),
        };
        app.db()?.execute_batch(
            "create table if not exists revisions(job integer primary key,rev text);
             create table if not exists checks(job integer primary key,versions text);
             create table if not exists trials(job integer primary key);
             create table if not exists external_builds(job integer not null,package text not null,external integer not null,primary key(job,package));
             create table if not exists jobs(id integer primary key autoincrement,name text,status text,created integer default(unixepoch()),finished integer,digest text,plan text,error text default '',artifacts text default '[]',published integer default 0);",
        )?;
        build_manager::initialize(&app)?;
        Ok(app)
    }

    fn create_arch_pkg(
        out_dir: &Path,
        pkgbase: &str,
        pkgname: &str,
        pkgver: &str,
        payload: &str,
    ) -> Result<(String, String, u64)> {
        let stage = out_dir.join(format!(".pkgstage-{pkgname}-{pkgver}"));
        fs::create_dir_all(&stage)?;
        let filename = format!("{pkgname}-{pkgver}-x86_64.pkg.tar.zst");
        let pkginfo = format!(
            "pkgname = {pkgname}\n\
             pkgbase = {pkgbase}\n\
             pkgver = {pkgver}\n\
             pkgdesc = test package {pkgname}\n\
             builddate = 1700000000\n\
             packager = Kiln Test <kiln@example.invalid>\n\
             size = {}\n\
             arch = x86_64\n",
            payload.len()
        );
        fs::write(stage.join(".PKGINFO"), pkginfo)?;
        fs::write(stage.join("payload.txt"), payload)?;
        let pkg_path = out_dir.join(&filename);
        let status = Command::new("bsdtar")
            .args(["--zstd", "-cf"])
            .arg(&pkg_path)
            .arg("-C")
            .arg(&stage)
            .args([".PKGINFO", "payload.txt"])
            .status()?;
        let _ = fs::remove_dir_all(&stage);
        ensure!(status.success(), "bsdtar failed creating {filename}");
        let sha = build::checksum(&pkg_path)?;
        let size = pkg_path.metadata()?.len();
        Ok((filename, sha, size))
    }

    fn insert_success_job(
        app: &App,
        pkgbase: &str,
        pkgname: &str,
        pkgver: &str,
        payload: &str,
    ) -> Result<(i64, String)> {
        let db = app.db()?;
        db.execute(
            "insert into jobs(name,status,digest,plan,artifacts,published) values(?,'success','d','[]','[]',0)",
            [pkgbase],
        )?;
        let id = db.last_insert_rowid();
        let job_dir = app.job(id);
        let out_dir = job_dir.join("out");
        fs::create_dir_all(&out_dir)?;
        fs::write(job_dir.join("log"), "")?;
        let (file, sha, size) = create_arch_pkg(&out_dir, pkgbase, pkgname, pkgver, payload)?;
        let artifacts = json!([{
            "file": file,
            "pkgname": pkgname,
            "pkgver": pkgver,
            "size": size,
            "sha256": sha,
            "source": pkgbase,
        }]);
        db.execute(
            "update jobs set artifacts=? where id=?",
            params![artifacts.to_string(), id],
        )?;
        Ok((id, file))
    }

    fn db_filenames(dir: &Path, repo_name: &str) -> Result<BTreeSet<String>> {
        let db_path = dir.join(format!("{repo_name}.db.tar.gz"));
        let out = Command::new("bsdtar")
            .arg("-xOf")
            .arg(&db_path)
            .arg("*/desc")
            .output()?;
        ensure!(out.status.success(), "bsdtar failed reading repo db");
        let text = String::from_utf8(out.stdout)?;
        Ok(text
            .split("%FILENAME%\n")
            .skip(1)
            .filter_map(|part| part.lines().next().map(str::to_owned))
            .collect())
    }

    fn run_publish_unpublish_reflow_scenario(prefix: &str, force_stub: bool) -> Result<()> {
        let root = temp_dir(prefix)?;
        let (_tools, key) = setup_test_tools(&root.0, force_stub)?;
        let app = init_test_app(&root.0, &key)?;

        // Publish pkg-a v1, then pkg-a v2, then pkg-b v1.
        let (job_a1, file_a1) = insert_success_job(&app, "pkg-a", "pkg-a", "1.0-1", "a-v1")?;
        app.publish(job_a1)?;

        let (job_a2, file_a2) = insert_success_job(&app, "pkg-a", "pkg-a", "2.0-1", "a-v2")?;
        app.publish(job_a2)?;

        // v2 generation must NOT retain pkg-a v1 package or signature.
        let cur = app.state.join("mirror/current");
        assert!(cur.join(&file_a2).is_file());
        assert!(cur.join(format!("{file_a2}.sig")).is_file());
        assert!(!cur.join(&file_a1).exists());
        assert!(!cur.join(format!("{file_a1}.sig")).exists());
        assert_eq!(
            db_filenames(&cur, &app.name)?,
            BTreeSet::from([file_a2.clone()])
        );

        let (job_b1, file_b1) = insert_success_job(&app, "pkg-b", "pkg-b", "1.0-1", "b-v1")?;
        app.publish(job_b1)?;
        assert_eq!(
            db_filenames(&cur, &app.name)?,
            BTreeSet::from([file_a2.clone(), file_b1.clone()])
        );

        // Even if a stale old package file lingered in current from a legacy release,
        // unpublishing pkg-a must copy strictly from the remaining active manifest.
        let stale_dir = fs::read_link(&cur)?;
        let (stale_file, _, _) = create_arch_pkg(&stale_dir, "pkg-a", "pkg-a", "0.9-1", "a-v0.9")?;
        assert!(cur.join(&stale_file).is_file());

        // Unpublish pkg-a: only pkg-b remains in directory, repo db, and active manifest.
        app.unpublish_package("pkg-a")?;
        assert!(cur.join(&file_b1).is_file());
        assert!(cur.join(format!("{file_b1}.sig")).is_file());
        assert!(!cur.join(&file_a1).exists());
        assert!(!cur.join(format!("{file_a1}.sig")).exists());
        assert!(!cur.join(&file_a2).exists());
        assert!(!cur.join(format!("{file_a2}.sig")).exists());
        assert!(!cur.join(&stale_file).exists());
        assert_eq!(
            db_filenames(&cur, &app.name)?,
            BTreeSet::from([file_b1.clone()])
        );
        let active_after_a = app.active_packages()?;
        let active_keys: BTreeSet<_> = active_after_a
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(active_keys, BTreeSet::from(["pkg-b".to_string()]));

        // Unpublish pkg-b: repo becomes empty, .kiln-release is {}, and re-querying does not resurrect.
        app.unpublish_package("pkg-b")?;
        assert!(!cur.join(&file_b1).exists());
        assert!(!cur.join(format!("{file_b1}.sig")).exists());
        assert!(!cur.join(format!("{}.db.tar.gz", app.name)).exists());
        let manifest_text = fs::read_to_string(cur.join(".kiln-release"))?;
        assert_eq!(serde_json::from_str::<V>(&manifest_text)?, json!({}));
        assert_eq!(app.active_packages()?, json!({}));

        // Even if a legacy .db somehow coexisted with an explicit empty .kiln-release ({}),
        // active_packages() must trust .kiln-release and NOT resurrect packages from .db.
        let empty_gen = fs::read_link(&cur)?;
        let (ghost_file, _, _) = create_arch_pkg(&empty_gen, "ghost", "ghost", "1.0-1", "ghost")?;
        let out = tool_command("repo-add")
            .current_dir(&empty_gen)
            .args([format!("{}.db.tar.gz", app.name), ghost_file])
            .output()?;
        ensure!(
            out.status.success(),
            "repo-add failed creating ghost db: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(app.active_packages()?, json!({}));

        Ok(())
    }

    #[test]
    fn publish_and_unpublish_avoid_old_version_reflow_and_empty_manifest_resurrection() -> Result<()>
    {
        run_publish_unpublish_reflow_scenario("release-reflow", false)
    }

    #[test]
    fn publish_and_unpublish_works_with_repo_add_stub() -> Result<()> {
        run_publish_unpublish_reflow_scenario("release-reflow-stub", true)
    }

    #[test]
    fn active_packages_falls_back_to_legacy_db_when_manifest_missing() -> Result<()> {
        let root = temp_dir("release-legacy")?;
        let (_tools, key) = setup_test_tools(&root.0, false)?;
        let app = init_test_app(&root.0, &key)?;

        let legacy_gen = app.state.join("mirror/1-1000");
        fs::create_dir_all(&legacy_gen)?;
        let (pkg_file, sha, _) =
            create_arch_pkg(&legacy_gen, "legacy-pkg", "legacy-pkg", "1.2-1", "legacy")?;
        let out = tool_command("repo-add")
            .current_dir(&legacy_gen)
            .args([format!("{}.db.tar.gz", app.name), pkg_file.clone()])
            .output()?;
        ensure!(
            out.status.success(),
            "repo-add failed for legacy repo: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!legacy_gen.join(".kiln-release").exists());
        app.switch(&legacy_gen)?;

        let active = app.active_packages()?;
        let entry = &active["legacy-pkg"];
        assert!(entry.is_object(), "expected legacy-pkg entry in {active}");
        assert!(entry["job"].is_null());
        let files = entry["files"].as_array().context("missing files array")?;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["file"], pkg_file);
        assert_eq!(files[0]["pkgname"], "legacy-pkg");
        assert_eq!(files[0]["pkgver"], "1.2-1");
        assert_eq!(files[0]["sha256"], sha);
        assert_eq!(files[0]["source"], "legacy-pkg");

        Ok(())
    }
}
