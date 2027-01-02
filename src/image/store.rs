use super::{admission, storage};
use anyhow::{Result, ensure};
use kiln_build_protocol::*;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

const APP_ID: i64 = 0x4b49_4d47;
const MAX_ATTEMPTS: u32 = 2;
const MAX_LOG_BYTES: u64 = 32 * 1024 * 1024;

pub(super) type ApiResult<T> = Result<T, Fault>;

#[derive(Debug)]
pub(super) struct Fault {
    pub status: u16,
    pub body: BuildError,
}

impl Fault {
    pub fn new(status: u16, code: ErrorCode, message: &str) -> Self {
        Self {
            status,
            body: BuildError::new(code, message),
        }
    }
    pub fn invalid(message: &str) -> Self {
        Self::new(400, ErrorCode::InvalidRequest, message)
    }
    pub fn not_found() -> Self {
        Self::new(404, ErrorCode::NotFound, "resource not found")
    }
    fn stale() -> Self {
        Self::new(
            409,
            ErrorCode::LeaseLost,
            "attempt lease is stale or expired",
        )
    }
    pub fn conflict(message: &str) -> Self {
        Self::new(409, ErrorCode::Conflict, message)
    }
    pub fn capacity() -> Self {
        Self::new(
            413,
            ErrorCode::PayloadTooLarge,
            "image storage or size limit reached",
        )
    }
}

impl From<BuildError> for Fault {
    fn from(body: BuildError) -> Self {
        let status = if matches!(body.code, ErrorCode::LeaseLost | ErrorCode::Conflict) {
            409
        } else {
            400
        };
        Self { status, body }
    }
}

impl From<anyhow::Error> for Fault {
    fn from(error: anyhow::Error) -> Self {
        eprintln!("image controller: {error:#}");
        Self::new(
            500,
            ErrorCode::Conflict,
            "image controller storage operation failed",
        )
    }
}

macro_rules! internal_error {
    ($($ty:ty),+) => { $(impl From<$ty> for Fault {
        fn from(error: $ty) -> Self { anyhow::Error::from(error).into() }
    })+ };
}
internal_error!(rusqlite::Error, std::io::Error, serde_json::Error);

pub(super) struct Store {
    db: Mutex<Connection>,
    root: PathBuf,
    lease: u64,
    min_free: u64,
    pub max_artifact: u64,
    pub uploading: AtomicBool,
    _lock: fs::File,
}

impl Drop for Store {
    fn drop(&mut self) {
        // Unlock explicitly even if a concurrent fork briefly inherited this descriptor.
        let _ = self._lock.unlock();
    }
}

