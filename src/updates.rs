use super::*;
use rusqlite::OptionalExtension;
impl App {
    pub fn check_versions(&self, n: &str) -> Result<V> {
        ensure!(valid(n), "invalid package");
        let path = self.sources().join(n);
        ensure!(
            !path.is_symlink() && path.join("PKGBUILD").is_file(),
            "unknown package"
        );
        let info = recipe(&path)?;
        self.check_recipe(n, &info, &path)
    }
    pub fn check_recipe(&self, n: &str, info: &V, path: &Path) -> Result<V> {
        let Some(sources) = info["yaml"]["update_on"].as_array() else {
            return Ok(json!({"versions":[]}));
        };
        if sources.is_empty() {
            return Ok(json!({"versions":[]}));
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let dir = self.state.join(format!("check-{stamp}"));
        let mut cfg = json!({"__config__":{"oldver":"old.json","newver":"new.json"}});
        for (i, item) in sources.iter().enumerate() {
            cfg[format!("check{i}")] = lilac::update_source(n, item, path)?;
        }
        let contents = toml::to_string(&cfg)?;
        fs::create_dir(&dir)?;
        let result = (|| -> Result<V> {
            fs::write(dir.join("versions.toml"), contents)?;
            let output = Command::new("/usr/bin/timeout")
                .current_dir(&dir)
                .args([
                    "90",
                    "nvchecker",
                    "--failures",
                    "-t",
                    "1",
                    "-c",
                    "versions.toml",
                    "--logger",
                    "json",
                ])
                .output()?;
            ensure!(
                output.status.success(),
                "nvchecker failed for {n}: {}",
                output.status
            );
            let new: V = serde_json::from_slice(&fs::read(dir.join("new.json"))?)?;
            let mut versions = vec![];
            for i in 0..sources.len() {
                versions.push(
                    new["data"][format!("check{i}")]["version"]
                        .as_str()
                        .context("missing upstream version")?
                        .to_owned(),
                )
            }
            Ok(json!({"versions":versions}))
        })();
        fs::remove_dir_all(&dir)?;
        result
    }
    pub fn scheduled(&self, n: &str) -> Result<V> {
        ensure!(valid(n), "invalid package");
        let path = self.sources().join(n);
        ensure!(!path.is_symlink(), "invalid package");
        let info = recipe(&path)?;
        if info["yaml"]["managed"] == false {
            return Ok(json!({"skipped":"unmanaged"}));
        }
        let checked = if self.config["check_updates"] == true {
            self.check_recipe(n, &info, &path)?
        } else {
            json!({"versions":[]})
        };

        let c = self.db()?;
        let previous:Option<(String,i64)>=c.query_row("select versions,unixepoch()-finished from checks join jobs on jobs.id=checks.job where jobs.name=?1 and jobs.status='success' order by jobs.id desc limit 1",[n],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        let mut changed = previous.is_none();
        if let Some((old, age)) = previous {
            let old: V = serde_json::from_str(&old)?;
            for (i, v) in checked["versions"].as_array().unwrap().iter().enumerate() {
                if old[i] != *v
                    && age >= lilac::throttle(&info["yaml"]["update_on"][i]["lilac_throttle"])?
                {
                    changed = true;
                }
            }
        }
        let _source = source::SOURCE
            .read()
            .map_err(|_| anyhow::anyhow!("source unavailable"))?;
        ensure!(
            self.sources().join(n) == path,
            "repository changed during version check"
        );
        self.snapshot(n, !changed, None, Some(&checked["versions"]))
    }
    pub fn scheduled_version(&self, id: i64) -> Result<Option<String>> {
        let value: Option<String> = self
            .db()?
            .query_row("select versions from checks where job=?", [id], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(value
            .map(|raw| serde_json::from_str::<V>(&raw))
            .transpose()?
            .and_then(|v| v[0].as_str().map(String::from)))
    }
}

impl App {
    pub fn auto_enqueue(&self, name: &str, changed_only: bool) -> Result<V> {
        ensure!(valid(name), "invalid package");
        let path = self.sources().join(name);
        ensure!(!path.is_symlink(), "invalid package");
        if !lilac::managed(&path)? {
            return Ok(json!({"skipped":"unmanaged"}));
        }
        self.enqueue(name, changed_only)
    }
    fn version_marker(&self, job: &V) -> V {
        let mut versions = std::collections::BTreeMap::new();
        for a in job["artifacts"].as_array().into_iter().flatten() {
            if a["source"] == job["name"] && a["pkgver"].is_string() {
                versions.insert(a["pkgname"].to_string(), a["pkgver"].clone());
            }
        }
        if versions.is_empty() {
            job["sha256"].clone()
        } else {
            json!(versions)
        }
    }
    pub fn follow_build(&self, id: i64) -> Result<()> {
        let j = self.jobs(id)?;
        if j["trial"] == true || j["status"] != "success" || j["revision"] != json!(self.revision())
        {
            return Ok(());
        }
        let name = j["name"].as_str().context("missing name")?;
        let prev:Option<i64>=self.db()?.query_row("select id from jobs where name=?1 and id<?2 and status='success' and id not in (select job from trials) order by id desc limit 1",params![name,id],|r|r.get(0)).optional()?;
        if let Some(old) = prev
            && self.version_marker(&self.jobs(old)?) == self.version_marker(&j)
        {
            return Ok(());
        }
        let mut graph = std::collections::BTreeMap::<String, Vec<String>>::new();
        for p in self.inventory()?.as_array().context("inventory")? {
            if p["yaml"]["managed"] == false {
                continue;
            }
            for trigger in p["yaml"]["update_on_build"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if let (Some(src), Some(dst)) = (trigger["pkgbase"].as_str(), p["name"].as_str()) {
                    if trigger.get("from_pattern").is_some() || trigger.get("to_pattern").is_some()
                    {
                        eprintln!("unsupported trigger filter: {dst}");
                        continue;
                    }
                    graph.entry(src.into()).or_default().push(dst.into());
                }
            }
        }
        for dest in graph.get(name).into_iter().flatten() {
            let mut stack = vec![dest];
            let mut seen = std::collections::HashSet::new();
            while let Some(p) = stack.pop() {
                if seen.insert(p) {
                    stack.extend(graph.get(p).into_iter().flatten());
                }
            }
            if seen.contains(&name.to_string()) {
                eprintln!("cyclic update_on_build: {name} -> {dest}");
                continue;
            }
            if let Err(e) = self.auto_enqueue(dest, false) {
                eprintln!("update_on_build {name} -> {dest}: {e:#}");
            }
        }
        Ok(())
    }
}
