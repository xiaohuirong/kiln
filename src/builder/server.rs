use super::*;
use hmac::{Hmac, Mac};
use rusqlite::OptionalExtension;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;
use tiny_http::{Header, Request, Response, ResponseBox, Server};

#[derive(Clone)]
pub(super) struct Worker {
    pub id: String,
    pub arch: String,
    pub socket: PathBuf,
    pub profiles: BTreeSet<String>,
    pub kinds: BTreeSet<String>,
    pub labels: BTreeSet<String>,
    pub weight: u64,
}

#[derive(Clone)]
pub(super) struct RemoteWorker {
    pub id: String,
    pub arch: String,
    pub profiles: BTreeSet<String>,
    pub kinds: BTreeSet<String>,
    pub labels: BTreeSet<String>,
    pub weight: u64,
    pub paused: bool,
    pub last_seen: i64,
    pub status: V,
}

pub(super) struct Service {
    pub storage: PathBuf,
    pub limit: u64,
    pub sources: BTreeMap<String, String>,
    pub allow_remote_workers: bool,
    pub lease_seconds: u64,
    pub max_retries: u64,
    pub retention_keep_jobs: usize,
    pub retention_blobs_days: u64,
    db_path: PathBuf,
    access_key: [u8; 32],
    worker_key: [u8; 32],
    base_url: String,
    workers: Vec<Worker>,
    samples: RwLock<BTreeMap<String, V>>,
    paused_static: RwLock<BTreeSet<String>>,
    remote_workers: RwLock<BTreeMap<String, RemoteWorker>>,
}

