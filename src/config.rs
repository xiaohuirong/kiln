use crate::*;
use std::collections::BTreeSet;

const REPO_KEYS: &[&str] = &[
    "name",
    "repository",
    "source",
    "state",
    "listen",
    "reader_file",
    "agent_file",
    "arch",
    "builder",
    "plugin",
    "format",
    "build_environment",
    "publish",
    "signing_key",
    "rootfs",
    "mirror_dir",
    "aur_cache",
    "compat",
    "network",
    "allow_snapshot_hooks",
    "profiles",
    "prefix_map",
    "workers",
    "timeout",
    "node",
    "user_worker",
    "daemon_worker",
    "worker_config",
    "probe_interval",
    "min_memory_mb",
    "max_load",
    "target_note",
    "git_url",
    "git_path",
    "git_push",
    "git_token_file",
    "git_ssh_key",
    "git_author",
    "git_email",
    "interval",
    "schedule",
    "watch",
    "build_changes",
    "check_updates",
    "update_threads",
    "build_new",
    "rebuild_missing",
    "retry_failed",
    "rebuild_dependents",
    "history",
    "lilac_report",
    "targets",
    "worker_pool",
    "scheduler",
    "builder_service",
    "retention",
    "mcp_allow_trial",
    "network_isolation",
];

const MULTI_REPO_TOP_KEYS: &[&str] = &[
    "repositories",
    "default_repository",
    "listen",
    "state",
    "retention",
    "mcp_allow_trial",
];

const TARGET_KEYS: &[&str] = &[
    "builder",
    "plugin",
    "format",
    "build_environment",
    "publish",
    "signing_key",
    "rootfs",
    "mirror_dir",
    "aur_cache",
    "compat",
    "network",
    "allow_snapshot_hooks",
    "profiles",
    "prefix_map",
    "workers",
    "timeout",
    "node",
    "user_worker",
    "daemon_worker",
    "worker_config",
    "probe_interval",
    "min_memory_mb",
    "max_load",
    "target_note",
    "history",
    "build_new",
    "rebuild_missing",
    "retry_failed",
    "rebuild_dependents",
    "worker_pool",
    "scheduler",
    "builder_service",
    "retention",
    "network_isolation",
];

const SCHEDULER_KEYS: &[&str] = &[
    "sample_interval",
    "default_seconds",
    "exploration_factor",
    "load_weight",
    "wait_tolerance_seconds",
    "transport_retries",
];

const BUILDER_SERVICE_KEYS: &[&str] = &[
    "url",
    "key",
    "key_file",
    "recipe_source",
    "recipe_path",
    "labels",
    "kind",
];

const WORKER_POOL_KEYS: &[&str] = &[
    "node",
    "user_worker",
    "daemon_worker",
    "worker_config",
    "workers",
    "min_memory_mb",
    "max_load",
    "rootfs",
    "mirror_dir",
    "profiles",
    "prefix_map",
    "timeout",
];

const RETENTION_KEYS: &[&str] = &[
    "jobs_per_package",
    "releases",
    "sources",
    "blobs_days",
    "interval_hours",
];

const WORKER_KEYS: &[&str] = &[
    "id",
    "arch",
    "executor",
    "socket",
    "group_socket",
    "light",
    "timeout",
    "profiles",
    "native_helper",
    "rootfs",
    "mirror_dir",
    "network",
    "compat",
    "aur_cache",
    "server",
    "key",
    "key_file",
    "kinds",
    "labels",
    "drivers",
    "allow_custom_entrypoint",
    "weight",
    "heartbeat_seconds",
    "poll_seconds",
    "network_isolation",
    "namcap",
];

const BUILDER_SERVER_KEYS: &[&str] = &[
    "listen",
    "storage",
    "database",
    "key",
    "key_file",
    "worker_key",
    "worker_key_file",
    "public_url",
    "max_upload_bytes",
    "workers",
    "recipe_sources",
    "allow_remote_workers",
    "lease_seconds",
    "max_retries",
    "retention",
    "namcap",
];

const BUILDER_NAMCAP_KEYS: &[&str] = &["min_mode", "profiles"];

const WORKER_NAMCAP_KEYS: &[&str] = &[
    "binary",
    "pacman_db",
    "pacman_conf",
    "makepkg_conf",
    "per_package_timeout_seconds",
    "total_timeout_seconds",
];

const BUILDER_WORKER_ENTRY_KEYS: &[&str] =
    &["arch", "socket", "profiles", "kinds", "labels", "weight"];

