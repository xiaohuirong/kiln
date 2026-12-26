use crate::*;
use std::io::BufRead;

fn tool_def(name: &str, description: &str, read_only: bool, properties: V, required: &[&str]) -> V {
    let annotations = if read_only {
        json!({"readOnlyHint": true})
    } else {
        json!({"readOnlyHint": false, "destructiveHint": false})
    };
    json!({
        "name": name,
        "description": description,
        "annotations": annotations,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        }
    })
}

fn list(allow_trial: bool) -> V {
    let arch_prop = json!({"type": "string", "description": "Optional target architecture"});
    let id_prop = json!({"type": "integer", "minimum": 1});
    let pkg_prop = json!({"type": "string"});
    let file_prop =
        json!({"type": "string", "description": "Recipe filename, e.g. PKGBUILD or lilac.yaml"});
    let etag_prop = json!({"type": "string", "description": "Current etag returned by read_recipe or save_draft"});

    let mut tools = vec![
        tool_def(
            "health",
            "Read the build service health and current source revision",
            true,
            json!({}),
            &[],
        ),
        tool_def(
            "jobs",
            "List recent build attempts",
            true,
            json!({"arch": arch_prop}),
            &[],
        ),
        tool_def(
            "diagnose",
            "Inspect one build result, structured failure analysis, source and artifact hashes",
            true,
            json!({"id": id_prop, "arch": arch_prop}),
            &["id"],
        ),
        tool_def(
            "log",
            "Read the last 64 KiB of an untrusted build log",
            true,
            json!({"id": id_prop, "arch": arch_prop}),
            &["id"],
        ),
        tool_def(
            "plan",
            "Resolve a package dependency plan without building",
            true,
            json!({"package": pkg_prop, "arch": arch_prop}),
            &["package"],
        ),
        tool_def(
            "history",
            "Read previous Lilac attempts for one package",
            true,
            json!({"package": pkg_prop, "arch": arch_prop}),
            &["package"],
        ),
        tool_def(
            "overview",
            "Read cross-arch repository overview, queue counts, recent failures, and package x arch matrix",
            true,
            json!({}),
            &[],
        ),
        tool_def(
            "nodes",
            "Read worker fleet status, load, memory, slots, and pause state across all architectures",
            true,
            json!({}),
            &[],
        ),
        tool_def(
            "releases",
            "Inspect published packages, mirror files, pending builds, and release generations",
            true,
            json!({"arch": arch_prop}),
            &[],
        ),
        tool_def(
            "list_recipes",
            "List all packages in the repository",
            true,
            json!({}),
            &[],
        ),
        tool_def(
            "recipe_files",
            "List editable files in a package directory",
            true,
            json!({"package": pkg_prop}),
            &["package"],
        ),
        tool_def(
            "read_recipe",
            "Read a recipe file (including draft, conflict flag, and etag when authorized)",
            true,
            json!({"package": pkg_prop, "file": file_prop}),
            &["package", "file"],
        ),
        tool_def(
            "recipe_history",
            "List Git commit history for one package recipe",
            true,
            json!({"package": pkg_prop}),
            &["package"],
        ),
        tool_def(
            "recipe_diff",
            "Compare a package recipe between two Git commit revisions (from may be 'empty', to may be 'current')",
            true,
            json!({
                "package": pkg_prop,
                "from": {"type": "string", "description": "Base full commit hash or 'empty'"},
                "to": {"type": "string", "description": "Target full commit hash or 'current'"}
            }),
            &["package", "from", "to"],
        ),
        tool_def(
            "batches",
            "List recent update and build batches",
            true,
            json!({}),
            &[],
        ),
        tool_def(
            "batch_detail",
            "Inspect one batch report",
            true,
            json!({"id": id_prop}),
            &["id"],
        ),
        tool_def(
            "update_log",
            "Read recipe update log for a package in a batch",
            true,
            json!({"batch": id_prop, "package": pkg_prop}),
            &["batch", "package"],
        ),
        tool_def(
            "job_inputs",
            "Read pinned inputs, Git source commits, and locked dependency hashes for a job",
            true,
            json!({"id": id_prop, "arch": arch_prop}),
            &["id"],
        ),
        tool_def(
            "job_artifacts",
            "Read artifact manifest and file availability for a job",
            true,
            json!({"id": id_prop, "arch": arch_prop}),
            &["id"],
        ),
        tool_def(
            "package_builds",
            "List build history for a package",
            true,
            json!({
                "package": pkg_prop,
                "arch": arch_prop,
                "before": {"type": "integer", "minimum": 0}
            }),
            &["package"],
        ),
        tool_def(
            "recipe_versions",
            "Read version observation and Git pin history for a package",
            true,
            json!({"package": pkg_prop}),
            &["package"],
        ),
        tool_def(
            "service_logs",
            "Read structured JSONL tail of manager, scheduler, or publish service logs",
            true,
            json!({
                "component": {"type": "string", "enum": ["manager", "scheduler", "publish"]},
                "arch": arch_prop
            }),
            &["component"],
        ),
    ];

    if allow_trial {
        tools.extend([
            tool_def(
                "save_draft",
                "Save a shared recipe draft in SQLite without touching Git main",
                false,
                json!({
                    "package": pkg_prop,
                    "file": file_prop,
                    "etag": etag_prop,
                    "text": {"type": "string"}
                }),
                &["package", "file", "etag", "text"],
            ),
            tool_def(
                "discard_draft",
                "Discard a saved recipe draft",
                false,
                json!({
                    "package": pkg_prop,
                    "file": file_prop,
                    "etag": etag_prop
                }),
                &["package", "file", "etag"],
            ),
            tool_def(
                "trial_build",
                "Launch an isolated, unpublishable trial build using the saved draft",
                false,
                json!({
                    "package": pkg_prop,
                    "file": file_prop,
                    "etag": etag_prop,
                    "arch": arch_prop
                }),
                &["package", "file", "etag"],
            ),
            tool_def(
                "check_upstream",
                "Check upstream versions for a package via nvchecker",
                false,
                json!({"package": pkg_prop}),
                &["package"],
            ),
        ]);
    }

    json!({"tools": tools})
}

