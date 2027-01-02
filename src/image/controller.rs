use super::{
    admission, config, storage,
    store::{ApiResult, Fault, Store},
};
use anyhow::{Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, Response, StatusCode, header},
    response::IntoResponse,
};
use http_body_util::BodyExt;
use kiln_build_protocol::*;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256 as Digest256};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

const PREFIX: &str = "/api/build/v1/";
const JSON_LIMIT: usize = MAX_LOG_CHUNK_BYTES * 6 + 4096;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(1800);

struct App {
    store: Store,
    client: String,
    workers: Vec<(String, String)>,
}

impl App {
    fn auth(&self, headers: &HeaderMap, worker_route: bool) -> ApiResult<Option<&str>> {
        let value = single(headers, "authorization")
            .map_err(|_| Fault::new(403, ErrorCode::Forbidden, "invalid image credential"))?
            .and_then(|text| text.split_once(' '))
            .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty())
            .map(|(_, token)| token)
            .ok_or_else(|| {
                Fault::new(
                    401,
                    ErrorCode::Unauthenticated,
                    "Bearer credential required",
                )
            })?;
        if worker_route {
            if let Some((id, _)) = self
                .workers
                .iter()
                .find(|(_, token)| crate::ct_eq(token, value))
            {
                return Ok(Some(id));
            }
        } else if crate::ct_eq(&self.client, value) {
            return Ok(None);
        }
        Err(Fault::new(
            403,
            ErrorCode::Forbidden,
            "invalid image credential or role",
        ))
    }
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> ApiResult<Option<&'a str>> {
    let mut values = headers.get_all(name).iter();
    let first = values
        .next()
        .map(|value| {
            value
                .to_str()
                .map_err(|_| Fault::invalid("invalid header value"))
        })
        .transpose()?;
    if values.next().is_some() {
        return Err(Fault::invalid("duplicate header"));
    }
    Ok(first)
}

async fn json_bytes(body: Body) -> ApiResult<axum::body::Bytes> {
    tokio::time::timeout(Duration::from_secs(15), to_bytes(body, JSON_LIMIT))
        .await
        .map_err(|_| Fault::invalid("request body timed out"))?
        .map_err(|_| Fault::invalid("invalid or oversized JSON body"))
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> ApiResult<T> {
    use serde_path_to_error::Segment;
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = serde_path_to_error::deserialize(&mut decoder).map_err(|error| {
        let mut field = String::new();
        for segment in error.path() {
            let item = match segment {
                Segment::Seq { index } => index.to_string(),
                Segment::Map { key } => key.clone(),
                Segment::Enum { variant } => variant.clone(),
                Segment::Unknown => continue,
            };
            field.push('/');
            field.push_str(&item.replace('~', "~0").replace('/', "~1"));
        }
        // The enum decoder can report an unknown field at the containing target.
        let description = error.inner().to_string();
        if let Some(unknown) = description
            .strip_prefix("unknown field `")
            .and_then(|s| s.split('`').next())
            && !field.ends_with(&format!("/{unknown}"))
        {
            field.push('/');
            field.push_str(&unknown.replace('~', "~0").replace('/', "~1"));
        }
        Fault::from(
            BuildError::new(
                ErrorCode::InvalidRequest,
                "invalid JSON or unsupported field",
            )
            .at(field),
        )
    })?;
    decoder
        .end()
        .map_err(|_| Fault::invalid("trailing JSON data"))?;
    Ok(value)
}

fn job_id(value: &str) -> ApiResult<JobId> {
    value
        .parse::<JobId>()
        .ok()
        .filter(|id| id.get() <= i64::MAX as u64)
        .ok_or_else(Fault::not_found)
}

fn attempt(job: &str, generation: &str) -> ApiResult<AttemptRef> {
    Ok(AttemptRef {
        job_id: job_id(job)?,
        generation: generation.parse().map_err(|_| Fault::not_found())?,
    })
}

fn response(status: u16, data: impl Serialize) -> ApiResult<Response<Body>> {
    Ok(Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(serde_json::to_vec(&data)?))
        .unwrap())
}

fn error_response(error: Fault) -> Response<Body> {
    let mut response = response(error.status, error.body).expect("serializing image error");
    if error.status == 401 {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
    }
    response
}

async fn call(State(app): State<Arc<App>>, req: Request) -> axum::response::Response {
    match dispatch(&app, req).await {
        Ok(response) => response,
        Err(error) => error_response(error),
    }
    .into_response()
}

