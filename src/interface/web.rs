use crate::*;
use tiny_http::{Header, Request, Response, ResponseBox, Server};
fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k, v).unwrap()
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
        ["", "mirror", repo, _, _] => {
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
            h.field.equiv("Authorization") && h.value.as_str() == format!("Bearer {token}")
        })
    };
    let admin = authorized(&a.token);
    if !(admin || method == "GET" && authorized(&a.reader)) {
        return Ok(data(json!({"error":"authorization required"}), 401));
    }
    if let ["", "api", "v1", "recipes", pkg, tail @ ..] = parts.as_slice() {
        let (v, status) = recipes::handle(&apps[0], a, pkg, tail, admin, &method, r.as_reader())?;
        return Ok(data(v, status));
    }
    let v = match (method.as_str(), parts.as_slice()) {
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
        ("GET", ["", "api", "v1", "recipe-versions", package]) => {
            apps[0].recipe_versions(package)?
        }
        ("POST", ["", "api", "v1", "releases", id, "activate"]) => a.activate(num(id)?)?,
        ("GET", ["", "api", "v1", "health"]) => {
            a.db()?
                .query_row("select count(*) from jobs", [], |r| r.get::<_, i64>(0))?;
            json!({"repo":a.name,"target_note":a.config["target_note"],"architectures":apps.iter().map(|a|&a.arch).collect::<Vec<_>>(),"arch":a.arch,"status":"ok","role":if admin{"admin"}else{"reader"},"workers":a.worker_capacity(),"node":a.config["node"],"revision":a.revision(),"version":env!("CARGO_PKG_VERSION")})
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
            let j = a.jobs(num(id)?)?;
            let code = match j["status"].as_str() {
                Some("failed") if j["error"].as_str().unwrap_or("").contains("hooks") => {
                    "HOOK_UNSUPPORTED"
                }
                Some("failed") => "BUILD_FAILED",
                Some("interrupted") => "SERVER_RESTART",
                Some("skipped") => "DEPENDENCY_FAILED",
                _ => "NONE",
            };
            json!({"code":code,"job":j,"log":format!("jobs/{id}/log")})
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
        for _ in 0..6 {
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
