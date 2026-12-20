use super::*;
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
fn route(
    apps: &[Arc<App>],
    r: &mut Request,
    publish: &std::sync::Mutex<()>,
) -> Result<ResponseBox> {
    let path = r.url().to_owned();
    let parts: Vec<_> = path.split('/').collect();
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
    if method == "GET" && path == "/" {
        return Ok(Response::from_string(include_str!("ui.html"))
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
                        .filter_map(|p| filename(p).ok())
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
        ("POST", ["", "api", "v1", "sync"]) => apps[0].sync()?,
        ("POST", ["", "api", "v1", "check", n]) => a.check_versions(n)?,
        ("GET", ["", "api", "v1", "history", offset]) => a.history(offset.parse()?, None)?,
        ("GET", ["", "api", "v1", "history", offset, n]) => a.history(offset.parse()?, Some(n))?,
        ("GET", ["", "api", "v1", "builds"]) => a.build_packages()?,
        ("GET", ["", "api", "v1", "builds", name, before]) => {
            a.package_builds(name, before.parse()?)?
        }
        ("GET", ["", "api", "v1", "releases"]) => a.releases()?,
        ("POST", ["", "api", "v1", "releases", id, "activate"]) => {
            let _guard = publish
                .lock()
                .map_err(|_| anyhow::anyhow!("publisher unavailable"))?;
            a.activate(num(id)?)?
        }
        ("GET", ["", "api", "v1", "health"]) => {
            a.db()?
                .query_row("select count(*) from jobs", [], |r| r.get::<_, i64>(0))?;
            json!({"target_note":a.config["target_note"],"architectures":apps.iter().map(|a|&a.arch).collect::<Vec<_>>(),"arch":a.arch,"status":"ok","role":if admin{"admin"}else{"reader"},"workers":a.workers(),"node":a.config["node"],"revision":a.revision(),"version":env!("CARGO_PKG_VERSION")})
        }
        ("POST", ["", "api", "v1", "jobs", id, "cancel"]) => a.cancel(num(id)?)?,
        ("POST", ["", "api", "v1", "jobs", id, "retry"]) => {
            let j = a.jobs(num(id)?)?;
            ensure!(j["trial"] != true, "retry from editor");
            a.enqueue(j["name"].as_str().context("missing name")?, false)?
        }
        ("GET", ["", "api", "v1", "jobs", id, "diagnosis"]) => {
            let j = a.jobs(num(id)?)?;
            let code = match j["status"].as_str() {
                Some("failed") if j["error"].as_str().unwrap_or("").contains("hooks") => {
                    "HOOK_UNSUPPORTED"
                }
                Some("failed") => "BUILD_FAILED",
                Some("interrupted") => "SERVER_RESTART",
                _ => "NONE",
            };
            json!({"code":code,"job":j,"log":format!("jobs/{id}/log")})
        }
        ("GET", ["", "api", "v1", "packages"]) => apps[0].inventory()?,
        ("GET", ["", "api", "v1", "jobs"]) => {
            json!({"repo":a.name,"arch":a.arch,"builder":a.config["builder"],"jobs":a.jobs(0)?})
        }
        ("POST", ["", "api", "v1", "jobs"]) => {
            let mut body = String::new();
            r.as_reader().take(4097).read_to_string(&mut body)?;
            ensure!(body.len() <= 4096, "body too large");
            let input: V = serde_json::from_str(&body)?;
            let n = input["package"].as_str().context("missing package")?;
            return Ok(data(a.enqueue(n, false)?, 202));
        }
        ("GET", ["", "api", "v1", "jobs", id]) => a.jobs(num(id)?)?,
        ("GET", ["", "api", "v1", "plans", name]) => {
            let mut order = vec![];
            a.plan(&|n| a.sources().join(n), name, &mut vec![], &mut order)?;
            json!({"order":order,"arch":a.arch,"builder":a.config["builder"]})
        }
        ("GET", ["", "api", "v1", "jobs", id, "log"]) => {
            let p = a.job(num(id)?).join("log");
            let mut b = vec![];
            let offset = match fs::File::open(p) {
                Ok(mut f) => {
                    let offset = f.metadata()?.len().saturating_sub(65536);
                    f.seek(SeekFrom::Start(offset))?;
                    f.take(65536).read_to_end(&mut b)?;
                    offset
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e.into()),
            };
            json!({"tail":String::from_utf8_lossy(&b), "offset":offset})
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
        ("POST", ["", "api", "v1", "jobs", id, "publish"]) => {
            let _guard = publish
                .lock()
                .map_err(|_| anyhow::anyhow!("publisher unavailable"))?;
            a.publish(num(id)?)?
        }
        _ => return Ok(data(json!({"error":"unknown endpoint"}), 404)),
    };
    Ok(data(v, 200))
}
pub fn serve(apps: Vec<Arc<App>>) -> Result<()> {
    let a = &apps[0];
    let addr = a.config["listen"].as_str().unwrap_or("127.0.0.1:8787");
    let server = Arc::new(Server::http(addr).map_err(|e| anyhow::anyhow!("{e}"))?);
    eprintln!("http://{addr}  token: {}", a.state.join("token").display());
    for target in &apps {
        target.start_monitor()?;
        target.start();
    }
    let publish = Arc::new(std::sync::Mutex::new(()));
    thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                for mut r in server.incoming_requests() {
                    let res = route(&apps, &mut r, &publish)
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
