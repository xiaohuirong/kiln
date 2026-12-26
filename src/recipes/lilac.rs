use crate::*;
use std::collections::BTreeSet;

pub fn uses_new_version(info: &V, path: &Path) -> Result<bool> {
    let hook = path.join("lilac.py");
    Ok(info["yaml"]["pre_build_script"]
        .as_str()
        .is_some_and(|script| script.contains("_G.newver"))
        || (hook.is_file() && fs::read_to_string(hook)?.contains("_G.newver")))
}

pub fn throttle(v: &V) -> Result<i64> {
    if v.is_null() {
        return Ok(0);
    }
    let raw = v.as_str().context("invalid lilac_throttle")?;
    let i = raw
        .find(|c: char| !c.is_ascii_digit())
        .context("missing throttle unit")?;
    let unit = match &raw[i..] {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 604800,
        _ => bail!("unsupported throttle unit"),
    };
    raw[..i]
        .parse::<i64>()?
        .checked_mul(unit)
        .context("invalid throttle")
}
pub fn normalize(pkg: &str, item: &V) -> Result<V> {
    let mut data = item.clone();
    let obj = data.as_object_mut().context("invalid update source")?;
    if let Some(alias) = obj.remove("alias") {
        let default = match alias.as_str() {
            Some("protobuf") => {
                json!({"source":"alpm","alpm":"protobuf","provided":"libprotobuf.so","strip_release":true})
            }
            Some(key @ ("boost" | "python" | "ruby" | "perl" | "lua")) => {
                json!({"source":"alpm","alpm":if key=="boost"{"boost-libs"}else{key},"from_pattern":r"^(\d+\.\d+)\..*","to_pattern":r"\1"})
            }
            _ => bail!("unknown alias {alias}"),
        };
        for (k, v) in default.as_object().unwrap() {
            obj.entry(k).or_insert(v.clone());
        }
    }
    throttle(&item["lilac_throttle"])?;
    obj.remove("lilac_throttle");
    for (k, v) in obj.iter_mut() {
        if v.is_null() || v == "" {
            *v = json!(if k == "to_pattern" { "" } else { pkg });
        }
    }
    let source = data["source"].as_str().context("missing source")?;
    ensure!(
        matches!(
            source,
            "manual" | "aur" | "github" | "gitlab" | "archpkg" | "alpm" | "git"
        ),
        "unsupported source {source}"
    );
    for key in ["use_keyfile", "postcmd", "cmd", "dbpath", "keyfile"] {
        ensure!(data.get(key).is_none(), "unsafe update option {key}");
    }
    if source == "git" {
        // The nvchecker Git source constructs a shell command.
        let url = data["git"].as_str().context("missing git URL")?;
        let safe = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._+-".contains(&b))
        };
        ensure!(
            url.strip_prefix("https://").is_some_and(safe)
                && data
                    .get("branch")
                    .is_none_or(|s| s.as_str().is_some_and(safe)),
            "invalid Git source"
        );
    }
    Ok(data)
}
pub fn options(y: &V) -> Result<bool> {
    match y.get("makechrootpkg_args") {
        None => Ok(false),
        Some(v) if v == &json!([]) => Ok(false),
        Some(v) if v == &json!(["GOPROXY=https://goproxy.cn"]) => Ok(true),
        _ => bail!("unsupported makechrootpkg_args"),
    }
}
pub fn timeout(y: &V, cap: u64) -> Result<u64> {
    let Some(h) = y.get("time_limit_hours") else {
        return Ok(cap);
    };
    let seconds = h.as_f64().context("invalid time limit")? * 3600.;
    ensure!(seconds >= 1. && seconds.is_finite(), "invalid time limit");
    Ok((seconds as u64).min(cap))
}
pub fn managed(path: &Path) -> Result<bool> {
    Ok(recipe(path)?["yaml"]["managed"] != false)
}
impl App {
    pub fn audit(&self) -> Result<Vec<V>> {
        let root = self.sources();
        let mut rows = vec![];
        for dir in entries(&root)? {
            if dir.is_symlink()
                || !dir.is_dir()
                || !(dir.join("PKGBUILD").is_file() || dir.join("lilac.yaml").is_file())
            {
                continue;
            }
            let n = filename(&dir)?;
            let mut errors = vec![];
            let mut tags = BTreeSet::new();
            let info = recipe(&dir).unwrap_or_else(|e| {
                errors.push(e.to_string());
                json!({"yaml":{}})
            });
            let y = &info["yaml"];
            if !dir.join("lilac.yaml").is_file() {
                tags.insert("PKGBUILD only".to_owned());
            }
            if info["python"] == true {
                tags.insert("lilac.py".into());
            }
            for key in y.as_object().unwrap().keys() {
                tags.insert(format!("field/{key}"));
            }
            for key in ["pre_build", "post_build"] {
                if let Some(hook) = y[key].as_str() {
                    tags.insert(format!("hook/{hook}"));
                }
            }
            if y.get("pre_build_scripts").is_some() {
                errors.push("unknown pre_build_scripts (use pre_build_script)".into());
            }
            if let Err(e) = options(y).and_then(|_| timeout(y, 86400)) {
                errors.push(e.to_string());
            }
            let prefix = y["build_prefix"].as_str().unwrap_or("default");
            tags.insert(format!("profile/{prefix}"));
            let mut sources = vec![];
            if let Some(items) = y.get("update_on") {
                if !items.is_array() {
                    errors.push("invalid update_on".into());
                }
                for item in items.as_array().into_iter().flatten() {
                    for k in item.as_object().into_iter().flat_map(|o| o.keys()) {
                        tags.insert(format!("option/{k}"));
                    }
                    if let Some(a) = item["alias"].as_str() {
                        tags.insert(format!("alias/{a}"));
                    }
                    match update_source(n, item, &dir) {
                        Ok(v) => {
                            tags.insert(format!("source/{}", v["source"].as_str().unwrap()));
                            sources.push(v["source"].clone());
                        }
                        Err(e) => {
                            errors.push(e.to_string());
                            tags.insert(format!(
                                "source/{}",
                                item["source"].as_str().unwrap_or("?")
                            ));
                        }
                    }
                }
            }
            if sources.len() > 1 {
                tags.insert("multi-source".into());
            }
            if y["managed"] == false {
                tags.insert("managed=false".into());
            }
            for key in ["repo_depends", "repo_makedepends"] {
                for d in y[key].as_array().into_iter().flatten() {
                    if d.is_object() {
                        tags.insert("split package".into());
                    }
                }
            }
            let mut order = vec![];
            if let Err(e) = self.plan(&|b| root.join(b), n, &mut vec![], &mut order) {
                errors.push(e.to_string());
                order.clear();
            }
            rows.push(json!({"name":n,"managed":y["managed"]!=false,"tags":tags,"sources":sources,"plan":order,"errors":errors}));
        }
        Ok(rows)
    }
    pub fn report(&self) -> Result<V> {
        let reference = if let Some(path) = self.config["lilac_report"].as_str() {
            serde_json::from_slice::<V>(&fs::read(path)?)?
        } else {
            V::Null
        };
        Ok(json!({"recipes":self.audit()?,"reference":reference}))
    }
}

