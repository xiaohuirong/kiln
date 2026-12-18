use super::*;

fn skeleton(src: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            skeleton(&entry.path(), &to.join(entry.file_name()))?;
        }
    }
    Ok(())
}
impl App {
    pub fn allowed(&self, k: &str, n: &str) -> bool {
        self.config[k]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == n))
    }
    pub fn workers(&self) -> u64 {
        self.config["workers"].as_u64().unwrap_or(1).clamp(1, 16)
    }
    pub fn hook_stage(
        &self,
        id: i64,
        work: &Path,
        deps: &Path,
        log: &fs::File,
        stage: &str,
    ) -> Result<()> {
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.current_dir(work).args(["-k", "10", "180"]);
        self.namespace(
            &mut cmd,
            Path::new(self.config["rootfs"].as_str().context("hook rootfs")?),
            work,
            deps,
            Some((stage, self.scheduled_version(id)?)),
        )?;
        self.execute(id, &mut cmd, log)
    }
    pub fn sandbox(&self, cmd: &mut Command, root: &Path, work: &Path, out: &Path) -> Result<()> {
        self.namespace(cmd, root, work, out, None)
    }
    fn namespace(
        &self,
        cmd: &mut Command,
        root: &Path,
        work: &Path,
        out: &Path,
        hook: Option<(&str, Option<String>)>,
    ) -> Result<()> {
        ensure!(
            root.is_absolute() && root.join("usr/bin/makepkg").is_file(),
            "invalid rootfs"
        );
        cmd.env_clear().env("PATH", "/usr/bin").args([
            "/usr/bin/bwrap",
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
        ]);
        let n = filename(work)?;
        if self.allowed("network", n) {
            cmd.args([
                "--share-net",
                "--ro-bind",
                "/etc/resolv.conf",
                "/etc/resolv.conf",
            ]);
        }
        let mirror = self.config["mirror_dir"].as_str();
        if self.allowed("compat", n) {
            ensure!(mirror.is_some(), "compat requires mirror_dir");
            if let Some((stage, _)) = &hook {
                cmd.args(["--setenv", "KILN_STAGE", stage]);
            }
            let r = recipe(work)?;
            if let Some(aur) = self.config["aur_cache"].as_str() {
                cmd.args(["--ro-bind", aur, "/aur"]);
            }
            if let Some((_, Some(version))) = &hook {
                cmd.args(["--setenv", "KILN_VERSION", version]);
            } else if hook.as_ref().is_none_or(|(stage, _)| *stage == "pre_build")
                && ((work.join("lilac.py").is_file()
                    && fs::read_to_string(work.join("lilac.py"))?.contains("_G.newver"))
                    || r["yaml"]["pre_build_script"]
                        .as_str()
                        .is_some_and(|s| s.contains("_G.newver")))
            {
                let v = self.check_recipe(n, &r, work)?;
                cmd.args([
                    "--setenv",
                    "KILN_VERSION",
                    v["versions"][0].as_str().context("no upstream version")?,
                ]);
            }
            cmd.args([
                "--setenv",
                "KILN_RECIPE",
                &r.to_string(),
                "--setenv",
                "KILN_HOOKS",
                include_str!("compat.py"),
                "--ro-bind",
                "/usr/bin/updpkgsums",
                "/tools/updpkgsums",
                "--setenv",
                "PATH",
                "/tools:/usr/bin",
            ]);
        }
        if let Some(m) = mirror {
            ensure!(Path::new(m).is_absolute(), "mirror_dir must be absolute");
            cmd.arg("--ro-bind")
                .arg(m)
                .arg("/mirror")
                .arg("--ro-bind")
                .arg(out)
                .arg("/deps");
            for key in ["pubring.gpg", "trustdb.gpg"] {
                cmd.arg("--ro-bind")
                    .arg(root.join("etc/pacman.d/gnupg").join(key))
                    .arg(format!("/keys/{key}"));
            }
            cmd.args(["--tmpfs", "/var"]);
            cmd.arg("--ro-bind").arg(root.join("etc")).arg("/config");
            ensure!(
                !root.join("etc/pacman.d/gnupg/private-keys-v1.d").exists(),
                "rootfs must not contain private keys"
            );
            for dir in ["usr", "var/lib/pacman/local"] {
                let upper = self.state.join("skeleton").join(dir);
                skeleton(&root.join(dir), &upper)?;
                cmd.arg("--overlay-src")
                    .arg(root.join(dir))
                    .arg("--overlay-src")
                    .arg(upper)
                    .arg("--tmp-overlay")
                    .arg(format!("/{dir}"));
            }
        } else {
            for dir in [
                "usr",
                "etc/makepkg.conf",
                "etc/makepkg.conf.d",
                "etc/pacman.conf",
                "etc/pacman.d/mirrorlist",
                "var/lib/pacman/local",
                "etc/ssl/certs",
            ] {
                let p = root.join(dir);
                if p.exists() {
                    cmd.arg("--ro-bind").arg(p).arg(format!("/{dir}"));
                }
            }
        }
        for dir in ["bin", "sbin", "lib", "lib64"] {
            cmd.args([
                "--symlink",
                if dir.contains("bin") {
                    "usr/bin"
                } else {
                    "usr/lib"
                },
                dir,
            ]);
        }
        cmd.args([
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--dir",
            "/tmp/home",
            "--ro-bind",
            "/etc/passwd",
            "/etc/passwd",
            "--ro-bind",
            "/etc/group",
            "/etc/group",
            "--setenv",
            "HOME",
            "/tmp/home",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--bind",
        ])
        .arg(work)
        .args(["/work", "--chdir", "/work"]);
        if mirror.is_some() {
            cmd.args(["/usr/bin/bash", "-c", include_str!("sandbox.sh")]);
        } else {
            cmd.args(["/usr/bin/makepkg", "--noconfirm", "--holdver", "--nosign"]);
        }
        Ok(())
    }
    pub fn execute(&self, id: i64, cmd: &mut Command, log: &fs::File) -> Result<()> {
        writeln!(
            &*log,
            "starting build in {}",
            cmd.get_current_dir().unwrap_or(Path::new(".")).display()
        )?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .spawn()?;
        self.monitor(id, &mut child)
    }
    pub fn monitor(&self, id: i64, child: &mut std::process::Child) -> Result<()> {
        loop {
            if let Some(s) = child.try_wait()? {
                ensure!(s.success(), "command failed: {s}");
                return Ok(());
            }
            if self.job(id).join("cancel").exists() {
                // GNU timeout propagates TERM to its process group and enforces its kill deadline.
                let _ = Command::new("/usr/bin/kill")
                    .args(["-TERM", &child.id().to_string()])
                    .status();
                child.wait()?;
                bail!("cancelled")
            }
            thread::sleep(Duration::from_millis(150));
        }
    }
    pub fn cancel(&self, id: i64) -> Result<V> {
        let c = self.db()?;
        let changed=c.execute("update jobs set status=case status when 'queued' then 'cancelled' else 'cancelling' end,finished=case when status='queued' then unixepoch() end where id=? and status in ('queued','running')",[id])?;
        ensure!(changed == 1, "job is not active");
        fs::write(self.job(id).join("cancel"), "")?;
        self.jobs(id)
    }
}
