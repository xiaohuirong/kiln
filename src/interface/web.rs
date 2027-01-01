use crate::*;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Request, Response, ResponseBox, Server};

static CONFIG_LOCK: Mutex<()> = Mutex::new(());

fn config_etag(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn parse_toml_text(text: &str) -> Result<(toml::Table, V)> {
    let table = text.parse::<toml::Table>().map_err(|error| {
        if let Some(span) = error.span() {
            let line = text.as_bytes()[..span.start.min(text.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1;
            anyhow::anyhow!("TOML syntax error at line {line}: {}", error.message())
        } else {
            anyhow::anyhow!("TOML syntax error: {}", error.message())
        }
    })?;
    let parsed = serde_json::to_value(&table)?;
    Ok((table, parsed))
}

fn merge_patch_into_toml(
    table: &mut toml::Table,
    patch: &serde_json::Map<String, V>,
) -> Result<()> {
    for (key, value) in patch {
        match value {
            V::Null => {
                table.remove(key);
            }
            V::Object(map) => {
                let entry = table
                    .entry(key.clone())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                if !entry.is_table() {
                    *entry = toml::Value::Table(toml::Table::new());
                }
                let sub = entry.as_table_mut().unwrap();
                merge_patch_into_toml(sub, map)?;
            }
            other => {
                let tv = toml::Value::try_from(other.clone())
                    .with_context(|| format!("invalid value for '{key}'"))?;
                table.insert(key.clone(), tv);
            }
        }
    }
    Ok(())
}

fn build_candidate_config(
    current_text: &str,
    repo_name: &str,
    input: &V,
) -> Result<(String, V, Vec<String>)> {
    if let Some(text) = input.get("text").and_then(V::as_str) {
        ensure!(text.len() <= 256 * 1024, "config too large");
        let (_, parsed) = parse_toml_text(text)?;
        let repos = controller::startup::validate_full_config(&parsed)?;
        return Ok((text.to_owned(), parsed, repos));
    }
    if let Some(patch) = input.get("patch").and_then(V::as_object) {
        let (mut table, _) = parse_toml_text(current_text)?;
        if table
            .get("repositories")
            .and_then(toml::Value::as_table)
            .is_some()
        {
            let mut repo_patch = patch.clone();
            if let Some(listen) = repo_patch.remove("listen") {
                let mut top = serde_json::Map::new();
                top.insert("listen".into(), listen);
                merge_patch_into_toml(&mut table, &top)?;
            }
            let repos_tbl = table
                .get_mut("repositories")
                .and_then(toml::Value::as_table_mut)
                .context("repositories must be a table")?;
            let repo_tbl = repos_tbl
                .get_mut(repo_name)
                .and_then(toml::Value::as_table_mut)
                .with_context(|| format!("repository '{repo_name}' not found in config"))?;
            merge_patch_into_toml(repo_tbl, &repo_patch)?;
        } else {
            merge_patch_into_toml(&mut table, patch)?;
        }
        let text = toml::to_string_pretty(&table)?;
        let (_, parsed) = parse_toml_text(&text)?;
        let repos = controller::startup::validate_full_config(&parsed)?;
        return Ok((text, parsed, repos));
    }
    bail!("expected 'text' or 'patch'")
}

fn schedule_preview(config: &V, repo_name: &str) -> Result<V> {
    let repo = config
        .get("repositories")
        .map_or(config, |repos| &repos[repo_name]);
    let Some(expr) = manager::configured_schedule(repo) else {
        return Ok(V::Null);
    };
    let spec = manager::parse_cron(expr)?;
    let (now, tz) = manager::schedule_clock();
    Ok(json!({
        "next_run": spec.next_delay_secs(now, tz).map(|delay| now + delay as i64),
        "tz_offset_seconds": tz,
    }))
}

fn list_config_backups(state: &Path) -> Vec<V> {
    let dir = state.join("config-backups");
    let Ok(items) = entries(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for path in items.into_iter().rev() {
        let Ok(name) = filename(&path) else {
            continue;
        };
        if !valid(name) || !name.ends_with(".toml") {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        out.push(json!({
            "name": name,
            "size": meta.len(),
            "modified": modified,
        }));
        if out.len() >= 30 {
            break;
        }
    }
    out
}

fn settings_payload(primary: &App) -> Result<V> {
    ensure!(
        !primary.config_path.as_os_str().is_empty(),
        "config path unavailable"
    );
    let text = fs::read_to_string(&primary.config_path)
        .with_context(|| format!("reading config {}", primary.config_path.display()))?;
    let (_, parsed) = parse_toml_text(&text)?;
    let etag = config_etag(&text);
    let writable = fs::OpenOptions::new()
        .write(true)
        .open(&primary.config_path)
        .is_ok();
    let can_restart = std::env::var_os("INVOCATION_ID").is_some();
    let multi_repo = parsed.get("repositories").is_some();
    let backups = list_config_backups(&primary.state);
    Ok(json!({
        "path": primary.config_path.display().to_string(),
        "etag": etag,
        "writable": writable,
        "can_restart": can_restart,
        "multi_repo": multi_repo,
        "repo_name": primary.name,
        "text": text,
        "parsed": parsed,
        "backups": backups,
    }))
}

fn read_json_body(r: &mut Request, limit: u64) -> Result<V> {
    let mut body = String::new();
    r.as_reader().take(limit + 1).read_to_string(&mut body)?;
    ensure!(body.len() as u64 <= limit, "body too large");
    Ok(serde_json::from_str(&body)?)
}
fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k, v).unwrap()
}
fn read_log_tail(path: &Path, max_bytes: u64) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let offset = meta.len().saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = file.take(max_bytes).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}
fn overview(apps: &[Arc<App>]) -> Result<V> {
    let primary = &apps[0];
    let architectures: Vec<&String> = apps.iter().map(|t| &t.arch).collect();
    let mut matrix_map: BTreeMap<String, BTreeMap<String, V>> = BTreeMap::new();
    if let Ok(V::Array(items)) = primary.inventory() {
        for item in items {
            if let Some(name) = item["name"].as_str() {
                matrix_map.entry(name.to_owned()).or_default();
            }
        }
    }
    let mut total_active = 0usize;
    let mut total_queued = 0i64;
    let mut failed_recent = 0usize;
    let mut online_workers = 0usize;
    let mut targets_out = Vec::with_capacity(apps.len());
    for target in apps {
        let info = target.node_info()?;
        let active_count = info["active"].as_array().map_or(0, Vec::len);
        let queued_count = info["queued"].as_i64().unwrap_or(0);
        let paused = info["paused"].as_bool().unwrap_or(false);
        let slots = info["slots"].as_u64().unwrap_or(0);
        total_active += active_count;
        total_queued += queued_count;
        if let Some(workers) = info["workers"].as_array().filter(|w| !w.is_empty()) {
            online_workers += workers
                .iter()
                .filter(|w| w["sample"]["online"] == true)
                .count();
        } else if info["sample"]["online"] == true {
            online_workers += 1;
        }
        let db = target.db()?;
        let mut q = db.prepare(
            "select j.id,j.name,j.status,j.created,j.finished,r.worker,j.published,exists(select 1 from trials where job=j.id)
             from jobs j left join build_runs r on j.id=r.job
             order by j.id desc limit 15",
        )?;
        let recent_jobs = q
            .query_map([], |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "name": r.get::<_, String>(1)?,
                    "status": r.get::<_, String>(2)?,
                    "created": r.get::<_, i64>(3)?,
                    "finished": r.get::<_, Option<i64>>(4)?,
                    "worker": r.get::<_, Option<String>>(5)?,
                    "published": r.get::<_, bool>(6)?,
                    "trial": r.get::<_, bool>(7)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        failed_recent += recent_jobs
            .iter()
            .filter(|j| matches!(j["status"].as_str(), Some("failed" | "interrupted")))
            .count();
        let mut mq = db.prepare(
            "select j.name,j.id,j.status,j.published,exists(select 1 from trials where job=j.id)
             from (select name,max(id) latest from jobs group by name) s
             join jobs j on j.id=s.latest",
        )?;
        let mut mrows = mq.query([])?;
        while let Some(r) = mrows.next()? {
            let name: String = r.get(0)?;
            let entry = json!({
                "id": r.get::<_, i64>(1)?,
                "status": r.get::<_, String>(2)?,
                "published": r.get::<_, bool>(3)?,
                "trial": r.get::<_, bool>(4)?,
            });
            matrix_map
                .entry(name)
                .or_default()
                .insert(target.arch.clone(), entry);
        }
        targets_out.push(json!({
            "arch": target.arch,
            "active": active_count,
            "queued": queued_count,
            "paused": paused,
            "slots": slots,
            "recent_jobs": recent_jobs,
        }));
    }
    let mut matrix: Vec<(u8, String, V)> = matrix_map
        .into_iter()
        .map(|(package, statuses)| {
            let mut rank = 2u8;
            for st in statuses.values() {
                match st["status"].as_str() {
                    Some("running" | "queued" | "cancelling") => {
                        rank = 0;
                        break;
                    }
                    Some("failed" | "interrupted" | "skipped") if rank > 1 => {
                        rank = 1;
                    }
                    _ => {}
                }
            }
            let row = json!({
                "package": package,
                "statuses": statuses,
            });
            (rank, package, row)
        })
        .collect();
    matrix.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let total_packages = matrix.len();
    let matrix: Vec<V> = matrix.into_iter().map(|(_, _, row)| row).collect();
    let recent_batches = match primary.batches(None)? {
        V::Array(mut items) => {
            items.truncate(10);
            items
        }
        _ => Vec::new(),
    };
    Ok(json!({
        "repo": primary.name,
        "revision": primary.revision(),
        "architectures": architectures,
        "summary": {
            "active": total_active,
            "queued": total_queued,
            "failed_recent": failed_recent,
            "total_packages": total_packages,
            "online_workers": online_workers,
        },
        "targets": targets_out,
        "matrix": matrix,
        "recent_batches": recent_batches,
    }))
}
fn data(v: V, code: u16) -> ResponseBox {
    Response::from_string(v.to_string())
        .with_status_code(code)
        .with_header(header("Content-Type", "application/json; charset=utf-8"))
        .boxed()
}
fn num(s: &str) -> Result<i64> {
    let id = s.parse()?;
    ensure!(id > 0, "invalid job id");
    Ok(id)
}
fn parse_force(input: &V) -> Result<bool> {
    input
        .get("force")
        .map(|value| value.as_bool().context("force must be a boolean"))
        .transpose()
        .map(|force| force.unwrap_or(true))
}
fn route(repositories: &[Vec<Arc<App>>], r: &mut Request) -> Result<ResponseBox> {
    let path = r.url().to_owned();
    let path: Vec<_> = path.split('/').collect();
    let scoped = matches!(path.as_slice(), ["", "repositories", ..]);
    let (apps, parts) = match path.as_slice() {
        ["", "repositories", repo, tail @ ..] => {
            let Some(apps) = repositories.iter().find(|apps| apps[0].name == *repo) else {
                return Ok(data(json!({"error":"unknown repository"}), 404));
            };
            if tail.is_empty() {
                return Ok(Response::empty(308)
                    .with_header(header("Location", &format!("/repositories/{repo}/")))
                    .boxed());
            }
            let mut route = vec![""];
            route.extend_from_slice(tail);
            (apps, route)
        }
        ["", "mirror", repo, "gpg.asc"] | ["", "mirror", repo, _, _] => {
            let Some(apps) = repositories.iter().find(|apps| apps[0].name == *repo) else {
                return Ok(data(json!({"error":"unknown repository"}), 404));
            };
            (apps, path)
        }
        _ => (&repositories[0], path),
    };
    let home = parts == ["", ""];
    let (a, parts) = if let ["", "targets", arch, tail @ ..] = parts.as_slice() {
        let Some(target) = apps.iter().skip(1).find(|a| a.arch == *arch) else {
            return Ok(data(json!({"error":"unknown target"}), 404));
        };
        let mut route = vec![""];
        route.extend_from_slice(tail);
        (target, route)
    } else if let ["", "mirror", repo, arch, _] = parts.as_slice() {
        let Some(target) = apps.iter().find(|a| a.name == *repo && a.arch == *arch) else {
            return Ok(data(
                json!({"error":"unknown repository or architecture"}),
                404,
            ));
        };
        (target, parts)
    } else {
        (&apps[0], parts)
    };
    let method = r.method().as_str().to_owned();
    if method == "GET" && home {
        let page = include_str!("ui.html");
        let html = if repositories.len() > 1 {
            let root = if scoped { "../../" } else { "" };
            let links = repositories
                .iter()
                .map(|group| {
                    let name = &group[0].name;
                    format!(r#"<a href="{root}repositories/{name}/">{name}</a>"#)
                })
                .collect::<Vec<_>>()
                .join(" ");
            page.replace(
                "<!-- repository navigation -->",
                &format!(r#"<nav class="row" aria-label="仓库">{links}</nav>"#),
            )
        } else {
            page.to_owned()
        };
        return Ok(Response::from_string(html)
            .with_header(header("Content-Type", "text/html; charset=utf-8"))
            .boxed());
    }
    if let ["", "mirror", repo, "gpg.asc"] = parts.as_slice()
        && (method == "GET" || method == "HEAD")
        && *repo == apps[0].name
    {
        let Some(key) = apps
            .iter()
            .find_map(|t| t.config["signing_key"].as_str().filter(|s| !s.is_empty()))
        else {
            return Ok(data(
                json!({"error":"repository signing key not configured"}),
                404,
            ));
        };
        let output = Command::new("gpg")
            .args(["--batch", "--armor", "--export", key])
            .output()
            .context("exporting repository GPG key")?;
        ensure!(
            output.status.success() && !output.stdout.is_empty(),
            "failed to export GPG public key {key}"
        );
        return Ok(Response::from_data(output.stdout)
            .with_header(header(
                "Content-Type",
                "application/pgp-keys; charset=utf-8",
            ))
            .with_header(header(
                "Content-Disposition",
                &format!("inline; filename={repo}.asc"),
            ))
            .boxed());
    }
    if let ["", "mirror", repo, arch, n] = parts.as_slice()
        && (method == "GET" || method == "HEAD")
        && *repo == a.name
        && *arch == a.arch
    {
        let dir = a.state.join("mirror/current").canonicalize()?;
        if n.is_empty() {
            return Ok(data(
                json!(
                    entries(&dir)?
                        .iter()
                        .filter_map(|p| filename(p).ok().filter(|n| valid(n)))
                        .collect::<Vec<_>>()
                ),
                200,
            ));
        }
        ensure!(valid(n), "invalid file");
        let p = dir.join(n).canonicalize()?;
        ensure!(p.starts_with(&dir) && p.is_file(), "invalid mirror path");
        return Ok(Response::from_file(fs::File::open(p)?)
            .with_header(header("Content-Type", "application/octet-stream"))
            .with_header(header("Content-Disposition", "attachment"))
            .boxed());
    }
    let authorized = |token: &str| {
        r.headers().iter().any(|h| {
            h.field.equiv("Authorization")
                && h.value
                    .as_str()
                    .strip_prefix("Bearer ")
                    .is_some_and(|presented| ct_eq(presented, token))
        })
    };
    let admin = authorized(&a.token);
    let agent = !admin && authorized(&a.agent);
    let reader = !admin && !agent && authorized(&a.reader);
    if !(admin || agent || reader) {
        return Ok(data(json!({"error":"authorization required"}), 401));
    }
    if matches!(parts.as_slice(), ["", "api", "v1", "settings", ..]) && !admin {
        let code = if agent { 403 } else { 401 };
        let msg = if agent {
            "admin role required"
        } else {
            "authorization required"
        };
        return Ok(data(json!({"error": msg}), code));
    }
    if method != "GET" {
        if admin {
            // full access
        } else if agent {
            let allowed = matches!(
                parts.as_slice(),
                ["", "api", "v1", "recipes", _, _] | ["", "api", "v1", "check", _]
            );
            if !allowed {
                return Ok(data(json!({"error":"admin role required"}), 403));
            }
        } else {
            return Ok(data(json!({"error":"authorization required"}), 401));
        }
    }
    if let ["", "api", "v1", "recipes", pkg, tail @ ..] = parts.as_slice() {
        let (v, status) = recipes::handle(
            &apps[0],
            a,
            pkg,
            tail,
            admin || agent,
            admin,
            &method,
            r.as_reader(),
        )?;
        return Ok(data(v, status));
    }
    let v = match (method.as_str(), parts.as_slice()) {
        ("GET", ["", "api", "v1", "overview"]) => overview(apps)?,
        ("GET", ["", "api", "v1", "settings"]) => {
            let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            settings_payload(&apps[0])?
        }
        ("POST", ["", "api", "v1", "settings", "validate"]) => {
            let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let input = read_json_body(r, 270 * 1024)?;
            let primary = &apps[0];
            ensure!(
                !primary.config_path.as_os_str().is_empty(),
                "config path unavailable"
            );
            let current_text = fs::read_to_string(&primary.config_path)
                .with_context(|| format!("reading config {}", primary.config_path.display()))?;
            let (text, parsed, repos) =
                build_candidate_config(&current_text, &primary.name, &input)?;
            json!({
                "ok": true,
                "repositories": repos,
                "text": text,
                "parsed": parsed,
                "schedule_preview": schedule_preview(&parsed, &primary.name)?,
            })
        }
        ("POST", ["", "api", "v1", "settings"]) => {
            let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let input = read_json_body(r, 270 * 1024)?;
            let primary = &apps[0];
            ensure!(
                !primary.config_path.as_os_str().is_empty(),
                "config path unavailable"
            );
            let etag = input["etag"].as_str().context("missing etag")?;
            let current_text = fs::read_to_string(&primary.config_path)
                .with_context(|| format!("reading config {}", primary.config_path.display()))?;
            if etag != config_etag(&current_text) {
                return Ok(data(
                    json!({"error": "配置文件已被修改，请先重新加载后再保存"}),
                    409,
                ));
            }
            let (candidate_text, _, repos) =
                build_candidate_config(&current_text, &primary.name, &input)?;
            let mut cfg_file = fs::OpenOptions::new()
                .write(true)
                .open(&primary.config_path)
                .with_context(|| {
                    format!(
                        "config file {} is not writable by kiln service",
                        primary.config_path.display()
                    )
                })?;
            let backup_dir = primary.state.join("config-backups");
            fs::create_dir_all(&backup_dir)?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let backup_name = format!("server-{}-{:03}.toml", now.as_secs(), now.subsec_millis());
            let backup_path = backup_dir.join(&backup_name);
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mut bf = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&backup_path)?;
                bf.write_all(current_text.as_bytes())?;
                bf.sync_all()?;
            }
            cfg_file.set_len(0)?;
            cfg_file.seek(SeekFrom::Start(0))?;
            cfg_file.write_all(candidate_text.as_bytes())?;
            cfg_file.sync_all()?;
            let _ = primary.service_event(
                logs::Component::Manager,
                json!({
                    "event": "config_saved",
                    "path": primary.config_path.display().to_string(),
                    "backup": backup_name,
                    "repositories": repos,
                }),
            );
            let mut payload = settings_payload(primary)?;
            payload["backup"] = json!(backup_name);
            payload["saved"] = json!(true);
            payload
        }
        ("GET", ["", "api", "v1", "settings", "backups", name]) => {
            ensure!(
                valid(name) && name.ends_with(".toml"),
                "invalid backup name"
            );
            let dir = apps[0].state.join("config-backups").canonicalize()?;
            let path = dir.join(name).canonicalize()?;
            ensure!(
                path.starts_with(&dir) && path.is_file(),
                "invalid backup path"
            );
            let text = fs::read_to_string(&path)?;
            json!({"name": name, "text": text})
        }
        ("GET", ["", "api", "v1", "settings", "doctor"]) => {
            let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let primary = &apps[0];
            ensure!(
                !primary.config_path.as_os_str().is_empty(),
                "config path unavailable"
            );
            let cfg = read_config(&primary.config_path)?;
            config::doctor_server(&cfg)
        }
        ("POST", ["", "api", "v1", "settings", "restart"]) => {
            ensure!(
                std::env::var_os("INVOCATION_ID").is_some(),
                "restart is only supported when running under systemd"
            );
            let primary = &apps[0];
            {
                let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let cfg = read_config(&primary.config_path)?;
                controller::startup::validate_full_config(&cfg)?;
            }
            let _ = primary.service_event(
                logs::Component::Manager,
                json!({"event": "service_restart_requested"}),
            );
            thread::spawn(|| {
                thread::sleep(Duration::from_millis(350));
                std::process::exit(75);
            });
            json!({"restarting": true})
        }
        ("POST", ["", "api", "v1", "gc"]) => {
            let mut body = String::new();
            r.as_reader().take(4097).read_to_string(&mut body)?;
            ensure!(body.len() <= 4096, "body too large");
            let dry_run = if body.trim().is_empty() {
                false
            } else {
                let input: V = serde_json::from_str(&body)?;
                input
                    .get("dry_run")
                    .map(|v| v.as_bool().context("dry_run must be a boolean"))
                    .transpose()?
                    .unwrap_or(false)
            };
            let results = apps
                .iter()
                .enumerate()
                .map(|(idx, target)| target.gc(idx == 0, dry_run))
                .collect::<Result<Vec<_>>>()?;
            json!({"results": results})
        }
        ("GET", ["", "api", "v1", "lilac"]) => apps[0].report()?,
        ("GET", ["", "api", "v1", "nodes"]) => V::Array(
            apps.iter()
                .map(|a| a.node_info())
                .collect::<Result<Vec<_>>>()?,
        ),
        ("POST", ["", "api", "v1", "nodes", arch, action]) => apps
            .iter()
            .find(|a| a.arch == *arch)
            .context("unknown node")?
            .manage(action)?,
        ("POST", ["", "api", "v1", "sync"]) => manager::sync(apps, false)?,
        ("POST", ["", "api", "v1", "check", n]) => a.check_versions(n)?,
        ("GET", ["", "api", "v1", "history", offset]) => a.history(offset.parse()?, None)?,
        ("GET", ["", "api", "v1", "history", offset, n]) => a.history(offset.parse()?, Some(n))?,
        ("GET", ["", "api", "v1", "builds"]) => a.build_packages()?,
        ("GET", ["", "api", "v1", "builds", name, before]) => {
            a.package_builds(name, before.parse()?)?
        }
        ("GET", ["", "api", "v1", "releases"]) => a.releases()?,
        ("GET", ["", "api", "v1", "releases", "current"]) => a.current_release()?,
        ("GET", ["", "api", "v1", "releases", "detail"]) => a.release_detail()?,
        ("POST", ["", "api", "v1", "releases", "remove"]) => {
            let input = read_json_body(r, 4096)?;
            let pkg = input["package"].as_str().context("missing package")?;
            if let Some(confirm) = input.get("confirm").and_then(V::as_str) {
                ensure!(confirm == pkg, "确认包名不匹配");
            }
            a.unpublish_package(pkg)?
        }
        ("POST", ["", "api", "v1", "recipe-delete"]) => {
            let input = read_json_body(r, 8192)?;
            let pkg = input["package"].as_str().context("missing package")?;
            let confirm = input["confirm"].as_str().context("missing confirm")?;
            ensure!(valid(pkg), "invalid package name");
            ensure!(confirm == pkg, "确认包名不匹配，请完整输入要删除的包名");
            let primary = &apps[0];
            let synced_only = input
                .get("synced_only")
                .and_then(V::as_bool)
                .unwrap_or(false);
            if synced_only {
                primary.cleanup_recipe_state(pkg)?;
                let sync_res = manager::sync(apps, false)?;
                let _ = primary.service_event(
                    logs::Component::Manager,
                    json!({"event": "recipe_deleted", "package": pkg, "mode": "github"}),
                );
                json!({"deleted": pkg, "mode": "github", "revision": sync_res["revision"]})
            } else if primary.config["git_url"].is_string() {
                let message = input.get("message").and_then(V::as_str);
                let commit = primary.delete_recipe_git(pkg, message)?;
                let _ = manager::sync(apps, false)?;
                json!({"deleted": pkg, "mode": "git", "revision": commit})
            } else {
                primary.delete_recipe_local(pkg)?;
                json!({"deleted": pkg, "mode": "local"})
            }
        }
        ("GET", ["", "api", "v1", "recipe-versions", package]) => {
            apps[0].recipe_versions(package)?
        }
        ("GET", ["", "api", "v1", "recipe-history", package]) => apps[0].recipe_history(package)?,
        ("GET", ["", "api", "v1", "recipe-history", package, rev]) => {
            apps[0].recipe_at_revision(package, rev, None)?
        }
        ("GET", ["", "api", "v1", "recipe-history", package, rev, tail @ ..])
            if !tail.is_empty() =>
        {
            apps[0].recipe_at_revision(package, rev, Some(&tail.join("/")))?
        }
        ("GET", ["", "api", "v1", "recipe-diff", package, from, to]) => {
            apps[0].recipe_diff(package, from, to)?
        }
        ("POST", ["", "api", "v1", "releases", id, "activate"]) => a.activate(num(id)?)?,
        ("GET", ["", "api", "v1", "health"]) => {
            a.db()?
                .query_row("select count(*) from jobs", [], |r| r.get::<_, i64>(0))?;
            json!({"repo":a.name,"target_note":a.config["target_note"],"architectures":apps.iter().map(|a|&a.arch).collect::<Vec<_>>(),"arch":a.arch,"status":"ok","role":if admin{"admin"}else if agent{"agent"}else{"reader"},"workers":a.worker_capacity(),"node":a.config["node"],"revision":a.revision(),"version":env!("CARGO_PKG_VERSION")})
        }
        ("POST", ["", "api", "v1", "jobs", id, "cancel"]) => a.cancel(num(id)?)?,
        ("POST", ["", "api", "v1", "jobs", id, "retry"]) => {
            let j = a.jobs(num(id)?)?;
            ensure!(j["trial"] != true, "retry from editor");
            let name = j["name"].as_str().context("missing name")?;
            if j["batch"].is_null() {
                a.enqueue(name, false)?
            } else {
                let batch = manager::manual(&apps[0], &[a], &[name.to_owned()].into(), true)?;
                if let Some(error) = batch["errors"][name].as_str() {
                    bail!("{error}");
                }
                batch["jobs"][&a.arch][name].clone()
            }
        }
        ("GET", ["", "api", "v1", "jobs", id, "artifacts"]) => {
            let id = num(id)?;
            let job = a.jobs(id)?;
            let files = job["artifacts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|artifact| {
                    let mut entry = artifact.clone();
                    entry["available"] = json!(a.artifact_file(id, artifact).is_ok());
                    entry
                })
                .collect::<Vec<_>>();
            json!({"job":id,"artifacts":files})
        }
        ("GET", ["", "api", "v1", "jobs", id, "inputs"]) => {
            let (hash, manifest): (String, String) = a
                .db()?
                .query_row(
                    "select digest,manifest from build_inputs where job=?",
                    [num(id)?],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .context("build input manifest unavailable")?;
            json!({"sha256":hash,"input":serde_json::from_str::<V>(&manifest)?})
        }
        ("GET", ["", "api", "v1", "jobs", id, "diagnosis"]) => {
            let job_id = num(id)?;
            let j = a.jobs(job_id)?;
            let log_tail = read_log_tail(&a.job(job_id).join("log"), 128 * 1024);
            let analysis = diagnosis::analyze(
                j["status"].as_str().unwrap_or(""),
                j["error"].as_str().unwrap_or(""),
                &log_tail,
            );
            json!({"code":analysis["code"],"analysis":analysis,"job":j,"log":format!("jobs/{id}/log")})
        }
        ("GET", ["", "api", "v1", "packages"]) => apps[0].inventory()?,
        ("GET", ["", "api", "v1", "jobs"]) => {
            json!({"repo":a.name,"arch":a.arch,"builder":a.config["builder"],"jobs":a.jobs(0)?})
        }
        ("POST", ["", "api", "v1", "batches"]) => {
            let mut body = String::new();
            r.as_reader().take(16385).read_to_string(&mut body)?;
            ensure!(body.len() <= 16384, "body too large");
            let input: V = serde_json::from_str(&body)?;
            let list = |key: &str| -> Result<Vec<String>> {
                input[key]
                    .as_array()
                    .filter(|x| !x.is_empty())
                    .context("missing selection")?
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .filter(|n| valid(n))
                            .map(str::to_owned)
                            .context("invalid selection")
                    })
                    .collect()
            };
            let packages = list("packages")?.into_iter().collect();
            let mut targets = Vec::new();
            for arch in list("architectures")?
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
            {
                targets.push(
                    apps.iter()
                        .find(|target| target.arch == arch)
                        .context("unknown architecture")?
                        .as_ref(),
                );
            }
            return Ok(data(
                manager::manual(&apps[0], &targets, &packages, parse_force(&input)?)?,
                202,
            ));
        }
        ("POST", ["", "api", "v1", "jobs"]) => {
            let mut body = String::new();
            r.as_reader().take(4097).read_to_string(&mut body)?;
            ensure!(body.len() <= 4096, "body too large");
            let input: V = serde_json::from_str(&body)?;
            let n = input["package"].as_str().context("missing package")?;
            if input.get("force").is_some() {
                let batch =
                    manager::manual(&apps[0], &[a], &[n.to_owned()].into(), parse_force(&input)?)?;
                if let Some(error) = batch["errors"][n]
                    .as_str()
                    .or(batch["jobs"][&a.arch]["error"].as_str())
                {
                    bail!("{error}");
                }
                let mut job = batch["jobs"][&a.arch][n].clone();
                ensure!(job.is_object(), "no build plan");
                job["batch"] = batch["id"].clone();
                return Ok(data(job, 202));
            }
            return Ok(data(a.enqueue(n, false)?, 202));
        }
        ("GET", ["", "api", "v1", "jobs", id]) => a.jobs(num(id)?)?,
        ("GET", ["", "api", "v1", "plans", name]) => {
            let mut order = vec![];
            a.plan(&|n| a.sources().join(n), name, &mut vec![], &mut order)?;
            json!({"order":order,"arch":a.arch,"builder":a.config["builder"]})
        }
        ("GET", ["", "api", "v1", "jobs", id, "log"]) => logs::tail(&a.job(num(id)?).join("log"))?,
        ("GET", ["", "api", "v1", "logs", component]) => {
            logs::tail(&a.service_log_path(logs::Component::parse(component)?))?
        }
        ("GET", ["", "api", "v1", "batches"]) => apps[0].batches(None)?,
        ("GET", ["", "api", "v1", "batches", batch]) => apps[0].batches(Some(num(batch)?))?,
        ("GET", ["", "api", "v1", "batches", batch, "logs", package]) => {
            ensure!(valid(package), "invalid package name");
            logs::tail(&apps[0].update_log_dir(num(batch)?).join(package))?
        }
        ("GET", ["", "api", "v1", "jobs", id, "log", "raw", start @ ..]) if start.len() <= 1 => {
            let id = num(id)?;
            let mut f = fs::File::open(a.job(id).join("log"))?;
            let offset = start.first().map_or(Ok(0u64), |s| s.parse())?;
            let size = f.metadata()?.len();
            if offset > size {
                return Ok(data(json!({"error":"log offset exceeds file size"}), 416));
            }
            f.seek(SeekFrom::Start(offset))?;
            let len = size - offset;
            return Ok(Response::new(
                200.into(),
                vec![
                    header("Content-Type", "text/plain; charset=utf-8"),
                    header(
                        "Content-Disposition",
                        &format!("attachment; filename=kiln-{id}.log"),
                    ),
                ],
                f.take(len),
                Some(usize::try_from(len)?),
                None,
            )
            .boxed());
        }
        ("POST", ["", "api", "v1", "jobs", id, "publish"]) => a.publish(num(id)?)?,
        _ => return Ok(data(json!({"error":"unknown endpoint"}), 404)),
    };
    Ok(data(v, 200))
}
pub fn serve(repositories: Vec<Vec<Arc<App>>>) -> Result<()> {
    let a = &repositories[0][0];
    let addr = a.config["listen"].as_str().unwrap_or("127.0.0.1:8787");
    let server = Arc::new(Server::http(addr).map_err(|e| anyhow::anyhow!("{e}"))?);
    for apps in &repositories {
        let primary = &apps[0];
        eprintln!(
            "http://{addr}/repositories/{}/  token: {}",
            primary.name,
            primary.state.join("token").display()
        );
        manager::start(apps)?;
        for target in apps {
            target.start_monitor()?;
            target.start(primary)?;
        }
    }
    thread::scope(|scope| {
        for _ in 0..24 {
            scope.spawn(|| {
                for mut r in server.incoming_requests() {
                    let res = route(&repositories, &mut r)
                        .unwrap_or_else(|e| data(json!({"error":format!("{e:#}")}), 400));
                    let _ = r.respond(
                        res.with_header(header("Cache-Control", "no-store"))
                            .with_header(header("X-Content-Type-Options", "nosniff"))
                            .with_header(header("X-Frame-Options", "DENY")),
                    );
                }
            });
        }
    });
    Ok(())
}
