use super::*;
use std::time::Instant;

pub(super) fn validate_dependency_name(name: &str, kind: &str) -> Result<()> {
    if kind == "arch-pkg" {
        ensure!(package_name(name), "invalid package archive {name}");
    } else {
        ensure!(
            name.len() <= 255 && valid(name),
            "invalid dependency filename {name}"
        );
    }
    Ok(())
}

#[derive(Clone)]
pub struct Client {
    url: String,
    key: String,
}

impl Client {
    pub fn from_url_and_key(url: &str, key: String) -> Result<Self> {
        let value = url.trim_end_matches('/');
        ensure!(
            http_url(value) && !value.contains(['?', '#']),
            "invalid builder URL"
        );
        Ok(Self {
            url: value.to_owned(),
            key,
        })
    }

    pub fn from_config(config: &V) -> Result<Self> {
        let value = config["url"].as_str().context("missing builder URL")?;
        Self::from_url_and_key(value, configured_key(config)?)
    }

    fn request(
        &self,
        method: &str,
        route: &str,
        body: Option<(&Path, &str)>,
        output: &Path,
        extra_headers: &[(&str, &str)],
        deadline: Option<Instant>,
    ) -> Result<u16> {
        let output = output.canonicalize()?;
        let mut curl = Command::new("curl");
        curl.args([
            "--disable",
            "--globoff",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "10",
            "--proto",
            "=http,https",
            "--config",
            "-",
            "--request",
            method,
            "--output",
        ])
        .arg(output)
        .args([
            "--write-out",
            "%{http_code}",
            "--url",
            &format!("{}{route}", self.url),
        ]);
        for (name, val) in extra_headers {
            curl.args(["--header", &format!("{name}: {val}")]);
        }
        if let Some((input, content)) = body {
            let absolute = input.canonicalize()?;
            let name = absolute.to_str().context("upload path must be UTF-8")?;
            curl.args(["--header", content, "--data-binary", &format!("@{name}")]);
        }
        let timeout_secs = if route.starts_with("/api/v1/blobs") || route.contains("/artifacts/") {
            1800
        } else {
            25
        };
        let timeout = if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "builder HTTP request deadline elapsed"
            );
            // Curl accepts milliseconds, and a zero timeout disables its limit.
            let millis = (remaining.as_millis() + 1).min(timeout_secs * 1000);
            format!("{}.{:03}", millis / 1000, millis % 1000)
        } else {
            timeout_secs.to_string()
        };
        let mut child = curl
            .args(["--max-time", &timeout])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let write = writeln!(
            child.stdin.take().context("missing curl input")?,
            "header = \"Authorization: Bearer {}\"",
            self.key
        );
        let result = child.wait_with_output()?;
        ensure!(
            deadline.is_none_or(|deadline| Instant::now() < deadline),
            "builder HTTP request deadline elapsed"
        );
        write?;
        ensure!(
            result.status.success(),
            "builder HTTP connection failed ({})",
            result.status
        );
        Ok(String::from_utf8(result.stdout)?.parse()?)
    }

    fn data_raw(
        &self,
        method: &str,
        route: &str,
        body: Option<(&Path, &str)>,
        extra_headers: &[(&str, &str)],
        deadline: Option<Instant>,
    ) -> Result<(u16, V)> {
        let (tmp, _) = Temporary::new(&std::env::temp_dir())?;
        let status = self.request(method, route, body, &tmp.0, extra_headers, deadline)?;
        let mut bytes = Vec::new();
        fs::File::open(&tmp.0)?
            .take(8 * MIB + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= 8 * MIB, "builder response too large");
        let response = serde_json::from_slice::<V>(&bytes)
            .with_context(|| format!("invalid builder response (HTTP {status})"))?;
        Ok((status, response))
    }

    fn data(
        &self,
        method: &str,
        route: &str,
        body: Option<(&Path, &str)>,
        extra_headers: &[(&str, &str)],
        deadline: Option<Instant>,
    ) -> Result<V> {
        let (status, response) = self.data_raw(method, route, body, extra_headers, deadline)?;
        ensure!(
            (200..300).contains(&status),
            "builder HTTP {status}: {}",
            response["error"]["message"]
                .as_str()
                .unwrap_or("request failed")
        );
        Ok(response)
    }

    pub fn get(&self, route: &str) -> Result<V> {
        self.data("GET", route, None, &[], None)
    }

    pub fn post(&self, route: &str, body: &V) -> Result<V> {
        self.post_with_headers(route, body, &[])
    }

    fn post_with_headers(&self, route: &str, body: &V, headers: &[(&str, &str)]) -> Result<V> {
        let (tmp, mut file) = Temporary::new(&std::env::temp_dir())?;
        serde_json::to_writer(&mut file, body)?;
        self.data(
            "POST",
            route,
            Some((&tmp.0, "Content-Type: application/json")),
            headers,
            None,
        )
    }

    pub fn post_status(&self, route: &str, body: &V) -> Result<(u16, V)> {
        let (tmp, mut file) = Temporary::new(&std::env::temp_dir())?;
        serde_json::to_writer(&mut file, body)?;
        self.data_raw(
            "POST",
            route,
            Some((&tmp.0, "Content-Type: application/json")),
            &[],
            None,
        )
    }

    #[allow(dead_code)]
    pub fn upload_bytes(&self, bytes: &[u8]) -> Result<String> {
        let (tmp, mut file) = Temporary::new(&std::env::temp_dir())?;
        file.write_all(bytes)?;
        file.flush()?;
        self.upload(&tmp.0)
    }

    pub fn upload(&self, file: &Path) -> Result<String> {
        ensure!(file.metadata()?.is_file(), "upload requires a regular file");
        let res = self.data(
            "POST",
            "/api/v1/blobs",
            Some((file, "Content-Type: application/octet-stream")),
            &[],
            None,
        )?;
        let hash = res["sha256"]
            .as_str()
            .filter(|hash| digest(hash))
            .context("invalid upload receipt")?;
        Ok(hash.to_owned())
    }

    pub fn download_blob(&self, sha: &str, target: &Path) -> Result<()> {
        ensure!(digest(sha), "invalid blob digest");
        let dir = target.parent().context("missing target parent")?;
        fs::create_dir_all(dir)?;
        let (tmp, _) = Temporary::new(dir)?;
        let route = format!("/api/v1/blobs/{sha}");
        let status = self.request("GET", &route, None, &tmp.0, &[], None)?;
        ensure!(status == 200, "blob download failed (HTTP {status})");
        ensure!(build::checksum(&tmp.0)? == sha, "blob checksum mismatch");
        if target.exists() {
            let _ = fs::remove_file(target);
        }
        fs::hard_link(&tmp.0, target)?;
        Ok(())
    }

    pub fn append_log(&self, job_id: i64, worker_id: &str, bytes: &[u8]) -> Result<V> {
        let (tmp, mut file) = Temporary::new(&std::env::temp_dir())?;
        file.write_all(bytes)?;
        file.flush()?;
        self.data(
            "POST",
            &format!("/api/v1/jobs/{job_id}/log/append"),
            Some((&tmp.0, "Content-Type: application/octet-stream")),
            &[("X-Worker-Id", worker_id)],
            None,
        )
    }

    pub fn upload_artifact(
        &self,
        job_id: i64,
        worker_id: &str,
        name: &str,
        file: &Path,
    ) -> Result<V> {
        ensure!(
            file.metadata()?.is_file(),
            "artifact must be a regular file"
        );
        self.data(
            "POST",
            &format!("/api/v1/jobs/{job_id}/artifacts/upload/{name}"),
            Some((file, "Content-Type: application/octet-stream")),
            &[("X-Worker-Id", worker_id)],
            None,
        )
    }

    pub fn file_dependency(&self, file: &Path) -> Result<V> {
        let name = filename(file)?;
        validate_dependency_name(name, "arch-pkg")?;
        Ok(json!({"name":name,"sha256":self.upload(file)?}))
    }

    pub fn upload_recipe_file(&self, root: &Path, name: &str) -> Result<V> {
        self.upload_input_file(root, name, "arch-pkg")
    }

    pub fn upload_input_file(&self, root: &Path, name: &str, kind: &str) -> Result<V> {
        use std::os::unix::fs::PermissionsExt;
        let (path, meta) = input_file_for_kind(root, name, kind)?;
        Ok(json!({
            "path":name,
            "sha256":self.upload(&path)?,
            "executable":meta.permissions().mode() & 0o111 != 0,
        }))
    }

    pub fn require_feature(&self, feature: &str) -> Result<()> {
        let health = self.get("/api/v1/health")?;
        ensure!(
            health["features"]
                .as_array()
                .is_some_and(|features| features.iter().any(|f| f == feature)),
            "Builder server does not support {feature}; upgrade kilnd"
        );
        Ok(())
    }

    pub fn submit(&self, pkgbuild: &Path, spec: V) -> Result<i64> {
        let accepted = self.submit_response(pkgbuild, spec)?;
        accepted["id"]
            .as_i64()
            .filter(|i| *i > 0)
            .context("builder did not return a job ID")
    }

    pub fn submit_response(&self, pkgbuild: &Path, mut spec: V) -> Result<V> {
        ensure!(
            (1..=MIB).contains(&pkgbuild.metadata()?.len()),
            "invalid PKGBUILD size"
        );
        spec["pkgbuild"] = json!(self.upload(pkgbuild)?);
        self.submit_spec_response(&spec, None)
    }

    pub fn submit_spec_response(&self, spec: &V, key: Option<&str>) -> Result<V> {
        let header = key.map(|key| ("Idempotency-Key", key));
        let accepted = self.post_with_headers("/api/v1/jobs", spec, header.as_slice())?;
        accepted["id"]
            .as_i64()
            .filter(|i| *i > 0)
            .context("builder did not return a job ID")?;
        Ok(accepted)
    }

    pub fn status(&self, id: i64) -> Result<V> {
        self.status_with_deadline(id, None)
    }

    pub fn status_with_deadline(&self, id: i64, deadline: Option<Instant>) -> Result<V> {
        self.data("GET", &format!("/api/v1/jobs/{id}"), None, &[], deadline)
    }

    pub fn diagnose(&self, id: i64) -> Result<V> {
        self.get(&format!("/api/v1/jobs/{id}/diagnosis"))
    }

    pub fn gc(&self, dry_run: bool) -> Result<V> {
        self.post("/api/v1/gc", &json!({"dry_run": dry_run}))
    }

    pub fn cancel(&self, id: i64) -> Result<V> {
        self.post(&format!("/api/v1/jobs/{id}/cancel"), &json!({}))
    }

    pub fn logs(&self, id: i64, offset: u64, output: &mut impl Write) -> Result<(u64, String)> {
        let page = self.get(&format!("/api/v1/jobs/{id}/log?offset={offset}"))?;
        let next = page["next_offset"]
            .as_u64()
            .filter(|n| *n >= offset)
            .context("invalid log offset")?;
        output.write_all(
            page["text"]
                .as_str()
                .context("invalid log output")?
                .as_bytes(),
        )?;
        output.flush()?;
        Ok((
            next,
            page["status"]
                .as_str()
                .context("invalid build status")?
                .to_owned(),
        ))
    }

    pub fn logs_tail_page(&self, id: i64, tail: u64) -> Result<V> {
        self.get(&format!("/api/v1/jobs/{id}/log?tail={tail}"))
    }

    pub fn logs_tail(&self, id: i64, tail: u64, output: &mut impl Write) -> Result<(u64, String)> {
        let page = self.logs_tail_page(id, tail)?;
        let start = page["offset"].as_u64().context("invalid log offset")?;
        let next = page["next_offset"]
            .as_u64()
            .filter(|n| *n >= start)
            .context("invalid log next_offset")?;
        output.write_all(
            page["text"]
                .as_str()
                .context("invalid log output")?
                .as_bytes(),
        )?;
        output.flush()?;
        Ok((
            next,
            page["status"]
                .as_str()
                .context("invalid build status")?
                .to_owned(),
        ))
    }

    pub fn download(&self, id: i64, artifact: &V, directory: &Path) -> Result<PathBuf> {
        let kind = artifact["kind"].as_str().unwrap_or("arch-pkg");
        let name = artifact["name"]
            .as_str()
            .filter(|name| allowed_artifact_name(name, kind))
            .context("invalid artifact name")?;
        let hash = artifact["sha256"]
            .as_str()
            .filter(|value| digest(value))
            .context("missing artifact SHA-256")?;
        let length = artifact["size"].as_u64().context("missing artifact size")?;
        let target = directory.join(name);
        if target.exists() {
            ensure!(
                target.symlink_metadata()?.is_file()
                    && target.metadata()?.len() == length
                    && build::checksum(&target)? == hash,
                "destination already exists with different contents"
            );
            return Ok(target);
        }
        let (tmp, _) = Temporary::new(directory)?;
        let route = format!("/api/v1/jobs/{id}/artifacts/{name}");
        let status = self.request("GET", &route, None, &tmp.0, &[], None)?;
        ensure!(status == 200, "artifact download failed (HTTP {status})");
        ensure!(
            tmp.0.metadata()?.len() == length && build::checksum(&tmp.0)? == hash,
            "artifact checksum mismatch"
        );
        fs::hard_link(&tmp.0, &target)?;
        Ok(target)
    }
}
