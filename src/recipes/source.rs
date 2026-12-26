use crate::*;
use std::sync::{Mutex, RwLock};
#[derive(Default)]
pub struct Locks {
    pub batch: Mutex<()>,
    pub snapshot: RwLock<()>,
    git: Mutex<()>,
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("timeout")
        .args(["180", "git", "-c", "core.hooksPath=/dev/null"])
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {} failed ({})",
        args[0],
        output.status
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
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
            url.starts_with("https://") || url.starts_with('/'),
            "only HTTPS and absolute local Git repositories supported"
        );
        let folder = self.config["git_path"]
            .as_str()
            .context("missing git_path")?;
        ensure!(valid(folder), "invalid git_path");
        let repo = self.state.join("sources.git");
        if !repo.is_dir() {
            git(&self.state, &["init", "--bare", "sources.git"])?;
        }
        git(
            &repo,
            &["fetch", "--depth=64", "--no-tags", url, "refs/heads/main"],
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
                status.success() && temp.join(folder).is_dir() && !temp.join(folder).is_symlink(),
                "invalid archive"
            );
            fs::remove_file(tar)?;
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
        let repo = self.state.join("sources.git");
        git(
            &repo,
            &["fetch", "--depth=64", "--no-tags", url, "refs/heads/main"],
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
            let out = Command::new("timeout")
                .args(["180", "git", "-c", "core.hooksPath=/dev/null"])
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
                )
                .args(args)
                .output()?;
            ensure!(
                out.status.success(),
                "git {} failed ({})",
                args[0],
                out.status
            );
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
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
            let commit = command(&[
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-m",
                &format!("{name}: update recipe"),
            ])?;
            command(&["push", url, &format!("{commit}:refs/heads/main")])?;
            Ok(commit)
        })();
        let _ = fs::remove_file(index);
        let _ = fs::remove_dir_all(work);
        let _ = fs::remove_dir_all(original_dir);
        result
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
        Ok(())
    }
}