async fn dispatch(app: &App, req: Request) -> ApiResult<Response<Body>> {
    let (parts, body) = req.into_parts();
    let path = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .ok_or_else(Fault::not_found)?;
    let worker = app.auth(&parts.headers, path.starts_with("worker/"))?;
    let route: Vec<_> = path.split('/').collect();
    let store = &app.store;
    match (parts.method, route.as_slice(), worker) {
        (Method::GET, ["recipes", "arch-minimal", "revisions", "1"], None) => {
            response(200, admission::recipe())
        }
        (Method::POST, ["jobs"], None) => {
            let key = single(&parts.headers, "idempotency-key")?;
            if key.is_some_and(|key| key.is_empty() || key.len() > 128) {
                return Err(Fault::invalid("invalid Idempotency-Key"));
            }
            let bytes = json_bytes(body).await?;
            let raw: serde_json::Value = decode(&bytes)?;
            if let Some(target) = raw.get("target").and_then(|t| t.as_object()) {
                for (key, expected) in [
                    ("backend", "arch_image"),
                    ("arch", "x86_64"),
                    ("target_format", "iso"),
                ] {
                    if target
                        .get(key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|value| value != expected)
                    {
                        return Err(BuildError::new(
                            ErrorCode::UnsupportedTarget,
                            "unsupported image target",
                        )
                        .at(format!("/target/{key}"))
                        .into());
                    }
                }
            }
            let request: BuildRequest = decode(&bytes)?;
            response(202, store.submit(request, key)?)
        }
        (Method::GET, ["jobs", job], None) => response(200, store.get(job_id(job)?)?),
        (Method::POST, ["jobs", job, "cancel"], None) => response(200, store.cancel(job_id(job)?)?),
        (Method::GET, ["jobs", job, "attempts", generation, "logs"], None) => {
            let cursor = parts.uri.query().map_or(Ok(0), |query| {
                query
                    .strip_prefix("cursor=")
                    .and_then(|cursor| cursor.parse().ok())
                    .ok_or_else(|| Fault::invalid("invalid log cursor"))
            })?;
            response(200, store.logs(attempt(job, generation)?, cursor)?)
        }
        (Method::POST, ["worker", "claim"], Some(worker)) => {
            let capabilities = decode(&json_bytes(body).await?)?;
            match store.claim(worker, &capabilities)? {
                Some(claim) => response(200, claim),
                None => Ok(Response::builder().status(204).body(Body::empty()).unwrap()),
            }
        }
        (
            Method::POST,
            ["worker", "jobs", job, "attempts", generation, "heartbeat"],
            Some(worker),
        ) => response(200, store.heartbeat(worker, attempt(job, generation)?)?),
        (Method::POST, ["worker", "jobs", job, "attempts", generation, "logs"], Some(worker)) => {
            response(
                200,
                store.append(
                    worker,
                    attempt(job, generation)?,
                    decode(&json_bytes(body).await?)?,
                )?,
            )
        }
        (
            Method::POST,
            ["worker", "jobs", job, "attempts", generation, "complete"],
            Some(worker),
        ) => response(
            200,
            store.complete(
                worker,
                attempt(job, generation)?,
                decode(&json_bytes(body).await?)?,
            )?,
        ),
        (
            Method::PUT,
            [
                "worker",
                "jobs",
                job,
                "attempts",
                generation,
                "artifacts",
                name,
            ],
            Some(worker),
        ) => response(
            200,
            upload(
                store,
                worker,
                attempt(job, generation)?,
                name,
                &parts.headers,
                body,
            )
            .await?,
        ),
        (Method::GET, ["jobs", job, "artifacts", name], None) => {
            download(store, job_id(job)?, name, &parts.headers).await
        }
        _ => Err(Fault::not_found()),
    }
}

