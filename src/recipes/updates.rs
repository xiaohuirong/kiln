use crate::*;
use rusqlite::OptionalExtension;
pub struct Preparation {
    pub path: PathBuf,
    pub original: String,
    pub digest: String,
    pub versions: V,
    pub version: Option<String>,
    pub git_sources: Option<V>,
    pub checked: Option<i64>,
    pub hooks_prepared: bool,
}

struct Previous {
    original: String,
    digest: String,
    upstream: String,
    age: i64,
    checked: i64,
    version: Option<String>,
    git_sources: Option<String>,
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
    let previous = app
        .db()?
        .query_row(
            "select original,digest,upstream,unixepoch()-checked,checked,version,git_sources
         from recipe_versions where package=? order by batch desc limit 1",
            [name],
            |r| {
                Ok(Previous {
                    original: r.get(0)?,
                    digest: r.get(1)?,
                    upstream: r.get(2)?,
                    age: r.get(3)?,
                    checked: r.get(4)?,
                    version: r.get(5)?,
                    git_sources: r.get(6)?,
                })
            },
        )
        .optional()?;
    let mut versions = previous
        .as_ref()
        .map(|prev| serde_json::from_str(&prev.upstream))
        .transpose()?
        .unwrap_or(json!([]));
    let hooks_prepared = app.compat_enabled(name, &info);
    let needs_observation = versions[0].as_str().is_none()
        || previous
            .as_ref()
            .is_none_or(|prev| original != prev.original && original != prev.digest);
    let probe = match check {
        VersionCheck::Disabled => false,
        VersionCheck::Requested => true,
        VersionCheck::RequiredByHook => {
            hooks_prepared && needs_observation && lilac::uses_new_version(&info, &path)?
        }
    };
    let mut throttled = false;
    if probe {
        let observed = app.check_recipe(name, &info, &path)?["versions"].clone();
        let mut accepted = observed.clone();
        if let Some(prev) = &previous {
            for (i, v) in observed.as_array().into_iter().flatten().enumerate() {
                if *v != versions[i]
                    && versions[i].is_string()
                    && prev.age < lilac::throttle(&info["yaml"]["update_on"][i]["lilac_throttle"])?
                {
                    accepted[i] = versions[i].clone();
                    throttled = true;
                }
            }
        }
        versions = accepted;
    }
    let mut version = None;
    let mut git_sources = None;
    let can_prepare = hooks_prepared
        || (app.config["rootfs"].is_string() && app.config["mirror_dir"].is_string());
    let mut reused = false;
    if let Some(prev) = &previous
        && (original == prev.original || original == prev.digest)
        && versions == serde_json::from_str::<V>(&prev.upstream)?
        && app.state.join("prepared").join(&prev.digest).is_dir()
    {
        fs::remove_dir_all(&path)?;
        copy_tree(
            &app.state.join("prepared").join(&prev.digest),
            Some(&path),
            &mut Sha256::new(),
        )?;
        let pins: Option<V> = prev
            .git_sources
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let has_pins = pins
            .as_ref()
            .and_then(V::as_array)
            .is_some_and(|pins| !pins.is_empty());
        let observed_pins = if can_prepare
            && (pins.is_none()
                || (has_pins && !throttled && !matches!(check, VersionCheck::Disabled)))
        {
            Some(app.probe_git_sources(&path, &log)?)
        } else {
            pins.clone()
        };
        if observed_pins == pins
            || (pins.is_none()
                && observed_pins
                    .as_ref()
                    .and_then(V::as_array)
                    .is_some_and(Vec::is_empty))
        {
            reused = true;
            version = prev.version.clone();
            git_sources = observed_pins;
        } else {
            fs::remove_dir_all(&path)?;
            copy_tree(&source.join(name), Some(&path), &mut Sha256::new())?;
        }
    }
    if !reused && can_prepare {
        let (prepared, pins) = app.prepare_update(&path, versions[0].as_str(), &log)?;
        version = Some(prepared);
        git_sources = Some(pins);
    }
    let mut hash = Sha256::new();
    copy_tree(&path, None, &mut hash)?;
    let digest = format!("{:x}", hash.finalize());
    let version = version.or_else(|| history::recipe_version(&path.join("PKGBUILD")));
    writeln!(
        &log,
        "{name}: recipe={digest} version={version:?} upstream={versions}"
    )?;
    for pin in git_sources
        .as_ref()
        .and_then(V::as_array)
        .into_iter()
        .flatten()
    {
        writeln!(&log, "Git source {} at {}", pin["ref"], pin["commit"])?;
    }
    let recorded_versions = versions.to_string();
    let checked =
        previous.and_then(|prev| (recorded_versions == prev.upstream).then_some(prev.checked));
    Ok(Preparation {
        path,
        original,
        digest,
        versions,
        version,
        git_sources,
        checked,
        hooks_prepared,
    })
}

impl App {
    pub fn recipe_versions(&self, package: &str) -> Result<V> {
        ensure!(valid(package), "invalid package name");
        let db = self.db()?;
        let mut query = db.prepare(
            "select batch,checked,version,upstream,original,digest,revision,git_sources from recipe_versions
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
                "revision":r.get::<_,Option<String>>(6)?,
                "git_sources":r.get::<_,Option<String>>(7)?.map(|pins| serde_json::from_str::<V>(&pins)).transpose()?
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