fn request(
    addr: std::net::SocketAddr,
    key: &str,
    method: &str,
    url: &str,
    body: Option<&V>,
) -> Result<V> {
    let mut sock = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    sock.set_read_timeout(Some(Duration::from_secs(60)))?;
    if let Some(payload) = body {
        let encoded = serde_json::to_string(payload)?;
        write!(
            sock,
            "{method} {url} HTTP/1.0\r\nHost: {addr}\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            encoded.len()
        )?;
        sock.write_all(encoded.as_bytes())?;
    } else {
        write!(
            sock,
            "{method} {url} HTTP/1.0\r\nHost: {addr}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
        )?;
    }
    let mut res = String::new();
    sock.take(4 * 1024 * 1024).read_to_string(&mut res)?;
    let (head, text) = res
        .split_once("\r\n\r\n")
        .context("invalid HTTP response")?;
    let _: V = serde_json::from_str(text)?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    Ok(json!({
        "content": [{"type": "text", "text": text}],
        "isError": !matches!(status, Some(200..=299))
    }))
}

fn call(
    addr: std::net::SocketAddr,
    key: &str,
    prefix: &str,
    primary_arch: &str,
    allow_trial: bool,
    params: &V,
) -> Result<V> {
    let args = &params["arguments"];
    let positive_id = |field: &str| {
        args[field]
            .as_u64()
            .filter(|&i| i > 0)
            .with_context(|| format!("invalid {field}"))
    };
    let pkg = || {
        args["package"]
            .as_str()
            .filter(|s| valid(s))
            .context("invalid package")
    };
    let file = || {
        args["file"]
            .as_str()
            .filter(|s| valid(s))
            .context("invalid file")
    };
    let etag = || {
        args["etag"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("invalid etag")
    };
    let arch_prefix = || -> Result<String> {
        match args.get("arch") {
            None | Some(V::Null) => Ok(prefix.to_owned()),
            Some(v) => {
                let arch = v.as_str().filter(|s| valid(s)).context("invalid arch")?;
                if arch == primary_arch {
                    Ok(prefix.to_owned())
                } else {
                    Ok(format!("{prefix}/targets/{arch}"))
                }
            }
        }
    };

    let (method, url, body): (&str, String, Option<V>) = match params["name"].as_str() {
        Some("health") => ("GET", format!("{prefix}/api/v1/health"), None),
        Some("jobs") => ("GET", format!("{}/api/v1/jobs", arch_prefix()?), None),
        Some("diagnose") => (
            "GET",
            format!(
                "{}/api/v1/jobs/{}/diagnosis",
                arch_prefix()?,
                positive_id("id")?
            ),
            None,
        ),
        Some("log") => (
            "GET",
            format!("{}/api/v1/jobs/{}/log", arch_prefix()?, positive_id("id")?),
            None,
        ),
        Some("plan") => (
            "GET",
            format!("{}/api/v1/plans/{}", arch_prefix()?, pkg()?),
            None,
        ),
        Some("history") => (
            "GET",
            format!("{}/api/v1/history/0/{}", arch_prefix()?, pkg()?),
            None,
        ),
        Some("overview") => ("GET", format!("{prefix}/api/v1/overview"), None),
        Some("nodes") => ("GET", format!("{prefix}/api/v1/nodes"), None),
        Some("releases") => (
            "GET",
            format!("{}/api/v1/releases/detail", arch_prefix()?),
            None,
        ),
        Some("list_recipes") => ("GET", format!("{prefix}/api/v1/packages"), None),
        Some("recipe_files") => ("GET", format!("{prefix}/api/v1/recipes/{}", pkg()?), None),
        Some("read_recipe") => (
            "GET",
            format!("{prefix}/api/v1/recipes/{}/{}", pkg()?, file()?),
            None,
        ),
        Some("recipe_history") => (
            "GET",
            format!("{prefix}/api/v1/recipe-history/{}", pkg()?),
            None,
        ),
        Some("recipe_diff") => {
            let from = args["from"]
                .as_str()
                .filter(|s| *s == "empty" || recipes::pkgbuild::full_commit(s))
                .context("invalid from revision")?;
            let to = args["to"]
                .as_str()
                .filter(|s| *s == "current" || recipes::pkgbuild::full_commit(s))
                .context("invalid to revision")?;
            (
                "GET",
                format!("{prefix}/api/v1/recipe-diff/{}/{from}/{to}", pkg()?),
                None,
            )
        }
        Some("batches") => ("GET", format!("{prefix}/api/v1/batches"), None),
        Some("batch_detail") => (
            "GET",
            format!("{prefix}/api/v1/batches/{}", positive_id("id")?),
            None,
        ),
        Some("update_log") => (
            "GET",
            format!(
                "{prefix}/api/v1/batches/{}/logs/{}",
                positive_id("batch")?,
                pkg()?
            ),
            None,
        ),
        Some("job_inputs") => (
            "GET",
            format!(
                "{}/api/v1/jobs/{}/inputs",
                arch_prefix()?,
                positive_id("id")?
            ),
            None,
        ),
        Some("job_artifacts") => (
            "GET",
            format!(
                "{}/api/v1/jobs/{}/artifacts",
                arch_prefix()?,
                positive_id("id")?
            ),
            None,
        ),
        Some("package_builds") => {
            let before = match args.get("before") {
                None | Some(V::Null) => 0,
                Some(v) => v.as_u64().context("invalid before cursor")?,
            };
            (
                "GET",
                format!("{}/api/v1/builds/{}/{before}", arch_prefix()?, pkg()?),
                None,
            )
        }
        Some("recipe_versions") => (
            "GET",
            format!("{prefix}/api/v1/recipe-versions/{}", pkg()?),
            None,
        ),
        Some("service_logs") => {
            let component = args["component"]
                .as_str()
                .filter(|c| matches!(*c, "manager" | "scheduler" | "publish"))
                .context("invalid log component")?;
            (
                "GET",
                format!("{}/api/v1/logs/{component}", arch_prefix()?),
                None,
            )
        }
        Some("save_draft") if allow_trial => {
            let text = args["text"].as_str().context("missing text")?;
            (
                "POST",
                format!("{prefix}/api/v1/recipes/{}/{}", pkg()?, file()?),
                Some(json!({"etag": etag()?, "text": text})),
            )
        }
        Some("discard_draft") if allow_trial => (
            "POST",
            format!("{prefix}/api/v1/recipes/{}/{}", pkg()?, file()?),
            Some(json!({"action": "discard", "etag": etag()?})),
        ),
        Some("trial_build") if allow_trial => (
            "POST",
            format!("{}/api/v1/recipes/{}/{}", arch_prefix()?, pkg()?, file()?),
            Some(json!({"action": "build", "etag": etag()?})),
        ),
        Some("check_upstream") if allow_trial => (
            "POST",
            format!("{prefix}/api/v1/check/{}", pkg()?),
            Some(json!({})),
        ),
        _ => bail!("unknown tool"),
    };

    request(addr, key, method, &url, body.as_ref())
}

pub fn serve_with_options(cfg: &V, prefix: &str, allow_trial: bool) -> Result<()> {
    let addr: std::net::SocketAddr = cfg["listen"].as_str().unwrap_or("127.0.0.1:8787").parse()?;
    ensure!(
        addr.ip().is_loopback(),
        "MCP transport requires a local server"
    );
    let state_dir = Path::new(cfg["state"].as_str().unwrap_or("state"));
    let reader_path = || {
        cfg["reader_file"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("reader-token"))
    };
    let file = if allow_trial {
        if let Some(agent_file) = cfg["agent_file"].as_str() {
            PathBuf::from(agent_file)
        } else {
            let agent_path = state_dir.join("agent-token");
            if agent_path.is_file() {
                agent_path
            } else {
                reader_path()
            }
        }
    } else {
        reader_path()
    };
    let key = fs::read_to_string(file)?;
    let key = key.trim();
    ensure!(
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid token"
    );
    let primary_arch = cfg["arch"].as_str().unwrap_or(std::env::consts::ARCH);
    for line in std::io::stdin().lock().lines() {
        let req: V = serde_json::from_str(&line?).unwrap_or(V::Null);
        if req.get("id").is_none() && !req.is_null() {
            continue;
        }
        let result = match req["method"].as_str() {
            Some("initialize") => Ok(
                json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"kiln","version":env!("CARGO_PKG_VERSION")}}),
            ),
            Some("ping") => Ok(json!({})),
            Some("tools/list") => Ok(list(allow_trial)),
            Some("tools/call") => {
                call(addr, key, prefix, primary_arch, allow_trial, &req["params"])
            }
            _ => Err(anyhow::anyhow!("method not found")),
        };
        let mut response = json!({"id":req["id"],"jsonrpc":"2.0"});
        match result {
            Ok(v) => response["result"] = v,
            Err(e) => response["error"] = json!({"code":-32602,"message":e.to_string()}),
        }
        println!("{response}");
    }
    Ok(())
}