const CLIENT_KEYS: &[&str] = &["url", "key", "key_file", "image"];
const CLIENT_IMAGE_KEYS: &[&str] = &["url", "token", "token_file"];

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn suggest<'a>(unknown: &str, allowed: &[&'a str]) -> Option<&'a str> {
    allowed
        .iter()
        .map(|candidate| (*candidate, levenshtein(unknown, candidate)))
        .filter(|(_, dist)| *dist <= 3)
        .min_by_key(|(_, dist)| *dist)
        .map(|(candidate, _)| candidate)
}

fn check_keys(scope: &str, value: &V, allowed: &[&str]) -> Result<()> {
    let obj = value
        .as_object()
        .with_context(|| format!("{scope} must be a table"))?;
    let set: BTreeSet<&str> = allowed.iter().copied().collect();
    for key in obj.keys() {
        if !set.contains(key.as_str()) {
            if let Some(hint) = suggest(key, allowed) {
                bail!("unknown config key '{key}' in {scope} (did you mean '{hint}'?)");
            }
            bail!("unknown config key '{key}' in {scope}");
        }
    }
    Ok(())
}

fn validate_retention(scope: &str, value: &V) -> Result<()> {
    check_keys(scope, value, RETENTION_KEYS)?;
    for key in RETENTION_KEYS {
        if let Some(v) = value.get(*key) {
            ensure!(
                v.as_u64().is_some(),
                "{scope}.{key} must be a non-negative integer"
            );
        }
    }
    Ok(())
}

fn validate_scheduler(scope: &str, value: &V) -> Result<()> {
    check_keys(scope, value, SCHEDULER_KEYS)?;
    Ok(())
}

fn validate_builder_service(scope: &str, value: &V) -> Result<()> {
    check_keys(scope, value, BUILDER_SERVICE_KEYS)?;
    Ok(())
}

fn validate_worker_pool(scope: &str, value: &V) -> Result<()> {
    let obj = value
        .as_object()
        .with_context(|| format!("{scope} must be a table"))?;
    for (id, entry) in obj {
        check_keys(&format!("{scope}.{id}"), entry, WORKER_POOL_KEYS)?;
    }
    Ok(())
}

fn validate_repo_body(scope: &str, value: &V) -> Result<()> {
    check_keys(scope, value, REPO_KEYS)?;
    if let Some(sched) = value.get("schedule") {
        let expr = sched
            .as_str()
            .with_context(|| format!("{scope}.schedule must be a cron string"))?;
        controller::manager::parse_cron(expr)
            .with_context(|| format!("{scope}.schedule: invalid cron expression"))?;
    }
    if let Some(sub) = value.get("repository") {
        check_keys(&format!("{scope}.repository"), sub, &["name", "repodir"])?;
    }
    if let Some(sub) = value.get("scheduler") {
        validate_scheduler(&format!("{scope}.scheduler"), sub)?;
    }
    if let Some(sub) = value.get("builder_service") {
        validate_builder_service(&format!("{scope}.builder_service"), sub)?;
    }
    if let Some(sub) = value.get("worker_pool") {
        validate_worker_pool(&format!("{scope}.worker_pool"), sub)?;
    }
    if let Some(sub) = value.get("retention") {
        validate_retention(&format!("{scope}.retention"), sub)?;
    }
    if let Some(targets) = value.get("targets") {
        let obj = targets
            .as_object()
            .with_context(|| format!("{scope}.targets must be a table"))?;
        for (arch, target) in obj {
            let tscope = format!("{scope}.targets.{arch}");
            check_keys(&tscope, target, TARGET_KEYS)?;
            if let Some(sub) = target.get("scheduler") {
                validate_scheduler(&format!("{tscope}.scheduler"), sub)?;
            }
            if let Some(sub) = target.get("builder_service") {
                validate_builder_service(&format!("{tscope}.builder_service"), sub)?;
            }
            if let Some(sub) = target.get("worker_pool") {
                validate_worker_pool(&format!("{tscope}.worker_pool"), sub)?;
            }
            if let Some(sub) = target.get("retention") {
                validate_retention(&format!("{tscope}.retention"), sub)?;
            }
        }
    }
    Ok(())
}

