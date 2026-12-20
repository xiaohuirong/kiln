use super::*;

pub struct Client {
    url: String,
    key: String,
}

impl Client {
    pub fn from_config(config: &V) -> Result<Self> {
        let value = config["url"]
            .as_str()
            .context("missing builder URL")?
            .trim_end_matches('/');
        ensure!(
            http_url(value) && !value.contains(['?', '#']),
            "invalid builder URL"
        );
        Ok(Self {
            url: value.to_owned(),
            key: configured_key(config)?,
        })
    }

    fn request(
        &self,
        method: &str,
        route: &str,
        body: Option<&Path>,
        output: &Path,
        content: &str,
    ) -> Result<u16> {
        let output = output.canonicalize()?;
        let timeout = if route == "/api/v1/blobs" || route.contains("/artifacts/") {
            "1800"
        } else {
            "25"
        };
        let mut curl = Command::new("curl");
        curl.args([
            "--disable",
            "--globoff",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "10",
            "--max-time",
            timeout,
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
        if let Some(input) = body {
            let absolute = input.canonicalize()?;
            let name = absolute.to_str().context("upload path must be UTF-8")?;
            curl.args(["--header", content, "--data-binary", &format!("@{name}")]);
        }
        let mut child = curl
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
        write?;
        ensure!(
            result.status.success(),
            "builder HTTP connection failed ({})",
            result.status
        );
        Ok(String::from_utf8(result.stdout)?.parse()?)
    }

    fn data(&self, method: &str, route: &str, body: Option<&Path>, content: &str) -> Result<V> {
        let (tmp, _) = Temporary::new(&std::env::temp_dir())?;
        let status = self.request(method, route, body, &tmp.0, content)?;
        let mut bytes = Vec::new();
        fs::File::open(&tmp.0)?
            .take(8 * MIB + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= 8 * MIB, "builder response too large");
        let response = serde_json::from_slice::<V>(&bytes)
            .with_context(|| format!("invalid builder response (HTTP {status})"))?;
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
        self.data("GET", route, None, "")
    }

    pub fn post(&self, route: &str, body: &V) -> Result<V> {
        let (tmp, mut file) = Temporary::new(&std::env::temp_dir())?;
        serde_json::to_writer(&mut file, body)?;
        self.data(
            "POST",
            route,
            Some(&tmp.0),
            "Content-Type: application/json",
        )
    }

    fn upload(&self, file: &Path) -> Result<String> {
        ensure!(file.metadata()?.is_file(), "upload requires a regular file");
        let res = self.data(
            "POST",
            "/api/v1/blobs",
            Some(file),
            "Content-Type: application/octet-stream",
        )?;
        let hash = res["sha256"]
            .as_str()
            .filter(|hash| digest(hash))
            .context("invalid upload receipt")?;
        Ok(hash.to_owned())
    }

    pub fn file_dependency(&self, file: &Path) -> Result<V> {
        let name = filename(file)?;
        ensure!(package_name(name), "invalid package archive {name}");
        Ok(json!({"name":name,"sha256":self.upload(file)?}))
    }

    pub fn upload_recipe_file(&self, root: &Path, name: &str) -> Result<V> {
        use std::os::unix::fs::PermissionsExt;
        let (path, meta) = recipe_file(root, name)?;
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

    pub fn submit(&self, pkgbuild: &Path, mut spec: V) -> Result<i64> {
        ensure!(
            (1..=MIB).contains(&pkgbuild.metadata()?.len()),
            "invalid PKGBUILD size"
        );
        spec["pkgbuild"] = json!(self.upload(pkgbuild)?);
        let accepted = self.post("/api/v1/jobs", &spec)?;
        accepted["id"]
            .as_i64()
            .filter(|i| *i > 0)
            .context("builder did not return a job ID")
    }

    pub fn status(&self, id: i64) -> Result<V> {
        self.get(&format!("/api/v1/jobs/{id}"))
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

    pub fn download(&self, id: i64, artifact: &V, directory: &Path) -> Result<PathBuf> {
        let name = artifact["name"]
            .as_str()
            .filter(|name| package_name(name))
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
        let status = self.request("GET", &route, None, &tmp.0, "")?;
        ensure!(status == 200, "artifact download failed (HTTP {status})");
        ensure!(
            tmp.0.metadata()?.len() == length && build::checksum(&tmp.0)? == hash,
            "artifact checksum mismatch"
        );
        fs::hard_link(&tmp.0, &target)?;
        Ok(target)
    }
}
