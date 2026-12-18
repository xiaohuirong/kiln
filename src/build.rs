use super::*;
type Deps = std::collections::BTreeSet<(String, String)>;
// Follow runtime edges of all dependencies, but only the target's build edges.
fn local_deps(name: &str, graph: &V) -> Result<Deps> {
    let mut selected = Deps::new();
    let mut pending = vec![name.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(base) = pending.pop() {
        if !seen.insert(base.clone()) {
            continue;
        }
        for key in ["repo_depends", "repo_makedepends"] {
            if key == "repo_makedepends" && base != name {
                continue;
            }
            let Some(items) = graph[&base].get(key) else {
                continue;
            };
            for d in items.as_array().context("invalid repo dependency")? {
                let (dir, pkg) = if let Some(s) = d.as_str() {
                    (s, s)
                } else {
                    let obj = d
                        .as_object()
                        .filter(|m| m.len() == 1)
                        .context("expected pkgbase: pkgname")?;
                    let (k, v) = obj.iter().next().unwrap();
                    (k.as_str(), v.as_str().context("invalid split package")?)
                };
                ensure!(valid(dir) && valid(pkg), "invalid repo dependency");
                pending.push(dir.to_owned());
                selected.insert((dir.to_owned(), pkg.to_owned()));
            }
        }
    }
    Ok(selected)
}
fn stage_deps(name: &str, graph: &V, manifests: &[V], out: &Path, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    for (base, pkg) in local_deps(name, graph)? {
        let mut matches = manifests
            .iter()
            .filter(|m| m["source"] == base && m["pkgname"] == pkg);
        let m = matches
            .next()
            .with_context(|| format!("missing local dependency {base}/{pkg}"))?;
        ensure!(
            matches.next().is_none(),
            "ambiguous dependency {base}/{pkg}"
        );
        let file = m["file"].as_str().context("invalid manifest")?;
        fs::hard_link(out.join(file), dir.join(file))?;
    }
    Ok(())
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
pub fn package(n: &str) -> bool {
    n.ends_with(".pkg.tar.zst") || n.ends_with(".pkg.tar.xz")
}
pub fn checksum(p: &Path) -> Result<String> {
    let mut h = Sha256::new();
    std::io::copy(&mut fs::File::open(p)?, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}
impl App {
    pub fn arch_build(&self) -> bool {
        self.config["builder"] == "arch"
            || (self.config["builder"] == "plugin" && self.config["format"] == "arch")
    }
    fn build(&self, id: i64, log: &fs::File) -> Result<V> {
        let job = self.jobs(id)?;
        let dir = self.job(id);
        let out = dir.join("out");
        fs::create_dir(&out)?;
        let mut manifests = vec![];
        let mut graph = json!({});
        for pkg in job["plan"].as_array().context("invalid plan")? {
            let n = pkg.as_str().context("invalid name")?;
            let work = dir.join("source").join(n);
            let r = recipe(&work)?;
            graph[n] = r["yaml"].clone();
            let deps = dir.join("deps").join(n);
            if self.config["builder"] == "arch" {
                stage_deps(n, &graph, &manifests, &out, &deps)?;
            }
            writeln!(
                &*log,
                "==> {n} / {} / {}",
                self.arch, self.config["builder"]
            )?;
            if self.allowed("compat", n) {
                ensure!(
                    self.config["builder"] == "arch"
                        && self.config["rootfs"].is_string()
                        && (self.config["node"].is_null() || self.config["node"] == "local"),
                    "compat requires a local sandbox"
                );
                writeln!(&*log, "running isolated Lilac hooks")?;
            } else if r["python"] == true || r["hooks"] != json!([]) {
                writeln!(&*log, "snapshot mode: skipping lilac.py and {}", r["hooks"])?;
                ensure!(
                    self.config["allow_snapshot_hooks"] == true,
                    "{n}: Lilac hooks require explicit allow_snapshot_hooks for snapshot-only build"
                );
            }
            let mut cmd = Command::new("timeout");
            cmd.current_dir(&work).args([
                "-k",
                "30",
                &lilac::timeout(&r["yaml"], self.config["timeout"].as_u64().unwrap_or(3600))?
                    .to_string(),
            ]);
            let node = self.config["node"]
                .as_str()
                .filter(|_| self.config["builder"] == "arch");
            match self.config["builder"].as_str() {
                Some("archive") => {
                    cmd.arg("tar")
                        .arg("-czf")
                        .arg(out.join(format!("{n}.tar.gz")))
                        .arg(".");
                }
                Some("plugin") => {
                    let plugin = self.config["plugin"].as_str().context("missing plugin")?;
                    ensure!(
                        Path::new(plugin).is_absolute(),
                        "absolute plugin path required"
                    );
                    cmd.arg(plugin).arg(n).arg(&self.arch).arg(&out);
                }
                Some("arch") => {
                    ensure!(
                        node.is_some() || self.arch == std::env::consts::ARCH,
                        "use native worker or guest for {}",
                        self.arch
                    );
                    let default = format!("extra-{}", self.arch);
                    let prefix = lilac::profile(&self.config, &r["yaml"], &self.arch)?;
                    if lilac::options(&r["yaml"])? && node.is_none() {
                        lilac::apply_proxy(&work)?;
                    }
                    if node.is_some() {
                        ensure!(
                            prefix == default || self.allowed("profiles", &prefix),
                            "disabled worker profile {prefix}"
                        );
                    } else if let Some(root) = self.config["rootfs"].as_str() {
                        ensure!(prefix == default, "unsupported prefix for rootfs");
                        self.sandbox(&mut cmd, Path::new(root), &work, &deps)?;
                    } else {
                        cmd.arg(format!("/usr/bin/{prefix}-build")).args([
                            "-r",
                            "/var/lib/kiln-chroots",
                            "--",
                        ]);
                        for f in entries(&deps)? {
                            if package(filename(&f)?) {
                                cmd.arg("-I").arg(f);
                            }
                        }
                        cmd.args(["--", "--holdver"]);
                    }
                }
                _ => bail!("choose arch, archive or plugin"),
            }
            let prior = entries(&out)?;
            if let Some(node) = node {
                if self.allowed("compat", n) {
                    self.hook_stage(id, &work, &deps, log, "pre_build")?;
                }
                self.remote(id, node, &work, &deps, &mut cmd, log)
            } else {
                self.execute(id, &mut cmd, log)
            }
            .with_context(|| format!("build {n}"))?;
            if node.is_some() && self.allowed("compat", n) {
                self.hook_stage(id, &work, &deps, log, "post_build")?;
            }
            if self.arch_build() {
                for p in entries(&work)? {
                    let file = filename(&p)?;
                    if package(file) {
                        ensure!(
                            !p.is_symlink() && p.is_file() && !out.join(file).exists(),
                            "invalid output"
                        );
                        fs::copy(&p, out.join(file))?;
                    }
                }
            }
            let before = manifests.len();
            for f in entries(&out)? {
                let file = filename(&f)?;
                ensure!(
                    valid(file) && f.is_file() && !f.is_symlink(),
                    "invalid artifact {file}"
                );
                if prior.contains(&f) {
                    continue;
                }
                let mut pkgname = V::Null;
                let mut pkgver = V::Null;
                if self.arch_build() {
                    ensure!(package(file), "not an Arch package");
                    let info = Command::new("bsdtar")
                        .arg("-xOf")
                        .arg(&f)
                        .arg(".PKGINFO")
                        .output()?;
                    let s = String::from_utf8(info.stdout)?;
                    pkgver = json!(s.lines().find_map(|s| s.strip_prefix("pkgver = ")));
                    pkgname = json!(
                        s.lines()
                            .find_map(|s| s.strip_prefix("pkgname = "))
                            .filter(|s| valid(s))
                            .context("missing pkgname")?
                    );
                    ensure!(
                        info.status.success()
                            && s.lines()
                                .any(|l| l == "arch = any" || l == format!("arch = {}", self.arch)),
                        "invalid package architecture"
                    );
                }
                manifests.push(json!({"pkgver":pkgver,"pkgname":pkgname,"file":file,"size":f.metadata()?.len(),"sha256":checksum(&f)?,"source":n}));
            }
            ensure!(manifests.len() > before, "{n}: no artifacts");
        }
        Ok(json!(manifests))
    }
    pub fn publish(&self, id: i64) -> Result<V> {
        let job = self.jobs(id)?;
        ensure!(job["trial"] != true, "trial builds cannot be published");
        ensure!(job["status"] == "success", "build not successful");
        let base = self.state.join("mirror");
        fs::create_dir_all(&base)?;
        let url = format!("/mirror/{}/{}/", self.name, self.arch);
        if job["published"] == true {
            return Ok(json!({"path":url}));
        }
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
        let stage = base.join(format!("{id}-{stamp}.tmp"));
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
        for a in job["artifacts"].as_array().context("missing artifacts")? {
            let n = a["file"].as_str().context("invalid file")?;
            let p = stage.join(n);
            if self.arch_build() && p.exists() {
                ensure!(
                    a["sha256"] == checksum(&p)?,
                    "same package filename with different content"
                );
            }
            fs::copy(self.job(id).join("out").join(n), &p)?;
            ensure!(a["sha256"] == checksum(&p)?, "artifact checksum changed");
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
        self.validate_release(&stage)?;
        fs::rename(&stage, &release)?;
        self.switch(&release)?;
        self.db()?
            .execute("update jobs set published=1 where id=?", [id])?;
        Ok(json!({"path":url}))
    }
    fn next(&self) -> Result<bool> {
        let c = self.db()?;
        use rusqlite::OptionalExtension;
        let Some(id)=c.query_row("update jobs set status='running' where id=(select min(id) from jobs where status='queued' and (select paused=0 and ready=1 from node)) returning id",[],|r|r.get::<_,i64>(0)).optional()? else {return Ok(false)};
        let result = fs::File::create(self.job(id).join("log"))
            .map_err(anyhow::Error::from)
            .and_then(|f| self.build(id, &f));
        let (status, error, files) = match result {
            Ok(a) => ("success", String::new(), a),
            Err(e) => ("failed", format!("{e:#}"), json!([])),
        };
        c.execute(
            "update jobs set status=case when status='cancelling' then 'cancelled' else ? end,error=?,artifacts=?,finished=unixepoch() where id=?",
            params![status, error, files.to_string(), id],
        )?;
        if status == "success"
            && self.config["rebuild_dependents"] == true
            && let Err(e) = self.follow_build(id)
        {
            eprintln!("update_on_build: {e:#}");
        }
        Ok(true)
    }
    pub fn start(self: &Arc<Self>) {
        for _ in 0..self.workers() {
            let worker = self.clone();
            thread::spawn(move || {
                loop {
                    match worker.next() {
                        Ok(true) => continue,
                        Err(e) => eprintln!("worker: {e:#}"),
                        _ => {}
                    }
                    thread::sleep(Duration::from_millis(500))
                }
            });
        }
        if let Some(s) = self.config["interval"].as_u64().filter(|s| *s >= 60) {
            let app = self.clone();
            thread::spawn(move || {
                loop {
                    if app.config["git_url"].is_string() {
                        match app.sync() {
                            Ok(v) => eprintln!("sync: {v}"),
                            Err(e) => eprintln!("sync: {e:#}"),
                        }
                    }
                    if let Some(names) = app.config["watch"].as_array() {
                        for n in names.iter().filter_map(V::as_str) {
                            if let Err(e) = app.scheduled(n) {
                                eprintln!("watch {n}: {e:#}")
                            }
                        }
                    }
                    thread::sleep(Duration::from_secs(s));
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_install_requested_split_and_runtime_closure() {
        let graph = json!({
        "app":{"repo_depends":["a"],"repo_makedepends":[{"b":"b-tools"}]},
        "a":{"repo_depends":["c"],"repo_makedepends":["unused"]},
        "b":{"repo_depends":["c"]},"c":{},"unused":{}
        });
        let selected = local_deps("app", &graph).unwrap();
        assert_eq!(
            selected,
            [("a", "a"), ("b", "b-tools"), ("c", "c")]
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .into()
        );
        assert!(local_deps("app", &json!({"app":{"repo_depends":[{"a":"../bad"}]}})).is_err());
    }
}