async fn upload(
    store: &Store,
    worker: &str,
    attempt: AttemptRef,
    name: &str,
    headers: &HeaderMap,
    mut body: Body,
) -> ApiResult<Artifact> {
    store.check_upload(worker, attempt)?;
    if !admission::artifact_name(name) {
        return Err(Fault::invalid("invalid ISO filename"));
    }
    let bytes = single(headers, "content-length")?
        .and_then(|length| length.parse::<std::num::NonZeroU64>().ok())
        .ok_or_else(|| Fault::invalid("positive Content-Length required"))?;
    if bytes.get() > store.max_artifact {
        return Err(Fault::capacity());
    }
    let _slot = store.upload_slot()?;
    store.has_space(bytes.get())?;
    let (partial, file) = store.begin_upload(worker, attempt)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut digest = Digest256::new();
    let mut received = 0u64;
    let mut last_check = Instant::now();
    let absolute = tokio::time::Instant::now() + TRANSFER_TIMEOUT;
    loop {
        let frame = tokio::time::timeout_at(
            absolute.min(tokio::time::Instant::now() + Duration::from_secs(10)),
            body.frame(),
        )
        .await
        .map_err(|_| Fault::invalid("artifact upload timed out"))?;
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|_| Fault::invalid("artifact upload interrupted"))?;
        let data = frame
            .into_data()
            .map_err(|_| Fault::invalid("unexpected artifact trailers"))?;
        received = received.saturating_add(data.len() as u64);
        if received > bytes.get() {
            return Err(Fault::invalid("artifact exceeds declared length"));
        }
        if last_check.elapsed() >= Duration::from_millis(500) {
            store.check_upload(worker, attempt)?;
            store.has_space(bytes.get() - received)?;
            last_check = Instant::now();
        }
        digest.update(&data);
        file.write_all(&data).await?;
    }
    if received != bytes.get() {
        return Err(Fault::invalid(
            "artifact length differs from Content-Length",
        ));
    }
    file.sync_all().await?;
    store.stage(
        worker,
        attempt,
        &partial,
        Artifact {
            name: name.into(),
            bytes,
            sha256: hex::encode(digest.finalize()).try_into().unwrap(),
        },
    )
}

fn byte_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let parse = |value: &str| {
        value
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| value.parse::<u64>().ok())
            .flatten()
    };
    if first.is_empty() {
        let tail = parse(last)?.min(size);
        return (tail > 0).then(|| (size - tail, size - 1));
    }
    let start = parse(first)?;
    let end = if last.is_empty() {
        size - 1
    } else {
        parse(last)?.min(size - 1)
    };
    (start <= end).then_some((start, end))
}

async fn download(
    store: &Store,
    id: JobId,
    name: &str,
    headers: &HeaderMap,
) -> ApiResult<Response<Body>> {
    let (artifact, path) = store.artifact(id, name)?;
    let size = artifact.bytes.get();
    let etag = format!("\"{}\"", artifact.sha256.as_str());
    let requested = single(headers, "range")?;
    let use_range =
        requested.is_some() && single(headers, "if-range")?.is_none_or(|tag| tag == etag);
    let (start, end) = if use_range {
        let Some(range) = byte_range(requested.unwrap(), size) else {
            let mut response = error_response(Fault::new(
                416,
                ErrorCode::RangeNotSatisfiable,
                "unsatisfiable byte range",
            ));
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{size}").parse().unwrap(),
            );
            return Ok(response);
        };
        range
    } else {
        (0, size - 1)
    };
    let file = storage::regular(&path)?;
    if file.metadata()?.len() != size {
        return Err(anyhow::anyhow!("published ISO size changed").into());
    }
    let mut file = tokio::fs::File::from_std(file);
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let len = end - start + 1;
    let mut response = Response::builder()
        .status(if use_range {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "private, no-cache")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag);
    if use_range {
        response = response.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    Ok(response
        .body(Body::from_stream(ReaderStream::with_capacity(
            file.take(len),
            storage::BUFFER,
        )))
        .unwrap())
}