#[derive(Debug)]
struct ApiError {
    status: u16,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
    fn input(e: anyhow::Error) -> Self {
        Self::new(400, "invalid_request", e.to_string())
    }
    fn missing(what: &str) -> Self {
        Self::new(404, "not_found", format!("{what} not found"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        eprintln!("builder API: {e:#}");
        Self::new(500, "internal_error", "internal server error")
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

fn header(key: &str, value: &str) -> Header {
    Header::from_bytes(key, value).unwrap()
}

fn json_response(status: u16, v: V) -> ResponseBox {
    Response::from_string(v.to_string())
        .with_status_code(status)
        .with_header(header("Content-Type", "application/json"))
        .boxed()
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[allow(clippy::too_many_arguments)]
pub(super) fn worker_matches(
    arch: &str,
    profile: &str,
    kind: &str,
    labels: &[String],
    w_arch: &str,
    w_profiles: &BTreeSet<String>,
    w_kinds: &BTreeSet<String>,
    w_labels: &BTreeSet<String>,
) -> bool {
    w_arch == arch
        && w_kinds.contains(kind)
        && labels.iter().all(|l| w_labels.contains(l))
        && (kind != "arch-pkg" || w_profiles.contains(profile))
}

fn read_json_body(request: &mut Request, max_bytes: u64, allow_empty: bool) -> ApiResult<V> {
    let mut body = Vec::new();
    request
        .as_reader()
        .take(max_bytes + 1)
        .read_to_end(&mut body)
        .context("reading request")?;
    if body.len() as u64 > max_bytes {
        return Err(ApiError::new(
            413,
            "too_large",
            "request exceeds size limit",
        ));
    }
    if allow_empty && body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(json!({}));
    }
    serde_json::from_slice(&body).map_err(|_| ApiError::new(400, "invalid_request", "invalid JSON"))
}

fn init_database(db: &Connection) -> Result<()> {
    db.execute_batch(
        "pragma journal_mode=WAL;
        create table if not exists builder_jobs (
            id integer primary key autoincrement, arch text not null, profile text not null, spec text not null,
            status text not null default 'queued', created integer not null default(unixepoch()),
            started integer, finished integer, worker text, error text, artifacts text not null default '[]',
            kind text not null default 'arch-pkg', labels text not null default '[]',
            lease_until integer, retries integer not null default 0,
            name text, tags text not null default '[]'
        );
        create table if not exists builder_requests (
            request_key text primary key, fingerprint text not null, job integer not null
        );
        create index if not exists builder_queue on builder_jobs(status,arch,profile,id);",
    )?;
    let mut cols = BTreeSet::new();
    {
        let mut stmt = db.prepare("pragma table_info(builder_jobs)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            cols.insert(row.get::<_, String>(1)?);
        }
    }
    if !cols.contains("kind") {
        db.execute(
            "alter table builder_jobs add column kind text not null default 'arch-pkg'",
            [],
        )?;
    }
    if !cols.contains("labels") {
        db.execute(
            "alter table builder_jobs add column labels text not null default '[]'",
            [],
        )?;
    }
    if !cols.contains("lease_until") {
        db.execute(
            "alter table builder_jobs add column lease_until integer",
            [],
        )?;
    }
    if !cols.contains("retries") {
        db.execute(
            "alter table builder_jobs add column retries integer not null default 0",
            [],
        )?;
    }
    if !cols.contains("name") {
        db.execute("alter table builder_jobs add column name text", [])?;
    }
    if !cols.contains("tags") {
        db.execute(
            "alter table builder_jobs add column tags text not null default '[]'",
            [],
        )?;
    }
    db.execute_batch(
        "create index if not exists builder_queue_kind on builder_jobs(status,kind,arch,id);
        create index if not exists builder_jobs_status_arch_id on builder_jobs(status,arch,id);
        update builder_jobs set status='interrupted',finished=unixepoch(),error='builder restarted',lease_until=null
            where status in ('running','cancelling');",
    )?;
    Ok(())
}

fn parse_query_params(query: &str) -> ApiResult<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = percent_decode(key).map_err(ApiError::input)?;
        let value = percent_decode(value).map_err(ApiError::input)?;
        pairs.push((key, value));
    }
    Ok(pairs)
}

fn list_job_ids(
    db: &Connection,
    status: Option<&str>,
    arch: Option<&str>,
    tags: &[String],
    before: i64,
    limit: i64,
) -> Result<(Vec<i64>, Option<i64>)> {
    let mut sql = String::from("select id from builder_jobs where 1=1");
    let mut bind = Vec::<rusqlite::types::Value>::new();
    if let Some(status) = status {
        sql.push_str(" and status=?");
        bind.push(rusqlite::types::Value::Text(status.to_owned()));
    }
    if let Some(arch) = arch {
        sql.push_str(" and arch=?");
        bind.push(rusqlite::types::Value::Text(arch.to_owned()));
    }
    for tag in tags {
        sql.push_str(
            " and exists (select 1 from json_each(case when json_valid(builder_jobs.tags) and json_type(builder_jobs.tags)='array' then builder_jobs.tags else '[]' end) where value=?)",
        );
        bind.push(rusqlite::types::Value::Text(tag.clone()));
    }
    if before > 0 {
        sql.push_str(" and id<?");
        bind.push(rusqlite::types::Value::Integer(before));
    }
    sql.push_str(" order by id desc limit ?");
    bind.push(rusqlite::types::Value::Integer(limit + 1));

    let mut stmt = db.prepare(&sql)?;
    let mut ids = stmt
        .query_map(rusqlite::params_from_iter(bind.iter()), |r| {
            r.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if ids.len() > limit as usize {
        ids.truncate(limit as usize);
        ids.last().copied()
    } else {
        None
    };
    Ok((ids, next))
}

struct ValidatedJob<'a> {
    arch: &'a str,
    profile: String,
    kind: &'a str,
    labels: Vec<String>,
    name: Option<String>,
    tags: Vec<String>,
}

pub fn serve(config: V) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    config::validate_builder_server_config(&config)?;
    let access_key: [u8; 32] = Sha256::digest(configured_key(&config)?).into();
    let worker_key: [u8; 32] =
        if config.get("worker_key").is_some() || config.get("worker_key_file").is_some() {
            Sha256::digest(configured_key_pair(
                &config,
                "worker_key",
                "worker_key_file",
            )?)
            .into()
        } else {
            access_key
        };
    let storage = config_path(&config, "storage")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(storage)?;
    let storage = storage.canonicalize()?;
    for dir in ["blobs", "jobs"] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(storage.join(dir))?;
    }
    let lock = fs::File::options()
        .append(true)
        .create(true)
        .open(storage.join("builder.lock"))?;
    lock.try_lock().context("builder storage in use")?;
    let db_path = config["database"]
        .as_str()
        .map_or_else(|| storage.join("builder.db"), PathBuf::from);
    let db_lock = fs::File::options()
        .append(true)
        .create(true)
        .open(db_path.with_extension("builder-lock"))?;
    db_lock.try_lock().context("builder database in use")?;
    let base_url = config["public_url"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_owned();
    ensure!(
        base_url.is_empty() || (http_url(&base_url) && !base_url.contains(['?', '#'])),
        "invalid public_url"
    );
    let limit = config["max_upload_bytes"]
        .as_u64()
        .unwrap_or(2 * 1024 * MIB);
    ensure!(
        limit > 0 && limit <= INPUT_LIMIT,
        "invalid max_upload_bytes"
    );
    let lease_seconds = match config.get("lease_seconds") {
        Some(v) => {
            let n = v.as_u64().context("lease_seconds must be an integer")?;
            ensure!(
                (15..=3600).contains(&n),
                "lease_seconds must be between 15 and 3600"
            );
            n
        }
        None => 90,
    };
    let max_retries = match config.get("max_retries") {
        Some(v) => {
            let n = v.as_u64().context("max_retries must be an integer")?;
            ensure!(n <= 5, "max_retries must be between 0 and 5");
            n
        }
        None => 1,
    };
    let retention_keep_jobs = config["retention"]["jobs_per_package"]
        .as_u64()
        .unwrap_or(100) as usize;
    let retention_blobs_days = config["retention"]["blobs_days"].as_u64().unwrap_or(14);

    let mut workers = Vec::new();
    let mut sockets = BTreeSet::new();
    let config_workers = match config.get("workers") {
        Some(v) => Some(v.as_object().context("workers must be a table")?),
        None => None,
    };
    let has_static_workers = config_workers.is_some_and(|w| !w.is_empty());
    let allow_remote_workers = match config.get("allow_remote_workers") {
        Some(v) => v
            .as_bool()
            .context("allow_remote_workers must be a boolean")?,
        None => !has_static_workers,
    };
    ensure!(
        has_static_workers || allow_remote_workers,
        "configure at least one worker"
    );
    if let Some(config_workers) = config_workers {
        for (id, value) in config_workers {
            let arch = value["arch"]
                .as_str()
                .filter(|arch| valid(arch))
                .context("invalid worker arch")?;
            let socket = config_path(value, "socket")?;
            ensure!(
                valid(id) && socket.is_absolute(),
                "invalid worker id or socket"
            );
            ensure!(
                sockets.insert(socket.to_owned()),
                "worker socket is configured twice"
            );
            let mut profiles = BTreeSet::from([format!("extra-{arch}")]);
            if let Some(extra) = value.get("profiles") {
                for name in extra.as_array().context("profiles must be a list")? {
                    profiles.insert(
                        name.as_str()
                            .filter(|name| valid(name))
                            .context("invalid profile")?
                            .to_owned(),
                    );
                }
            }
            let kinds = if let Some(list) = value.get("kinds") {
                let arr = list.as_array().context("kinds must be a list")?;
                ensure!(!arr.is_empty(), "worker kinds must not be empty");
                let mut set = BTreeSet::new();
                for item in arr {
                    set.insert(
                        item.as_str()
                            .filter(|k| valid(k))
                            .context("invalid worker kind")?
                            .to_owned(),
                    );
                }
                set
            } else {
                BTreeSet::from(["arch-pkg".to_owned()])
            };
            let labels = if let Some(list) = value.get("labels") {
                parse_labels(list)?.into_iter().collect()
            } else {
                BTreeSet::new()
            };
            let weight = value
                .get("weight")
                .map(|v| {
                    v.as_u64()
                        .filter(|w| (1..=10000).contains(w))
                        .context("invalid worker weight")
                })
                .transpose()?
                .unwrap_or(100);
            workers.push(Worker {
                id: id.clone(),
                arch: arch.into(),
                socket: socket.into(),
                profiles,
                kinds,
                labels,
                weight,
            });
        }
    }
    let mut sources = BTreeMap::new();
    if let Some(value) = config.get("recipe_sources") {
        for (name, url) in value
            .as_object()
            .context("recipe_sources must be a table")?
        {
            let url = url.as_str().context("invalid recipe source")?;
            ensure!(
                valid(name) && (http_url(url) || Path::new(url).is_absolute()),
                "invalid recipe source {name}"
            );
            sources.insert(name.clone(), url.to_owned());
        }
    }
    let addr = config["listen"].as_str().unwrap_or("127.0.0.1:8790");
    let addr: std::net::SocketAddr = addr
        .parse()
        .context("listen must be an IP address and port")?;
    let server = Server::http(addr).map_err(|e| anyhow::anyhow!("{e}"))?;
    let base_url = if base_url.is_empty() {
        let bound = server
            .server_addr()
            .to_ip()
            .context("missing Builder listen address")?;
        if bound.ip().is_unspecified() {
            String::new()
        } else {
            format!("http://{bound}")
        }
    } else {
        base_url
    };
    let service = Arc::new(Service {
        storage,
        limit,
        sources,
        allow_remote_workers,
        lease_seconds,
        max_retries,
        retention_keep_jobs,
        retention_blobs_days,
        db_path,
        access_key,
        worker_key,
        base_url,
        workers,
        samples: Default::default(),
        paused_static: Default::default(),
        remote_workers: Default::default(),
    });
    init_database(&service.db()?)?;
    for worker in &service.workers {
        let node = worker.clone();
        let service = service.clone();
        thread::spawn(move || {
            loop {
                match worker::run_once(&service, &node) {
                    Ok(true) => continue,
                    Ok(false) => (),
                    Err(e) => eprintln!("builder worker {}: {e:#}", node.id),
                }
                thread::sleep(Duration::from_millis(500));
            }
        });
    }
    {
        let reaper = service.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(5));
                if let Err(e) = reaper.reap_expired_leases() {
                    eprintln!("builder lease reaper: {e:#}");
                }
            }
        });
    }
    if let Some(hours) = config["retention"]["interval_hours"]
        .as_u64()
        .filter(|h| *h > 0)
    {
        let gc_svc = service.clone();
        thread::spawn(move || {
            let interval = Duration::from_secs(hours.saturating_mul(3600).max(300));
            loop {
                thread::sleep(interval);
                if let Err(e) = gc::gc_builder_storage(
                    &gc_svc.storage,
                    &gc_svc.db_path,
                    gc_svc.retention_keep_jobs,
                    gc_svc.retention_blobs_days,
                    false,
                ) {
                    eprintln!("builder scheduled gc: {e:#}");
                }
            }
        });
    }
    eprintln!("kilnd listening at {}", server.server_addr());
    thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| {
                for mut request in server.incoming_requests() {
                    let result = service.route(&mut request).unwrap_or_else(|e| {
                        json_response(
                            e.status,
                            json!({"error":{"code":e.code,"message":e.message}}),
                        )
                    });
                    let _ = request.respond(
                        result
                            .with_header(header("Cache-Control", "no-store"))
                            .with_header(header("Referrer-Policy", "no-referrer"))
                            .with_header(header("X-Content-Type-Options", "nosniff")),
                    );
                }
            });
        }
    });
    Ok(())
}

impl Service {
    pub fn db(&self) -> Result<Connection> {
        let db = Connection::open(&self.db_path)?;
        db.busy_timeout(Duration::from_secs(10))?;
        Ok(db)
    }

    pub fn job_dir(&self, id: i64) -> PathBuf {
        self.storage.join("jobs").join(id.to_string())
    }
    pub fn blob(&self, hash: &str) -> PathBuf {
        self.storage.join("blobs").join(hash)
    }

    pub fn sample(&self, worker: &Worker, value: V) {
        if let Ok(mut samples) = self.samples.write() {
            samples.insert(worker.id.clone(), value);
        }
    }

    pub fn is_static_paused(&self, id: &str) -> bool {
        self.paused_static.read().is_ok_and(|set| set.contains(id))
    }

    pub fn cancelled(&self, id: i64) -> Result<bool> {
        Ok(self.db()?.query_row(
            "select status='cancelling' from builder_jobs where id=?",
            [id],
            |r| r.get(0),
        )?)
    }

    fn append_job_log_note(&self, id: i64, line: &str) {
        let dir = self.job_dir(id);
        let _ = fs::create_dir_all(&dir);
        if let Ok(mut file) = fs::File::options()
            .create(true)
            .append(true)
            .open(dir.join("build.log"))
        {
            let _ = writeln!(file, "{line}");
        }
    }

