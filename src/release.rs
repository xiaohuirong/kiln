use super::*;
impl App {
    pub fn releases(&self) -> Result<V> {
        let root = self.state.join("mirror");
        let mut ids = vec![];
        let mut current = None;
        if root.is_dir() {
            let target = fs::read_link(root.join("current")).ok();
            for p in entries(&root)? {
                if !p.is_dir() || p.is_symlink() {
                    continue;
                }
                if let Some((i, t)) = filename(&p)?.split_once('-')
                    && t.parse::<u128>().is_ok()
                    && let Ok(id) = i.parse::<i64>()
                {
                    ids.push(id);
                    if target.as_ref() == Some(&p) {
                        current = Some(id)
                    }
                }
            }
        }
        ids.sort_unstable();
        Ok(json!({"current":current,"available":ids}))
    }
    pub fn reconcile(&self) -> Result<()> {
        if let Some(id) = self.releases()?["current"].as_i64() {
            self.db()?
                .execute("update jobs set published=1 where id=?", [id])?;
        }
        Ok(())
    }
    pub fn activate(&self, id: i64) -> Result<V> {
        let root = self.state.join("mirror");
        ensure!(self.jobs(id)?["published"] == true, "job was not published");
        let release = entries(&root)?
            .into_iter()
            .rev()
            .find(|p| {
                !p.is_symlink()
                    && p.is_dir()
                    && filename(p).is_ok_and(|s| {
                        s.strip_prefix(&format!("{id}-"))
                            .is_some_and(|t| t.parse::<u128>().is_ok())
                    })
            })
            .context("release missing")?;
        self.validate_release(&release)?;
        self.switch(&release)?;
        self.releases()
    }
    pub fn switch(&self, release: &Path) -> Result<()> {
        let base = self.state.join("mirror");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let link = base.join(format!("next-{stamp}"));
        std::os::unix::fs::symlink(release, &link)?;
        fs::rename(link, base.join("current"))?;
        fs::File::open(base)?.sync_all()?;
        Ok(())
    }
    pub fn validate_release(&self, dir: &Path) -> Result<()> {
        if !self.arch_build() {
            return Ok(());
        }
        let db = dir.join(format!("{}.db", self.name));
        let key = self.config["signing_key"].as_str().context("missing key")?;
        let verify = |p: &Path| -> Result<()> {
            let output = Command::new("gpg")
                .args(["--batch", "--status-fd", "1", "--verify"])
                .arg(format!("{}.sig", p.display()))
                .arg(p)
                .output()?;
            ensure!(output.status.success(), "bad signature: {}", p.display());
            if key.len() >= 40 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
                ensure!(
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|l| l.starts_with("[GNUPG:] VALIDSIG ")
                            && l.split_whitespace().any(|w| w.eq_ignore_ascii_case(key))),
                    "signer mismatch"
                );
            }
            Ok(())
        };
        verify(&db)?;
        let meta = Command::new("bsdtar")
            .arg("-xOf")
            .arg(&db)
            .arg("*/desc")
            .output()?;
        ensure!(meta.status.success(), "unreadable package index");
        let content = String::from_utf8(meta.stdout)?;
        let mut count = 0;
        for part in content.split("%FILENAME%\n").skip(1) {
            let n = part.lines().next().context("filename missing")?;
            ensure!(valid(n), "unsafe filename");
            let p = dir.join(n);
            ensure!(!p.is_symlink() && p.is_file(), "missing package {n}");
            let digest = part
                .split_once("%SHA256SUM%\n")
                .and_then(|(_, s)| s.lines().next())
                .context("checksum missing")?;
            ensure!(build::checksum(&p)? == digest, "corrupt package {n}");
            verify(&p)?;
            count += 1;
        }
        ensure!(count > 0, "empty index");
        Ok(())
    }
}