#[tokio::main]
pub(super) async fn run(path: &Path) -> Result<()> {
    let config: config::Controller = config::load(path)?;
    ensure!(
        config.listen.ip().is_loopback() && config.listen.port() != 0,
        "the image controller must listen on a dedicated loopback port behind TLS termination"
    );
    ensure!(
        !config.workers.is_empty() && config.workers.len() <= 32,
        "invalid worker credential count"
    );
    let client = config::token(&config.client_token_file)?;
    let mut workers = Vec::<(String, String)>::new();
    for worker in config.workers {
        let token = config::token(&worker.token_file)?;
        ensure!(
            crate::valid(&worker.id)
                && worker.id.len() <= 80
                && token != client
                && !workers
                    .iter()
                    .any(|(id, existing)| id == &worker.id || existing == &token),
            "conflicting image credentials"
        );
        workers.push((worker.id, token));
    }
    let storage = storage::open_root(&config.storage)?;
    let store = Store::open(
        storage,
        config.lease_seconds,
        config.min_free_bytes,
        config.max_artifact_bytes,
    )?;
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let app = Arc::new(App {
        store,
        client,
        workers,
    });
    let reaper = Arc::clone(&app);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            if let Err(error) = reaper.store.reap() {
                eprintln!("image lease reaper: {}", error.body);
            }
        }
    });
    axum::serve(listener, Router::new().fallback(call).with_state(app)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn state(root: &Path) -> App {
        App {
            store: Store::open(root.to_owned(), 60, 0, 10 * config::GIB).unwrap(),
            client: "client-test".into(),
            workers: vec![
                ("worker".into(), "worker-test".into()),
                ("other".into(), "worker-other".into()),
            ],
        }
    }

    async fn request(
        app: &App,
        method: &str,
        path: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Response<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"));
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (key, value) in headers {
            builder = builder.header(*key, *value);
        }
        dispatch(app, builder.body(body).unwrap())
            .await
            .unwrap_or_else(error_response)
    }

    #[tokio::test]
    async fn admission_and_publish() {
        let dir = tempfile::tempdir().unwrap();
        let app = state(dir.path());
        let recipe = admission::recipe();
        let valid = serde_json::json!({
            "version":1,"recipe":recipe,
            "target":{"backend":"arch_image","arch":"x86_64","target_format":"iso","packages":["tree"]},
        });
        let changes = [
            (
                "/target/target_format",
                serde_json::json!("vhdx"),
                ErrorCode::UnsupportedTarget,
            ),
            (
                "/target/packages",
                serde_json::json!(["../tree"]),
                ErrorCode::InvalidRequest,
            ),
            (
                "/target/packages",
                serde_json::json!(["tree", "tree"]),
                ErrorCode::InvalidRequest,
            ),
            (
                "/target/packages",
                serde_json::json!(["base-devel"]),
                ErrorCode::UnknownPackage,
            ),
            (
                "/target/packages",
                serde_json::json!(["gnome"]),
                ErrorCode::PackageGroup,
            ),
            (
                "/target/packages",
                serde_json::json!(["https://example.test/p"]),
                ErrorCode::InvalidRequest,
            ),
        ];
        for (pointer, value, expected) in changes {
            let mut bad = valid.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            let res = request(
                &app,
                "POST",
                "jobs",
                Some("client-test"),
                &[],
                Body::from(bad.to_string()),
            )
            .await;
            assert_eq!(res.status(), 400);
            let error: BuildError =
                serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(error.code, expected);
            assert!(error.field.is_some());
        }
        for mut bad in [valid.clone(), valid.clone()] {
            bad["target"]["script"] = serde_json::json!("no");
            let res = request(
                &app,
                "POST",
                "jobs",
                Some("client-test"),
                &[],
                Body::from(bad.to_string()),
            )
            .await;
            assert_eq!(res.status(), 400);
        }
        let capability = WorkerCapabilities {
            capabilities: vec![admission::capability()],
        };
        assert!(app.store.claim("worker", &capability).unwrap().is_none());
        let res = request(
            &app,
            "POST",
            "jobs",
            Some("client-test"),
            &[],
            Body::from(valid.to_string()),
        )
        .await;
        assert_eq!(res.status(), 202);
        let job: Job =
            serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
        let claim = app.store.claim("worker", &capability).unwrap().unwrap();
        let put = format!("worker/jobs/{}/attempts/1/artifacts/test.iso", job.id);
        let get = format!("jobs/{}/artifacts/test.iso", job.id);
        let bin = b"0123456789";
        for _ in 0..2 {
            let res = request(
                &app,
                "PUT",
                &put,
                Some("worker-test"),
                &[("content-length", "10")],
                Body::from(bin.as_slice()),
            )
            .await;
            assert_eq!(res.status(), 200);
        }
        let res = request(
            &app,
            "PUT",
            &put,
            Some("worker-test"),
            &[("content-length", "10")],
            Body::from("different!"),
        )
        .await;
        assert_eq!(res.status(), 409);
        let res = request(&app, "GET", &get, Some("client-test"), &[], Body::empty()).await;
        assert_eq!(res.status(), 404);
        let manifest = ArtifactManifest {
            attempt: claim.lease.attempt,
            recipe,
            capability: admission::capability(),
            artifacts: vec![Artifact {
                name: "test.iso".into(),
                bytes: 10.try_into().unwrap(),
                sha256: hex::encode(Digest256::digest(bin)).try_into().unwrap(),
            }],
        };
        let mut altered = manifest.clone();
        altered.artifacts[0].bytes = 9.try_into().unwrap();
        assert_eq!(
            app.store
                .complete(
                    "worker",
                    claim.lease.attempt,
                    Completion::Succeeded { manifest: altered }
                )
                .unwrap_err()
                .status,
            409
        );
        let completion = Completion::Succeeded { manifest };
        let published = app
            .store
            .complete("worker", claim.lease.attempt, completion.clone())
            .unwrap();
        assert_eq!(
            app.store
                .complete("worker", claim.lease.attempt, completion)
                .unwrap(),
            published
        );
        assert_eq!(app.store.cancel(job.id).unwrap_err().status, 409);
        for (auth, code) in [(None, 401), (Some("bad"), 403), (Some("worker-test"), 403)] {
            assert_eq!(
                request(&app, "GET", &get, auth, &[], Body::empty())
                    .await
                    .status(),
                code
            );
        }
        let res = request(&app, "GET", &get, Some("client-test"), &[], Body::empty()).await;
        let etag = res.headers()["etag"].to_str().unwrap().to_owned();
        for (range, validator, status, expected) in [
            ("bytes=3-", Some(etag.as_str()), 206, "3456789"),
            ("bytes=-4", None, 206, "6789"),
            ("bytes=3-", Some("W/\"different\""), 200, "0123456789"),
            ("bytes=3-4", Some("\"different\""), 200, "0123456789"),
        ] {
            let mut headers = vec![("range", range)];
            if let Some(validator) = validator {
                headers.push(("if-range", validator));
            }
            let res = request(
                &app,
                "GET",
                &get,
                Some("client-test"),
                &headers,
                Body::empty(),
            )
            .await;
            assert_eq!(res.status(), status);
            assert_eq!(
                res.headers()["content-length"]
                    .to_str()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap(),
                expected.len()
            );
            assert_eq!(to_bytes(res.into_body(), 20).await.unwrap(), expected);
        }
        let res = request(
            &app,
            "GET",
            &get,
            Some("client-test"),
            &[("range", "bytes=99-")],
            Body::empty(),
        )
        .await;
        assert_eq!(res.status(), 416);
        assert_eq!(res.headers()["content-range"], "bytes */10");
    }

    #[test]
    fn restart_and_cancel_fence_every_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let app = state(dir.path());
        let request = BuildRequest {
            version: PROTOCOL_VERSION,
            recipe: admission::recipe(),
            target: BuildTarget::ArchImage {
                arch: Architecture::X86_64,
                target_format: ImageFormat::Iso,
                packages: vec!["tree".into()],
            },
        };
        let job = app.store.submit(request.clone(), Some("key")).unwrap();
        assert_eq!(app.store.submit(request, Some("key")).unwrap(), job);
        let capable = WorkerCapabilities {
            capabilities: vec![admission::capability()],
        };
        let old = app
            .store
            .claim("worker", &capable)
            .unwrap()
            .unwrap()
            .lease
            .attempt;
        assert!(app.store.claim("other", &capable).unwrap().is_none());
        assert_eq!(
            app.store.heartbeat("other", old).unwrap_err().body.code,
            ErrorCode::LeaseLost
        );
        let chunk = LogAppend {
            cursor: 0,
            text: "构建\n".into(),
        };
        assert_eq!(
            app.store
                .append("worker", old, chunk.clone())
                .unwrap()
                .next_cursor,
            7
        );
        assert_eq!(
            app.store
                .append("worker", old, chunk.clone())
                .unwrap()
                .next_cursor,
            7
        );
        assert_eq!(app.store.logs(old, 3).unwrap().text, "建\n");
        assert_eq!(app.store.logs(old, 1).unwrap_err().status, 400);
        let (previous, mut stream) = app.store.begin_upload("worker", old).unwrap();
        stream.write_all(b"partial").unwrap();
        drop(stream);
        std::mem::forget(previous); // Simulate a controller exiting mid-upload.
        drop(app);
        let app = state(dir.path());
        let new = app
            .store
            .claim("other", &capable)
            .unwrap()
            .unwrap()
            .lease
            .attempt;
        assert_eq!(new.generation.get(), 2);
        assert!(app.store.logs(old, 0).unwrap().sealed);
        assert_eq!(app.store.logs(new, 0).unwrap().next_cursor, 0);
        for error in [
            app.store.append("worker", old, chunk).unwrap_err(),
            app.store.check_upload("worker", old).unwrap_err(),
            app.store
                .complete("worker", old, Completion::Cancelled {})
                .unwrap_err(),
        ] {
            assert_eq!(error.body.code, ErrorCode::LeaseLost);
        }
        assert!(
            !dir.path()
                .join(format!("attempt-{}-1.partial", old.job_id))
                .exists()
        );
        assert!(matches!(
            app.store.cancel(new.job_id).unwrap().state,
            JobState::Cancelling { .. }
        ));
        assert!(
            app.store
                .heartbeat("other", new)
                .unwrap()
                .cancellation_requested
        );
        assert!(app.store.check_upload("other", new).is_err());
        let complete = app
            .store
            .complete("other", new, Completion::Cancelled {})
            .unwrap();
        assert!(matches!(complete.state, JobState::Cancelled { .. }));
        assert_eq!(
            app.store
                .complete("other", new, Completion::Cancelled {})
                .unwrap(),
            complete
        );
    }
}
