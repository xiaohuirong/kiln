use crate::*;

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
#[derive(Debug)]
pub struct ProcessExit(pub std::process::ExitStatus);

impl std::fmt::Display for ProcessExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command failed: {}", self.0)
    }
}

impl std::error::Error for ProcessExit {}

impl App {
    pub fn allowed(&self, k: &str, n: &str) -> bool {
        self.config[k]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == n))
    }
    pub fn compat_enabled(&self, n: &str, info: &V) -> bool {
        if let Some(list) = self.config["compat"].as_array()
            && !list.is_empty()
        {
            return list.iter().any(|v| v == n);
        }
        let has_hooks =
            info["python"] == true || info["hooks"].as_array().is_some_and(|h| !h.is_empty());
        has_hooks
            && self.config["builder"] == "arch"
            && self.config["rootfs"].is_string()
            && self.config["mirror_dir"].is_string()
    }
    pub fn workers(&self) -> u64 {
        self.config["workers"].as_u64().unwrap_or(1).clamp(1, 16)
    }
    pub fn prepare_update(
        &self,
        work: &Path,
        version: Option<&str>,
        log: &fs::File,
    ) -> Result<(String, V)> {
        let pins = self.update_recipe_stage(work, "prepare_update", version, log)?;
        let version = work.join(".kiln-prepared-version");
        ensure!(
            version.symlink_metadata()?.is_file(),
            "invalid prepared version"
        );
        let value = fs::read_to_string(&version)?;
        fs::remove_file(version)?;
        Ok((value.trim().to_owned(), pins))
    }

    pub fn probe_git_sources(&self, work: &Path, log: &fs::File) -> Result<V> {
        self.update_recipe_stage(work, "probe_git", None, log)
    }

    fn update_recipe_stage(
        &self,
        work: &Path,
        stage: &str,
        version: Option<&str>,
        log: &fs::File,
    ) -> Result<V> {
        let manifest = work.join(".kiln-git-sources.json");
        ensure!(
            manifest
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && work
                    .join(".kiln-prepared-version")
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "reserved recipe filename"
        );
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.current_dir(work).args(["-k", "10", "180"]);
        self.namespace(
            &mut cmd,
            Path::new(
                self.config["rootfs"]
                    .as_str()
                    .context("update rootfs required")?,
            ),
            work,
            work,
            Some((stage, version.map(str::to_owned))),
        )?;
        let status = cmd
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .status()?;
        ensure!(status.success(), "recipe preparation failed: {status}");
        ensure!(
            manifest.symlink_metadata()?.is_file(),
            "invalid Git source manifest"
        );
        let pins = serde_json::from_reader(fs::File::open(&manifest)?.take(1_048_576))?;
        recipes::pkgbuild::validate_pins(&pins)?;
        fs::remove_file(manifest)?;
        Ok(pins)
    }

    pub fn prepared_build(
        &self,
        cmd: &mut Command,
        root: &Path,
        work: &Path,
        deps: &Path,
    ) -> Result<()> {
        self.namespace(cmd, root, work, deps, Some(("build_prepared", None)))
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
        if self.config["network_isolation"] != true || self.allowed("network", n) {
            cmd.arg("--share-net");
            if Path::new("/etc/resolv.conf").exists() {
                cmd.args(["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf"]);
            }
        }
        let mirror = self.config["mirror_dir"].as_str();
        let preparing = hook
            .as_ref()
            .is_some_and(|(stage, _)| matches!(*stage, "prepare_update" | "probe_git"));
        let r = recipe(work)?;
        let compat = self.compat_enabled(n, &r);
        if compat || preparing {
            ensure!(mirror.is_some(), "compat requires mirror_dir");
            if let Some((stage, _)) = &hook {
                cmd.args(["--setenv", "KILN_STAGE", stage]);
            }
            if compat {
                cmd.args(["--setenv", "KILN_RUN_LILAC", "1"]);
            }
            if let Some(aur) = self.config["aur_cache"].as_str() {
                cmd.args(["--ro-bind", aur, "/aur"]);
            }
            if let Some((_, Some(version))) = &hook {
                cmd.args(["--setenv", "KILN_VERSION", version]);
            } else if hook.as_ref().is_none_or(|(stage, _)| *stage == "pre_build")
                && lilac::uses_new_version(&r, work)?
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
                include_str!("../recipes/compat.py"),
            ]);
            if preparing {
                let targets = self.config["targets"]
                    .as_object()
                    .map(|targets| targets.keys().collect::<Vec<_>>())
                    .unwrap_or_default();
                cmd.args([
                    "--setenv",
                    "KILN_PKGBUILD_INFO",
                    recipes::pkgbuild::INFO_SCRIPT,
                    "--setenv",
                    "KILN_PIN_GIT",
                    recipes::pkgbuild::PIN_SCRIPT,
                    "--setenv",
                    "KILN_TARGET_ARCHES",
                    &json!(targets).to_string(),
                ]);
            }
            if compat {
                cmd.args([
                    "--ro-bind",
                    "/usr/bin/updpkgsums",
                    "/tools/updpkgsums",
                    "--setenv",
                    "PATH",
                    "/tools:/usr/bin",
                ]);
            }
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
                return if s.success() {
                    Ok(())
                } else {
                    Err(ProcessExit(s).into())
                };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(config: V) -> App {
        App {
            root: PathBuf::new(),
            state: PathBuf::new(),
            source_state: PathBuf::new(),
            config_path: PathBuf::new(),
            config,
            token: String::new(),
            agent: String::new(),
            reader: String::new(),
            arch: "x86_64".into(),
            name: "test".into(),
            publish_lock: Default::default(),
            source_locks: Default::default(),
        }
    }

    #[test]
    fn sandbox_shares_network_unless_network_isolation_is_enabled() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "kiln-net-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let rootfs = dir.join("rootfs");
        let work = dir.join("kiln-git");
        let out = dir.join("out");
        fs::create_dir_all(rootfs.join("usr/bin"))?;
        fs::write(rootfs.join("usr/bin/makepkg"), "")?;
        fs::create_dir_all(&work)?;
        fs::create_dir_all(&out)?;

        // Default: network_isolation unset -> --share-net is included for any package
        let mut cmd_default = Command::new("/usr/bin/timeout");
        test_app(json!({})).sandbox(&mut cmd_default, &rootfs, &work, &out)?;
        let args_default: Vec<_> = cmd_default
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args_default.iter().any(|a| a == "--share-net"));

        // Opt-in strict isolation without allowlist -> no --share-net
        let mut cmd_isolated = Command::new("/usr/bin/timeout");
        test_app(json!({"network_isolation": true})).sandbox(
            &mut cmd_isolated,
            &rootfs,
            &work,
            &out,
        )?;
        let args_isolated: Vec<_> = cmd_isolated
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args_isolated.iter().any(|a| a == "--share-net"));

        // Opt-in strict isolation with allowlist -> --share-net included
        let mut cmd_allowed = Command::new("/usr/bin/timeout");
        test_app(json!({"network_isolation": true, "network": ["kiln-git"]})).sandbox(
            &mut cmd_allowed,
            &rootfs,
            &work,
            &out,
        )?;
        let args_allowed: Vec<_> = cmd_allowed
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args_allowed.iter().any(|a| a == "--share-net"));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn compat_auto_enables_for_hooked_recipes_when_allowlist_unset() {
        let with_hooks = json!({"python": true, "hooks": ["pre_build"]});
        let plain = json!({"python": false, "hooks": []});
        let arch_app = test_app(json!({
            "builder": "arch",
            "rootfs": "/srv/rootfs",
            "mirror_dir": "/srv/mirror"
        }));
        assert!(arch_app.compat_enabled("pkg-a", &with_hooks));
        assert!(!arch_app.compat_enabled("pkg-plain", &plain));

        // Explicit compat allowlist restricts strictly to listed packages
        let restricted = test_app(json!({
            "builder": "arch",
            "rootfs": "/srv/rootfs",
            "mirror_dir": "/srv/mirror",
            "compat": ["only-me"]
        }));
        assert!(restricted.compat_enabled("only-me", &with_hooks));
        assert!(!restricted.compat_enabled("other", &with_hooks));

        // Without rootfs/mirror_dir, compat stays disabled
        let minimal = test_app(json!({"builder": "arch"}));
        assert!(!minimal.compat_enabled("pkg-a", &with_hooks));
    }
}
