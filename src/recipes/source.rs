use crate::*;
use std::sync::{Mutex, RwLock};
#[derive(Default)]
pub struct Locks {
    pub batch: Mutex<()>,
    pub snapshot: RwLock<()>,
    git: Mutex<()>,
}

#[cfg(test)]
impl Locks {
    pub(crate) fn lock_git(&self) -> std::sync::MutexGuard<'_, ()> {
        self.git.lock().expect("git lock poisoned")
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn git_auth_env(cfg: &V) -> Result<Vec<(String, String)>> {
    let mut env = Vec::new();
    if let Some(key_path) = cfg["git_ssh_key"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(
            Path::new(key_path).is_absolute()
                && Path::new(key_path).is_file()
                && !key_path.contains(['\'', '"', '\n', '\r']),
            "invalid git_ssh_key path"
        );
        env.push((
            "GIT_SSH_COMMAND".into(),
            format!(
                "ssh -i '{key_path}' -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=accept-new"
            ),
        ));
    } else if let Some(tok_path) = cfg["git_token_file"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ensure!(
            Path::new(tok_path).is_absolute(),
            "git_token_file must be an absolute path"
        );
        let token = fs::read_to_string(tok_path)
            .with_context(|| format!("reading git_token_file {tok_path}"))?;
        let token = token.trim();
        ensure!(!token.is_empty(), "git_token_file is empty");
        let b64 = base64_encode(format!("x-access-token:{token}").as_bytes());
        env.push(("GIT_CONFIG_COUNT".into(), "1".into()));
        env.push(("GIT_CONFIG_KEY_0".into(), "http.extraheader".into()));
        env.push((
            "GIT_CONFIG_VALUE_0".into(),
            format!("Authorization: Basic {b64}"),
        ));
    }
    Ok(env)
}

fn git_raw_env(path: &Path, args: &[&str], extra_env: &[(String, String)]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("timeout");
    cmd.args(["180", "git", "--no-pager", "-c", "core.hooksPath=/dev/null"])
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let output = cmd.args(args).output()?;
    ensure!(
        output.status.success(),
        "git {} failed ({})",
        args[0],
        output.status
    );
    Ok(output.stdout)
}

fn git_raw(path: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_raw_env(path, args, &[])
}

fn git_env(path: &Path, args: &[&str], extra_env: &[(String, String)]) -> Result<String> {
    Ok(String::from_utf8(git_raw_env(path, args, extra_env)?)?
        .trim()
        .to_string())
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    git_env(path, args, &[])
}
impl App {
    pub fn sources(&self) -> PathBuf {
        fs::read_link(self.source_state.join("current-source"))
            .unwrap_or_else(|_| self.root.clone())
    }
    pub fn revision(&self) -> Option<String> {
        fs::read_link(self.source_state.join("current-source"))
            .ok()
            .and_then(|p| p.parent()?.file_name()?.to_str().map(String::from))
    }
    pub fn server_git_push_ready(&self) -> bool {
        let Some(url) = self.config["git_url"].as_str() else {
            return false;
        };
        if url.starts_with('/') || url.starts_with("ssh://") || url.starts_with("git@") {
            return true;
        }
        if let Some(p) = self.config["git_token_file"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && Path::new(p).is_file()
        {
            return true;
        }
        if let Some(p) = self.config["git_ssh_key"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && Path::new(p).is_file()
        {
            return true;
        }
        false
    }
    pub fn sync(&self) -> Result<V> {
        let _guard = self
            .source_locks
            .git
            .try_lock()
            .map_err(|_| anyhow::anyhow!("sync already running"))?;
        let url = self.config["git_url"]
            .as_str()
            .context("git_url not configured")?;
        ensure!(
            url.starts_with("https://")
                || url.starts_with("ssh://")
                || url.starts_with("git@")
                || url.starts_with('/'),
            "only HTTPS, SSH, and absolute local Git repositories supported"
        );
        let auth_env = git_auth_env(&self.config)?;
        let folder = self.config["git_path"]
            .as_str()
            .context("missing git_path")?;
        ensure!(valid(folder), "invalid git_path");
        let repo = self.state.join("sources.git");
        if !repo.is_dir() {
            git(&self.state, &["init", "--bare", "sources.git"])?;
        }
        git_env(
            &repo,
            &["fetch", "--depth=64", "--no-tags", url, "refs/heads/main"],
            &auth_env,
        )?;
        let rev = git(&repo, &["rev-parse", "FETCH_HEAD"])?;
        let old = self.revision();
        let mut changed = std::collections::BTreeSet::new();
        if let Some(prev) = &old {
            if *prev == rev {
                return Ok(json!({"revision":rev,"changed":[]}));
            }
            git(&repo, &["merge-base", "--is-ancestor", prev, &rev])
                .context("non-fast-forward or history gap; keeping previous source")?;
            let files = git(
                &repo,
                &[
                    "diff",
                    "--no-renames",
                    "--name-only",
                    prev,
                    &rev,
                    "--",
                    folder,
                ],
            )?;
            for file in files.lines() {
                if let Some(n) = file.split('/').nth(1)
                    && valid(n)
                {
                    changed.insert(n.to_string());
                }
            }
        }
        let dest = self.state.join("sources").join(&rev);
        if !dest.exists() {
            let temp = self.state.join(format!(
                "checkout-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            ));
            fs::create_dir_all(&temp)?;
            if git(
                &repo,
                &["rev-parse", "--verify", &format!("{rev}:{folder}")],
            )
            .is_ok()
            {
                let tar = temp.join("src.tar");
                git(
                    &repo,
                    &[
                        "archive",
                        "--format=tar",
                        "-o",
                        tar.to_str().context("invalid archive path")?,
                        &rev,
                        folder,
                    ],
                )?;
                let status = Command::new("bsdtar")
                    .current_dir(&temp)
                    .args(["--no-same-owner", "-xf", "src.tar"])
                    .status()?;
                ensure!(
                    status.success()
                        && temp.join(folder).is_dir()
                        && !temp.join(folder).is_symlink(),
                    "invalid archive"
                );
                fs::remove_file(tar)?;
            } else {
                fs::create_dir_all(temp.join(folder))?;
            }
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::rename(&temp, &dest)?;
        }
        let src = dest.join(folder);
        {
            let _lock = self
                .source_locks
                .snapshot
                .write()
                .map_err(|_| anyhow::anyhow!("source unavailable"))?;
            let link = self.state.join("next-source");
            if link.is_symlink() {
                fs::remove_file(&link)?;
            }
            std::os::unix::fs::symlink(&src, &link)?;
            fs::rename(link, self.state.join("current-source"))?;
        }
        Ok(json!({"revision":rev,"changed":changed,"errors":[]}))
    }

    pub fn push_recipe(
        &self,
        base: &str,
        name: &str,
        original: &Path,
        prepared: &Path,
    ) -> Result<String> {
        self.push_recipe_with_message(base, name, original, prepared, None)
    }

    pub fn push_recipe_with_message(
        &self,
        base: &str,
        name: &str,
        original: &Path,
        prepared: &Path,
        message: Option<&str>,
    ) -> Result<String> {
        let _guard = self
            .source_locks
            .git
            .lock()
            .map_err(|_| anyhow::anyhow!("source unavailable"))?;
        let url = self.config["git_url"].as_str().context("missing git_url")?;
        let folder = self.config["git_path"]
            .as_str()
            .context("missing git_path")?;
        ensure!(valid(folder) && valid(name), "invalid recipe path");
        let auth_env = git_auth_env(&self.config)?;
        let repo = self.state.join("sources.git");
        git_env(
            &repo,
            &["fetch", "--depth=64", "--no-tags", url, "refs/heads/main"],
            &auth_env,
        )?;
        let head = git(&repo, &["rev-parse", "FETCH_HEAD"])?;
        let relative = format!("{folder}/{name}");
        let before = git(&repo, &["rev-parse", &format!("{base}:{relative}")])?;
        let latest = git(&repo, &["rev-parse", &format!("{head}:{relative}")])?;
        ensure!(
            before == latest,
            "recipe changed upstream, retry from {head}"
        );
        let sandbox = prepared.parent().context("missing update directory")?;
        let index = sandbox.join(".push-index");
        let work = sandbox.join(".push-tree");
        let package = work.join(&relative);
        let mut hash = Sha256::new();
        copy_tree(prepared, Some(&package), &mut hash)?;
        let original_dir = sandbox.join(".push-original");
        copy_tree(original, Some(&original_dir), &mut Sha256::new())?;
        let previous = files_in(&original_dir)?;
        let next = files_in(&package)?;
        let command = |args: &[&str]| -> Result<String> {
            let mut cmd = Command::new("timeout");
            cmd.args(["180", "git", "-c", "core.hooksPath=/dev/null"])
                .arg("--git-dir")
                .arg(&repo)
                .arg("--work-tree")
                .arg(&work)
                .env("GIT_INDEX_FILE", &index)
                .env("GIT_TERMINAL_PROMPT", "0")
                .env(
                    "GIT_AUTHOR_NAME",
                    self.config["git_author"].as_str().unwrap_or("Kiln"),
                )
                .env(
                    "GIT_AUTHOR_EMAIL",
                    self.config["git_email"]
                        .as_str()
                        .unwrap_or("kiln@localhost"),
                )
                .env(
                    "GIT_COMMITTER_NAME",
                    self.config["git_author"].as_str().unwrap_or("Kiln"),
                )
                .env(
                    "GIT_COMMITTER_EMAIL",
                    self.config["git_email"]
                        .as_str()
                        .unwrap_or("kiln@localhost"),
                );
            for (k, v) in &auth_env {
                cmd.env(k, v);
            }
            let out = cmd.args(args).output()?;
            ensure!(
                out.status.success(),
                "git {} failed ({})",
                args[0],
                out.status
            );
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let commit_msg = message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{name}: update recipe"));
        let result = (|| -> Result<String> {
            command(&["read-tree", &head])?;
            for (path, value) in &next {
                if previous.get(path) != Some(value) {
                    command(&["add", "-f", "--", &format!("{relative}/{path}")])?;
                }
            }
            for path in previous.keys() {
                if !next.contains_key(path) {
                    command(&[
                        "update-index",
                        "--force-remove",
                        "--",
                        &format!("{relative}/{path}"),
                    ])?;
                }
            }
            if command(&["diff", "--cached", "--name-only"])?.is_empty() {
                return Ok(head);
            }
            let tree = command(&["write-tree"])?;
            let commit = command(&["commit-tree", &tree, "-p", &head, "-m", &commit_msg])?;
            command(&["push", url, &format!("{commit}:refs/heads/main")])?;
            Ok(commit)
        })();
        let _ = fs::remove_file(index);
        let _ = fs::remove_dir_all(work);
        let _ = fs::remove_dir_all(original_dir);
        result
    }

    pub fn cleanup_recipe_state(&self, name: &str) -> Result<()> {
        let db = self.db()?;
        let _ = db.execute("delete from drafts where pkg=?", [name]);
        let _ = db.execute("delete from pending_recipes where package=?", [name]);
        Ok(())
    }

    pub fn delete_recipe_local(&self, name: &str) -> Result<()> {
        ensure!(valid(name), "invalid package name");
        let _lock = self
            .source_locks
            .snapshot
            .write()
            .map_err(|_| anyhow::anyhow!("source unavailable"))?;
        let root = self.sources().canonicalize()?;
        let dir = root.join(name);
        let meta = dir
            .symlink_metadata()
            .with_context(|| format!("recipe '{name}' not found"))?;
        ensure!(
            !meta.is_symlink() && meta.is_dir(),
            "invalid recipe directory"
        );
        let canon = dir.canonicalize()?;
        ensure!(
            canon.parent() == Some(root.as_path()),
            "invalid recipe path"
        );
        fs::remove_dir_all(&canon)?;
        self.cleanup_recipe_state(name)?;
        let _ = self.service_event(
            logs::Component::Manager,
            json!({"event": "recipe_deleted", "package": name, "mode": "local"}),
        );
        Ok(())
    }

    pub fn delete_recipe_git(&self, name: &str, message: Option<&str>) -> Result<String> {
        ensure!(valid(name), "invalid package name");
        let _guard = self
            .source_locks
            .git
            .lock()
            .map_err(|_| anyhow::anyhow!("source unavailable"))?;
        let url = self.config["git_url"].as_str().context("missing git_url")?;
        let folder = self.config["git_path"]
            .as_str()
            .context("missing git_path")?;
        ensure!(valid(folder), "invalid git_path");
        let auth_env = git_auth_env(&self.config)?;
        let repo = self.state.join("sources.git");
        ensure!(repo.is_dir(), "synchronized git repository not found");
        git_env(
            &repo,
            &["fetch", "--depth=64", "--no-tags", url, "refs/heads/main"],
            &auth_env,
        )?;
        let head = git(&repo, &["rev-parse", "FETCH_HEAD"])?;
        let relative = format!("{folder}/{name}");
        git(&repo, &["rev-parse", &format!("{head}:{relative}")])
            .with_context(|| format!("recipe '{name}' not found in git repository"))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let index = self.state.join(format!(".delete-index-{stamp}"));
        let work = self.state.join(format!(".delete-work-{stamp}"));
        fs::create_dir_all(&work)?;
        let command = |args: &[&str]| -> Result<String> {
            let mut cmd = Command::new("timeout");
            cmd.args(["180", "git", "-c", "core.hooksPath=/dev/null"])
                .arg("--git-dir")
                .arg(&repo)
                .arg("--work-tree")
                .arg(&work)
                .env("GIT_INDEX_FILE", &index)
                .env("GIT_TERMINAL_PROMPT", "0")
                .env(
                    "GIT_AUTHOR_NAME",
                    self.config["git_author"].as_str().unwrap_or("Kiln"),
                )
                .env(
                    "GIT_AUTHOR_EMAIL",
                    self.config["git_email"]
                        .as_str()
                        .unwrap_or("kiln@localhost"),
                )
                .env(
                    "GIT_COMMITTER_NAME",
                    self.config["git_author"].as_str().unwrap_or("Kiln"),
                )
                .env(
                    "GIT_COMMITTER_EMAIL",
                    self.config["git_email"]
                        .as_str()
                        .unwrap_or("kiln@localhost"),
                );
            for (k, v) in &auth_env {
                cmd.env(k, v);
            }
            let out = cmd.args(args).output()?;
            ensure!(
                out.status.success(),
                "git {} failed ({}): {}",
                args[0],
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let commit_msg = message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Delete {name}"));
        let result = (|| -> Result<String> {
            command(&["read-tree", &head])?;
            let files = command(&["ls-files", "--", &relative])?;
            ensure!(!files.is_empty(), "recipe '{name}' has no tracked files");
            for file in files.lines() {
                if !file.is_empty() {
                    command(&["update-index", "--force-remove", "--", file])?;
                }
            }
            let tree = command(&["write-tree"])?;
            let commit = command(&["commit-tree", &tree, "-p", &head, "-m", &commit_msg])?;
            command(&["push", url, &format!("{commit}:refs/heads/main")])?;
            Ok(commit)
        })();
        let _ = fs::remove_file(&index);
        let _ = fs::remove_dir_all(&work);
        let commit = result?;
        self.cleanup_recipe_state(name)?;
        let _ = self.service_event(
            logs::Component::Manager,
            json!({"event": "recipe_deleted", "package": name, "mode": "git", "revision": commit}),
        );
        Ok(commit)
    }

    fn git_recipe_context(&self, pkg: &str) -> Result<Option<(PathBuf, String, String)>> {
        ensure!(valid(pkg), "invalid package name");
        let repo = self.source_state.join("sources.git");
        let Some(folder) = self.config["git_path"].as_str().filter(|f| valid(f)) else {
            return Ok(None);
        };
        if !repo.is_dir() {
            return Ok(None);
        }
        let head = match self.revision() {
            Some(rev) => rev,
            None => match git(&repo, &["rev-parse", "--verify", "FETCH_HEAD"]) {
                Ok(rev) => rev,
                Err(_) => return Ok(None),
            },
        };
        Ok(Some((repo, format!("{folder}/{pkg}"), head)))
    }

    pub fn recipe_history(&self, pkg: &str) -> Result<V> {
        let Some((repo, rel, head)) = self.git_recipe_context(pkg)? else {
            return Ok(json!({"git": false, "package": pkg, "commits": []}));
        };
        let raw = git_raw(
            &repo,
            &[
                "log",
                "-n",
                "50",
                "--format=%x1e%H%x1f%h%x1f%at%x1f%an%x1f%s",
                "--name-status",
                &head,
                "--",
                &rel,
            ],
        )?;
        let text = String::from_utf8_lossy(&raw);
        let prefix = format!("{rel}/");
        let mut commits = Vec::new();
        for chunk in text.split('\x1e') {
            let chunk = chunk.trim();
            if chunk.is_empty() {
                continue;
            }
            let mut lines = chunk.lines();
            let Some(header) = lines.next() else {
                continue;
            };
            let parts: Vec<&str> = header.split('\x1f').collect();
            if parts.len() < 5 {
                continue;
            }
            let mut files = Vec::new();
            for line in lines {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() >= 2 {
                    let status = cols[0];
                    let path = cols.last().copied().unwrap_or("");
                    let clean = path.strip_prefix(&prefix).unwrap_or(path);
                    files.push(json!({"status": status, "path": clean}));
                }
            }
            commits.push(json!({
                "sha": parts[0],
                "short": parts[1],
                "time": parts[2].parse::<i64>().unwrap_or(0),
                "author": parts[3],
                "subject": parts[4],
                "files": files,
            }));
        }
        Ok(json!({
            "git": true,
            "package": pkg,
            "current": head,
            "commits": commits,
        }))
    }

    pub fn recipe_at_revision(&self, pkg: &str, rev: &str, file: Option<&str>) -> Result<V> {
        let (repo, rel, _) = self
            .git_recipe_context(pkg)?
            .context("Git recipe history unavailable")?;
        ensure!(
            recipes::pkgbuild::full_commit(rev),
            "invalid commit revision"
        );
        git(
            &repo,
            &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
        )?;
        if let Some(file) = file {
            ensure!(
                !file.is_empty()
                    && file.len() <= 512
                    && file
                        .split('/')
                        .all(|part| valid(part) && !matches!(part, "pkg" | "src" | "__pycache__"))
                    && !file.contains(".pkg.tar.")
                    && !file.ends_with(".log"),
                "unsupported recipe file path"
            );
            let spec = format!("{rev}:{rel}/{file}");
            let size: u64 = git(&repo, &["cat-file", "-s", &spec])?.parse()?;
            ensure!(size <= 128 * 1024, "file larger than 128 KiB");
            let bytes = git_raw(&repo, &["cat-file", "blob", &spec])?;
            let text = String::from_utf8(bytes).context("binary file")?;
            ensure!(!text.contains('\0'), "binary file");
            return Ok(json!({
                "package": pkg,
                "revision": rev,
                "file": file,
                "text": text,
            }));
        }
        let tree = git(&repo, &["ls-tree", "-r", "--name-only", rev, "--", &rel])?;
        let prefix = format!("{rel}/");
        let mut files: Vec<String> = tree
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix))
            .filter(|f| {
                !f.is_empty()
                    && f.split('/')
                        .all(|part| valid(part) && !matches!(part, "pkg" | "src" | "__pycache__"))
                    && !f.contains(".pkg.tar.")
                    && !f.ends_with(".log")
            })
            .map(str::to_owned)
            .collect();
        files.sort_by_key(|s| s != "PKGBUILD");
        Ok(json!({
            "package": pkg,
            "revision": rev,
            "files": files,
        }))
    }

    pub fn recipe_diff(&self, pkg: &str, from: &str, to: &str) -> Result<V> {
        const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let (repo, rel, head) = self
            .git_recipe_context(pkg)?
            .context("Git recipe history unavailable")?;
        let from_ref = if from == "empty" {
            EMPTY_TREE.to_owned()
        } else {
            ensure!(
                recipes::pkgbuild::full_commit(from),
                "invalid base commit revision"
            );
            git(
                &repo,
                &["rev-parse", "--verify", &format!("{from}^{{commit}}")],
            )?
        };
        let to_ref = if to == "current" {
            head
        } else {
            ensure!(
                recipes::pkgbuild::full_commit(to),
                "invalid target commit revision"
            );
            git(
                &repo,
                &["rev-parse", "--verify", &format!("{to}^{{commit}}")],
            )?
        };
        let raw = git_raw(
            &repo,
            &[
                "diff",
                "--no-color",
                "-U3",
                "--find-renames",
                &from_ref,
                &to_ref,
                "--",
                &rel,
            ],
        )?;
        let truncated = raw.len() > 512 * 1024;
        let slice = if truncated {
            &raw[..512 * 1024]
        } else {
            &raw[..]
        };
        let diff = String::from_utf8_lossy(slice).into_owned();
        let mut additions = 0usize;
        let mut deletions = 0usize;
        for line in diff.lines() {
            if line.starts_with('+') && !line.starts_with("+++") {
                additions += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                deletions += 1;
            }
        }
        Ok(json!({
            "package": pkg,
            "from": from,
            "to": to,
            "from_sha": from_ref,
            "to_sha": to_ref,
            "additions": additions,
            "deletions": deletions,
            "truncated": truncated,
            "diff": diff,
        }))
    }
}

fn files_in(root: &Path) -> Result<std::collections::BTreeMap<String, (u32, String)>> {
    use std::os::unix::fs::PermissionsExt;
    let mut files = std::collections::BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for path in entries(&dir)? {
            if path.is_dir() {
                dirs.push(path);
            } else {
                let name = path
                    .strip_prefix(root)?
                    .to_str()
                    .context("invalid source filename")?;
                files.insert(
                    name.to_owned(),
                    (
                        path.metadata()?.permissions().mode(),
                        build::checksum(&path)?,
                    ),
                );
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_updates_only_recipe_files_and_detects_conflicts() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "kiln-push-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        struct TestDir(PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fs::create_dir(&dir)?;
        let _cleanup = TestDir(dir.clone());
        let bare = dir.join("upstream.git");
        let checkout = dir.join("checkout");
        fs::create_dir(&checkout)?;
        git(&dir, &["init", "-q", "--bare", "upstream.git"])?;
        git(&checkout, &["init", "-q", "-b", "main"])?;
        git(&checkout, &["config", "user.name", "Kiln Test"])?;
        git(&checkout, &["config", "user.email", "kiln@example.invalid"])?;
        let recipe = checkout.join("packages/example");
        fs::create_dir_all(recipe.join("src"))?;
        fs::write(recipe.join("PKGBUILD"), "pkgver=1\n")?;
        fs::write(recipe.join("obsolete.patch"), "obsolete")?;
        fs::write(
            recipe.join("src/retained"),
            "tracked but excluded from builds",
        )?;
        git(&checkout, &["add", "."])?;
        git(&checkout, &["commit", "-qm", "baseline"])?;
        git(&checkout, &["push", bare.to_str().unwrap(), "main"])?;
        let state = dir.join("state");
        fs::create_dir(&state)?;
        let app = App {
            root: checkout.join("packages"),
            source_state: state.clone(),
            state,
            config_path: PathBuf::new(),
            config: json!({"git_url":bare,"git_path":"packages"}),
            token: String::new(),
            agent: String::new(),
            reader: String::new(),
            arch: "x86_64".into(),
            name: "push-test".into(),
            publish_lock: Default::default(),
            source_locks: Default::default(),
        };
        app.sync()?;
        let base = app.revision().unwrap();
        let original = app.sources().join("example");
        let prepared = dir.join("prepared/example");
        fs::create_dir_all(&prepared)?;
        fs::write(prepared.join("PKGBUILD"), "pkgver=2\n")?;
        fs::write(prepared.join("new.patch"), "new")?;
        let revision = app.push_recipe(&base, "example", &original, &prepared)?;
        assert_eq!(git(&bare, &["rev-parse", "main"])?, revision);
        assert_eq!(
            git(&bare, &["show", "main:packages/example/PKGBUILD"])?,
            "pkgver=2"
        );
        assert_eq!(
            git(&bare, &["show", "main:packages/example/new.patch"])?,
            "new"
        );
        assert_eq!(
            git(&bare, &["show", "main:packages/example/src/retained"])?,
            "tracked but excluded from builds"
        );
        assert!(git(&bare, &["show", "main:packages/example/obsolete.patch"]).is_err());
        assert!(
            app.push_recipe(&base, "example", &original, &prepared)
                .is_err()
        );
        app.sync()?;
        let hist = app.recipe_history("example")?;
        assert_eq!(hist["git"], true);
        let commits = hist["commits"].as_array().unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0]["sha"], revision);
        assert_eq!(commits[1]["sha"], base);
        let snap = app.recipe_at_revision("example", &base, Some("PKGBUILD"))?;
        assert_eq!(snap["text"], "pkgver=1\n");
        let files = app.recipe_at_revision("example", &revision, None)?;
        assert!(
            files["files"]
                .as_array()
                .unwrap()
                .contains(&json!("new.patch"))
        );
        let diff = app.recipe_diff("example", &base, &revision)?;
        assert!(diff["additions"].as_u64().unwrap() >= 2);
        assert!(diff["diff"].as_str().unwrap().contains("+pkgver=2"));
        let init_diff = app.recipe_diff("example", "empty", &base)?;
        assert!(init_diff["diff"].as_str().unwrap().contains("+pkgver=1"));
        let del_commit = app.delete_recipe_git("example", Some("Remove example"))?;
        assert_eq!(git(&bare, &["rev-parse", "main"])?, del_commit);
        assert!(git(&bare, &["rev-parse", "main:packages/example"]).is_err());
        app.sync()?;
        assert!(!app.sources().join("example").exists());
        Ok(())
    }
}