pub fn validate_server_config(config: &V) -> Result<()> {
    if let Some(repos) = config.get("repositories") {
        check_keys("server config", config, MULTI_REPO_TOP_KEYS)?;
        if let Some(sub) = config.get("retention") {
            validate_retention("retention", sub)?;
        }
        let obj = repos
            .as_object()
            .filter(|m| !m.is_empty())
            .context("repositories must be a nonempty table")?;
        for (name, repo) in obj {
            validate_repo_body(&format!("repositories.{name}"), repo)?;
        }
    } else {
        validate_repo_body("server config", config)?;
    }
    Ok(())
}

pub fn validate_worker_config(config: &V) -> Result<()> {
    check_keys("worker config", config, WORKER_KEYS)?;
    if let Some(exec) = config.get("executor") {
        ensure!(
            matches!(
                exec.as_str(),
                Some("sandbox" | "devtools" | "qemu-user" | "driver")
            ),
            "worker executor must be sandbox, devtools, qemu-user, or driver"
        );
    }
    if let Some(drivers) = config.get("drivers") {
        let obj = drivers
            .as_object()
            .context("worker drivers must be a table of kind = \"/abs/path\"")?;
        for (kind, path) in obj {
            ensure!(valid(kind), "invalid driver kind '{kind}'");
            let path = path
                .as_str()
                .with_context(|| format!("driver '{kind}' path must be a string"))?;
            ensure!(
                Path::new(path).is_absolute(),
                "driver '{kind}' must be an absolute executable path"
            );
        }
    }
    if let Some(namcap_cfg) = config.get("namcap") {
        check_keys("worker config.namcap", namcap_cfg, WORKER_NAMCAP_KEYS)?;
        for key in ["binary", "pacman_db", "pacman_conf", "makepkg_conf"] {
            if let Some(val) = namcap_cfg.get(key) {
                let path = val
                    .as_str()
                    .with_context(|| format!("worker config.namcap.{key} must be a string"))?;
                ensure!(
                    Path::new(path).is_absolute(),
                    "worker config.namcap.{key} must be an absolute path"
                );
            }
        }
        if let Some(v) = namcap_cfg.get("per_package_timeout_seconds") {
            ensure!(
                v.as_u64().is_some_and(|n| (1..=300).contains(&n)),
                "worker config.namcap.per_package_timeout_seconds must be between 1 and 300"
            );
        }
        if let Some(v) = namcap_cfg.get("total_timeout_seconds") {
            ensure!(
                v.as_u64().is_some_and(|n| (1..=600).contains(&n)),
                "worker config.namcap.total_timeout_seconds must be between 1 and 600"
            );
        }
    }
    Ok(())
}

pub fn validate_builder_server_config(config: &V) -> Result<()> {
    check_keys("kilnd server config", config, BUILDER_SERVER_KEYS)?;
    if let Some(workers) = config.get("workers") {
        let obj = workers.as_object().context("workers must be a table")?;
        for (id, entry) in obj {
            check_keys(&format!("workers.{id}"), entry, BUILDER_WORKER_ENTRY_KEYS)?;
        }
    }
    if let Some(ret) = config.get("retention") {
        validate_retention("retention", ret)?;
    }
    if let Some(namcap_cfg) = config.get("namcap") {
        check_keys("namcap", namcap_cfg, BUILDER_NAMCAP_KEYS)?;
        if let Some(mode) = namcap_cfg.get("min_mode") {
            let text = mode
                .as_str()
                .context("namcap.min_mode must be a string (off, warn, or strict)")?;
            namcap::NamcapMode::parse(text)?;
        }
        if let Some(profiles) = namcap_cfg.get("profiles") {
            let obj = profiles
                .as_object()
                .context("namcap.profiles must be a table of profile = \"off|warn|strict\"")?;
            for (profile, mode) in obj {
                ensure!(
                    valid(profile),
                    "invalid profile '{profile}' in namcap.profiles"
                );
                let text = mode.as_str().with_context(|| {
                    format!("namcap.profiles.{profile} must be a string (off, warn, or strict)")
                })?;
                namcap::NamcapMode::parse(text)?;
            }
        }
    }
    Ok(())
}

pub fn validate_client_config(config: &V) -> Result<()> {
    check_keys("kilnc client config", config, CLIENT_KEYS)?;
    if let Some(sub) = config.get("image") {
        check_keys("kilnc client config.image", sub, CLIENT_IMAGE_KEYS)?;
    }
    Ok(())
}

