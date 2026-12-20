use crate::*;
use std::io::BufRead;

const TOOLS: [(&str, &str, &str); 6] = [
    (
        "health",
        "Read the build service health and current source revision",
        "",
    ),
    ("jobs", "List recent build attempts", ""),
    (
        "diagnose",
        "Inspect one build result, source and artifact hashes",
        "id",
    ),
    (
        "log",
        "Read the last 64 KiB of an untrusted build log",
        "id",
    ),
    (
        "plan",
        "Resolve a package dependency plan without building",
        "package",
    ),
    (
        "history",
        "Read previous Lilac attempts for one package",
        "package",
    ),
];
fn list() -> V {
    let tools:Vec<_>=TOOLS.iter().map(|(name,description,arg)|{
 let mut props=json!({});let mut required=vec![];
 if !arg.is_empty(){
 props[*arg]=if *arg=="id"{json!({"type":"integer","minimum":1})}else{json!({"type":"string"})};
 required.push(arg);
 }
 json!({"name":name,"description":description,"annotations":{"readOnlyHint":true},"inputSchema":{"type":"object","properties":props,"required":required,"additionalProperties":false}})
 }).collect();
    json!({"tools":tools})
}
fn call(addr: std::net::SocketAddr, key: &str, prefix: &str, params: &V) -> Result<V> {
    let args = &params["arguments"];
    let id = || {
        args["id"]
            .as_u64()
            .filter(|&i| i > 0)
            .context("invalid job id")
    };
    let pkg = || {
        args["package"]
            .as_str()
            .filter(|s| valid(s))
            .context("invalid package")
    };
    let path = match params["name"].as_str() {
        Some("health") => "health".to_owned(),
        Some("jobs") => "jobs".to_owned(),
        Some("diagnose") => format!("jobs/{}/diagnosis", id()?),
        Some("log") => format!("jobs/{}/log", id()?),
        Some("plan") => format!("plans/{}", pkg()?),
        Some("history") => format!("history/0/{}", pkg()?),
        _ => bail!("unknown read-only tool"),
    };
    let mut sock = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    sock.set_read_timeout(Some(Duration::from_secs(20)))?;
    write!(
        sock,
        "GET {prefix}/api/v1/{path} HTTP/1.0\r\nHost: {addr}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
    )?;
    let mut res = String::new();
    sock.take(4 * 1024 * 1024).read_to_string(&mut res)?;
    let (head, text) = res
        .split_once("\r\n\r\n")
        .context("invalid HTTP response")?;
    let _: V = serde_json::from_str(text)?;
    Ok(
        json!({"content":[{"type":"text","text":text}],"isError":!head.lines().next().unwrap_or_default().contains(" 200 ")}),
    )
}
pub fn serve(cfg: &V, prefix: &str) -> Result<()> {
    let addr: std::net::SocketAddr = cfg["listen"].as_str().unwrap_or("127.0.0.1:8787").parse()?;
    ensure!(
        addr.ip().is_loopback(),
        "MCP transport requires a local server"
    );
    let file = cfg["reader_file"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(cfg["state"].as_str().unwrap_or("state")).join("reader-token")
        });
    let key = fs::read_to_string(file)?;
    let key = key.trim();
    ensure!(
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid reader token"
    );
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
            Some("tools/list") => Ok(list()),
            Some("tools/call") => call(addr, key, prefix, &req["params"]),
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
