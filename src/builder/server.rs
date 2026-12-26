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
}
pub(super) struct Service {
    pub storage: PathBuf,
    pub limit: u64,
    pub sources: BTreeMap<String, String>,
    db_path: PathBuf,
    access_key: [u8; 32],
    base_url: String,
    workers: Vec<Worker>,
    samples: RwLock<BTreeMap<String, V>>,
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

pub fn serve(config: V) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let access_key = Sha256::digest(configured_key(&config)?).into();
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
    let mut workers = Vec::new();
    let mut sockets = BTreeSet::new();
    let config_workers = config["workers"]
        .as_object()
        .filter(|w| !w.is_empty())
        .context("configure at least one worker")?;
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
        workers.push(Worker {
            id: id.clone(),
            arch: arch.into(),
            socket: socket.into(),
            profiles,
        });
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
        db_path,
        access_key,
        base_url,
        workers,
        samples: Default::default(),
    });
    service.db()?.execute_batch(
        "pragma journal_mode=WAL;
        create table if not exists builder_jobs (
            id integer primary key autoincrement, arch text not null, profile text not null, spec text not null,
            status text not null default 'queued', created integer not null default(unixepoch()),
            started integer, finished integer, worker text, error text, artifacts text not null default '[]'
        );
        create table if not exists builder_requests (
            request_key text primary key, fingerprint text not null, job integer not null
        );
        create index if not exists builder_queue on builder_jobs(status,arch,profile,id);
        update builder_jobs set status='interrupted',finished=unixepoch(),error='builder restarted'
            where status in ('running','cancelling');"
    )?;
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
    pub fn cancelled(&self, id: i64) -> Result<bool> {
        Ok(self.db()?.query_row(
            "select status='cancelling' from builder_jobs where id=?",
            [id],
            |r| r.get(0),
        )?)
    }

    fn authenticate(&self, request: &Request) -> bool {
        request.headers().iter().any(|h| {
            h.field.equiv("Authorization")
                && h.value
                    .as_str()
                    .strip_prefix("Bearer ")
                    .filter(|v| v.len() <= 256)
                    .is_some_and(|value| {
                        Sha256::digest(value.as_bytes())
                            .iter()
                            .zip(self.access_key)
                            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                            == 0
                    })
        })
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
        if !self.authenticate(request) {
            return Ok(json_response(
                401,
                json!({"error":{"code":"unauthorized","message":"valid builder key required"}}),
            )
            .with_header(header("WWW-Authenticate", "Bearer")));
        }
        let params = query
            .split('&')
            .filter_map(|part| part.split_once('='))
            .collect::<BTreeMap<_, _>>();
        let number = |name: &str, default: i64| -> ApiResult<i64> {
            params.get(name).map_or(Ok(default), |value| {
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
                json!({"api_version":1,"status":"ok","features":["recipe_files","git_sources"]}),
            ),
            ("GET", ["", "api", "v1", "workers"]) => {
                let samples = self
                    .samples
                    .read()
                    .map_err(|_| anyhow::anyhow!("worker samples unavailable"))?;
                let workers = self
                    .workers
                    .iter()
                    .map(|w| {
                        json!({"id":w.id,"arch":w.arch,"profiles":w.profiles,
                    "status":samples.get(&w.id).cloned().unwrap_or_else(||json!({"online":false}))})
                    })
                    .collect::<Vec<_>>();
                json_response(200, json!({"workers":workers}))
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
                let mut body = Vec::new();
                request
                    .as_reader()
                    .take(MIB + 1)
                    .read_to_end(&mut body)
                    .context("reading request")?;
                if body.len() as u64 > MIB {
                    return Err(ApiError::new(
                        413,
                        "too_large",
                        "request exceeds size limit",
                    ));
                }
                let spec: V = serde_json::from_slice(&body)
                    .map_err(|_| ApiError::new(400, "invalid_request", "invalid JSON"))?;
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
                let db = self.db()?;
                let mut rows = db.prepare(
                    "select id from builder_jobs where (?1=0 or id<?1) order by id desc limit ?2",
                )?;
                let limit = number("limit", 50)?.clamp(1, 100);
                let jobs = rows
                    .query_map(params![number("before", 0)?, limit + 1], |r| {
                        r.get::<_, i64>(0)
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let next = jobs.get(limit as usize).map(|_| jobs[limit as usize - 1]);
                let jobs = jobs
                    .into_iter()
                    .take(limit as usize)
                    .map(|id| self.job(id))
                    .collect::<ApiResult<Vec<_>>>()?;
                json_response(200, json!({"jobs":jobs,"next_before":next}))
            }
            ("GET", ["", "api", "v1", "jobs", job]) => json_response(200, self.job(id(job)?)?),
            ("POST", ["", "api", "v1", "jobs", job, "cancel"]) => {
                let job = id(job)?;
                let db = self.db()?;
                let changed = db.execute(
                    "update builder_jobs set
                    status=case status when 'queued' then 'cancelled' else 'cancelling' end,
                    finished=case status when 'queued' then unixepoch() end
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
        if !package_name(name) {
            return Err(ApiError::missing("artifact"));
        }
        let manifest = self
            .db()?
            .query_row(
                "select artifacts from builder_jobs where id=? and status='success'",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| ApiError::missing("artifact"))?;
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
        let (arch, profile) = self.validate(spec).map_err(ApiError::input)?;
        let job: i64 = tx.query_row(
            "insert into builder_jobs(arch,profile,spec) values(?,?,?) returning id",
            params![arch, profile, body],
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
        let row = db.query_row(
            "select arch,profile,status,created,started,finished,worker,error,artifacts from builder_jobs where id=?",
            [id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,
                r.get::<_,i64>(3)?,r.get::<_,Option<i64>>(4)?,r.get::<_,Option<i64>>(5)?,
                r.get::<_,Option<String>>(6)?,r.get::<_,Option<String>>(7)?,r.get::<_,String>(8)?))
        ).optional()?.ok_or_else(||ApiError::missing("job"))?;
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
        Ok(
            json!({"id":id,"arch":row.0,"profile":row.1,"status":row.2,"created":row.3,"started":row.4,
                  "finished":row.5,"worker":row.6,"error":row.7,"artifacts":artifacts}),
        )
    }

    fn validate<'a>(&self, spec: &'a V) -> Result<(&'a str, String)> {
        ensure!(spec.is_object(), "expected an object");
        let arch = spec["arch"]
            .as_str()
            .filter(|v| valid(v))
            .context("invalid arch")?;
        let profile = spec["profile"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("extra-{arch}"));
        ensure!(
            self.workers
                .iter()
                .any(|w| w.arch == arch && w.profiles.contains(&profile)),
            "no worker configured for architecture/profile"
        );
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
        if let Some(files) = spec.get("files") {
            let files = files
                .as_array()
                .filter(|files| files.len() <= 4096)
                .context("invalid recipe file list")?;
            let mut paths = BTreeSet::new();
            for file in files {
                let path = file["path"]
                    .as_str()
                    .filter(|name| recipe_path(name))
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
                    .filter(|n| package_name(n))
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
        Ok((arch, profile))
    }
}
