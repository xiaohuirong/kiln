use super::{admission, config, storage, vm::Vm};
use anyhow::{Context, Result, bail, ensure};
use kiln_build_protocol::*;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CANCELLED: u8 = 1;
const LEASE_LOST: u8 = 2;
const SHUTDOWN: u8 = 3;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(4);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(1800);
const MAX_RESPONSE: u64 = 512 * 1024;

pub(super) struct Control {
    expires: AtomicU64,
    stop: AtomicU8,
    finished: AtomicBool,
    shutdown: Arc<AtomicBool>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Control {
    fn new(lease: AttemptLease, shutdown: Arc<AtomicBool>) -> Self {
        Self {
            expires: AtomicU64::new(lease.expires_at.get()),
            stop: AtomicU8::new(0),
            finished: AtomicBool::new(false),
            shutdown,
        }
    }

    fn reason(&self) -> u8 {
        if self.shutdown.load(Ordering::Acquire) {
            SHUTDOWN
        } else if now() >= self.expires.load(Ordering::Acquire) {
            LEASE_LOST
        } else {
            self.stop.load(Ordering::Acquire)
        }
    }

    pub fn check(&self) -> Result<()> {
        ensure!(self.reason() == 0, "image attempt must stop");
        Ok(())
    }
}

pub(super) struct Client {
    root: PathBuf,
    base: String,
    token: String,
    #[cfg(test)]
    upload_rate: Option<String>,
}

enum Input<'a> {
    Empty,
    Json(&'a [u8]),
    File(&'a Path),
}

impl Client {
    fn new(root: PathBuf, base: &str, token: String) -> Result<Self> {
        let uri: axum::http::Uri = base.parse().context("invalid image controller URL")?;
        ensure!(
            base.len() <= 1024
                && !base.contains(['@', '?', '#'])
                && uri.path() == "/"
                && uri.authority().is_some(),
            "image controller URL must be an origin"
        );
        ensure!(
            uri.scheme_str() == Some("https")
                || (uri.scheme_str() == Some("http")
                    && matches!(uri.host(), Some("127.0.0.1" | "[::1]"))),
            "image controller requires HTTPS outside a local TLS termination boundary"
        );
        Ok(Self {
            root,
            base: base.trim_end_matches('/').into(),
            token,
            #[cfg(test)]
            upload_rate: None,
        })
    }

    fn request(
        &self,
        method: &str,
        route: &str,
        input: Input<'_>,
        timeout: Duration,
        check: impl Fn() -> Result<()>,
    ) -> Result<(u16, Vec<u8>)> {
        check()?;
        let response = tempfile::Builder::new()
            .prefix(".image-http-")
            .tempfile_in(&self.root)?;
        let mut cmd = Command::new("/usr/bin/curl");
        cmd.env_clear()
            .env("PATH", "/usr/bin")
            .env("HOME", &self.root)
            .env("TMPDIR", &self.root)
            .args([
                "--disable",
                "--silent",
                "--globoff",
                "--noproxy",
                "*",
                "--proto",
                "=http,https",
                "--connect-timeout",
                "3",
                "--max-time",
                &timeout.as_secs().to_string(),
                "--max-filesize",
                &MAX_RESPONSE.to_string(),
                "--header",
                "@-",
                "--request",
                method,
                "--write-out",
                "%{http_code}",
                "--url",
                &format!("{}/api/build/v1/{route}", self.base),
                "--output",
            ])
            .arg(response.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let input_file = match input {
            Input::Empty => None,
            Input::Json(data) => {
                let mut file = tempfile::Builder::new()
                    .prefix(".image-http-")
                    .tempfile_in(&self.root)?;
                file.write_all(data)?;
                cmd.args([
                    "--header",
                    "Content-Type: application/json",
                    "--data-binary",
                ])
                .arg(format!("@{}", file.path().display()));
                Some(file)
            }
            Input::File(path) => {
                // CURLOPT_UPLOAD reads the regular file as curl drains the socket.
                cmd.args([
                    "--header",
                    "Content-Type: application/octet-stream",
                    "--upload-file",
                ])
                .arg(path);
                #[cfg(test)]
                if let Some(rate) = &self.upload_rate {
                    cmd.args(["--limit-rate", rate]);
                }
                None
            }
        };
        let _input_file = input_file;
        let parent = std::process::id();
        // In the exec child, bind the transfer process to its supervisor.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let result = (|| -> Result<_> {
            let mut secret = child.stdin.take().context("curl credential pipe missing")?;
            secret.write_all(format!("Authorization: Bearer {}\n", self.token).as_bytes())?;
            drop(secret);
            loop {
                check()?;
                if let Some(status) = child.try_wait()? {
                    ensure!(status.success(), "image HTTP transfer failed ({status})");
                    let mut code = String::new();
                    child
                        .stdout
                        .take()
                        .context("curl status pipe missing")?
                        .read_to_string(&mut code)?;
                    let mut bytes = Vec::new();
                    response
                        .reopen()?
                        .take(MAX_RESPONSE + 1)
                        .read_to_end(&mut bytes)?;
                    ensure!(
                        bytes.len() as u64 <= MAX_RESPONSE,
                        "image HTTP response too large"
                    );
                    return Ok((code.parse()?, bytes));
                }
                thread::sleep(Duration::from_millis(50));
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    fn post<T: Serialize, R: DeserializeOwned>(&self, route: &str, value: &T) -> Result<Option<R>> {
        let bytes = serde_json::to_vec(value)?;
        let (status, response) =
            self.request("POST", route, Input::Json(&bytes), CONTROL_TIMEOUT, || {
                Ok(())
            })?;
        if status == 204 {
            return Ok(None);
        }
        Ok(Some(decode(status, &response)?))
    }

    fn renew(&self, attempt: AttemptRef) -> Result<Option<Heartbeat>> {
        let (status, bytes) = self.request(
            "POST",
            &route(attempt, "heartbeat"),
            Input::Empty,
            CONTROL_TIMEOUT,
            || Ok(()),
        )?;
        if status == 409 || status == 403 || status == 401 {
            return Ok(None);
        }
        let heartbeat: Heartbeat = decode(status, &bytes)?;
        ensure!(
            heartbeat.lease.attempt == attempt && heartbeat.lease.expires_at.get() > now(),
            "invalid lease renewal"
        );
        Ok(Some(heartbeat))
    }

    fn upload(
        &self,
        attempt: AttemptRef,
        dir: &Path,
        artifact: &Artifact,
        control: &Control,
    ) -> Result<()> {
        let route = route(attempt, &format!("artifacts/{}", artifact.name));
        let path = dir.join(&artifact.name);
        for index in 0..3 {
            control.check()?;
            match self.request("PUT", &route, Input::File(&path), UPLOAD_TIMEOUT, || {
                control.check()
            }) {
                Ok((200, bytes)) => {
                    let receipt: Artifact = serde_json::from_slice(&bytes)?;
                    ensure!(
                        &receipt == artifact,
                        "controller artifact receipt differs from local ISO"
                    );
                    return Ok(());
                }
                Ok((status, _)) if !matches!(status, 409 | 429 | 500 | 502 | 503 | 504) => {
                    bail!("image artifact upload rejected (HTTP {status})")
                }
                result if index == 2 => {
                    let (status, _) = result?;
                    bail!("image artifact upload rejected (HTTP {status})");
                }
                _ => thread::sleep(Duration::from_millis(500)),
            }
        }
        unreachable!()
    }
}

fn decode<T: DeserializeOwned>(status: u16, value: &[u8]) -> Result<T> {
    if status != 200 {
        if let Ok(error) = serde_json::from_slice::<BuildError>(value) {
            bail!("image controller returned HTTP {status}: {:?}", error.code);
        }
        bail!("image controller returned HTTP {status}");
    }
    Ok(serde_json::from_slice(value)?)
}

fn route(attempt: AttemptRef, tail: &str) -> String {
    format!(
        "worker/jobs/{}/attempts/{}/{tail}",
        attempt.job_id, attempt.generation
    )
}

fn heartbeat(client: &Client, attempt: AttemptRef, control: &Control) {
    while !control.finished.load(Ordering::Acquire) && control.reason() != LEASE_LOST {
        match client.renew(attempt) {
            Ok(Some(next)) => {
                control
                    .expires
                    .store(next.lease.expires_at.get(), Ordering::Release);
                if next.cancellation_requested {
                    control.stop.store(CANCELLED, Ordering::Release);
                }
            }
            Ok(None) => {
                control.stop.store(LEASE_LOST, Ordering::Release);
                break;
            }
            Err(error) => eprintln!("image lease renewal: {error}"),
        }
        for _ in 0..10 {
            if control.finished.load(Ordering::Acquire) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

struct Logs {
    file_offset: u64,
    cursor: u64,
    pending: Option<(usize, LogAppend)>,
}

impl Logs {
    fn flush(&mut self, client: &Client, attempt: AttemptRef, dir: &Path) -> Result<bool> {
        if self.pending.is_none() {
            let Ok(mut file) = File::open(dir.join("guest.log")) else {
                return Ok(false);
            };
            file.seek(SeekFrom::Start(self.file_offset))?;
            let mut data = Vec::new();
            file.take((MAX_LOG_CHUNK_BYTES / 4) as u64)
                .read_to_end(&mut data)?;
            if data.is_empty() {
                return Ok(false);
            }
            // A serial read may end inside a UTF-8 character. Preserve that tail
            // for the next read and replace only invalid byte sequences.
            if let Err(error) = std::str::from_utf8(&data)
                && error.error_len().is_none()
                && error.valid_up_to() > 0
            {
                data.truncate(error.valid_up_to());
            }
            let text = String::from_utf8_lossy(&data).into_owned();
            self.pending = Some((
                data.len(),
                LogAppend {
                    cursor: self.cursor,
                    text,
                },
            ));
        }
        let (count, append) = self.pending.as_ref().unwrap();
        let ack: LogAck = client
            .post(&route(attempt, "logs"), append)?
            .context("missing log acknowledgement")?;
        ensure!(
            ack.next_cursor == append.end_cursor()?,
            "unexpected durable log cursor"
        );
        self.cursor = ack.next_cursor;
        self.file_offset += *count as u64;
        self.pending = None;
        Ok(true)
    }
}

fn failure(code: FailureCode, message: &str) -> Completion {
    Completion::Failed {
        error: BuildFailure {
            code,
            message: message.into(),
        },
    }
}

fn execute(client: &Client, vm: &Vm, claim: Claim, shutdown: Arc<AtomicBool>) -> Result<()> {
    let attempt = claim.lease.attempt;
    let control = Control::new(claim.lease, shutdown);
    let packages = admission::admit(&claim.request)?;
    let directory = tempfile::Builder::new()
        .prefix(".image-attempt-")
        .tempdir_in(&client.root)?;
    let dir = directory.path();
    let mut logs = Logs {
        file_offset: 0,
        cursor: 0,
        pending: None,
    };
    let outcome = thread::scope(|scope| {
        scope.spawn(|| heartbeat(client, attempt, &control));
        let mut result = match vm.build(dir, packages, &control, || {
            let until = Instant::now() + Duration::from_millis(400);
            for _ in 0..32 {
                if control.reason() != 0 || Instant::now() >= until {
                    break;
                }
                match logs.flush(client, attempt, dir) {
                    Ok(true) => (),
                    Ok(false) => break,
                    Err(error) => {
                        eprintln!("image log delivery: {error}");
                        break;
                    }
                }
            }
        }) {
            Ok(artifact) => match client.upload(attempt, dir, &artifact, &control) {
                Ok(()) => Completion::Succeeded {
                    manifest: ArtifactManifest {
                        attempt,
                        recipe: claim.request.recipe.clone(),
                        capability: claim.request.capability(),
                        artifacts: vec![artifact],
                    },
                },
                Err(error) => {
                    eprintln!("image artifact transfer: {error:#}");
                    failure(FailureCode::TransportFailed, "artifact transfer failed")
                }
            },
            Err(error) => {
                eprintln!("image build: {error:#}");
                failure(FailureCode::BackendFailed, "image backend failed")
            }
        };
        // Drain the bounded remainder after QEMU is reaped. Leave enough time
        // for a cancellation selected during the upload to win on the server.
        let deadline = Instant::now() + Duration::from_secs(10);
        while deadline > Instant::now() && !matches!(control.reason(), LEASE_LOST | SHUTDOWN) {
            if !matches!(logs.flush(client, attempt, dir), Ok(true)) {
                break;
            }
        }
        if control.reason() == CANCELLED {
            result = Completion::Cancelled {};
        }
        control.finished.store(true, Ordering::Release);
        result
    });
    directory
        .close()
        .context("cleaning image attempt workspace")?;
    let mut completion = outcome;
    // Retry identical completion when a reply is lost. If cancellation won
    // during cleanup, report it only after independently confirming it.
    for _ in 0..3 {
        match control.reason() {
            LEASE_LOST | SHUTDOWN => return Ok(()),
            CANCELLED => completion = Completion::Cancelled {},
            _ => (),
        }
        match client.post::<_, Job>(&route(attempt, "complete"), &completion) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => bail!("image completion returned no job"),
            Err(error) => {
                eprintln!("image completion: {error}");
                if let Ok(Some(next)) = client.renew(attempt)
                    && next.cancellation_requested
                {
                    control
                        .expires
                        .store(next.lease.expires_at.get(), Ordering::Release);
                    control.stop.store(CANCELLED, Ordering::Release);
                }
            }
        }
    }
    bail!("image completion could not be confirmed")
}

pub(super) fn run(path: &Path) -> Result<()> {
    let config: config::Worker = config::load(path)?;
    let root = storage::open_root(&config.storage)?;
    let vm = Vm::new(&config, root.clone())?;
    let _lock = storage::lock(&root, "worker.lock")?;
    let client = Client::new(root, &config.controller, config::token(&config.token_file)?)?;
    for entry in fs::read_dir(&client.root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let kind = entry.file_type()?;
        if name.starts_with(".image-attempt-") && kind.is_dir() {
            fs::remove_dir_all(entry.path())?;
        }
        if name.starts_with(".image-http-") && kind.is_file() {
            fs::remove_file(entry.path())?;
        }
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(libc::SIGTERM, Arc::clone(&shutdown))?;
    signal_hook::flag::register(libc::SIGINT, Arc::clone(&shutdown))?;
    let capabilities = WorkerCapabilities {
        capabilities: vec![admission::capability()],
    };
    while !shutdown.load(Ordering::Acquire) {
        match vm
            .space()
            .and_then(|()| client.post("worker/claim", &capabilities))
        {
            Ok(Some(claim)) => {
                if let Err(error) = execute(&client, &vm, claim, Arc::clone(&shutdown)) {
                    eprintln!("image worker: {error:#}");
                }
            }
            Ok(None) => (),
            Err(error) => eprintln!("image claim: {error:#}"),
        }
        for _ in 0..10 {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    #[ignore = "requires the explicit image data-plane benchmark fixture"]
    fn transfer_fixture() -> Result<()> {
        let root = PathBuf::from(std::env::var("KILN_IMAGE_TEST_ROOT")?);
        let base = std::env::var("KILN_IMAGE_TEST_BASE")?;
        let token = config::token(&PathBuf::from(std::env::var("KILN_IMAGE_TEST_TOKEN_FILE")?))?;
        let mut client = Client::new(root.clone(), &base, token)?;
        client.upload_rate = Some("48M".into());
        let name = "fixture.iso".to_owned();
        let file = storage::regular(&root.join(&name))?;
        let (size, digest) = match std::env::var("KILN_IMAGE_TEST_SHA256") {
            Ok(sha256) => (file.metadata()?.len(), sha256),
            Err(_) => storage::hash(file)?,
        };
        let artifact = Artifact {
            name,
            bytes: size.try_into()?,
            sha256: digest.try_into().map_err(anyhow::Error::msg)?,
        };
        let capability = WorkerCapabilities {
            capabilities: vec![admission::capability()],
        };
        let claim: Claim = client
            .post("worker/claim", &capability)?
            .context("expected a queued fixture")?;
        let control = Control::new(claim.lease, Arc::new(AtomicBool::new(false)));
        let attempt = claim.lease.attempt;
        let result = thread::scope(|scope| {
            scope.spawn(|| heartbeat(&client, attempt, &control));
            let result = client.upload(attempt, &root, &artifact, &control);
            control.finished.store(true, Ordering::Release);
            result
        });
        let completion = if std::env::var_os("KILN_IMAGE_TEST_CANCEL").is_some() {
            ensure!(
                result.is_err() && control.reason() == CANCELLED,
                "fixture did not observe cancellation"
            );
            Completion::Cancelled {}
        } else {
            result?;
            Completion::Succeeded {
                manifest: ArtifactManifest {
                    attempt,
                    recipe: claim.request.recipe.clone(),
                    capability: claim.request.capability(),
                    artifacts: vec![artifact],
                },
            }
        };
        let job: Job = client
            .post(&route(attempt, "complete"), &completion)?
            .context("expected completed fixture")?;
        println!("IMAGE_TRANSFER_COMPLETE {}", job.id);
        Ok(())
    }
}
