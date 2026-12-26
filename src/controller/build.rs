use crate::*;
type Deps = std::collections::BTreeSet<(String, String)>;
// Follow runtime edges of all dependencies, but only the target's build edges.
pub fn local_deps(name: &str, graph: &V, include_make: bool) -> Result<Deps> {
    let mut selected = Deps::new();
    let mut pending = vec![name.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(base) = pending.pop() {
        if !seen.insert(base.clone()) {
            continue;
        }
        for key in ["repo_depends", "repo_makedepends"] {
            if key == "repo_makedepends" && (!include_make || base != name) {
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
    for (base, pkg) in local_deps(name, graph, true)? {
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
    pub fn build(&self, id: i64, log: &fs::File) -> Result<V> {
        let job = self.jobs(id)?;
        let input: V = {
            use rusqlite::OptionalExtension;
            self.db()?
                .query_row("select recipe from managed_jobs where job=?", [id], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
                .map(|s| serde_json::from_str(&s))
                .transpose()?
                .unwrap_or(V::Null)
        };
        let managed = !input.is_null();
        let prepared = input["hooks_prepared"] == true;
        let dir = self.job(id);
        let out = dir.join("out");
        fs::create_dir(&out)?;
        let mut manifests = vec![];
        let mut graph = json!({});
        for pkg in job["plan"].as_array().context("invalid plan")? {
            let n = pkg.as_str().context("invalid name")?;
            let source = dir.join("source").join(n);
            let work = if managed {
                let work = dir.join("work").join(n);
                copy_tree(&source, Some(&work), &mut Sha256::new())?;
                work
            } else {
                source
            };
            let r = recipe(&work)?;
            graph[n] = r["yaml"].clone();
            let deps = dir.join("deps").join(n);
            if self.config["builder"] == "arch" {
                if managed {
                    self.stage_inputs(id, &deps)?;
                } else {
                    stage_deps(n, &graph, &manifests, &out, &deps)?;
                }
            }
            writeln!(
                &*log,
                "==> {n} / {} / {}\n==> [kiln:stage=prepare]",
                self.arch, self.config["builder"]
            )?;
            if self.allowed("compat", n) {
                ensure!(
                    self.config["builder"] == "arch"
                        && self.config["rootfs"].is_string()
                        && (managed
                            || self.config["node"].is_null()
                            || self.config["node"] == "local"),
                    "compat requires a local sandbox"
                );
                writeln!(&*log, "running isolated Lilac hooks")?;
            } else if !prepared && (r["python"] == true || r["hooks"] != json!([])) {
                writeln!(&*log, "snapshot mode: skipping lilac.py and {}", r["hooks"])?;
                ensure!(
                    self.config["allow_snapshot_hooks"] == true,
                    "{n}: Lilac hooks require explicit allow_snapshot_hooks for snapshot-only build"
                );
            }
            let timeout =
                lilac::timeout(&r["yaml"], self.config["timeout"].as_u64().unwrap_or(3600))?;
            let mut cmd = Command::new("timeout");
            cmd.current_dir(&work)
                .args(["-k", "30", &timeout.to_string()]);
            let external = self.config["builder_service"].is_object();
            let node = self.config["node"]
                .as_str()
                .filter(|_| self.config["builder"] == "arch" && !external);
            let profile = (self.config["builder"] == "arch")
                .then(|| lilac::profile(&self.config, &r["yaml"], &self.arch))
                .transpose()?;
            match self.config["builder"].as_str() {
                Some("archive") => {
                    cmd.arg("tar")
                        .args([
                            "--sort=name",
                            "--mtime=@0",
                            "--owner=0",
                            "--group=0",
                            "--numeric-owner",
                            "-czf",
                        ])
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
                        external || node.is_some() || self.arch == std::env::consts::ARCH,
                        "use native worker or guest for {}",
                        self.arch
                    );
                    let default = format!("extra-{}", self.arch);
                    let prefix = profile.as_deref().context("missing Arch profile")?;
                    if lilac::options(&r["yaml"])? && node.is_none() {
                        lilac::apply_proxy(&work)?;
                    }
                    if external || node.is_some() {
                        ensure!(
                            prefix == default || self.allowed("profiles", prefix),
                            "disabled worker profile {prefix}"
                        );
                    } else if let Some(root) = self.config["rootfs"].as_str() {
                        ensure!(prefix == default, "unsupported prefix for rootfs");
                        if prepared && self.allowed("compat", n) {
                            self.prepared_build(&mut cmd, Path::new(root), &work, &deps)?;
                        } else {
                            self.sandbox(&mut cmd, Path::new(root), &work, &deps)?;
                        }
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
            if (external || node.is_some()) && self.allowed("compat", n) && !prepared {
                self.hook_stage(id, &work, &deps, log, "pre_build")?;
            }
            writeln!(&*log, "==> [kiln:stage=build]")?;
            if external {
                self.service_build(
                    id,
                    n,
                    &work,
                    &deps,
                    profile.as_deref().context("missing Arch profile")?,
                    timeout,
                    log,
                    &input,
                )
            } else {
                if let Some(pins) = input.get("git_sources") {
                    recipes::pkgbuild::apply_pins(&work.join("PKGBUILD"), pins)?;
                }
                if let Some(node) = node {
                    self.remote(id, node, &work, &deps, &mut cmd, log)
                } else {
                    self.execute(id, &mut cmd, log)
                }
            }
            .with_context(|| format!("build {n}"))?;
            if (external || node.is_some()) && self.allowed("compat", n) {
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
                let mut buildinfo = V::Null;
                if self.arch_build() {
                    ensure!(package(file), "not an Arch package");
                    let info = Command::new("bsdtar")
                        .arg("-xOf")
                        .arg(&f)
                        .arg(".PKGINFO")
                        .output()?;
                    let s = String::from_utf8(info.stdout)?;
                    pkgver = json!(s.lines().find_map(|s| s.strip_prefix("pkgver = ")));
                    if input.get("git_sources").is_some()
                        && let Some(expected) = input["version"].as_str()
                    {
                        ensure!(
                            pkgver.as_str().is_some_and(|built| {
                                recipes::pkgbuild::expected_version(built)
                                    == recipes::pkgbuild::expected_version(expected)
                            }),
                            "{n}: expected package version {expected}, built {pkgver}"
                        );
                    }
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
                    let info = Command::new("bsdtar")
                        .arg("-xOf")
                        .arg(&f)
                        .arg(".BUILDINFO")
                        .output()?;
                    if info.status.success() {
                        buildinfo = json!(format!("{:x}", Sha256::digest(info.stdout)));
                    }
                }
                manifests.push(json!({"pkgver":pkgver,"pkgname":pkgname,"buildinfo_sha256":buildinfo,"file":file,"size":f.metadata()?.len(),"sha256":checksum(&f)?,"source":n}));
            }
            ensure!(manifests.len() > before, "{n}: no artifacts");
        }
        Ok(json!(manifests))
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
        let selected = local_deps("app", &graph, true).unwrap();
        assert_eq!(
            selected,
            [("a", "a"), ("b", "b-tools"), ("c", "c")]
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .into()
        );
        assert!(
            local_deps(
                "app",
                &json!({"app":{"repo_depends":[{"a":"../bad"}]}}),
                true
            )
            .is_err()
        );
    }
}