    fn reap_expired_leases(&self) -> Result<()> {
        let db = self.db()?;
        let mut stmt = db.prepare(
            "select id, status, retries from builder_jobs
             where status in ('running','cancelling')
               and lease_until is not null
               and lease_until < unixepoch()",
        )?;
        let expired: Vec<(i64, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, status, retries) in expired {
            if status == "cancelling" {
                let changed = db.execute(
                    "update builder_jobs set status='cancelled', finished=unixepoch(), lease_until=null
                     where id=?1 and status='cancelling' and lease_until is not null and lease_until < unixepoch()",
                    [id],
                )?;
                if changed > 0 {
                    self.append_job_log_note(
                        id,
                        "==> Worker lease expired while cancelling; marked cancelled.",
                    );
                }
            } else if (retries as u64) < self.max_retries {
                let changed = db.execute(
                    "update builder_jobs set status='queued', worker=null, started=null, lease_until=null, retries=retries+1
                     where id=?1 and status='running' and lease_until is not null and lease_until < unixepoch()",
                    [id],
                )?;
                if changed > 0 {
                    self.append_job_log_note(
                        id,
                        &format!(
                            "==> [kiln:stage=requeue] Worker lease expired; requeuing job (retry {}/{}).",
                            retries + 1,
                            self.max_retries
                        ),
                    );
                }
            } else {
                let changed = db.execute(
                    "update builder_jobs set status='interrupted', finished=unixepoch(), lease_until=null, error='worker lease expired'
                     where id=?1 and status='running' and lease_until is not null and lease_until < unixepoch()",
                    [id],
                )?;
                if changed > 0 {
                    self.append_job_log_note(id, "==> Worker lease expired; no retries remaining.");
                }
            }
        }
        Ok(())
    }

    fn check_bearer(&self, request: &Request, expected: &[u8; 32]) -> bool {
        request.headers().iter().any(|h| {
            h.field.equiv("Authorization")
                && h.value
                    .as_str()
                    .strip_prefix("Bearer ")
                    .filter(|v| v.len() <= 256)
                    .is_some_and(|value| {
                        Sha256::digest(value.as_bytes())
                            .iter()
                            .zip(expected)
                            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                            == 0
                    })
        })
    }

    fn authenticate(&self, request: &Request) -> bool {
        self.check_bearer(request, &self.access_key)
    }

    fn authenticate_worker(&self, request: &Request) -> bool {
        self.check_bearer(request, &self.worker_key) || self.check_bearer(request, &self.access_key)
    }

    fn unauthorized() -> ResponseBox {
        json_response(
            401,
            json!({"error":{"code":"unauthorized","message":"valid builder key required"}}),
        )
        .with_header(header("WWW-Authenticate", "Bearer"))
    }

