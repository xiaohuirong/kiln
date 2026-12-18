use super::*;
use std::sync::{Mutex, RwLock};
static SYNC: Mutex<()> = Mutex::new(());
pub static SOURCE: RwLock<()> = RwLock::new(());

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
        let _guard = SYNC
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
            let _lock = SOURCE
                .write()
                .map_err(|_| anyhow::anyhow!("source unavailable"))?;
            let link = self.state.join("next-source");
            if link.is_symlink() {
                fs::remove_file(&link)?;
            }
            std::os::unix::fs::symlink(&src, &link)?;
            fs::rename(link, self.state.join("current-source"))?;
        }
        let mut errors = vec![];
        if self.config["build_changes"] == true {
            for n in &changed {
                if src.join(n).join("PKGBUILD").is_file()
                    && let Err(e) = self.auto_enqueue(n, true)
                {
                    errors.push(format!("{n}: {e}"));
                }
            }
        }
        Ok(json!({"revision":rev,"changed":changed,"errors":errors}))
    }
}