fn check_binary(name: &str) -> bool {
    if Path::new(name).is_absolute() {
        return Path::new(name).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
}

/// Run comprehensive environment & configuration diagnostics for a Kiln server config.
pub fn doctor_server(cfg: &V) -> V {
    let mut checks = Vec::new();
    let mut push = |name: &str, ok: bool, detail: String| {
        checks.push(json!({"check": name, "ok": ok, "detail": detail}));
    };

    match validate_server_config(cfg) {
        Ok(()) => push(
            "config_schema",
            true,
            "Configuration schema is valid".into(),
        ),
        Err(e) => push("config_schema", false, format!("{e:#}")),
    }

    for tool in ["git", "tar", "bsdtar", "timeout"] {
        let found = check_binary(tool);
        push(
            &format!("tool:{tool}"),
            found,
            if found {
                "installed".into()
            } else {
                format!("missing {tool} in PATH")
            },
        );
    }

    let repos: Vec<(&str, &V)> = if let Some(table) = cfg.get("repositories").and_then(V::as_object)
    {
        table.iter().map(|(k, v)| (k.as_str(), v)).collect()
    } else {
        vec![(cfg["name"].as_str().unwrap_or("default"), cfg)]
    };

    for (name, repo) in repos {
        let source = repo["source"]
            .as_str()
            .or(repo["repository"]["repodir"].as_str());
        let src_ok = source.is_some_and(|p| Path::new(p).is_dir());
        push(
            &format!("repo:{name}:source"),
            src_ok,
            source.map_or_else(
                || "source not set".into(),
                |p| format!("{p} ({})", if src_ok { "exists" } else { "missing" }),
            ),
        );

        let builder = repo["builder"].as_str().unwrap_or("unset");
        if builder == "arch" {
            if let Some(root) = repo["rootfs"].as_str() {
                let ok = Path::new(root).join("usr/bin/makepkg").is_file();
                push(&format!("repo:{name}:rootfs"), ok, root.to_owned());
                let bwrap = check_binary("/usr/bin/bwrap");
                push(
                    &format!("repo:{name}:bwrap"),
                    bwrap,
                    "/usr/bin/bwrap".into(),
                );
            }
            if let Some(key) = repo["signing_key"].as_str().filter(|k| !k.is_empty()) {
                let gpg = check_binary("gpg");
                let repo_add = check_binary("repo-add");
                push(
                    &format!("repo:{name}:signing"),
                    gpg && repo_add,
                    format!("key={key}, gpg={gpg}, repo-add={repo_add}"),
                );
            }
        }
        if repo.get("interval").is_some() && repo["check_updates"] != false {
            let nvc = check_binary("nvchecker");
            push(
                &format!("repo:{name}:nvchecker"),
                nvc,
                if nvc {
                    "installed".into()
                } else {
                    "nvchecker missing for scheduled update checks".into()
                },
            );
        }
    }

    let all_ok = checks.iter().all(|c| c["ok"] == true);
    json!({"ok": all_ok, "version": env!("CARGO_PKG_VERSION"), "checks": checks})
}

/// Run environment & configuration diagnostics for a kilnd builder server or worker config.
pub fn doctor_builder(cfg: &V, is_worker: bool) -> V {
    let mut checks = Vec::new();
    let mut push = |name: &str, ok: bool, detail: String| {
        checks.push(json!({"check": name, "ok": ok, "detail": detail}));
    };

    if is_worker {
        match validate_worker_config(cfg) {
            Ok(()) => push(
                "config_schema",
                true,
                "Worker configuration schema is valid".into(),
            ),
            Err(e) => push("config_schema", false, format!("{e:#}")),
        }
        let exec = cfg["executor"].as_str().unwrap_or("sandbox");
        if exec == "qemu-user" {
            let arch = cfg["arch"].as_str().unwrap_or("aarch64");
            match native::qemu_user_ready_for(arch) {
                Ok(()) => push("qemu_user", true, format!("qemu-user ready for {arch}")),
                Err(e) => push("qemu_user", false, format!("{e:#}")),
            }
        } else if exec == "devtools" {
            let ok = check_binary("/usr/bin/makechrootpkg");
            push("devtools", ok, "/usr/bin/makechrootpkg".into());
        } else if exec == "sandbox" {
            let bwrap = check_binary("/usr/bin/bwrap");
            let root_ok = cfg["rootfs"]
                .as_str()
                .is_some_and(|r| Path::new(r).join("usr/bin/makepkg").is_file());
            push("bwrap", bwrap, "/usr/bin/bwrap".into());
            push(
                "rootfs",
                root_ok,
                cfg["rootfs"].as_str().unwrap_or("missing").into(),
            );
        }
        if let Some(drivers) = cfg.get("drivers").and_then(V::as_object) {
            for (kind, path) in drivers {
                let p = path.as_str().unwrap_or("");
                let ok = Path::new(p).is_file();
                push(&format!("driver:{kind}"), ok, p.to_owned());
            }
        }
    } else {
        match validate_builder_server_config(cfg) {
            Ok(()) => push(
                "config_schema",
                true,
                "Builder server configuration schema is valid".into(),
            ),
            Err(e) => push("config_schema", false, format!("{e:#}")),
        }
        for tool in ["bsdtar", "git", "curl", "timeout"] {
            let ok = check_binary(tool);
            push(
                &format!("tool:{tool}"),
                ok,
                if ok {
                    "installed".into()
                } else {
                    "missing".into()
                },
            );
        }
        if let Some(workers) = cfg.get("workers").and_then(V::as_object) {
            for (id, w) in workers {
                let sock = w["socket"].as_str().unwrap_or("");
                let exists = Path::new(sock).exists();
                push(
                    &format!("worker_socket:{id}"),
                    exists,
                    format!(
                        "{sock} ({})",
                        if exists {
                            "present"
                        } else {
                            "not listening yet"
                        }
                    ),
                );
            }
        }
    }

    let all_ok = checks.iter().all(|c| c["ok"] == true);
    json!({"ok": all_ok, "version": env!("CARGO_PKG_VERSION"), "checks": checks})
}

/// Print human-readable doctor output.
pub fn print_doctor(report: &V, as_json: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "Kiln Doctor (v{}) — {}",
        report["version"].as_str().unwrap_or("?"),
        if report["ok"] == true {
            "OK"
        } else {
            "ISSUES FOUND"
        }
    );
    for item in report["checks"].as_array().into_iter().flatten() {
        let mark = if item["ok"] == true { "PASS" } else { "FAIL" };
        println!(
            "  [{mark}] {:26} {}",
            item["check"].as_str().unwrap_or(""),
            item["detail"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_typo_keys_with_helpful_suggestion() {
        let cfg = json!({"source": "/tmp/src", "builder": "archive", "singing_key": "ABC"});
        let err = validate_server_config(&cfg).unwrap_err().to_string();
        assert!(
            err.contains("singing_key") && err.contains("signing_key"),
            "{err}"
        );
    }

    #[test]
    fn accepts_valid_multi_repo_and_worker_and_builder_configs() -> Result<()> {
        let server = json!({
            "listen": "127.0.0.1:8787",
            "default_repository": "main",
            "repositories": {
                "main": {
                    "source": "/srv/pkgs",
                    "builder": "arch",
                    "retention": {"jobs_per_package": 20, "releases": 5},
                    "targets": {
                        "aarch64": {"builder": "arch", "publish": "manual"}
                    }
                }
            }
        });
        validate_server_config(&server)?;

        let builder = json!({
            "listen": "127.0.0.1:8790",
            "storage": "/var/lib/kiln-builder",
            "key": "0123456789abcdef0123456789abcdef",
            "allow_remote_workers": true,
            "lease_seconds": 120,
            "retention": {"blobs_days": 14},
            "namcap": {
                "min_mode": "warn",
                "profiles": {"extra-x86_64": "strict"}
            }
        });
        validate_builder_server_config(&builder)?;

        let bad_builder = json!({
            "listen": "127.0.0.1:8790",
            "storage": "/var/lib/kiln-builder",
            "key": "0123456789abcdef0123456789abcdef",
            "namcap": {"min_mode": "bogus"}
        });
        assert!(validate_builder_server_config(&bad_builder).is_err());

        let worker = json!({
            "id": "arm-box-1",
            "arch": "aarch64",
            "server": "https://build.example.org",
            "key": "0123456789abcdef0123456789abcdef",
            "kinds": ["arch-pkg", "image"],
            "labels": ["native", "kvm"],
            "drivers": {"image": "/usr/local/bin/build-image"},
            "namcap": {
                "binary": "/usr/bin/namcap",
                "pacman_db": "/var/lib/pacman",
                "per_package_timeout_seconds": 30,
                "total_timeout_seconds": 120
            }
        });
        validate_worker_config(&worker)?;
        let bad_worker = json!({
            "id": "arm-box-1",
            "namcap": {"binary": "relative/namcap"}
        });
        assert!(validate_worker_config(&bad_worker).is_err());
        Ok(())
    }
}
