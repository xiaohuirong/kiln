use super::*;
impl App {
    pub fn check_versions(&self, n: &str) -> Result<V> {
        ensure!(valid(n), "invalid package");
        let path = self.sources().join(n);
        ensure!(
            !path.is_symlink() && path.join("PKGBUILD").is_file(),
            "unknown package"
        );
        let info = recipe(&path)?;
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
            let source = item["source"]
                .as_str()
                .context("unsupported update alias")?;
            ensure!(
                matches!(
                    source,
                    "manual" | "aur" | "github" | "gitlab" | "archpkg" | "alpm"
                ),
                "unsupported update source {source}"
            );
            ensure!(
                item.get("use_keyfile").is_none() && item.get("postcmd").is_none(),
                "unsafe update options"
            );
            cfg[format!("check{i}")] = item.clone();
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
        let checked = if self.config["check_updates"] == true {
            self.check_versions(n)?
        } else {
            json!({"versions":[]})
        };
        let value = checked["versions"].to_string();
        let c = self.db()?;
        let changed=c.query_row("select coalesce((select versions<>?2 from checks join jobs on jobs.id=checks.job where jobs.name=?1 and jobs.status='success' order by jobs.id desc limit 1),1)",params![n,value],|r|r.get::<_,bool>(0))?;
        let result = self.enqueue(n, !changed)?;
        if let Some(id) = result["id"].as_i64()
            && result["existing"] != true
        {
            c.execute(
                "insert into checks(job,versions) values(?,?)",
                params![id, value],
            )?;
        }
        Ok(result)
    }
}
