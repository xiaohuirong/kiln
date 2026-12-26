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
        let mut skip_files = std::collections::BTreeSet::<String>::new();
        for f in removed_entry["files"].as_array().into_iter().flatten() {
            if let Some(name) = f["file"].as_str() {
                skip_files.insert(name.to_owned());
                skip_files.insert(format!("{name}.sig"));
            }
        }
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
        let mut remaining_pkgs = Vec::new();
        for p in entries(&cur_dir)? {
            let n = filename(&p)?;
            if p.is_symlink() || !p.is_file() || n.starts_with('.') || skip_files.contains(n) {
                continue;
            }
            if self.arch_build()
                && (n.starts_with(&format!("{}.db", self.name))
                    || n.starts_with(&format!("{}.files", self.name)))
            {
                continue;
            }
            fs::copy(&p, stage.join(n))?;
            if self.arch_build() && build::package(n) {
                remaining_pkgs.push(n.to_owned());
            }
        }
        if self.arch_build() && !remaining_pkgs.is_empty() {
            let key = self.config["signing_key"]
                .as_str()
                .filter(|k| !k.is_empty())
                .context("signing_key required")?;
            let db_file = format!("{}.db.tar.gz", self.name);
            run(
                Command::new("repo-add")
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
                if parsed.as_object().is_some_and(|m| !m.is_empty()) {
                    return Ok(parsed);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.legacy_db_packages(&current)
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