// Only literal HTTPS Git sources can be resolved without evaluating PKGBUILD.
pub fn update_source(pkg: &str, item: &V, dir: &Path) -> Result<V> {
    if item["source"] != "vcs" {
        return normalize(pkg, item);
    }
    let file = dir.join("PKGBUILD");
    ensure!(file.symlink_metadata()?.is_file(), "invalid PKGBUILD");
    let content = fs::read_to_string(file)?;
    let spec = if let Some(s) = item["vcs"].as_str().filter(|s| !s.is_empty()) {
        s
    } else {
        let src = content
            .lines()
            .find_map(|l| l.trim_start().strip_prefix("source=("))
            .context("VCS source requires literal source array")?;
        src.trim_start()
            .trim_start_matches(['\'', '"'])
            .split(['\'', '"', ')', ' ', '\t'])
            .next()
            .context("empty source")?
    };
    let url = spec
        .rsplit("::")
        .next()
        .unwrap()
        .strip_prefix("git+https://")
        .context("VCS requires literal git+https URL")?;
    let (repo, branch) = url
        .split_once("#branch=")
        .map_or((url, None), |(r, b)| (r, Some(b)));
    let mut entry = item.clone();
    entry.as_object_mut().unwrap().remove("vcs");
    entry["source"] = json!("git");
    entry["git"] = json!(format!("https://{repo}"));
    entry["use_commit"] = json!(true);
    if let Some(b) = branch {
        entry["branch"] = json!(b)
    }
    normalize(pkg, &entry)
}

pub fn profile(config: &V, y: &V, arch: &str) -> Result<String> {
    let default = format!("extra-{arch}");
    let configured = y["build_prefix"].as_str().unwrap_or(&default);
    let prefix = config["prefix_map"]
        .get(configured)
        .and_then(V::as_str)
        .unwrap_or(configured);
    let explicitly_allowed = config["profiles"]
        .as_array()
        .is_some_and(|list| list.iter().any(|v| v == prefix));
    ensure!(
        valid(prefix)
            && (prefix == default
                || explicitly_allowed
                || (arch == "x86_64"
                    && matches!(
                        prefix,
                        "multilib" | "archlinuxcn-x86_64" | "archoream-x86_64"
                    ))),
        "unsupported build prefix {prefix}"
    );
    Ok(prefix.to_owned())
}
pub fn apply_proxy(work: &Path) -> Result<()> {
    let p = work.join("PKGBUILD");
    ensure!(p.symlink_metadata()?.is_file(), "invalid PKGBUILD");
    let mut file = fs::OpenOptions::new().append(true).open(p)?;
    writeln!(file, "\nexport GOPROXY=https://goproxy.cn")?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restricted_profiles_and_overrides() {
        for name in [
            "extra-x86_64",
            "multilib",
            "archlinuxcn-x86_64",
            "archoream-x86_64",
        ] {
            assert_eq!(
                profile(&V::Null, &json!({"build_prefix":name}), "x86_64").unwrap(),
                name
            );
        }
        assert!(
            profile(
                &V::Null,
                &json!({"build_prefix":"../fake-x86_64"}),
                "x86_64"
            )
            .is_err()
        );
        assert!(options(&json!({"makechrootpkg_args":["-d","/"]})).is_err());
        assert!(options(&json!({"makechrootpkg_args":["GOPROXY=https://goproxy.cn"]})).unwrap());
        assert_eq!(timeout(&json!({"time_limit_hours":2}), 9000).unwrap(), 7200);
        assert_eq!(timeout(&json!({"time_limit_hours":5}), 600).unwrap(), 600);
        assert_eq!(throttle(&json!("5d")).unwrap(), 432000);
        assert!(throttle(&json!("5bad")).is_err());
    }
}
