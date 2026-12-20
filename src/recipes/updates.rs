use crate::*;
use rusqlite::OptionalExtension;
pub struct Preparation {
    pub path: PathBuf,
    pub original: String,
    pub digest: String,
    pub versions: V,
    pub version: Option<String>,
    pub checked: Option<i64>,
    pub hooks_prepared: bool,
}

pub enum VersionCheck {
    Disabled,
    RequiredByHook,
    Requested,
}

pub fn prepare(
    app: &App,
    source: &Path,
    work: &Path,
    logs: &Path,
    name: &str,
    check: VersionCheck,
) -> Result<Preparation> {
    let path = work.join(name);
    let log = fs::File::create(logs.join(name))?;
    let mut hash = Sha256::new();
    copy_tree(&source.join(name), Some(&path), &mut hash)?;
    let original = format!("{:x}", hash.finalize());
    let info = recipe(&path)?;
    let previous: Option<(String, String, String, i64, i64, Option<String>)> = app.db()?.query_row(
        "select original,digest,upstream,unixepoch()-checked,checked,version from recipe_versions where package=? order by batch desc limit 1",
        [name], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)),
    ).optional()?;
    let mut versions = previous
        .as_ref()
        .map(|(_, _, v, _, _, _)| serde_json::from_str(v))
        .transpose()?
        .unwrap_or(json!([]));
    let hooks_prepared = app.allowed("compat", name);
    let needs_observation = versions[0].as_str().is_none()
        || previous
            .as_ref()
            .is_none_or(|(old, digest, _, _, _, _)| &original != old && &original != digest);
    let probe = match check {
        VersionCheck::Disabled => false,
        VersionCheck::Requested => true,
        VersionCheck::RequiredByHook => {
            hooks_prepared && needs_observation && lilac::uses_new_version(&info, &path)?
        }
    };
    if probe {
        let observed = app.check_recipe(name, &info, &path)?["versions"].clone();
        let mut accepted = observed.clone();
        if let Some((_, _, _, age, _, _)) = previous {
            for (i, v) in observed.as_array().into_iter().flatten().enumerate() {
                if *v != versions[i]
                    && versions[i].is_string()
                    && age < lilac::throttle(&info["yaml"]["update_on"][i]["lilac_throttle"])?
                {
                    accepted[i] = versions[i].clone();
                }
            }
        }
        versions = accepted;
    }
    let mut version = None;
    if let Some((old, digest, recorded, _, _, prior_version)) = &previous
        && (&original == old || &original == digest)
        && versions == serde_json::from_str::<V>(recorded)?
        && app.state.join("prepared").join(digest).is_dir()
    {
        fs::remove_dir_all(&path)?;
        version = prior_version.clone();
        copy_tree(
            &app.state.join("prepared").join(digest),
            Some(&path),
            &mut Sha256::new(),
        )?;
    } else if hooks_prepared
        || (app.config["rootfs"].is_string() && app.config["mirror_dir"].is_string())
    {
        version = Some(app.prepare_update(&path, versions[0].as_str(), &log)?);
    }
    let mut hash = Sha256::new();
    copy_tree(&path, None, &mut hash)?;
    let digest = format!("{:x}", hash.finalize());
    let version = version.or_else(|| history::recipe_version(&path.join("PKGBUILD")));
    writeln!(
        &log,
        "{name}: recipe={digest} version={version:?} upstream={versions}"
    )?;
    let recorded_versions = versions.to_string();
    let checked = previous
        .and_then(|(_, _, recorded, _, date, _)| (recorded_versions == recorded).then_some(date));
    Ok(Preparation {
        path,
        original,
        digest,
        versions,
        version,
        checked,
        hooks_prepared,
    })
}

impl App {
    pub fn recipe_versions(&self, package: &str) -> Result<V> {
        ensure!(valid(package), "invalid package name");
        let db = self.db()?;
        let mut query = db.prepare(
            "select batch,checked,version,upstream,original,digest,revision from recipe_versions
             where package=? order by batch desc limit 100",
        )?;
        let mut rows = query.query([package])?;
        let mut versions = Vec::new();
        while let Some(r) = rows.next()? {
            versions.push(json!({
                "batch":r.get::<_,i64>(0)?,
                "checked":r.get::<_,i64>(1)?,
                "version":r.get::<_,Option<String>>(2)?,
                "upstream":serde_json::from_str::<V>(&r.get::<_,String>(3)?)?,
                "original_sha256":r.get::<_,String>(4)?,
                "recipe_sha256":r.get::<_,String>(5)?,
                "revision":r.get::<_,Option<String>>(6)?
            }));
        }
        Ok(json!({"package":package,"versions":versions}))
    }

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
    pub fn build_triggers(&self, id: i64) -> Result<std::collections::BTreeSet<String>> {
        let j = self.jobs(id)?;
        let mut targets = std::collections::BTreeSet::new();
        if j["trial"] == true || j["status"] != "success" {
            return Ok(targets);
        }
        if j["batch"].is_null() && j["revision"] != json!(self.revision()) {
            return Ok(targets);
        }
        let name = j["name"].as_str().context("missing name")?;
        let db = self.db()?;
        if db.query_row(
            "select exists(select 1 from jobs where name=?1 and id>?2 and status='success' and id not in (select job from trials))",
            params![name,id], |row| row.get::<_,bool>(0),
        )? {
            return Ok(targets);
        }
        let prev:Option<i64>=db.query_row("select id from jobs where name=?1 and id<?2 and status='success' and id not in (select job from trials) order by id desc limit 1",params![name,id],|r|r.get(0)).optional()?;
        if let Some(old) = prev
            && self.version_marker(&self.jobs(old)?) == self.version_marker(&j)
        {
            return Ok(targets);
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
                        self.service_event(
                            logs::Component::Manager,
                            json!({"warning":"unsupported update_on_build filter","package":dst}),
                        )?;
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
                self.service_event(
                    logs::Component::Manager,
                    json!({"warning":"cyclic update_on_build","upstream":name,"package":dest}),
                )?;
                continue;
            }
            targets.insert(dest.clone());
        }
        Ok(targets)
    }
}