    fn route(&self, request: &mut Request) -> ApiResult<ResponseBox> {
        let method = request.method().as_str().to_owned();
        let url = request.url().to_owned();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let parts = path.split('/').collect::<Vec<_>>();
        let id = |value: &str| -> ApiResult<i64> {
            value
                .parse()
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid job id"))
        };

        // Unauthenticated routes: Dashboard HTML shell and signed artifact downloads
        if matches!(
            (method.as_str(), parts.as_slice()),
            ("GET", ["", ""] | ["", "index.html"])
        ) {
            return Ok(Response::from_string(include_str!("ui.html"))
                .with_status_code(200)
                .with_header(header("Content-Type", "text/html; charset=utf-8"))
                .boxed());
        }
        if let ("GET" | "HEAD", ["", "api", "v1", "downloads", job, name]) =
            (method.as_str(), parts.as_slice())
        {
            let mut token = [0; 32];
            let supplied = query
                .split('&')
                .find_map(|part| part.strip_prefix("token="))
                .ok_or_else(|| ApiError::missing("artifact"))?;
            hex::decode_to_slice(supplied, &mut token)
                .map_err(|_| ApiError::missing("artifact"))?;
            return self.download_artifact(id(job)?, name, Some(&token));
        }

        // Worker-authenticated routes (accepts worker_key OR main key)
        match (method.as_str(), parts.as_slice()) {
            ("POST", ["", "api", "v1", "worker", "register"]) => {
                if !self.authenticate_worker(request) {
                    return Ok(Self::unauthorized());
                }
                return self.worker_register(request);
            }
            ("POST", ["", "api", "v1", "worker", "heartbeat"]) => {
                if !self.authenticate_worker(request) {
                    return Ok(Self::unauthorized());
                }
                return self.worker_heartbeat(request);
            }
            ("POST", ["", "api", "v1", "worker", "claim"]) => {
                if !self.authenticate_worker(request) {
                    return Ok(Self::unauthorized());
                }
                return self.worker_claim(request);
            }
            ("GET", ["", "api", "v1", "blobs", sha]) => {
                if !self.authenticate_worker(request) {
                    return Ok(Self::unauthorized());
                }
                return self.download_blob(sha);
            }
            ("POST", ["", "api", "v1", "jobs", job, "log", "append"]) => {
                if !self.authenticate_worker(request) {
                    return Ok(Self::unauthorized());
                }
                return self.worker_append_log(id(job)?, request);
            }
            ("POST", ["", "api", "v1", "jobs", job, "artifacts", "upload", name]) => {
                if !self.authenticate_worker(request) {
                    return Ok(Self::unauthorized());
                }
                return self.worker_upload_artifact(id(job)?, name, request);
            }
            ("POST", ["", "api", "v1", "jobs", job, "complete"]) => {
                if !self.authenticate_worker(request) {
                    return Ok(Self::unauthorized());
                }
                return self.worker_complete(id(job)?, request);
            }
            _ => {}
        }

        // Client/admin-authenticated routes (requires main access_key)
        if !self.authenticate(request) {
            return Ok(Self::unauthorized());
        }
        let params = parse_query_params(query)?;
        let param = |name: &str| -> Option<&str> {
            params
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let number = |name: &str, default: i64| -> ApiResult<i64> {
            param(name).map_or(Ok(default), |value| {
                value
                    .parse::<i64>()
                    .ok()
                    .filter(|v| *v >= 0)
                    .ok_or_else(|| ApiError::new(400, "invalid_request", format!("invalid {name}")))
            })
        };
        let res = match (method.as_str(), parts.as_slice()) {
            ("GET", ["", "api", "v1", "health"]) => json_response(
                200,
                json!({
                    "api_version": 1,
                    "status": "ok",
                    "features": ["recipe_files", "git_sources", "job_kinds", "remote_workers", "diagnosis", "gc"]
                }),
            ),
            ("GET", ["", "api", "v1", "workers"]) => self.list_workers()?,
            (
                "POST",
                [
                    "",
                    "api",
                    "v1",
                    "workers",
                    wid,
                    action @ ("pause" | "resume"),
                ],
            ) => self.set_worker_paused(wid, *action == "pause")?,
            ("POST", ["", "api", "v1", "gc"]) => {
                let body = read_json_body(request, 64 * 1024, true)?;
                let dry_run = body["dry_run"].as_bool().unwrap_or(false);
                let keep_jobs = body["keep_jobs"]
                    .as_u64()
                    .map(|n| n as usize)
                    .unwrap_or(self.retention_keep_jobs);
                let blobs_days = body["blobs_days"]
                    .as_u64()
                    .unwrap_or(self.retention_blobs_days);
                let report = gc::gc_builder_storage(
                    &self.storage,
                    &self.db_path,
                    keep_jobs,
                    blobs_days,
                    dry_run,
                )?;
                json_response(200, report)
            }
            ("POST", ["", "api", "v1", "blobs"]) => {
                if request
                    .body_length()
                    .is_some_and(|len| len as u64 > self.limit)
                {
                    return Err(ApiError::new(413, "too_large", "upload exceeds size limit"));
                }
                let dir = self.storage.join("blobs");
                let (tmp, mut output) = Temporary::new(&dir)?;
                let size =
                    std::io::copy(&mut request.as_reader().take(self.limit + 1), &mut output)
                        .context("blob upload failed")?;
                if size > self.limit {
                    return Err(ApiError::new(413, "too_large", "upload exceeds size limit"));
                }
                output.sync_all().context("sync blob")?;
                let digest = build::checksum(&tmp.0)?;
                let blob = self.blob(&digest);
                match fs::hard_link(&tmp.0, &blob) {
                    Ok(()) => fs::File::open(&dir)
                        .and_then(|f| f.sync_all())
                        .context("sync blob directory")?,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(e) => return Err(anyhow::Error::from(e).into()),
                }
                json_response(201, json!({"sha256":digest,"size":size}))
            }
            ("POST", ["", "api", "v1", "jobs"]) => {
                let spec = read_json_body(request, MIB, false)?;
                let key = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Idempotency-Key"))
                    .map(|h| h.value.as_str());
                let (job, status) = self.submit(&spec, key)?;
                let url = format!("{}/api/v1/jobs/{job}", self.base_url);
                json_response(202, json!({"id":job,"status":status,"url":url}))
                    .with_header(header("Location", &url))
            }
            ("GET", ["", "api", "v1", "jobs"]) => {
                let status = param("status")
                    .map(|value| {
                        valid_job_status(value).then_some(value).ok_or_else(|| {
                            ApiError::new(400, "invalid_request", format!("invalid status {value}"))
                        })
                    })
                    .transpose()?;
                let arch = param("arch")
                    .map(|value| {
                        valid(value).then_some(value).ok_or_else(|| {
                            ApiError::new(400, "invalid_request", format!("invalid arch {value}"))
                        })
                    })
                    .transpose()?;
                let raw_tags = params
                    .iter()
                    .filter_map(|(key, value)| (key == "tag").then_some(value.as_str()))
                    .collect::<Vec<_>>();
                let tags = normalize_tags(raw_tags).map_err(ApiError::input)?;
                let before = number("before", 0)?;
                let limit = number("limit", 50)?.clamp(1, 100);
                let db = self.db()?;
                let (ids, next) = list_job_ids(&db, status, arch, &tags, before, limit)?;
                let jobs = ids
                    .into_iter()
                    .map(|id| self.job(id))
                    .collect::<ApiResult<Vec<_>>>()?;
                json_response(200, json!({"jobs":jobs,"next_before":next}))
            }
            ("GET", ["", "api", "v1", "jobs", job]) => json_response(200, self.job(id(job)?)?),
            ("GET", ["", "api", "v1", "jobs", job, "diagnosis"]) => self.diagnose_job(id(job)?)?,
            ("POST", ["", "api", "v1", "jobs", job, "cancel"]) => {
                let job = id(job)?;
                let db = self.db()?;
                let changed = db.execute(
                    "update builder_jobs set
                    status=case status when 'queued' then 'cancelled' else 'cancelling' end,
                    finished=case status when 'queued' then unixepoch() end,
                    lease_until=case status when 'queued' then null else lease_until end
                    where id=? and status in ('queued','running')",
                    [job],
                )?;
                let info = self.job(job)?;
                if changed == 0
                    && !matches!(info["status"].as_str(), Some("cancelling" | "cancelled"))
                {
                    return Err(ApiError::new(
                        409,
                        "not_cancellable",
                        "job is already finished",
                    ));
                }
                json_response(200, info)
            }
            ("GET", ["", "api", "v1", "jobs", job, "log"]) => {
                let job = id(job)?;
                let info = self.job(job)?;
                let offset = number("offset", 0)? as u64;
                let limit = number("limit", 65536)?.clamp(1, 262144) as u64;
                let path = self.job_dir(job).join("build.log");
                let mut bytes = Vec::new();
                match fs::File::open(path) {
                    Ok(mut file) => {
                        file.seek(SeekFrom::Start(offset))
                            .context("log seek failed")?;
                        file.take(limit)
                            .read_to_end(&mut bytes)
                            .context("log read failed")?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(anyhow::Error::from(e).into()),
                }
                json_response(
                    200,
                    json!({"id":job,"status":info["status"],"offset":offset,"next_offset":offset+bytes.len() as u64,
                    "text":String::from_utf8_lossy(&bytes)}),
                )
            }
            ("GET" | "HEAD", ["", "api", "v1", "jobs", job, "artifacts", name]) => {
                self.download_artifact(id(job)?, name, None)?
            }
            ("GET", ["", "api", "v1", "jobs", job, "artifacts"]) => {
                let info = self.job(id(job)?)?;
                json_response(200, json!({"artifacts":info["artifacts"]}))
            }
            _ => return Err(ApiError::missing("endpoint")),
        };
        Ok(res)
    }

    fn list_workers(&self) -> ApiResult<ResponseBox> {
        let samples = self
            .samples
            .read()
            .map_err(|_| anyhow::anyhow!("worker samples unavailable"))?;
        let paused_static = self
            .paused_static
            .read()
            .map_err(|_| anyhow::anyhow!("paused worker state unavailable"))?;
        let remotes = self
            .remote_workers
            .read()
            .map_err(|_| anyhow::anyhow!("remote workers unavailable"))?;
        let now = unix_now();
        let mut workers = Vec::new();
        for w in &self.workers {
            let status = samples
                .get(&w.id)
                .cloned()
                .unwrap_or_else(|| json!({"online":false}));
            let online = status["online"] == true;
            workers.push(json!({
                "id": w.id,
                "arch": w.arch,
                "mode": "socket",
                "profiles": w.profiles,
                "kinds": w.kinds,
                "labels": w.labels,
                "weight": w.weight,
                "paused": paused_static.contains(&w.id),
                "online": online,
                "status": status,
            }));
        }
        for rw in remotes.values() {
            let online = now.saturating_sub(rw.last_seen) <= self.lease_seconds as i64;
            let mut status = rw.status.clone();
            if let Some(obj) = status.as_object_mut() {
                obj.insert("online".into(), json!(online));
                if !online && !obj.contains_key("error") {
                    obj.insert("error".into(), json!("heartbeat timed out"));
                }
            } else {
                status = json!({"online": online});
            }
            workers.push(json!({
                "id": rw.id,
                "arch": rw.arch,
                "mode": "remote",
                "profiles": rw.profiles,
                "kinds": rw.kinds,
                "labels": rw.labels,
                "weight": rw.weight,
                "paused": rw.paused,
                "last_seen": rw.last_seen,
                "online": online,
                "status": status,
            }));
        }
        Ok(json_response(200, json!({"workers": workers})))
    }

    fn set_worker_paused(&self, id: &str, pause: bool) -> ApiResult<ResponseBox> {
        if self.workers.iter().any(|w| w.id == id) {
            let mut set = self
                .paused_static
                .write()
                .map_err(|_| anyhow::anyhow!("paused worker lock poisoned"))?;
            if pause {
                set.insert(id.to_owned());
            } else {
                set.remove(id);
            }
            return Ok(json_response(
                200,
                json!({"id": id, "paused": pause, "mode": "socket"}),
            ));
        }
        let mut remotes = self
            .remote_workers
            .write()
            .map_err(|_| anyhow::anyhow!("remote workers lock poisoned"))?;
        if let Some(rw) = remotes.get_mut(id) {
            rw.paused = pause;
            return Ok(json_response(
                200,
                json!({"id": id, "paused": pause, "mode": "remote"}),
            ));
        }
        Err(ApiError::missing("worker"))
    }

    fn worker_register(&self, request: &mut Request) -> ApiResult<ResponseBox> {
        if !self.allow_remote_workers {
            return Err(ApiError::new(
                403,
                "remote_workers_disabled",
                "remote workers are disabled on this server",
            ));
        }
        let body = read_json_body(request, 64 * 1024, false)?;
        let id = body["id"]
            .as_str()
            .filter(|s| valid(s) && s.len() <= 128)
            .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid worker id"))?;
        if self.workers.iter().any(|w| w.id == id) {
            return Err(ApiError::new(
                409,
                "worker_conflict",
                "worker id conflicts with static socket worker",
            ));
        }
        let arch = body["arch"]
            .as_str()
            .filter(|s| valid(s))
            .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid worker arch"))?;
        let mut profiles = BTreeSet::from([format!("extra-{arch}")]);
        if let Some(arr) = body.get("profiles").and_then(V::as_array) {
            for item in arr {
                let p = item
                    .as_str()
                    .filter(|s| valid(s))
                    .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid profile"))?;
                profiles.insert(p.to_owned());
            }
        }
        let kinds = if let Some(arr) = body.get("kinds").and_then(V::as_array) {
            let mut set = BTreeSet::new();
            for item in arr {
                let k = item
                    .as_str()
                    .filter(|s| valid(s))
                    .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid kind"))?;
                set.insert(k.to_owned());
            }
            if set.is_empty() {
                set.insert("arch-pkg".to_owned());
            }
            set
        } else {
            BTreeSet::from(["arch-pkg".to_owned()])
        };
        let labels = if let Some(val) = body.get("labels") {
            parse_labels(val)
                .map_err(ApiError::input)?
                .into_iter()
                .collect()
        } else {
            BTreeSet::new()
        };
        let weight = body["weight"].as_u64().unwrap_or(100).clamp(1, 10000);
        let status = body
            .get("status")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"online": true}));
        let mut remotes = self
            .remote_workers
            .write()
            .map_err(|_| anyhow::anyhow!("remote workers lock poisoned"))?;
        let paused = remotes.get(id).is_some_and(|existing| existing.paused);
        remotes.insert(
            id.to_owned(),
            RemoteWorker {
                id: id.to_owned(),
                arch: arch.to_owned(),
                profiles,
                kinds,
                labels,
                weight,
                paused,
                last_seen: unix_now(),
                status,
            },
        );
        Ok(json_response(
            200,
            json!({"ok": true, "id": id, "lease_seconds": self.lease_seconds}),
        ))
    }

    fn worker_heartbeat(&self, request: &mut Request) -> ApiResult<ResponseBox> {
        if !self.allow_remote_workers {
            return Err(ApiError::new(
                403,
                "remote_workers_disabled",
                "remote workers are disabled on this server",
            ));
        }
        let body = read_json_body(request, 64 * 1024, false)?;
        let id = body["id"]
            .as_str()
            .filter(|s| valid(s))
            .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid worker id"))?;
        let paused = {
            let mut remotes = self
                .remote_workers
                .write()
                .map_err(|_| anyhow::anyhow!("remote workers lock poisoned"))?;
            let Some(rw) = remotes.get_mut(id) else {
                return Err(ApiError::missing("remote worker"));
            };
            rw.last_seen = unix_now();
            if let Some(status) = body.get("status").filter(|v| v.is_object()) {
                rw.status = status.clone();
            }
            rw.paused
        };
        let mut cancel_jobs = Vec::new();
        if let Some(active) = body.get("active_jobs").and_then(V::as_array) {
            let db = self.db()?;
            for item in active.iter().take(32) {
                if let Some(job_id) = item.as_i64().filter(|n| *n > 0) {
                    db.execute(
                        "update builder_jobs set lease_until=unixepoch()+?1
                         where id=?2 and worker=?3 and status in ('running','cancelling')",
                        params![self.lease_seconds as i64, job_id, id],
                    )?;
                    let cancelling: Option<bool> = db
                        .query_row(
                            "select status='cancelling' from builder_jobs where id=?1 and worker=?2",
                            params![job_id, id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if cancelling == Some(true) {
                        cancel_jobs.push(job_id);
                    }
                }
            }
        }
        Ok(json_response(
            200,
            json!({
                "ok": true,
                "paused": paused,
                "cancel_jobs": cancel_jobs,
                "lease_seconds": self.lease_seconds,
            }),
        ))
    }

    fn worker_claim(&self, request: &mut Request) -> ApiResult<ResponseBox> {
        if !self.allow_remote_workers {
            return Err(ApiError::new(
                403,
                "remote_workers_disabled",
                "remote workers are disabled on this server",
            ));
        }
        let body = read_json_body(request, 16 * 1024, false)?;
        let id = body["id"]
            .as_str()
            .filter(|s| valid(s))
            .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid worker id"))?;
        let rw = {
            let mut remotes = self
                .remote_workers
                .write()
                .map_err(|_| anyhow::anyhow!("remote workers lock poisoned"))?;
            let Some(rw) = remotes.get_mut(id) else {
                return Err(ApiError::missing("remote worker"));
            };
            rw.last_seen = unix_now();
            rw.clone()
        };
        if rw.paused || rw.status["blocked"].is_string() {
            return Ok(json_response(200, json!({"job": V::Null})));
        }
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidates: Vec<(i64, String, String, String, String)> = {
            let mut stmt = tx.prepare(
                "select id, kind, profile, labels, spec from builder_jobs
                 where status='queued' and arch=?1 order by id asc limit 200",
            )?;
            let rows = stmt.query_map([&rw.arch], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let chosen = candidates
            .into_iter()
            .find(|(_, kind, profile, labels_raw, _)| {
                let labels: Vec<String> = serde_json::from_str(labels_raw).unwrap_or_default();
                worker_matches(
                    &rw.arch,
                    profile,
                    kind,
                    &labels,
                    &rw.arch,
                    &rw.profiles,
                    &rw.kinds,
                    &rw.labels,
                )
            });
        let Some((job_id, kind, profile, _labels_raw, spec_raw)) = chosen else {
            return Ok(json_response(200, json!({"job": V::Null})));
        };
        let changed = tx.execute(
            "update builder_jobs set status='running', started=unixepoch(), worker=?1, lease_until=unixepoch()+?2
             where id=?3 and status='queued'",
            params![rw.id, self.lease_seconds as i64, job_id],
        )?;
        if changed == 0 {
            return Ok(json_response(200, json!({"job": V::Null})));
        }
        tx.commit()?;
        let dir = self.job_dir(job_id);
        fs::create_dir_all(dir.join("artifacts"))?;
        self.append_job_log_note(
            job_id,
            &format!("==> Remote worker {} ({}, kind={})", rw.id, rw.arch, kind),
        );
        let spec: V = serde_json::from_str(&spec_raw).context("invalid job spec")?;
        let timeout_seconds = spec["timeout_seconds"].as_u64().unwrap_or(3600);
        Ok(json_response(
            200,
            json!({
                "job": {
                    "id": job_id,
                    "arch": rw.arch,
                    "kind": kind,
                    "profile": profile,
                    "spec": spec,
                    "timeout_seconds": timeout_seconds,
                }
            }),
        ))
    }

    fn download_blob(&self, sha: &str) -> ApiResult<ResponseBox> {
        if !digest(sha) {
            return Err(ApiError::missing("blob"));
        }
        let path = self.blob(sha);
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return Err(ApiError::missing("blob"));
        }
        Ok(
            Response::from_file(fs::File::open(path).context("open blob")?)
                .with_header(header("ETag", &format!("\"{sha}\"")))
                .with_header(header("Content-Type", "application/octet-stream"))
                .boxed(),
        )
    }

    fn request_worker_id(request: &Request) -> Option<&str> {
        request
            .headers()
            .iter()
            .find(|h| h.field.equiv("X-Worker-Id"))
            .map(|h| h.value.as_str())
    }

    fn worker_append_log(&self, job_id: i64, request: &mut Request) -> ApiResult<ResponseBox> {
        let worker_hdr = Self::request_worker_id(request).map(str::to_owned);
        let db = self.db()?;
        let row: Option<(String, Option<String>)> = db
            .query_row(
                "select status, worker from builder_jobs where id=?",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((status, assigned)) = row else {
            return Err(ApiError::missing("job"));
        };
        if !matches!(status.as_str(), "running" | "cancelling") {
            return Err(ApiError::new(
                409,
                "invalid_state",
                "job is not actively running",
            ));
        }
        if let Some(wid) = worker_hdr
            && assigned.as_deref() != Some(wid.as_str())
        {
            return Err(ApiError::new(
                403,
                "worker_mismatch",
                "job is assigned to a different worker",
            ));
        }
        let mut bytes = Vec::new();
        request
            .as_reader()
            .take(MIB + 1)
            .read_to_end(&mut bytes)
            .context("reading log chunk")?;
        if bytes.len() as u64 > MIB {
            return Err(ApiError::new(
                413,
                "too_large",
                "log chunk exceeds 1 MiB limit",
            ));
        }
        let dir = self.job_dir(job_id);
        fs::create_dir_all(&dir)?;
        let mut file = fs::File::options()
            .create(true)
            .append(true)
            .open(dir.join("build.log"))?;
        file.write_all(&bytes)?;
        Ok(json_response(
            200,
            json!({"ok": true, "appended": bytes.len()}),
        ))
    }

    fn worker_upload_artifact(
        &self,
        job_id: i64,
        name: &str,
        request: &mut Request,
    ) -> ApiResult<ResponseBox> {
        let worker_hdr = Self::request_worker_id(request).map(str::to_owned);
        let db = self.db()?;
        let row: Option<(String, Option<String>, String)> = db
            .query_row(
                "select status, worker, kind from builder_jobs where id=?",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((status, assigned, kind)) = row else {
            return Err(ApiError::missing("job"));
        };
        if !matches!(status.as_str(), "running" | "cancelling") {
            return Err(ApiError::new(
                409,
                "invalid_state",
                "job is not actively running",
            ));
        }
        if let Some(wid) = worker_hdr
            && assigned.as_deref() != Some(wid.as_str())
        {
            return Err(ApiError::new(
                403,
                "worker_mismatch",
                "job is assigned to a different worker",
            ));
        }
        if !allowed_artifact_name(name, &kind) {
            return Err(ApiError::new(
                400,
                "invalid_request",
                format!("disallowed artifact filename {name} for kind {kind}"),
            ));
        }
        if request
            .body_length()
            .is_some_and(|len| len as u64 > self.limit)
        {
            return Err(ApiError::new(413, "too_large", "upload exceeds size limit"));
        }
        let artifacts_dir = self.job_dir(job_id).join("artifacts");
        fs::create_dir_all(&artifacts_dir)?;
        let (tmp, mut output) = Temporary::new(&artifacts_dir)?;
        let size = std::io::copy(&mut request.as_reader().take(self.limit + 1), &mut output)
            .context("artifact upload failed")?;
        if size > self.limit {
            return Err(ApiError::new(413, "too_large", "upload exceeds size limit"));
        }
        output.sync_all().context("sync artifact")?;
        let sha = build::checksum(&tmp.0)?;
        let dst = artifacts_dir.join(name);
        if dst.exists() {
            let _ = fs::remove_file(&dst);
        }
        fs::hard_link(&tmp.0, &dst)?;
        Ok(json_response(
            201,
            json!({"name": name, "sha256": sha, "size": size}),
        ))
    }

    fn worker_complete(&self, job_id: i64, request: &mut Request) -> ApiResult<ResponseBox> {
        let body = read_json_body(request, MIB, false)?;
        let worker_id = body["worker"]
            .as_str()
            .filter(|s| valid(s))
            .ok_or_else(|| ApiError::new(400, "invalid_request", "missing worker id"))?;
        let reported_status = body["status"]
            .as_str()
            .filter(|s| matches!(*s, "success" | "failed" | "cancelled"))
            .ok_or_else(|| ApiError::new(400, "invalid_request", "invalid completion status"))?;
        let reported_error = body["error"].as_str().map(str::to_owned);

        let db = self.db()?;
        let row: Option<(String, Option<String>, String, String, String)> = db
            .query_row(
                "select status, worker, arch, kind, spec from builder_jobs where id=?",
                [job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((db_status, assigned, arch, kind, spec_raw)) = row else {
            return Err(ApiError::missing("job"));
        };
        if !matches!(db_status.as_str(), "running" | "cancelling") {
            return Err(ApiError::new(
                409,
                "invalid_state",
                "job is already finished",
            ));
        }
        if assigned.as_deref() != Some(worker_id) {
            return Err(ApiError::new(
                403,
                "worker_mismatch",
                "job is assigned to a different worker",
            ));
        }

        let (final_status, final_error, final_artifacts) =
            if db_status == "cancelling" || reported_status == "cancelled" {
                ("cancelled", None, json!([]))
            } else if reported_status == "failed" {
                (
                    "failed",
                    reported_error.or_else(|| Some("remote worker reported failure".into())),
                    json!([]),
                )
            } else {
                // Verify uploaded artifacts on disk
                let spec: V = serde_json::from_str(&spec_raw).unwrap_or_else(|_| json!({}));
                let expected_version = spec["expected_version"].as_str();
                let artifacts_dir = self.job_dir(job_id).join("artifacts");
                let verify = (|| -> Result<V> {
                    let list = body["artifacts"]
                        .as_array()
                        .context("missing artifacts array")?;
                    ensure!(!list.is_empty(), "Worker returned no artifacts");
                    let mut seen = BTreeSet::new();
                    let mut verified = Vec::new();
                    for item in list {
                        let name = item["name"]
                            .as_str()
                            .filter(|n| allowed_artifact_name(n, &kind))
                            .context("invalid artifact name")?;
                        ensure!(seen.insert(name.to_owned()), "duplicate artifact {name}");
                        let path = artifacts_dir.join(name);
                        ensure!(
                            path.symlink_metadata().is_ok_and(|m| m.is_file()),
                            "uploaded artifact missing on disk: {name}"
                        );
                        let actual_sha = build::checksum(&path)?;
                        if let Some(expected_sha) = item["sha256"].as_str() {
                            ensure!(
                                actual_sha == expected_sha,
                                "artifact {name} SHA-256 mismatch"
                            );
                        }
                        let size = path.metadata()?.len();
                        if kind == "arch-pkg" {
                            verified.push(worker::inspect_arch_package(
                                &path,
                                &arch,
                                expected_version,
                                &actual_sha,
                                size,
                            )?);
                        } else {
                            verified.push(json!({
                                "name": name,
                                "arch": arch,
                                "kind": kind,
                                "media_type": artifact_media_type(name),
                                "sha256": actual_sha,
                                "size": size,
                            }));
                        }
                    }
                    Ok(json!(verified))
                })();
                match verify {
                    Ok(manifest) => ("success", None, manifest),
                    Err(e) => {
                        let msg = format!("{e:#}");
                        self.append_job_log_note(
                            job_id,
                            &format!("==> Artifact verification failed: {msg}"),
                        );
                        ("failed", Some(msg), json!([]))
                    }
                }
            };

        db.execute(
            "update builder_jobs
             set status=case status when 'cancelling' then 'cancelled' else ?1 end,
                 error=case status when 'cancelling' then null else ?2 end,
                 artifacts=case status when 'cancelling' then '[]' else ?3 end,
                 finished=unixepoch(),
                 lease_until=null
             where id=?4 and worker=?5",
            params![
                final_status,
                final_error,
                final_artifacts.to_string(),
                job_id,
                worker_id
            ],
        )?;
        Ok(json_response(200, self.job(job_id)?))
    }

    fn diagnose_job(&self, id: i64) -> ApiResult<ResponseBox> {
        let info = self.job(id)?;
        let status = info["status"].as_str().unwrap_or("");
        let error = info["error"].as_str().unwrap_or("");
        let log_path = self.job_dir(id).join("build.log");
        let log_text = match fs::File::open(log_path) {
            Ok(mut file) => {
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                let tail: u64 = 128 * 1024;
                if len > tail {
                    let _ = file.seek(SeekFrom::Start(len - tail));
                }
                let mut buf = Vec::new();
                let _ = file.take(tail).read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            }
            Err(_) => String::new(),
        };
        let analysis = diagnosis::analyze(status, error, &log_text);
        Ok(json_response(
            200,
            json!({
                "id": id,
                "status": status,
                "analysis": analysis,
                "job": info,
            }),
        ))
    }

    fn download_mac(&self, id: i64, name: &str, sha: &str) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.access_key).expect("valid HMAC key");
        mac.update(b"kiln-builder/artifact-download/v1\0");
        mac.update(&id.to_be_bytes());
        mac.update(name.as_bytes());
        mac.update(b"\0");
        mac.update(sha.as_bytes());
        mac
    }

    fn download_artifact(
        &self,
        id: i64,
        name: &str,
        token: Option<&[u8; 32]>,
    ) -> ApiResult<ResponseBox> {
        let row: Option<(String, String)> = self
            .db()?
            .query_row(
                "select kind, artifacts from builder_jobs where id=? and status='success'",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((kind, manifest)) = row else {
            return Err(ApiError::missing("artifact"));
        };
        if !allowed_artifact_name(name, &kind) {
            return Err(ApiError::missing("artifact"));
        }
        let artifacts: V = serde_json::from_str(&manifest).context("invalid artifact manifest")?;
        let artifact = artifacts
            .as_array()
            .into_iter()
            .flatten()
            .find(|value| value["name"] == name)
            .ok_or_else(|| ApiError::missing("artifact"))?;
        let sha = artifact["sha256"]
            .as_str()
            .context("artifact SHA-256 missing")?;
        if let Some(token) = token {
            self.download_mac(id, name, sha)
                .verify_slice(token)
                .map_err(|_| ApiError::missing("artifact"))?;
        }
        let file = self.job_dir(id).join("artifacts").join(name);
        if !file
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && Some(meta.len()) == artifact["size"].as_u64())
        {
            return Err(ApiError::missing("artifact file"));
        }
        Ok(
            Response::from_file(fs::File::open(file).context("open artifact")?)
                .with_header(header("ETag", &format!("\"{sha}\"")))
                .with_header(header("Content-Type", "application/octet-stream"))
                .with_header(header(
                    "Content-Disposition",
                    &format!("attachment; filename=\"{name}\""),
                ))
                .boxed(),
        )
    }

    fn submit(&self, spec: &V, key: Option<&str>) -> ApiResult<(i64, String)> {
        if key.is_some_and(|key| !valid(key) || key.len() > 128) {
            return Err(ApiError::new(
                400,
                "invalid_request",
                "invalid Idempotency-Key",
            ));
        }
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let body = spec.to_string();
        let fingerprint = format!("{:x}", Sha256::digest(&body));
        if let Some(request) = key {
            let previous: Option<(i64, String, String)> = tx.query_row(
                "select j.id,r.fingerprint,j.status from builder_requests r join builder_jobs j on j.id=r.job
                 where r.request_key=?", [request], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
            ).optional()?;
            if let Some((id, old, status)) = previous {
                if old != fingerprint {
                    return Err(ApiError::new(
                        409,
                        "idempotency_conflict",
                        "request key is bound to a different job input",
                    ));
                }
                return Ok((id, status));
            }
        }
        let validated = self.validate(spec).map_err(ApiError::input)?;
        let labels_json = serde_json::to_string(&validated.labels)?;
        let tags_json = serde_json::to_string(&validated.tags)?;
        let job: i64 = tx.query_row(
            "insert into builder_jobs(arch,profile,spec,kind,labels,name,tags) values(?,?,?,?,?,?,?) returning id",
            params![
                validated.arch,
                validated.profile,
                body,
                validated.kind,
                labels_json,
                validated.name,
                tags_json
            ],
            |r| r.get(0),
        )?;
        if let Some(request) = key {
            tx.execute(
                "insert into builder_requests values(?,?,?)",
                params![request, fingerprint, job],
            )?;
        }
        tx.commit()?;
        Ok((job, "queued".to_owned()))
    }

    fn job(&self, id: i64) -> ApiResult<V> {
        let db = self.db()?;
        let row = db
            .query_row(
                "select arch,profile,status,created,started,finished,worker,error,artifacts,kind,labels,retries,name,tags
                 from builder_jobs where id=?",
                [id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, i64>(11)?,
                        r.get::<_, Option<String>>(12)?,
                        r.get::<_, Option<String>>(13)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| ApiError::missing("job"))?;
        let mut artifacts: V = serde_json::from_str(&row.8).context("invalid artifact manifest")?;
        for a in artifacts.as_array_mut().context("invalid artifact list")? {
            let name = a["name"].as_str().context("missing name")?;
            let sha = a["sha256"].as_str().context("artifact SHA-256 missing")?;
            let token = hex::encode(self.download_mac(id, name, sha).finalize().into_bytes());
            a["url"] = json!(format!(
                "{}/api/v1/downloads/{id}/{name}?token={token}",
                self.base_url
            ));
        }
        let labels: V = serde_json::from_str(&row.10).unwrap_or_else(|_| json!([]));
        let name = row.12.filter(|value| !value.is_empty());
        let tags: V = row
            .13
            .as_deref()
            .and_then(|raw| serde_json::from_str::<V>(raw).ok())
            .filter(V::is_array)
            .unwrap_or_else(|| json!([]));
        Ok(json!({
            "id": id,
            "name": name,
            "arch": row.0,
            "profile": row.1,
            "kind": row.9,
            "labels": labels,
            "tags": tags,
            "status": row.2,
            "created": row.3,
            "started": row.4,
            "finished": row.5,
            "worker": row.6,
            "error": row.7,
            "retries": row.11,
            "artifacts": artifacts,
        }))
    }

    fn validate<'a>(&self, spec: &'a V) -> Result<ValidatedJob<'a>> {
        ensure!(spec.is_object(), "expected an object");
        let arch = spec["arch"]
            .as_str()
            .filter(|v| valid(v))
            .context("invalid arch")?;
        let kind = match spec.get("kind") {
            Some(v) => v
                .as_str()
                .filter(|s| valid(s))
                .context("invalid job kind")?,
            None => "arch-pkg",
        };
        let profile = match spec.get("profile") {
            Some(v) => v
                .as_str()
                .filter(|s| valid(s))
                .context("invalid profile")?
                .to_owned(),
            None => format!("extra-{arch}"),
        };
        let labels = match spec.get("labels") {
            Some(v) => parse_labels(v)?,
            None => Vec::new(),
        };
        let name = match spec.get("name") {
            Some(v) if !v.is_null() => Some(
                v.as_str()
                    .context("invalid job name")
                    .and_then(parse_job_name)?,
            ),
            _ => None,
        };
        let tags = match spec.get("tags") {
            Some(v) if !v.is_null() => parse_tags(v)?,
            _ => Vec::new(),
        };

        let static_match = self.workers.iter().any(|w| {
            worker_matches(
                arch,
                &profile,
                kind,
                &labels,
                &w.arch,
                &w.profiles,
                &w.kinds,
                &w.labels,
            )
        });
        let now = unix_now();
        let remote_match = self.remote_workers.read().is_ok_and(|remotes| {
            remotes.values().any(|rw| {
                now.saturating_sub(rw.last_seen) <= self.lease_seconds as i64
                    && worker_matches(
                        arch,
                        &profile,
                        kind,
                        &labels,
                        &rw.arch,
                        &rw.profiles,
                        &rw.kinds,
                        &rw.labels,
                    )
            })
        });
        ensure!(
            static_match || remote_match || self.allow_remote_workers,
            "no worker configured for architecture/profile"
        );

        if let Some(ep) = spec.get("entrypoint") {
            ensure!(
                ep.as_str().is_some_and(entrypoint_path),
                "invalid entrypoint path"
            );
        }
        if let Some(args) = spec.get("args") {
            let arr = args
                .as_array()
                .filter(|a| a.len() <= 64)
                .context("args must be an array of at most 64 strings")?;
            for item in arr {
                ensure!(
                    item.as_str().is_some_and(|s| s.len() <= 4096),
                    "invalid arg string"
                );
            }
        }
        if let Some(env_map) = spec.get("env") {
            let obj = env_map
                .as_object()
                .filter(|m| m.len() <= 64)
                .context("env must be an object with at most 64 entries")?;
            for (k, v) in obj {
                ensure!(
                    !k.is_empty()
                        && k.len() <= 64
                        && k.bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                    "invalid env key {k}"
                );
                ensure!(
                    v.as_str().is_some_and(|s| s.len() <= 4096),
                    "invalid env value for {k}"
                );
            }
        }

        if kind == "arch-pkg" {
            let hash = spec["pkgbuild"]
                .as_str()
                .filter(|v| digest(v))
                .context("invalid pkgbuild blob digest")?;
            let meta = self
                .blob(hash)
                .symlink_metadata()
                .context("PKGBUILD blob missing")?;
            ensure!(
                meta.is_file() && (1..=MIB).contains(&meta.len()),
                "invalid PKGBUILD size"
            );
            if let Some(pins) = spec.get("git_sources") {
                recipes::pkgbuild::validate_pins(pins)?;
            }
            if let Some(version) = spec.get("expected_version") {
                ensure!(
                    version.as_str().is_some_and(|text| {
                        !text.is_empty()
                            && text.len() <= 512
                            && text
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._+-~:".contains(&b))
                    }),
                    "invalid expected package version"
                );
            }
        } else {
            if let Some(val) = spec.get("pkgbuild").filter(|v| !v.is_null()) {
                let hash = val
                    .as_str()
                    .filter(|v| digest(v))
                    .context("invalid pkgbuild blob digest")?;
                let meta = self
                    .blob(hash)
                    .symlink_metadata()
                    .context("PKGBUILD blob missing")?;
                ensure!(
                    meta.is_file() && (1..=MIB).contains(&meta.len()),
                    "invalid PKGBUILD size"
                );
            }
            let has_files = spec
                .get("files")
                .and_then(V::as_array)
                .is_some_and(|f| !f.is_empty());
            let has_recipe = spec.get("recipe").is_some_and(|v| !v.is_null());
            let has_entrypoint = spec
                .get("entrypoint")
                .and_then(V::as_str)
                .is_some_and(|s| !s.is_empty());
            ensure!(
                has_files || has_recipe || has_entrypoint,
                "non-arch-pkg job requires at least one of files, recipe, or entrypoint"
            );
        }

        if let Some(files) = spec.get("files") {
            let files = files
                .as_array()
                .filter(|files| files.len() <= 4096)
                .context("invalid recipe file list")?;
            let mut paths = BTreeSet::new();
            for file in files {
                let path = file["path"]
                    .as_str()
                    .filter(|name| {
                        if kind == "arch-pkg" {
                            recipe_path(name)
                        } else {
                            entrypoint_path(name)
                        }
                    })
                    .context("invalid recipe file path")?;
                ensure!(paths.insert(path), "duplicate recipe file {path}");
                let hash = file["sha256"]
                    .as_str()
                    .filter(|hash| digest(hash))
                    .context("invalid recipe file digest")?;
                let meta = self
                    .blob(hash)
                    .symlink_metadata()
                    .context("recipe file blob missing")?;
                ensure!(
                    meta.is_file() && meta.len() <= self.limit,
                    "invalid recipe file size"
                );
                ensure!(
                    file.get("executable").is_none_or(V::is_boolean),
                    "invalid recipe file executable flag"
                );
            }
            for path in &paths {
                for (index, _) in path.match_indices('/') {
                    ensure!(
                        !paths.contains(&path[..index]),
                        "conflicting recipe file paths"
                    );
                }
            }
        }
        if let Some(value) = spec.get("timeout_seconds") {
            ensure!(
                value.as_u64().is_some_and(|v| (1..=86400).contains(&v)),
                "invalid timeout_seconds"
            );
        }
        let mut entries = BTreeSet::new();
        if let Some(list) = spec.get("dependencies") {
            let list = list
                .as_array()
                .filter(|list| list.len() <= 128)
                .context("invalid dependency list")?;
            for dep in list {
                let name = dep["name"]
                    .as_str()
                    .filter(|n| {
                        if kind == "arch-pkg" {
                            package_name(n)
                        } else {
                            n.len() <= 255 && valid(n)
                        }
                    })
                    .context("invalid dependency filename")?;
                ensure!(entries.insert(name), "duplicate dependency {name}");
                if let Some(url) = dep.get("url") {
                    ensure!(url.as_str().is_some_and(http_url), "invalid dependency URL");
                }
                if let Some(value) = dep.get("sha256") {
                    let hash = value
                        .as_str()
                        .filter(|v| digest(v))
                        .context("invalid dependency SHA-256")?;
                    if dep.get("url").is_none() {
                        ensure!(
                            self.blob(hash)
                                .symlink_metadata()
                                .is_ok_and(|m| m.is_file()),
                            "dependency blob missing"
                        );
                    }
                } else {
                    ensure!(dep.get("url").is_some(), "missing dependency URL or blob");
                }
            }
        }
        if let Some(origin) = spec.get("recipe") {
            let source = origin["source"].as_str().context("invalid recipe source")?;
            ensure!(self.sources.contains_key(source), "unknown recipe source");
            ensure!(
                origin["revision"]
                    .as_str()
                    .is_some_and(recipes::pkgbuild::full_commit),
                "invalid recipe revision"
            );
            ensure!(
                origin["directory"]
                    .as_str()
                    .is_some_and(|dir| dir.len() <= 512 && dir.split('/').all(valid)),
                "invalid recipe directory"
            );
        }
        Ok(ValidatedJob {
            arch,
            profile,
            kind,
            labels,
            name,
            tags,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_builder_jobs_table_safely() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "create table builder_jobs (
                id integer primary key autoincrement, arch text not null, profile text not null, spec text not null,
                status text not null default 'queued', created integer not null default(unixepoch()),
                started integer, finished integer, worker text, error text, artifacts text not null default '[]'
            );
            insert into builder_jobs(arch, profile, spec, status) values('x86_64', 'extra-x86_64', '{}', 'running');",
        )?;
        init_database(&db)?;
        // Second call must be idempotent.
        init_database(&db)?;
        let (kind, labels, retries, status, name, tags): (
            String,
            String,
            i64,
            String,
            Option<String>,
            String,
        ) = db.query_row(
            "select kind, labels, retries, status, name, tags from builder_jobs where id=1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;
        assert_eq!(kind, "arch-pkg");
        assert_eq!(labels, "[]");
        assert_eq!(retries, 0);
        assert_eq!(status, "interrupted");
        assert_eq!(name, None);
        assert_eq!(tags, "[]");
        Ok(())
    }

    #[test]
    fn filters_jobs_before_cursor_and_limit_without_gaps_or_duplicates() -> Result<()> {
        let db = Connection::open_in_memory()?;
        init_database(&db)?;
        let fixtures = [
            // (arch, status, name, tags)
            ("x86_64", "failed", Some("pkg-1"), r#"["nightly","core"]"#),
            ("aarch64", "failed", Some("pkg-2"), r#"["nightly"]"#),
            ("x86_64", "success", Some("pkg-3"), r#"["nightly"]"#),
            ("x86_64", "failed", None, "[]"), // legacy-like row
            ("x86_64", "failed", Some("pkg-5"), r#"["nightly-2"]"#), // must not match "nightly"
            ("x86_64", "failed", Some("pkg-6"), r#"["nightly","core"]"#),
            ("x86_64", "failed", Some("pkg-7"), r#"["nightly"]"#),
            ("aarch64", "success", Some("pkg-8"), r#"["release"]"#),
            ("x86_64", "failed", Some("pkg-9"), r#"["nightly","core"]"#),
        ];
        for (arch, status, name, tags) in fixtures {
            db.execute(
                "insert into builder_jobs(arch,profile,spec,status,name,tags) values(?,?,'{}',?,?,?)",
                params![arch, format!("extra-{arch}"), status, name, tags],
            )?;
        }

        // Filter: status=failed, arch=x86_64, tag=nightly -> matches IDs 9, 7, 6, 1 (desc).
        let (page1, next1) = list_job_ids(
            &db,
            Some("failed"),
            Some("x86_64"),
            &["nightly".into()],
            0,
            2,
        )?;
        assert_eq!(page1, vec![9, 7]);
        assert_eq!(next1, Some(7));

        let (page2, next2) = list_job_ids(
            &db,
            Some("failed"),
            Some("x86_64"),
            &["nightly".into()],
            next1.unwrap(),
            2,
        )?;
        assert_eq!(page2, vec![6, 1]);
        assert_eq!(next2, None);

        // Multi-tag AND filter: tag=nightly + tag=core -> matches IDs 9, 6, 1.
        let (multi1, mnext1) = list_job_ids(
            &db,
            Some("failed"),
            Some("x86_64"),
            &["nightly".into(), "core".into()],
            0,
            2,
        )?;
        assert_eq!(multi1, vec![9, 6]);
        assert_eq!(mnext1, Some(6));
        let (multi2, mnext2) = list_job_ids(
            &db,
            Some("failed"),
            Some("x86_64"),
            &["nightly".into(), "core".into()],
            mnext1.unwrap(),
            2,
        )?;
        assert_eq!(multi2, vec![1]);
        assert_eq!(mnext2, None);

        // Legacy row (id=4) appears when no tag filter is applied, and does not error.
        let (all_failed_x86, _) = list_job_ids(&db, Some("failed"), Some("x86_64"), &[], 0, 20)?;
        assert_eq!(all_failed_x86, vec![9, 7, 6, 5, 4, 1]);
        Ok(())
    }

    #[test]
    fn parses_percent_encoded_and_repeated_query_params() -> Result<()> {
        let parsed =
            parse_query_params("status=failed&tag=env%3Dprod&tag=tier%3Acore&tag=raw=val&limit=10")
                .expect("valid query");
        assert_eq!(
            parsed,
            vec![
                ("status".into(), "failed".into()),
                ("tag".into(), "env=prod".into()),
                ("tag".into(), "tier:core".into()),
                ("tag".into(), "raw=val".into()),
                ("limit".into(), "10".into()),
            ]
        );
        assert!(parse_query_params("tag=%ZZ").is_err());
        Ok(())
    }

    #[test]
    fn matches_workers_by_arch_kind_profile_and_labels() {
        let profiles = BTreeSet::from(["extra-aarch64".to_owned()]);
        let kinds = BTreeSet::from(["arch-pkg".to_owned(), "image".to_owned()]);
        let labels = BTreeSet::from(["native".to_owned(), "kvm".to_owned()]);

        assert!(worker_matches(
            "aarch64",
            "extra-aarch64",
            "arch-pkg",
            &["native".into()],
            "aarch64",
            &profiles,
            &kinds,
            &labels
        ));
        assert!(!worker_matches(
            "aarch64",
            "multilib",
            "arch-pkg",
            &[],
            "aarch64",
            &profiles,
            &kinds,
            &labels
        ));
        assert!(worker_matches(
            "aarch64",
            "ignored-for-image",
            "image",
            &["kvm".into(), "native".into()],
            "aarch64",
            &profiles,
            &kinds,
            &labels
        ));
        assert!(!worker_matches(
            "aarch64",
            "extra-aarch64",
            "image",
            &["gpu".into()],
            "aarch64",
            &profiles,
            &kinds,
            &labels
        ));
    }
}