pub(super) struct UploadSlot<'a>(&'a AtomicBool);
impl Drop for UploadSlot<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Row {
    job: Job,
    request: BuildRequest,
    generation: u32,
    worker: Option<String>,
    expires: u64,
    completion: Option<Completion>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Store {
    pub fn open(root: PathBuf, lease: u64, min_free: u64, max_artifact: u64) -> Result<Self> {
        ensure!(
            (5..=600).contains(&lease) && max_artifact > 0 && max_artifact <= i64::MAX as u64,
            "invalid image limits"
        );
        let lock = storage::lock(&root, "controller.lock")?;
        let file = root.join("images.sqlite3");
        if file.exists() || file.is_symlink() {
            let _ = storage::regular(&file)?;
        } else {
            let _ = tempfile::NamedTempFile::new_in(&root)?.persist_noclobber(&file)?;
        }
        for suffix in ["-journal", "-shm", "-wal"] {
            let sidecar = root.join(format!("images.sqlite3{suffix}"));
            if sidecar.exists() || sidecar.is_symlink() {
                let _ = storage::regular(&sidecar)?;
            }
        }
        let mut db = Connection::open(&file)?;
        let id: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let revision: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(
            matches!((id, revision), (APP_ID, 1) | (0, 0)),
            "storage contains a foreign database or unsupported image schema"
        );
        if id == 0 {
            let tables: i64 =
                db.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
            ensure!(
                tables == 0,
                "refusing to add image state to an existing database"
            );
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch("
                CREATE TABLE jobs (
                    id INTEGER PRIMARY KEY, request TEXT NOT NULL, state TEXT NOT NULL,
                    disposition TEXT NOT NULL DEFAULT 'queued',
                    generation INTEGER NOT NULL DEFAULT 0, worker TEXT, expires INTEGER NOT NULL DEFAULT 0,
                    idempotency TEXT UNIQUE, completion TEXT
                );
                CREATE INDEX image_queue ON jobs(disposition,id);
                CREATE TABLE attempts (
                    job INTEGER NOT NULL REFERENCES jobs(id), generation INTEGER NOT NULL,
                    cursor INTEGER NOT NULL DEFAULT 0, receipt TEXT,
                    PRIMARY KEY(job,generation)
                );
                CREATE TABLE logs (
                    job INTEGER NOT NULL, generation INTEGER NOT NULL,
                    cursor INTEGER NOT NULL, end_cursor INTEGER NOT NULL, text TEXT NOT NULL,
                    PRIMARY KEY(job,generation,cursor),
                    FOREIGN KEY(job,generation) REFERENCES attempts(job,generation)
                );
            ")?;
            tx.pragma_update(None, "application_id", APP_ID)?;
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        }
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.execute(
            "UPDATE jobs SET expires=0 WHERE disposition IN ('running','cancelling')",
            [],
        )?;
        let store = Self {
            db: Mutex::new(db),
            root,
            lease,
            min_free,
            max_artifact,
            uploading: AtomicBool::new(false),
            _lock: lock,
        };
        store.reap().map_err(|e| anyhow::anyhow!(e.body))?;
        store.remove_orphans()?;
        Ok(store)
    }

    fn transaction<T>(
        &self,
        action: impl FnOnce(&Transaction<'_>) -> ApiResult<T>,
    ) -> ApiResult<T> {
        let mut db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("image database lock poisoned"))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = action(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    fn row(db: &Connection, id: JobId) -> ApiResult<Row> {
        let row = db
            .query_row(
                "SELECT state,request,generation,worker,expires,completion FROM jobs WHERE id=?",
                [id.get()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((state, request, generation, worker, expires, completion)) = row else {
            return Err(Fault::not_found());
        };
        Ok(Row {
            job: Job {
                id,
                state: serde_json::from_str(&state)?,
            },
            request: serde_json::from_str(&request)?,
            generation,
            worker,
            expires,
            completion: completion
                .map(|value| serde_json::from_str(&value))
                .transpose()?,
        })
    }

    fn active(db: &Connection, worker: &str, attempt: AttemptRef, time: u64) -> ApiResult<Row> {
        let row = Self::row(db, attempt.job_id).map_err(|error| {
            if error.status == 404 {
                Fault::stale()
            } else {
                error
            }
        })?;
        if row.worker.as_deref() != Some(worker)
            || row.generation != attempt.generation.get()
            || time >= row.expires
            || !matches!(
                row.job.state,
                JobState::Running { .. } | JobState::Cancelling { .. }
            )
        {
            return Err(Fault::stale());
        }
        Ok(row)
    }

    fn set_state(db: &Connection, job: &Job, disposition: &str) -> ApiResult<()> {
        db.execute(
            "UPDATE jobs SET state=?1, disposition=?2 WHERE id=?3",
            params![
                serde_json::to_string(&job.state)?,
                disposition,
                job.id.get()
            ],
        )?;
        Ok(())
    }

    pub fn has_space(&self, bytes: u64) -> ApiResult<()> {
        if storage::free(&self.root)? < self.min_free.saturating_add(bytes) {
            return Err(Fault::capacity());
        }
        Ok(())
    }

    pub fn submit(&self, request: BuildRequest, key: Option<&str>) -> ApiResult<Job> {
        admission::admit(&request)?;
        self.transaction(|db| {
            if let Some(key) = key {
                let existing: Option<u64> = db
                    .query_row("SELECT id FROM jobs WHERE idempotency=?", [key], |r| {
                        r.get(0)
                    })
                    .optional()?;
                if let Some(id) = existing {
                    let row = Self::row(db, id.try_into().unwrap())?;
                    if row.request != request {
                        return Err(Fault::conflict(
                            "idempotency key reused for a different request",
                        ));
                    }
                    return Ok(row.job);
                }
            }
            self.has_space(0)?;
            let state = JobState::Queued {};
            db.execute(
                "INSERT INTO jobs(request,state,idempotency) VALUES(?1,?2,?3)",
                params![
                    serde_json::to_string(&request)?,
                    serde_json::to_string(&state)?,
                    key
                ],
            )?;
            Ok(Job {
                id: (db.last_insert_rowid() as u64).try_into().unwrap(),
                state,
            })
        })
    }

    pub fn get(&self, id: JobId) -> ApiResult<Job> {
        self.transaction(|db| Ok(Self::row(db, id)?.job))
    }

    pub fn claim(
        &self,
        worker: &str,
        capabilities: &WorkerCapabilities,
    ) -> ApiResult<Option<Claim>> {
        if !capabilities.capabilities.contains(&admission::capability()) {
            return Ok(None);
        }
        self.reap()?;
        self.transaction(|db| {
            if db.query_row("SELECT EXISTS(SELECT 1 FROM jobs WHERE disposition IN ('running','cancelling'))", [], |r| r.get::<_, bool>(0))? {
                return Ok(None);
            }
            let eligible: Option<(u64, u32, String)> = db.query_row(
                "SELECT id,generation,request FROM jobs WHERE disposition='queued' ORDER BY id LIMIT 1", [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            let Some((id, generation, request)) = eligible else { return Ok(None) };
            if self.has_space(0).is_err() { return Ok(None); }
            let attempt = AttemptRef { job_id: id.try_into().unwrap(), generation: (generation + 1).try_into().unwrap() };
            let expires = now() + self.lease;
            db.execute("INSERT INTO attempts(job,generation) VALUES(?,?)", params![id, attempt.generation.get()])?;
            db.execute("UPDATE jobs SET disposition='running',state=?1,generation=?2,worker=?3,expires=?4,completion=NULL WHERE id=?5",
                params![serde_json::to_string(&JobState::Running { generation: attempt.generation })?, attempt.generation.get(), worker, expires, id])?;
            Ok(Some(Claim { request: serde_json::from_str(&request)?, lease: AttemptLease { attempt, expires_at: expires.try_into().unwrap() } }))
        })
    }

    pub fn heartbeat(&self, worker: &str, attempt: AttemptRef) -> ApiResult<Heartbeat> {
        self.transaction(|db| {
            let time = now();
            let row = Self::active(db, worker, attempt, time)?;
            let expires = time + self.lease;
            db.execute(
                "UPDATE jobs SET expires=? WHERE id=?",
                params![expires, attempt.job_id.get()],
            )?;
            Ok(Heartbeat {
                lease: AttemptLease {
                    attempt,
                    expires_at: expires.try_into().unwrap(),
                },
                cancellation_requested: matches!(row.job.state, JobState::Cancelling { .. }),
            })
        })
    }

    pub fn cancel(&self, id: JobId) -> ApiResult<Job> {
        let (job, cleanup) = self.transaction(|db| {
            let mut job = Self::row(db, id)?.job;
            let mut cleanup = None;
            let disposition = match job.state {
                JobState::Queued {} => {
                    job.state = JobState::Cancelled { generation: None };
                    "cancelled"
                }
                JobState::Running { generation } => {
                    job.state = JobState::Cancelling { generation };
                    cleanup = Some(AttemptRef {
                        job_id: id,
                        generation,
                    });
                    "cancelling"
                }
                JobState::Cancelling { .. } | JobState::Cancelled { .. } => return Ok((job, None)),
                _ => return Err(Fault::conflict("job already reached a terminal state")),
            };
            Self::set_state(db, &job, disposition)?;
            Ok((job, cleanup))
        })?;
        if let Some(attempt) = cleanup {
            self.cleanup(attempt);
        }
        Ok(job)
    }

    pub fn append(
        &self,
        worker: &str,
        attempt: AttemptRef,
        append: LogAppend,
    ) -> ApiResult<LogAck> {
        let end = append.end_cursor()?;
        if end > MAX_LOG_BYTES {
            return Err(Fault::capacity());
        }
        let key = params![attempt.job_id.get(), attempt.generation.get()];
        self.transaction(|db| {
            Self::active(db, worker, attempt, now())?;
            let cursor: u64 = db.query_row(
                "SELECT cursor FROM attempts WHERE job=? AND generation=?",
                key,
                |r| r.get(0),
            )?;
            if append.cursor < cursor {
                let replay: Option<String> = db
                    .query_row(
                        "SELECT text FROM logs WHERE job=? AND generation=? AND cursor=?",
                        params![
                            attempt.job_id.get(),
                            attempt.generation.get(),
                            append.cursor
                        ],
                        |r| r.get(0),
                    )
                    .optional()?;
                if replay.as_deref() == Some(&append.text) {
                    return Ok(LogAck {
                        next_cursor: cursor,
                    });
                }
            }
            if append.cursor != cursor {
                return Err(Fault::conflict(
                    "log cursor gap, overlap or conflicting replay",
                ));
            }
            db.execute(
                "INSERT INTO logs VALUES(?1,?2,?3,?4,?5)",
                params![
                    attempt.job_id.get(),
                    attempt.generation.get(),
                    cursor,
                    end,
                    append.text
                ],
            )?;
            db.execute(
                "UPDATE attempts SET cursor=? WHERE job=? AND generation=?",
                params![end, attempt.job_id.get(), attempt.generation.get()],
            )?;
            Ok(LogAck { next_cursor: end })
        })
    }

    pub fn logs(&self, attempt: AttemptRef, cursor: u64) -> ApiResult<LogPage> {
        self.transaction(|db| {
            let row = Self::row(db, attempt.job_id)?;
            let active = row.generation == attempt.generation.get() && now() < row.expires
                && matches!(row.job.state, JobState::Running { .. } | JobState::Cancelling { .. });
            let end: u64 = db.query_row("SELECT cursor FROM attempts WHERE job=? AND generation=?",
                params![attempt.job_id.get(), attempt.generation.get()], |r| r.get(0)).optional()?.ok_or_else(Fault::not_found)?;
            if cursor > end { return Err(Fault::invalid("log cursor lies beyond the durable log")); }
            let (mut text, next_cursor) = if cursor == end {
                (String::new(), end)
            } else {
                let (start, stop, text): (u64,u64,String) = db.query_row("SELECT cursor,end_cursor,text FROM logs WHERE job=?1 AND generation=?2 AND cursor<=?3 AND end_cursor>?3 ORDER BY cursor DESC LIMIT 1",
                    params![attempt.job_id.get(), attempt.generation.get(), cursor], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
                let offset = (cursor - start) as usize;
                if !text.is_char_boundary(offset) { return Err(Fault::invalid("log cursor splits a UTF-8 character")); }
                (text, stop)
            };
            let offset = text.len().saturating_sub((next_cursor - cursor) as usize);
            text.drain(..offset);
            Ok(LogPage { next_cursor, text, sealed: !active })
        })
    }

    fn path(&self, attempt: AttemptRef, suffix: &str) -> PathBuf {
        self.root.join(format!(
            "attempt-{}-{}.{suffix}",
            attempt.job_id, attempt.generation
        ))
    }

    fn cleanup(&self, attempt: AttemptRef) {
        for suffix in ["partial", "iso"] {
            if let Err(error) = storage::unlink(&self.path(attempt, suffix)) {
                eprintln!("image cleanup for {attempt:?}: {error}");
            }
        }
    }

    fn remove_orphans(&self) -> Result<()> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("image database lock poisoned"))?;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some((identity, extension)) = name
                .to_str()
                .and_then(|name| name.strip_prefix("attempt-"))
                .and_then(|name| name.rsplit_once('.'))
            else {
                continue;
            };
            let Some((job, generation)) = identity.split_once('-') else {
                continue;
            };
            let (Ok(job_id), Ok(generation)) =
                (job.parse::<JobId>(), generation.parse::<Generation>())
            else {
                continue;
            };
            let removable = match extension {
                "partial" => true,
                "iso" => match Self::row(&db, job_id) {
                    Ok(Row {
                        job:
                            Job {
                                state: JobState::Succeeded { manifest },
                                ..
                            },
                        ..
                    }) => manifest.attempt.generation != generation,
                    Ok(_) | Err(Fault { status: 404, .. }) => true,
                    Err(error) => return Err(anyhow::anyhow!(error.body)),
                },
                _ => false,
            };
            if removable {
                storage::unlink(&entry.path())?;
            }
        }
        Ok(())
    }

    pub fn upload_slot(&self) -> ApiResult<UploadSlot<'_>> {
        self.uploading
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| UploadSlot(&self.uploading))
            .map_err(|_| Fault::conflict("an image upload is already in progress"))
    }

    pub fn check_upload(&self, worker: &str, attempt: AttemptRef) -> ApiResult<()> {
        self.transaction(|db| Self::upload_active(db, worker, attempt))
    }

    fn upload_active(db: &Connection, worker: &str, attempt: AttemptRef) -> ApiResult<()> {
        if matches!(
            Self::active(db, worker, attempt, now())?.job.state,
            JobState::Cancelling { .. }
        ) {
            return Err(Fault::conflict("cancellation requested"));
        }
        Ok(())
    }

    pub fn begin_upload(
        &self,
        worker: &str,
        attempt: AttemptRef,
    ) -> ApiResult<(Partial, fs::File)> {
        use std::os::unix::fs::OpenOptionsExt;
        self.transaction(|db| {
            Self::upload_active(db, worker, attempt)?;
            let path = self.path(attempt, "partial");
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            Ok((Partial(path), file))
        })
    }

    pub fn stage(
        &self,
        worker: &str,
        attempt: AttemptRef,
        partial: &Partial,
        artifact: Artifact,
    ) -> ApiResult<Artifact> {
        self.transaction(|db| {
            Self::upload_active(db, worker, attempt)?;
            let old = Self::receipt(db, attempt)?;
            if let Some(old) = old {
                return if old == artifact {
                    Ok(old)
                } else {
                    Err(Fault::conflict("different artifact already staged"))
                };
            }
            let final_path = self.path(attempt, "iso");
            fs::rename(&partial.0, &final_path)?;
            let result = (|| -> ApiResult<()> {
                fs::File::open(&self.root)?.sync_all()?;
                Self::upload_active(db, worker, attempt)?;
                db.execute(
                    "UPDATE attempts SET receipt=? WHERE job=? AND generation=?",
                    params![
                        serde_json::to_string(&artifact)?,
                        attempt.job_id.get(),
                        attempt.generation.get()
                    ],
                )?;
                Ok(())
            })();
            if result.is_err() {
                let _ = storage::unlink(&final_path);
            }
            result?;
            Ok(artifact)
        })
    }

    fn receipt(db: &Connection, attempt: AttemptRef) -> ApiResult<Option<Artifact>> {
        let receipt: Option<String> = db.query_row(
            "SELECT receipt FROM attempts WHERE job=? AND generation=?",
            params![attempt.job_id.get(), attempt.generation.get()],
            |r| r.get(0),
        )?;
        Ok(receipt
            .map(|value| serde_json::from_str(&value))
            .transpose()?)
    }

    pub fn complete(
        &self,
        worker: &str,
        attempt: AttemptRef,
        completion: Completion,
    ) -> ApiResult<Job> {
        let (job, cleanup) = self.transaction(|db| {
            let row = Self::row(db, attempt.job_id).map_err(|fault| {
                if fault.status == 404 {
                    Fault::stale()
                } else {
                    fault
                }
            })?;
            if row.generation != attempt.generation.get() || row.worker.as_deref() != Some(worker) {
                return Err(Fault::stale());
            }
            if let Some(accepted) = row.completion {
                return if accepted == completion {
                    Ok((row.job, false))
                } else {
                    Err(Fault::conflict("different completion already committed"))
                };
            }
            let mut job = Self::active(db, worker, attempt, now())?.job;
            let (state, disposition) = match completion {
                Completion::Cancelled {} if matches!(job.state, JobState::Cancelling { .. }) => (
                    JobState::Cancelled {
                        generation: Some(attempt.generation),
                    },
                    "cancelled",
                ),
                _ if matches!(job.state, JobState::Cancelling { .. }) => {
                    return Err(Fault::conflict("cancellation requested"));
                }
                Completion::Cancelled {} => return Err(Fault::conflict("job is not cancelling")),
                Completion::Failed { ref error } => {
                    if error.message.len() > 4096 {
                        return Err(Fault::invalid("failure message too large"));
                    }
                    if matches!(
                        error.code,
                        FailureCode::TransportFailed | FailureCode::LeaseLost
                    ) && row.generation < MAX_ATTEMPTS
                    {
                        (JobState::Queued {}, "queued")
                    } else {
                        (
                            JobState::Failed {
                                generation: attempt.generation,
                                error: error.clone(),
                            },
                            "failed",
                        )
                    }
                }
                Completion::Succeeded { ref manifest } => {
                    manifest.validate_for(&row.request, attempt)?;
                    let receipt = Self::receipt(db, attempt)?
                        .ok_or_else(|| Fault::conflict("no durable artifact receipt"))?;
                    if manifest.artifacts[0] != receipt
                        || storage::regular(&self.path(attempt, "iso"))?
                            .metadata()?
                            .len()
                            != receipt.bytes.get()
                    {
                        return Err(Fault::conflict(
                            "manifest differs from durable staged artifact",
                        ));
                    }
                    (
                        JobState::Succeeded {
                            manifest: manifest.clone(),
                        },
                        "succeeded",
                    )
                }
            };
            job.state = state;
            Self::active(db, worker, attempt, now())?;
            Self::set_state(db, &job, disposition)?;
            db.execute(
                "UPDATE jobs SET completion=?,expires=0 WHERE id=?",
                params![serde_json::to_string(&completion)?, job.id.get()],
            )?;
            Ok((job, disposition != "succeeded"))
        })?;
        if cleanup {
            self.cleanup(attempt);
        }
        Ok(job)
    }

    pub fn artifact(&self, id: JobId, name: &str) -> ApiResult<(Artifact, PathBuf)> {
        let JobState::Succeeded { manifest } = self.get(id)?.state else {
            return Err(Fault::not_found());
        };
        let artifact = manifest
            .artifacts
            .into_iter()
            .find(|a| a.name == name)
            .ok_or_else(Fault::not_found)?;
        Ok((artifact, self.path(manifest.attempt, "iso")))
    }

    pub fn reap(&self) -> ApiResult<()> {
        let expired = self.transaction(|db| {
            let mut query = db.prepare("SELECT id,generation,disposition FROM jobs WHERE disposition IN ('running','cancelling') AND expires <= ?")?;
            let rows = query.query_map([now()], |r| Ok((r.get::<_, u64>(0)?,r.get::<_, u32>(1)?,r.get::<_, String>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut expired = Vec::with_capacity(rows.len());
            for (id, generation, state) in rows {
                let attempt = AttemptRef { job_id: id.try_into().unwrap(), generation: generation.try_into().unwrap() };
                let (state, disposition) = if state == "cancelling" {
                    (JobState::Cancelled { generation: Some(attempt.generation) }, "cancelled")
                } else if generation < MAX_ATTEMPTS {
                    (JobState::Queued {}, "queued")
                } else {
                    (JobState::Failed { generation: attempt.generation,
                        error: BuildFailure { code: FailureCode::LeaseLost, message: "attempt lease expired".into() } }, "failed")
                };
                Self::set_state(db, &Job { id: attempt.job_id, state }, disposition)?;
                expired.push(attempt);
            }
            Ok(expired)
        })?;
        for attempt in expired {
            self.cleanup(attempt);
        }
        Ok(())
    }
}

pub(super) struct Partial(PathBuf);
impl Drop for Partial {
    fn drop(&mut self) {
        let _ = storage::unlink(Path::new(&self.0));
    }
}
