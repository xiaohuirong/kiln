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
    pub namcap_min_mode: namcap::NamcapMode,
    pub namcap_profile_min_modes: BTreeMap<String, namcap::NamcapMode>,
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

const LOG_TAIL_CHUNK_BYTES: usize = 8192;
const LOG_TAIL_DEFAULT_LIMIT: i64 = 1024 * 1024;
const LOG_TAIL_MAX_LIMIT: i64 = 1024 * 1024;

fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    let len = bytes.len();
    let start = len.saturating_sub(3);
    for i in (start..len).rev() {
        let b = bytes[i];
        if b & 0b1000_0000 == 0 {
            break;
        }
        if b & 0b1100_0000 == 0b1100_0000 {
            let expected_len = if b & 0b1110_0000 == 0b1100_0000 {
                2
            } else if b & 0b1111_0000 == 0b1110_0000 {
                3
            } else if b & 0b1111_1000 == 0b1111_0000 {
                4
            } else {
                break;
            };
            if len - i < expected_len && i > 0 {
                bytes.truncate(i);
            }
            break;
        }
    }
}

fn read_log_offset_file(path: &Path, offset: u64, limit: u64) -> Result<(u64, u64, String)> {
    let mut bytes = Vec::new();
    let mut has_more = false;
    match fs::File::open(path) {
        Ok(mut file) => {
            let file_len = file.seek(SeekFrom::End(0)).context("log seek failed")?;
            if offset < file_len {
                file.seek(SeekFrom::Start(offset))
                    .context("log seek failed")?;
                let capped = limit.min(file_len - offset);
                file.take(capped)
                    .read_to_end(&mut bytes)
                    .context("log read failed")?;
                has_more = offset + (bytes.len() as u64) < file_len;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    if has_more {
        trim_incomplete_utf8_tail(&mut bytes);
    }
    let next_offset = offset + bytes.len() as u64;
    Ok((
        offset,
        next_offset,
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}

fn read_log_tail_file(
    path: &Path,
    tail_lines: usize,
    max_bytes: u64,
) -> Result<(u64, u64, String)> {
    match fs::File::open(path) {
        Ok(mut file) => {
            read_log_tail_with_chunk(&mut file, tail_lines, max_bytes, LOG_TAIL_CHUNK_BYTES)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((0, 0, String::new())),
        Err(e) => Err(e.into()),
    }
}

fn read_log_tail_with_chunk(
    file: &mut fs::File,
    tail_lines: usize,
    max_bytes: u64,
    chunk_size: usize,
) -> Result<(u64, u64, String)> {
    let chunk_size = chunk_size.max(1);
    let snapshot_end = file.seek(SeekFrom::End(0)).context("log seek failed")?;
    if snapshot_end == 0 || tail_lines == 0 {
        return Ok((snapshot_end, snapshot_end, String::new()));
    }

    // A single trailing newline terminates the final line rather than starting an empty line.
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(snapshot_end - 1))
        .context("log seek failed")?;
    file.read_exact(&mut last).context("log read failed")?;
    let scan_end = if last[0] == b'\n' {
        snapshot_end - 1
    } else {
        snapshot_end
    };

    let floor = snapshot_end.saturating_sub(max_bytes);
    let mut pos = scan_end;
    let mut newlines_found = 0usize;
    let mut start_offset = floor;
    let mut found_line_boundary = false;
    let mut buf = vec![0u8; chunk_size];

    while pos > floor {
        let chunk_start = pos.saturating_sub(chunk_size as u64).max(floor);
        let to_read = (pos - chunk_start) as usize;
        file.seek(SeekFrom::Start(chunk_start))
            .context("log seek failed")?;
        file.read_exact(&mut buf[..to_read])
            .context("log read failed")?;
        for idx in (0..to_read).rev() {
            if buf[idx] == b'\n' {
                newlines_found += 1;
                if newlines_found == tail_lines {
                    start_offset = chunk_start + idx as u64 + 1;
                    found_line_boundary = true;
                    break;
                }
            }
        }
        if found_line_boundary {
            break;
        }
        pos = chunk_start;
    }

    if !found_line_boundary {
        start_offset = floor;
    }

    // Read strictly within the single snapshot [start_offset, snapshot_end).
    let read_len = (snapshot_end - start_offset) as usize;
    let mut out = vec![0u8; read_len];
    file.seek(SeekFrom::Start(start_offset))
        .context("log seek failed")?;
    file.read_exact(&mut out).context("log read failed")?;

    // If truncated by max_bytes mid-file, skip any leading UTF-8 continuation bytes so we
    // begin on a valid character boundary.
    if !found_line_boundary && start_offset > 0 {
        let skip = out
            .iter()
            .take(3)
            .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
            .count();
        if skip > 0 {
            out.drain(..skip);
            start_offset += skip as u64;
        }
    }

    let text = String::from_utf8_lossy(&out).into_owned();
    Ok((start_offset, snapshot_end, text))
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
            name text, tags text not null default '[]',
            namcap_mode text not null default 'off', namcap text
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
    if !cols.contains("namcap_mode") {
        db.execute(
            "alter table builder_jobs add column namcap_mode text not null default 'off'",
            [],
        )?;
    }
    if !cols.contains("namcap") {
        db.execute("alter table builder_jobs add column namcap text", [])?;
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

const CLAIM_SCAN_BATCH_SIZE: i64 = 200;

pub(super) struct ClaimedJob {
    pub id: i64,
    pub kind: String,
    pub profile: String,
    pub spec: String,
    pub namcap_mode: String,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn claim_queued_job(
    tx: &rusqlite::Transaction<'_>,
    worker_id: &str,
    arch: &str,
    profiles: &BTreeSet<String>,
    kinds: &BTreeSet<String>,
    labels: &BTreeSet<String>,
    lease_seconds: Option<i64>,
) -> Result<Option<ClaimedJob>> {
    let mut stmt = tx.prepare(
        "select id, kind, profile, labels from builder_jobs
         where status='queued' and arch=?1 and id>?2 order by id asc limit ?3",
    )?;
    let mut after_id: i64 = 0;
    let chosen = loop {
        let mut rows = stmt.query(params![arch, after_id, CLAIM_SCAN_BATCH_SIZE])?;
        let mut fetched = 0i64;
        let mut found = None;
        while let Some(row) = rows.next()? {
            fetched += 1;
            let id: i64 = row.get(0)?;
            after_id = id;
            let kind: String = row.get(1)?;
            let profile: String = row.get(2)?;
            let labels_raw: String = row.get(3)?;
            let job_labels: Vec<String> = serde_json::from_str(&labels_raw).unwrap_or_default();
            if worker_matches(
                arch,
                &profile,
                &kind,
                &job_labels,
                arch,
                profiles,
                kinds,
                labels,
            ) {
                found = Some((id, kind, profile));
                break;
            }
        }
        drop(rows);
        if let Some(matched) = found {
            break Some(matched);
        }
        if fetched < CLAIM_SCAN_BATCH_SIZE {
            break None;
        }
    };
    let Some((id, kind, profile)) = chosen else {
        return Ok(None);
    };
    let (spec, namcap_mode): (String, String) = tx.query_row(
        "select spec, namcap_mode from builder_jobs where id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let changed = match lease_seconds {
        Some(lease) => tx.execute(
            "update builder_jobs set status='running', started=unixepoch(), worker=?1, lease_until=unixepoch()+?2
             where id=?3 and status='queued'",
            params![worker_id, lease, id],
        )?,
        None => tx.execute(
            "update builder_jobs set status='running', started=unixepoch(), worker=?1
             where id=?2 and status='queued'",
            params![worker_id, id],
        )?,
    };
    if changed == 0 {
        return Ok(None);
    }
    Ok(Some(ClaimedJob {
        id,
        kind,
        profile,
        spec,
        namcap_mode,
    }))
}

fn refresh_blob_mtime(blob: &Path, now: std::time::SystemTime) -> Result<()> {
    let meta = blob.symlink_metadata().context("stat existing blob")?;
    ensure!(meta.is_file(), "existing blob is not a regular file");
    fs::File::open(blob)
        .context("open existing blob")?
        .set_modified(now)
        .context("refresh blob mtime")?;
    Ok(())
}

fn publish_blob(blobs_dir: &Path, tmp_path: &Path, digest: &str) -> Result<()> {
    let blob = blobs_dir.join(digest);
    let blob_dir = fs::File::open(blobs_dir)?;
    // Keep GC from unlinking a blob based on its old mtime while we publish or refresh it.
    blob_dir.lock()?;
    match fs::hard_link(tmp_path, &blob) {
        Ok(()) => blob_dir.sync_all().context("sync blob directory")?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            refresh_blob_mtime(&blob, std::time::SystemTime::now())?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

struct ValidatedJob<'a> {
    arch: &'a str,
    profile: String,
    kind: &'a str,
    labels: Vec<String>,
    name: Option<String>,
    tags: Vec<String>,
    namcap_mode: namcap::NamcapMode,
    referenced_blobs: BTreeSet<String>,
}

struct SubmittedJob {
    id: i64,
    status: String,
    arch: String,
    kind: String,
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
    let namcap_min_mode = match config["namcap"].get("min_mode") {
        Some(v) => namcap::NamcapMode::parse(
            v.as_str()
                .context("namcap.min_mode must be off, warn, or strict")?,
        )?,
        None => namcap::NamcapMode::Off,
    };
    let mut namcap_profile_min_modes = BTreeMap::new();
    if let Some(profiles) = config["namcap"].get("profiles").and_then(V::as_object) {
        for (profile, mode) in profiles {
            let text = mode
                .as_str()
                .with_context(|| format!("namcap.profiles.{profile} must be a string"))?;
            namcap_profile_min_modes.insert(profile.clone(), namcap::NamcapMode::parse(text)?);
        }
    }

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
        namcap_min_mode,
        namcap_profile_min_modes,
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

    fn effective_min_namcap(&self, profile: &str) -> namcap::NamcapMode {
        self.namcap_profile_min_modes
            .get(profile)
            .copied()
            .unwrap_or(self.namcap_min_mode)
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
                    "features": ["recipe_files", "git_sources", "job_kinds", "remote_workers", "diagnosis", "gc", "log_tail", "namcap"]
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
                publish_blob(&dir, &tmp.0, &digest)?;
                json_response(201, json!({"sha256":digest,"size":size}))
            }
            ("POST", ["", "api", "v1", "jobs"]) => {
                let spec = read_json_body(request, MIB, false)?;
                let key = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Idempotency-Key"))
                    .map(|h| h.value.as_str());
                let submitted = self.submit(&spec, key)?;
                let url = format!("{}/api/v1/jobs/{}", self.base_url, submitted.id);
                json_response(
                    202,
                    json!({
                        "id": submitted.id,
                        "arch": submitted.arch,
                        "kind": submitted.kind,
                        "status": submitted.status,
                        "url": url,
                        "name": submitted.name,
                        "tags": submitted.tags,
                    }),
                )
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
                    .map(|id| self.read_job(id, false))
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
                let has_tail = param("tail").is_some();
                let has_offset = param("offset").is_some();
                if has_tail && has_offset {
                    return Err(ApiError::new(
                        400,
                        "invalid_request",
                        "cannot specify both offset and tail",
                    ));
                }
                let path = self.job_dir(job).join("build.log");
                let (offset, next_offset, text) = if has_tail {
                    let tail = number("tail", 0)? as usize;
                    let limit = number("limit", LOG_TAIL_DEFAULT_LIMIT)?
                        .clamp(1, LOG_TAIL_MAX_LIMIT) as u64;
                    read_log_tail_file(&path, tail, limit)?
                } else {
                    let offset = number("offset", 0)? as u64;
                    let limit = number("limit", 65536)?.clamp(1, 262144) as u64;
                    read_log_offset_file(&path, offset, limit)?
                };
                json_response(
                    200,
                    json!({
                        "id": job,
                        "status": info["status"],
                        "offset": offset,
                        "next_offset": next_offset,
                        "text": text,
                    }),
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
        let Some(claimed) = claim_queued_job(
            &tx,
            &rw.id,
            &rw.arch,
            &rw.profiles,
            &rw.kinds,
            &rw.labels,
            Some(self.lease_seconds as i64),
        )?
        else {
            return Ok(json_response(200, json!({"job": V::Null})));
        };
        tx.commit()?;
        let job_id = claimed.id;
        let kind = claimed.kind;
        let profile = claimed.profile;
        let spec_raw = claimed.spec;
        let namcap_mode = claimed.namcap_mode;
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
                    "namcap_mode": namcap_mode,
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
        let row: Option<(String, Option<String>, String, String, String, String)> = db
            .query_row(
                "select status, worker, arch, kind, spec, namcap_mode from builder_jobs where id=?",
                [job_id],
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
            )
            .optional()?;
        let Some((db_status, assigned, arch, kind, spec_raw, namcap_mode_raw)) = row else {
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

        let expected_namcap =
            namcap::NamcapMode::parse(&namcap_mode_raw).unwrap_or(namcap::NamcapMode::Off);
        let validated_namcap = match body.get("namcap").filter(|v| !v.is_null()) {
            Some(val) => {
                Some(namcap::validate_summary(val, expected_namcap).map_err(ApiError::input)?)
            }
            None => None,
        };

        let (final_status, final_error, final_artifacts, final_namcap) =
            if db_status == "cancelling" || reported_status == "cancelled" {
                ("cancelled", None, json!([]), None)
            } else if reported_status == "failed" {
                (
                    "failed",
                    reported_error.or_else(|| Some("remote worker reported failure".into())),
                    json!([]),
                    validated_namcap,
                )
            } else if kind == "arch-pkg"
                && expected_namcap == namcap::NamcapMode::Strict
                && !validated_namcap.as_ref().is_some_and(namcap::strict_passed)
            {
                let msg = "namcap check failed: worker did not report a passing strict summary"
                    .to_owned();
                self.append_job_log_note(job_id, &format!("==> {msg}"));
                let summary = validated_namcap.or_else(|| {
                    Some(namcap::skipped_summary(
                        expected_namcap,
                        "worker did not report a namcap summary",
                    ))
                });
                ("failed", Some(msg), json!([]), summary)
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
                                |message| self.append_job_log_note(job_id, message),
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
                let summary = if kind == "arch-pkg" && expected_namcap != namcap::NamcapMode::Off {
                    validated_namcap.or_else(|| {
                        Some(namcap::skipped_summary(
                            expected_namcap,
                            "worker did not report a namcap summary",
                        ))
                    })
                } else {
                    validated_namcap
                };
                match verify {
                    Ok(manifest) => ("success", None, manifest, summary),
                    Err(e) => {
                        let msg = format!("{e:#}");
                        self.append_job_log_note(
                            job_id,
                            &format!("==> Artifact verification failed: {msg}"),
                        );
                        ("failed", Some(msg), json!([]), summary)
                    }
                }
            };

        let namcap_json = final_namcap.as_ref().map(V::to_string);
        db.execute(
            "update builder_jobs
             set status=case status when 'cancelling' then 'cancelled' else ?1 end,
                 error=case status when 'cancelling' then null else ?2 end,
                 artifacts=case status when 'cancelling' then '[]' else ?3 end,
                 namcap=case status when 'cancelling' then null else ?4 end,
                 finished=unixepoch(),
                 lease_until=null
             where id=?5 and worker=?6",
            params![
                final_status,
                final_error,
                final_artifacts.to_string(),
                namcap_json,
                job_id,
                worker_id
            ],
        )?;
        Ok(json_response(200, self.read_job(job_id, false)?))
    }

    fn diagnose_job(&self, id: i64) -> ApiResult<ResponseBox> {
        let info = self.job(id)?;
        let status = info["status"].as_str().unwrap_or("");
        let error = info["error"].as_str().unwrap_or("");
        let namcap_mode: String = self.db()?.query_row(
            "select namcap_mode from builder_jobs where id=?",
            [id],
            |row| row.get(0),
        )?;
        let log_path = self.job_dir(id).join("build.log");
        let log_text = match fs::File::open(log_path) {
            Ok(mut file) => {
                let len = file.metadata().map(|m| m.len()).unwrap_or(0);
                // Leave room for the build log alongside up to 256 KiB of namcap output.
                let tail: u64 = 512 * 1024;
                let _ = file.seek(SeekFrom::Start(len.saturating_sub(tail)));
                let mut buf = Vec::new();
                let _ = file.take(tail).read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            }
            Err(_) => String::new(),
        };
        let analysis = diagnosis::analyze_with_namcap(
            status,
            error,
            &log_text,
            &namcap_mode,
            info.get("namcap"),
        );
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

    fn submit(&self, spec: &V, key: Option<&str>) -> ApiResult<SubmittedJob> {
        if key.is_some_and(|key| !valid(key) || key.len() > 128) {
            return Err(ApiError::new(
                400,
                "invalid_request",
                "invalid Idempotency-Key",
            ));
        }
        let blob_dir = fs::File::open(self.storage.join("blobs"))?;
        // Serialize blob validation, mtime refresh, and DB enqueue with GC.
        blob_dir.lock()?;
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let body = spec.to_string();
        let fingerprint = format!("{:x}", Sha256::digest(&body));
        if let Some(request) = key {
            struct PreviousSubmission {
                id: i64,
                fingerprint: String,
                status: String,
                arch: String,
                kind: String,
                name: Option<String>,
                tags_json: Option<String>,
            }

            let previous = tx
                .query_row(
                    "select j.id,r.fingerprint,j.status,j.arch,j.kind,j.name,j.tags
                     from builder_requests r join builder_jobs j on j.id=r.job
                     where r.request_key=?",
                    [request],
                    |r| {
                        Ok(PreviousSubmission {
                            id: r.get(0)?,
                            fingerprint: r.get(1)?,
                            status: r.get(2)?,
                            arch: r.get(3)?,
                            kind: r.get(4)?,
                            name: r.get(5)?,
                            tags_json: r.get(6)?,
                        })
                    },
                )
                .optional()?;
            if let Some(previous) = previous {
                if previous.fingerprint != fingerprint {
                    return Err(ApiError::new(
                        409,
                        "idempotency_conflict",
                        "request key is bound to a different job input",
                    ));
                }
                let tags = previous
                    .tags_json
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                    .unwrap_or_default();
                return Ok(SubmittedJob {
                    id: previous.id,
                    status: previous.status,
                    arch: previous.arch,
                    kind: previous.kind,
                    name: previous.name.filter(|v| !v.is_empty()),
                    tags,
                });
            }
        }
        let validated = self.validate(spec).map_err(ApiError::input)?;
        let now = std::time::SystemTime::now();
        for hash in &validated.referenced_blobs {
            refresh_blob_mtime(&self.blob(hash), now)?;
        }
        let labels_json = serde_json::to_string(&validated.labels)?;
        let tags_json = serde_json::to_string(&validated.tags)?;
        let job: i64 = tx.query_row(
            "insert into builder_jobs(arch,profile,spec,kind,labels,name,tags,namcap_mode) values(?,?,?,?,?,?,?,?) returning id",
            params![
                validated.arch,
                validated.profile,
                body,
                validated.kind,
                labels_json,
                validated.name,
                tags_json,
                validated.namcap_mode.as_str()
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
        Ok(SubmittedJob {
            id: job,
            status: "queued".to_owned(),
            arch: validated.arch.to_owned(),
            kind: validated.kind.to_owned(),
            name: validated.name,
            tags: validated.tags,
        })
    }

    fn job(&self, id: i64) -> ApiResult<V> {
        self.read_job(id, true)
    }

    fn read_job(&self, id: i64, include_details: bool) -> ApiResult<V> {
        let db = self.db()?;
        let row = db
            .query_row(
                "select arch,profile,status,created,started,finished,worker,error,artifacts,kind,labels,retries,name,tags,namcap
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
                        r.get::<_, Option<String>>(14)?,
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
            if !include_details && let Some(fields) = a.as_object_mut() {
                fields.remove("pkginfo");
            }
        }
        let labels: V = serde_json::from_str(&row.10).unwrap_or_else(|_| json!([]));
        let name = row.12.filter(|value| !value.is_empty());
        let tags: V = row
            .13
            .as_deref()
            .and_then(|raw| serde_json::from_str::<V>(raw).ok())
            .filter(V::is_array)
            .unwrap_or_else(|| json!([]));
        let mut payload = json!({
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
        });
        if include_details
            && let Some(raw) = row.14.as_deref()
            && let Ok(namcap_val) = serde_json::from_str::<V>(raw)
            && namcap_val.is_object()
        {
            payload["namcap"] = namcap_val;
        }
        Ok(payload)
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
        let requested_namcap = match spec.get("namcap") {
            Some(v) if !v.is_null() => {
                let text = v
                    .as_str()
                    .context("invalid namcap mode (expected off, warn, or strict)")?;
                Some(namcap::NamcapMode::parse(text)?)
            }
            _ => None,
        };
        let namcap_mode = if kind == "arch-pkg" {
            let min_mode = self.effective_min_namcap(&profile);
            match requested_namcap {
                Some(mode) => {
                    ensure!(
                        mode >= min_mode,
                        "namcap mode '{mode}' is below minimum policy '{min_mode}' for profile '{profile}'"
                    );
                    mode
                }
                None => min_mode,
            }
        } else {
            ensure!(
                requested_namcap.is_none_or(|m| m == namcap::NamcapMode::Off),
                "namcap is only supported for arch-pkg jobs"
            );
            namcap::NamcapMode::Off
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

        let mut referenced_blobs = BTreeSet::new();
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
            referenced_blobs.insert(hash.to_owned());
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
                referenced_blobs.insert(hash.to_owned());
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
                referenced_blobs.insert(hash.to_owned());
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
                        referenced_blobs.insert(hash.to_owned());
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
            namcap_mode,
            referenced_blobs,
        })
    }

    #[cfg(test)]
    pub(super) fn new_for_test(
        storage: PathBuf,
        workers: Vec<Worker>,
        allow_remote_workers: bool,
    ) -> Result<Self> {
        fs::create_dir_all(storage.join("blobs"))?;
        fs::create_dir_all(storage.join("jobs"))?;
        let db_path = storage.join("builder.db");
        let key: [u8; 32] = Sha256::digest(b"test-builder-key-0123456789abcdef").into();
        let service = Self {
            storage,
            limit: 16 * MIB,
            sources: BTreeMap::new(),
            allow_remote_workers,
            lease_seconds: 90,
            max_retries: 1,
            retention_keep_jobs: 100,
            retention_blobs_days: 14,
            namcap_min_mode: namcap::NamcapMode::Off,
            namcap_profile_min_modes: BTreeMap::new(),
            db_path,
            access_key: key,
            worker_key: key,
            base_url: "http://127.0.0.1:0".to_owned(),
            workers,
            samples: Default::default(),
            paused_static: Default::default(),
            remote_workers: Default::default(),
        };
        init_database(&service.db()?)?;
        Ok(service)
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
        let (kind, labels, retries, status, name, tags, namcap_mode, namcap): (
            String,
            String,
            i64,
            String,
            Option<String>,
            String,
            String,
            Option<String>,
        ) = db.query_row(
            "select kind, labels, retries, status, name, tags, namcap_mode, namcap from builder_jobs where id=1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )?;
        assert_eq!(kind, "arch-pkg");
        assert_eq!(labels, "[]");
        assert_eq!(retries, 0);
        assert_eq!(status, "interrupted");
        assert_eq!(name, None);
        assert_eq!(tags, "[]");
        assert_eq!(namcap_mode, "off");
        assert_eq!(namcap, None);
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

    #[test]
    fn reads_log_tail_edge_cases_and_missing_file() -> Result<()> {
        let dir = std::env::temp_dir();
        let (tmp, mut file) = Temporary::new(&dir)?;

        // Empty log
        assert_eq!(
            read_log_tail_with_chunk(&mut file, 10, 4096, 8)?,
            (0, 0, String::new())
        );
        assert_eq!(
            read_log_tail_with_chunk(&mut file, 0, 4096, 8)?,
            (0, 0, String::new())
        );

        // Missing file returns zero offsets and empty text
        let missing = dir.join(format!(
            ".kiln-missing-log-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        assert_eq!(
            read_log_tail_file(&missing, 200, 4096)?,
            (0, 0, String::new())
        );

        // Trailing newline vs no trailing newline
        let content = "alpha\nbeta\ngamma\n";
        fs::write(&tmp.0, content)?;
        let mut r = fs::File::open(&tmp.0)?;
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 0, 4096, 4)?,
            (content.len() as u64, content.len() as u64, String::new())
        );
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 1, 4096, 4)?,
            (11, 17, "gamma\n".to_owned())
        );
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 2, 4096, 4)?,
            (6, 17, "beta\ngamma\n".to_owned())
        );
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 5, 4096, 4)?,
            (0, 17, content.to_owned())
        );

        let no_nl = "alpha\nbeta\ngamma";
        fs::write(&tmp.0, no_nl)?;
        let mut r = fs::File::open(&tmp.0)?;
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 1, 4096, 4)?,
            (11, 16, "gamma".to_owned())
        );
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 2, 4096, 4)?,
            (6, 16, "beta\ngamma".to_owned())
        );
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 3, 4096, 4)?,
            (0, 16, no_nl.to_owned())
        );

        // Blank lines only
        fs::write(&tmp.0, "\n\n")?;
        let mut r = fs::File::open(&tmp.0)?;
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 1, 4096, 2)?,
            (1, 2, "\n".to_owned())
        );
        assert_eq!(
            read_log_tail_with_chunk(&mut r, 2, 4096, 2)?,
            (0, 2, "\n\n".to_owned())
        );
        Ok(())
    }

    #[test]
    fn handles_multibyte_utf8_across_chunks_and_byte_limits() -> Result<()> {
        let dir = std::env::temp_dir();
        let (tmp, _) = Temporary::new(&dir)?;
        let lines = [
            "第一行-αβγ-🚀\n",
            "第二行-编译开始-🔧\n",
            "第三行-打包完成-✅\n",
            "第四行-无换行-🎉",
        ];
        let full = lines.concat();
        fs::write(&tmp.0, &full)?;

        // Backwards chunk size of 5 bytes splits multi-byte UTF-8 across chunks
        let mut r = fs::File::open(&tmp.0)?;
        let (off, next, text) = read_log_tail_with_chunk(&mut r, 2, 4096, 5)?;
        assert_eq!(text, format!("{}{}", lines[2], lines[3]));
        assert_eq!(next, full.len() as u64);
        assert_eq!(off as usize, full.len() - text.len());

        // Byte cap landing in the middle of a multi-byte UTF-8 character skips continuation bytes
        // instead of producing U+FFFD
        let (off_cap, next_cap, text_cap) = read_log_tail_with_chunk(&mut r, 10, 10, 5)?;
        assert_eq!(next_cap, full.len() as u64);
        assert!(
            !text_cap.contains('\u{FFFD}'),
            "got replacement char: {text_cap:?}"
        );
        assert!(full.ends_with(&text_cap));
        assert_eq!(off_cap as usize + text_cap.len(), full.len());

        // Forward offset pagination across small page size preserves multi-byte UTF-8 cleanly
        let mut assembled = String::new();
        let mut offset = 0u64;
        loop {
            let (page_off, page_next, chunk) = read_log_offset_file(&tmp.0, offset, 7)?;
            assert_eq!(page_off, offset);
            assert!(
                !chunk.contains('\u{FFFD}'),
                "split UTF-8 in offset mode: {chunk:?}"
            );
            assembled.push_str(&chunk);
            if page_next == offset {
                break;
            }
            offset = page_next;
        }
        assert_eq!(assembled, full);
        Ok(())
    }

    #[test]
    fn reads_large_log_tail_without_loading_whole_file() -> Result<()> {
        let dir = std::env::temp_dir();
        let (tmp, mut file) = Temporary::new(&dir)?;
        let total_lines = 4000usize;
        for i in 0..total_lines {
            writeln!(file, "line-{i:05}-{}", "x".repeat(80))?;
        }
        file.flush()?;
        let total_len = file.metadata()?.len();
        assert!(total_len > 262_144, "expected log larger than one page");

        let mut r = fs::File::open(&tmp.0)?;
        let (off, next, text) =
            read_log_tail_with_chunk(&mut r, 15, LOG_TAIL_DEFAULT_LIMIT as u64, 8192)?;
        assert_eq!(next, total_len);
        let returned: Vec<&str> = text.lines().collect();
        assert_eq!(returned.len(), 15);
        assert!(returned[0].starts_with("line-03985-"));
        assert!(returned[14].starts_with("line-03999-"));
        assert_eq!(off + text.len() as u64, total_len);
        Ok(())
    }

    #[test]
    fn concurrent_append_preserves_tail_to_offset_continuity() -> Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir();
        let (tmp, _) = Temporary::new(&dir)?;
        let path = tmp.0.clone();

        // Seed initial 50 lines
        {
            let mut f = fs::File::options().create(true).append(true).open(&path)?;
            for i in 0..50 {
                writeln!(f, "seq:{i:04}:中文日志")?;
            }
        }

        let done = Arc::new(AtomicBool::new(false));
        let writer_done = done.clone();
        let writer_path = path.clone();
        let writer = thread::spawn(move || -> Result<()> {
            let mut f = fs::File::options().append(true).open(&writer_path)?;
            for i in 50..600 {
                writeln!(f, "seq:{i:04}:中文日志")?;
                f.flush()?;
                if i % 10 == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            writer_done.store(true, Ordering::Release);
            Ok(())
        });

        // Take a tail snapshot while writer is concurrently appending, then resume via offset.
        let (_, mut offset, mut combined) =
            read_log_tail_file(&path, 10, LOG_TAIL_DEFAULT_LIMIT as u64)?;
        loop {
            let (_, next, chunk) = read_log_offset_file(&path, offset, 512)?;
            combined.push_str(&chunk);
            if next == offset {
                if done.load(Ordering::Acquire) {
                    // One final drain after writer completed
                    let (_, final_next, final_chunk) = read_log_offset_file(&path, offset, 65536)?;
                    combined.push_str(&final_chunk);
                    offset = final_next;
                    let (_, check_next, check_chunk) = read_log_offset_file(&path, offset, 65536)?;
                    assert_eq!(check_next, offset);
                    assert!(check_chunk.is_empty());
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            offset = next;
        }
        writer.join().expect("writer thread panicked")?;

        assert!(!combined.contains('\u{FFFD}'));
        let seqs: Vec<usize> = combined
            .lines()
            .map(|line| {
                let parts: Vec<&str> = line.split(':').collect();
                assert_eq!(parts.len(), 3, "malformed line: {line:?}");
                assert_eq!(parts[0], "seq");
                assert_eq!(parts[2], "中文日志");
                parts[1].parse::<usize>().unwrap()
            })
            .collect();
        assert!(!seqs.is_empty());
        let first = seqs[0];
        let expected: Vec<usize> = (first..600).collect();
        assert_eq!(seqs, expected, "detected duplicate or missing lines");
        Ok(())
    }

    #[test]
    fn caps_tail_limit_at_1_mib_so_worst_case_json_fits_client_8_mib_budget() -> Result<()> {
        assert_eq!(LOG_TAIL_MAX_LIMIT, 1024 * 1024);
        let dir = std::env::temp_dir();
        let (tmp, mut file) = Temporary::new(&dir)?;
        // Write > 2 MiB of worst-case bytes: ESC (\x1b -> \u001b = 6x), quotes (\" = 2x),
        // and invalid UTF-8 0xFF (lossy U+FFFD = 3x).
        let mut pattern = Vec::with_capacity(4096);
        for _ in 0..1024 {
            pattern.extend_from_slice(&[0x1b, b'"', 0xff, 0x1b]);
        }
        for _ in 0..600 {
            file.write_all(&pattern)?;
            file.write_all(b"\n")?;
        }
        file.flush()?;
        let total_len = file.metadata()?.len();
        assert!(total_len > 2 * MIB);

        let clamped = 4_194_304i64.clamp(1, LOG_TAIL_MAX_LIMIT) as u64;
        assert_eq!(clamped, MIB);
        let (offset, next_offset, text) = read_log_tail_file(&tmp.0, 10_000, clamped)?;
        assert_eq!(next_offset, total_len);
        assert!(next_offset - offset <= MIB);

        let payload = json!({
            "id": 1,
            "status": "success",
            "offset": offset,
            "next_offset": next_offset,
            "text": text,
        });
        let encoded = serde_json::to_vec(&payload)?;
        assert!(
            (encoded.len() as u64) < 8 * MIB,
            "encoded JSON {} bytes exceeded 8 MiB client limit",
            encoded.len()
        );
        let decoded: V = serde_json::from_slice(&encoded)?;
        assert_eq!(decoded["next_offset"], total_len);
        Ok(())
    }

    fn test_temp_dir(prefix: &str) -> Result<PathBuf> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "kiln-server-test-{prefix}-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn send_http_request(
        service: Arc<Service>,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<(u16, V)> {
        use std::net::TcpStream;
        let server = Server::http("127.0.0.1:0").map_err(|e| anyhow::anyhow!("{e}"))?;
        let addr = server
            .server_addr()
            .to_ip()
            .context("missing test server addr")?;
        let handle = thread::spawn(move || {
            if let Ok(mut req) = server.recv() {
                let resp = service.route(&mut req).unwrap_or_else(|e| {
                    json_response(
                        e.status,
                        json!({"error":{"code":e.code,"message":e.message}}),
                    )
                });
                let _ = req.respond(resp);
            }
        });

        let mut stream = TcpStream::connect(addr)?;
        let req_head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer test-builder-key-0123456789abcdef\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(req_head.as_bytes())?;
        stream.write_all(body)?;
        stream.flush()?;

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        let _ = handle.join();

        let text = String::from_utf8(raw)?;
        let (head, resp_body) = text
            .split_once("\r\n\r\n")
            .context("malformed HTTP response")?;
        let status: u16 = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .context("missing HTTP status")?
            .parse()?;
        let parsed: V = serde_json::from_str(resp_body)?;
        Ok((status, parsed))
    }

    #[test]
    fn worker_claim_claims_past_205_non_matching_jobs_in_fifo_order() -> Result<()> {
        let root = test_temp_dir("worker-claim-fifo")?;
        let service = Arc::new(Service::new_for_test(root.join("storage"), vec![], true)?);
        service.remote_workers.write().unwrap().insert(
            "rw-1".to_owned(),
            RemoteWorker {
                id: "rw-1".to_owned(),
                arch: "x86_64".to_owned(),
                profiles: BTreeSet::from(["extra-x86_64".to_owned()]),
                kinds: BTreeSet::from(["arch-pkg".to_owned()]),
                labels: BTreeSet::from(["fast".to_owned()]),
                weight: 100,
                paused: false,
                last_seen: unix_now(),
                status: json!({"online": true}),
            },
        );

        let db = service.db()?;
        let spec = json!({"arch": "x86_64", "pkgbuild": "a".repeat(64)}).to_string();
        for i in 0..205usize {
            let (kind, profile, labels) = match i % 3 {
                0 => ("arch-pkg", "multilib", "[]"),
                1 => ("image", "extra-x86_64", "[]"),
                _ => ("arch-pkg", "extra-x86_64", r#"["gpu"]"#),
            };
            db.execute(
                "insert into builder_jobs(arch,profile,spec,kind,labels) values('x86_64',?,?,?,?)",
                params![profile, spec, kind, labels],
            )?;
        }
        let match1: i64 = db.query_row(
            "insert into builder_jobs(arch,profile,spec,kind,labels) values('x86_64','extra-x86_64',?,'arch-pkg','[\"fast\"]') returning id",
            [&spec],
            |r| r.get(0),
        )?;
        let match2: i64 = db.query_row(
            "insert into builder_jobs(arch,profile,spec,kind,labels) values('x86_64','extra-x86_64',?,'arch-pkg','[]') returning id",
            [&spec],
            |r| r.get(0),
        )?;
        assert_eq!(match1, 206);
        assert_eq!(match2, 207);

        let claim_body = json!({"id": "rw-1"}).to_string();
        let (st1, resp1) = send_http_request(
            service.clone(),
            "POST",
            "/api/v1/worker/claim",
            claim_body.as_bytes(),
        )?;
        assert_eq!(st1, 200);
        assert_eq!(resp1["job"]["id"], json!(206));

        let (st2, resp2) = send_http_request(
            service.clone(),
            "POST",
            "/api/v1/worker/claim",
            claim_body.as_bytes(),
        )?;
        assert_eq!(st2, 200);
        assert_eq!(resp2["job"]["id"], json!(207));

        let (st3, resp3) = send_http_request(
            service.clone(),
            "POST",
            "/api/v1/worker/claim",
            claim_body.as_bytes(),
        )?;
        assert_eq!(st3, 200);
        assert!(resp3["job"].is_null());

        let remaining_queued: i64 = db.query_row(
            "select count(*) from builder_jobs where status='queued'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(remaining_queued, 205);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn concurrent_submit_reusing_expired_blobs_and_new_job_dir_survive_gc() -> Result<()> {
        use std::sync::Barrier;
        use std::time::SystemTime;

        let root = test_temp_dir("gc-submit-race")?;
        let service = Arc::new(Service::new_for_test(root.join("storage"), vec![], true)?);
        let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(100);

        let seed_expired_blob = |svc: &Service, content: &[u8]| -> Result<(String, PathBuf)> {
            let hash = format!("{:x}", Sha256::digest(content));
            let path = svc.blob(&hash);
            fs::write(&path, content)?;
            fs::File::open(&path)?.set_modified(old_time)?;
            Ok((hash, path))
        };

        // 1. Deterministic hook test: submit reuses expired blobs right before GC takes blobs lock,
        //    both with blobs_days == 0 and blobs_days == 1, plus new jobs/<id> after jobs snapshot.
        for blobs_days in [0u64, 1u64] {
            let (pkg_hash, pkg_path) =
                seed_expired_blob(&service, format!("pkgname=pkg-{blobs_days}\n").as_bytes())?;
            let (file_hash, file_path) =
                seed_expired_blob(&service, format!("patch-{blobs_days}").as_bytes())?;
            let (dep_hash, dep_path) =
                seed_expired_blob(&service, format!("dep-{blobs_days}").as_bytes())?;
            let spec = json!({
                "arch": "x86_64",
                "pkgbuild": pkg_hash,
                "files": [{"path": "fix.patch", "sha256": file_hash}],
                "dependencies": [{"name": "dep-1-1-any.pkg.tar.zst", "sha256": dep_hash}],
            });

            // Insert a finished old job so jobs/ cleanup runs alongside new submission.
            let old_job_id: i64 = service.db()?.query_row(
                "insert into builder_jobs(arch,profile,spec,status) values('x86_64','extra-x86_64','{}','success') returning id",
                [],
                |r| r.get(0),
            )?;
            fs::create_dir_all(service.job_dir(old_job_id))?;
            fs::write(service.job_dir(old_job_id).join("build.log"), "done\n")?;

            let svc_for_jobs = service.clone();
            let svc_for_blobs = service.clone();
            let spec_for_blobs = spec.clone();
            let new_job_id_cell = Arc::new(std::sync::Mutex::new(None::<i64>));
            let new_job_id_writer = new_job_id_cell.clone();

            let report = gc::gc_builder_storage_with_hooks(
                &service.storage,
                &service.db_path,
                0,
                blobs_days,
                false,
                move || {
                    // Create a new job & its directory after GC took its jobs snapshot.
                    let (snap_hash, _) = seed_expired_blob(
                        &svc_for_jobs,
                        format!("pkgname=snap-{blobs_days}\n").as_bytes(),
                    )
                    .unwrap();
                    let submitted = svc_for_jobs
                        .submit(&json!({"arch": "x86_64", "pkgbuild": snap_hash}), None)
                        .unwrap();
                    fs::create_dir_all(svc_for_jobs.job_dir(submitted.id)).unwrap();
                    fs::write(
                        svc_for_jobs.job_dir(submitted.id).join("build.log"),
                        "live\n",
                    )
                    .unwrap();
                    *new_job_id_writer.lock().unwrap() = Some(submitted.id);
                },
                move || {
                    // Submit a job reusing the three expired blobs before GC acquires blobs lock.
                    svc_for_blobs.submit(&spec_for_blobs, None).unwrap();
                },
            )?;

            let new_job_id = new_job_id_cell.lock().unwrap().unwrap();
            assert!(!service.job_dir(old_job_id).exists());
            assert!(service.job_dir(new_job_id).join("build.log").is_file());
            assert!(
                pkg_path.is_file(),
                "pkgbuild blob deleted (blobs_days={blobs_days})"
            );
            assert!(
                file_path.is_file(),
                "file blob deleted (blobs_days={blobs_days})"
            );
            assert!(
                dep_path.is_file(),
                "dep blob deleted (blobs_days={blobs_days})"
            );
            assert!(pkg_path.metadata()?.modified()? > old_time);
            assert!(file_path.metadata()?.modified()? > old_time);
            assert!(dep_path.metadata()?.modified()? > old_time);
            let removed_blobs = report["removed_blobs"].as_array().unwrap();
            assert!(!removed_blobs.iter().any(|v| v.as_str() == Some(&pkg_hash)));
            assert!(!removed_blobs.iter().any(|v| v.as_str() == Some(&file_hash)));
            assert!(!removed_blobs.iter().any(|v| v.as_str() == Some(&dep_hash)));
        }

        // 2. Real multi-threaded stress test: submit vs GC with blobs_days == 0 must never leave a
        //    queued job pointing to a deleted blob.
        for iter in 0..20usize {
            let (hash, path) =
                seed_expired_blob(&service, format!("pkgname=race-{iter}\n").as_bytes())?;
            let spec = json!({"arch": "x86_64", "pkgbuild": hash});
            let barrier = Arc::new(Barrier::new(2));

            let b1 = barrier.clone();
            let s1 = service.clone();
            let spec1 = spec.clone();
            let submit_thread = thread::spawn(move || {
                b1.wait();
                s1.submit(&spec1, None)
            });

            let b2 = barrier.clone();
            let storage2 = service.storage.clone();
            let db2 = service.db_path.clone();
            let gc_thread = thread::spawn(move || {
                b2.wait();
                gc::gc_builder_storage(&storage2, &db2, 0, 0, false)
            });

            let submit_res = submit_thread.join().expect("submit panicked");
            let gc_res = gc_thread.join().expect("gc panicked")?;
            assert!(gc_res["removed_blobs"].is_array());
            match submit_res {
                Ok(_) => {
                    assert!(
                        path.is_file(),
                        "invariant violated on iter {iter}: submit succeeded but GC deleted active blob!"
                    );
                }
                Err(err) => {
                    assert_eq!(err.status, 400);
                    assert!(!path.exists());
                }
            }
        }

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn blob_upload_already_exists_rejects_symlink_without_mutating_target_mtime() -> Result<()> {
        use std::time::SystemTime;

        let root = test_temp_dir("blob-symlink")?;
        let service = Arc::new(Service::new_for_test(root.join("storage"), vec![], true)?);
        let payload = b"symlink-collision-payload";
        let digest = format!("{:x}", Sha256::digest(payload));

        let external = root.join("external-secret.txt");
        fs::write(&external, b"outside storage")?;
        let original_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(12_345);
        fs::File::open(&external)?.set_modified(original_mtime)?;
        let before_mtime = external.metadata()?.modified()?;

        // Place a symlink inside storage/blobs/<digest> pointing to external file.
        std::os::unix::fs::symlink(&external, service.blob(&digest))?;

        // Direct publish_blob check
        let blobs_dir = service.storage.join("blobs");
        let (tmp, mut f) = Temporary::new(&blobs_dir)?;
        f.write_all(payload)?;
        f.sync_all()?;
        let direct_err = publish_blob(&blobs_dir, &tmp.0, &digest)
            .expect_err("publish_blob must reject symlink at blob path");
        assert!(
            format!("{direct_err:#}").contains("not a regular file"),
            "unexpected error: {direct_err:#}"
        );
        assert_eq!(external.metadata()?.modified()?, before_mtime);

        // Full HTTP POST /api/v1/blobs check
        let (status, resp) = send_http_request(service.clone(), "POST", "/api/v1/blobs", payload)?;
        assert_eq!(
            status, 500,
            "expected controlled HTTP error, got {status}: {resp}"
        );
        assert_eq!(resp["error"]["code"], json!("internal_error"));
        assert_eq!(
            external.metadata()?.modified()?,
            before_mtime,
            "external symlink target mtime must remain untouched"
        );

        // Also reject dangling symlink and directory at blob path.
        let dangling_digest = format!("{:x}", Sha256::digest(b"dangling-payload"));
        std::os::unix::fs::symlink(root.join("does-not-exist"), service.blob(&dangling_digest))?;
        let (dangling_status, _) = send_http_request(
            service.clone(),
            "POST",
            "/api/v1/blobs",
            b"dangling-payload",
        )?;
        assert_eq!(dangling_status, 500);

        let dir_digest = format!("{:x}", Sha256::digest(b"dir-payload"));
        fs::create_dir(service.blob(&dir_digest))?;
        let (dir_status, _) =
            send_http_request(service.clone(), "POST", "/api/v1/blobs", b"dir-payload")?;
        assert_eq!(dir_status, 500);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
