use crate::*;
use rusqlite::OptionalExtension;
use std::sync::Mutex;
static EDIT: Mutex<()> = Mutex::new(());
const LIMIT: usize = 128 * 1024;

fn read(dir: &Path, file: &str) -> Result<String> {
    ensure!(
        valid(file)
            && !file.contains(".pkg.tar.")
            && !file.ends_with(".log")
            && !matches!(file, "pkg" | "src" | "__pycache__"),
        "unsupported filename"
    );
    let p = dir.join(file);
    let meta = p.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= LIMIT as u64,
        "expected regular file up to 128 KiB"
    );
    let s = fs::read_to_string(p)?;
    ensure!(!s.contains('\0'), "binary file");
    Ok(s)
}

fn github(a: &App) -> Option<String> {
    let url = a.config["git_url"]
        .as_str()?
        .strip_prefix("https://github.com/")?;
    let repo = url.strip_suffix(".git").unwrap_or(url);
    let (owner, name) = repo.split_once('/')?;
    (valid(owner) && valid(name)).then(|| repo.to_string())
}

// Import old per-target drafts once. Keep the original table for recovery,
// including edits that collide with a draft from another architecture.
pub fn migrate(repo: &App, target: &App) -> Result<()> {
    let mut db = repo.db()?;
    db.execute(
        "attach database ? as legacy",
        [target
            .state
            .join("kiln.db")
            .to_str()
            .context("invalid target path")?],
    )?;
    let tx = db.transaction()?;
    if tx.query_row(
        "select exists(select 1 from legacy.sqlite_master where type='table' and name='drafts')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        let count = tx.execute(
            "insert or ignore into main.drafts select pkg,file,base,body from legacy.drafts",
            [],
        )?;
        let total: i64 = tx.query_row("select count(*) from legacy.drafts", [], |r| r.get(0))?;
        if total > 0 {
            eprintln!(
                "{}: imported {count}/{total} drafts, originals in legacy_drafts",
                target.arch
            )
        }
        tx.execute_batch("alter table legacy.drafts rename to legacy_drafts;")?;
    }
    tx.commit()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn handle(
    a: &App,
    target: &App,
    pkg: &str,
    tail: &[&str],
    can_edit: bool,
    is_admin: bool,
    method: &str,
    input: &mut dyn Read,
) -> Result<(V, u16)> {
    let req: V = match method {
        "GET" => V::Null,
        "POST" if can_edit => {
            let mut buf = Vec::new();
            input.take(1048577).read_to_end(&mut buf)?;
            ensure!(buf.len() <= 1048576, "request too large");
            serde_json::from_slice(&buf)?
        }
        _ => bail!("invalid method"),
    };
    let _edit = EDIT
        .lock()
        .map_err(|_| anyhow::anyhow!("editor unavailable"))?;
    let source_guard = a
        .source_locks
        .snapshot
        .read()
        .map_err(|_| anyhow::anyhow!("source unavailable"))?;
    let dir = a.sources().join(pkg);
    ensure!(
        valid(pkg) && !dir.is_symlink() && dir.join("PKGBUILD").symlink_metadata()?.is_file(),
        "invalid recipe"
    );
    let rev = a.revision();
    if tail.is_empty() && method == "GET" {
        let mut files = vec![];
        for p in entries(&dir)? {
            if let Ok(f) = filename(&p)
                && read(&dir, f).is_ok()
            {
                files.push(f.to_owned());
            }
        }
        files.sort_by_key(|s| s != "PKGBUILD");
        return Ok((json!({"files":files,"revision":rev}), 200));
    }
    let [file] = tail else {
        bail!("expected one file")
    };
    let text = read(&dir, file)?;
    let view = json!({"text":text,"revision":rev});
    if !can_edit {
        return Ok((view, 200));
    }
    let db = a.db()?;
    let load = |cur_dir: &Path, cur_rev: &Option<String>, cur_text: &str| -> Result<V> {
        let _ = cur_dir;
        let row: Option<(String, String)> = db
            .query_row(
                "select base,body from drafts where pkg=? and file=?",
                params![pkg, file],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let mut v = json!({"text":cur_text,"revision":cur_rev});
        v["etag"] = json!(format!(
            "{:x}",
            Sha256::digest(json!([pkg, file, cur_rev, cur_text, row]).to_string())
        ));
        v["draft"] = json!(row.as_ref().map(|r| &r.1));
        v["conflict"] = json!(row.is_some_and(|(base, body)| base != cur_text && body != cur_text));
        v["github"] = json!(github(a));
        v["folder"] = a.config["git_path"].clone();
        v["server_push"] = json!(a.server_git_push_ready());
        Ok(v)
    };
    let current = load(&dir, &rev, &text)?;
    if method == "GET" {
        return Ok((current, 200));
    }
    let action = req
        .get("action")
        .map_or(Some("save"), V::as_str)
        .context("invalid action")?;
    if req["etag"] != current["etag"] || (current["conflict"] == true && action != "discard") {
        return Ok((
            json!({"error":"仓库或草稿已更新，请复制未保存的内容后重新加载并核对差异。"}),
            409,
        ));
    }
    match action {
        "save" => {
            let body = req["text"].as_str().context("missing text")?;
            ensure!(
                body.len() <= LIMIT && !body.contains('\0'),
                "invalid text or larger than 128 KiB"
            );
            if *file == "lilac.yaml" {
                ensure!(
                    serde_yaml::from_str::<V>(body)?.is_object(),
                    "expected YAML mapping"
                );
            }
            if *file == "PKGBUILD" {
                ensure!(!body.trim().is_empty(), "empty PKGBUILD");
            }
            db.execute(
                "insert or replace into drafts values(?,?,?,?)",
                params![pkg, file, text, body],
            )?;
        }
        "discard" => {
            db.execute(
                "delete from drafts where pkg=? and file=?",
                params![pkg, file],
            )?;
        }
        "commit" => {
            if !is_admin {
                return Ok((json!({"error": "admin role required"}), 403));
            }
            let draft = current["draft"].as_str().context("save draft first")?;
            let message = req.get("message").and_then(V::as_str);
            if a.config["git_url"].is_string() {
                struct StageCleanup(PathBuf);
                impl Drop for StageCleanup {
                    fn drop(&mut self) {
                        let _ = fs::remove_dir_all(&self.0);
                    }
                }
                let base = rev.as_deref().context("missing synchronized revision")?;
                let stage = a.state.join("commit-stage");
                if stage.exists() {
                    fs::remove_dir_all(&stage)?;
                }
                let _stage_cleanup = StageCleanup(stage.clone());
                let orig = stage.join("original").join(pkg);
                let dst = stage.join("prepared").join(pkg);
                copy_tree(&dir, Some(&orig), &mut Sha256::new())?;
                copy_tree(&orig, Some(&dst), &mut Sha256::new())?;
                fs::write(dst.join(file), draft)?;
                // Release snapshot.read() before acquiring git.lock() inside
                // push_recipe_with_message to preserve git -> snapshot lock order
                // and avoid AB-BA deadlock with App::sync.
                drop(source_guard);
                a.push_recipe_with_message(base, pkg, &orig, &dst, message)?;
                drop(_stage_cleanup);
                a.sync()?;
                db.execute(
                    "delete from drafts where pkg=? and file=?",
                    params![pkg, file],
                )?;
                let _fresh_guard = a
                    .source_locks
                    .snapshot
                    .read()
                    .map_err(|_| anyhow::anyhow!("source unavailable"))?;
                let new_dir = a.sources().join(pkg);
                let new_rev = a.revision();
                let new_text = read(&new_dir, file)?;
                return Ok((load(&new_dir, &new_rev, &new_text)?, 200));
            }
            drop(source_guard);
            {
                let _w = a
                    .source_locks
                    .snapshot
                    .write()
                    .map_err(|_| anyhow::anyhow!("source unavailable"))?;
                fs::write(a.sources().join(pkg).join(file), draft)?;
            }
            db.execute(
                "delete from drafts where pkg=? and file=?",
                params![pkg, file],
            )?;
            let _fresh_guard = a
                .source_locks
                .snapshot
                .read()
                .map_err(|_| anyhow::anyhow!("source unavailable"))?;
            let new_dir = a.sources().join(pkg);
            let new_rev = a.revision();
            let new_text = read(&new_dir, file)?;
            return Ok((load(&new_dir, &new_rev, &new_text)?, 200));
        }
        "build" => {
            let draft = current["draft"].as_str().context("save draft first")?;
            // EDIT serializes use of this staging directory, including crash recovery.
            let stage = target.state.join("trial-stage");
            if stage.exists() {
                fs::remove_dir_all(&stage)?;
            }
            let dst = stage.join(pkg);
            let result = (|| {
                copy_tree(&dir, Some(&dst), &mut Sha256::new())?;
                fs::write(dst.join(file), draft)?;
                target.snapshot(pkg, false, Some(&dst), None)
            })();
            let _ = fs::remove_dir_all(stage);
            return Ok((result?, 200));
        }
        _ => bail!("unknown action"),
    }
    Ok((load(&dir, &rev, &text)?, 200))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Barrier, mpsc};

    struct TestDir(PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_cmd(dir: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    fn setup_git_editor_app(prefix: &str) -> Result<(TestDir, PathBuf, PathBuf, Arc<App>)> {
        let dir = std::env::temp_dir().join(format!(
            "kiln-editor-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir_all(&dir)?;
        let cleanup = TestDir(dir.clone());
        let bare = dir.join("upstream.git");
        let checkout = dir.join("checkout");
        fs::create_dir_all(&checkout)?;
        git_cmd(&dir, &["init", "-q", "--bare", "upstream.git"])?;
        git_cmd(&checkout, &["init", "-q", "-b", "main"])?;
        git_cmd(&checkout, &["config", "user.name", "Kiln Test"])?;
        git_cmd(&checkout, &["config", "user.email", "kiln@example.invalid"])?;
        let recipe = checkout.join("packages/example");
        fs::create_dir_all(&recipe)?;
        fs::write(recipe.join("PKGBUILD"), "pkgver=1\n")?;
        git_cmd(&checkout, &["add", "."])?;
        git_cmd(&checkout, &["commit", "-qm", "baseline"])?;
        git_cmd(&checkout, &["push", bare.to_str().unwrap(), "main"])?;
        let state = dir.join("state");
        fs::create_dir_all(&state)?;
        let app = Arc::new(App {
            root: checkout.join("packages"),
            source_state: state.clone(),
            state,
            config_path: PathBuf::new(),
            config: json!({"git_url": bare, "git_path": "packages"}),
            token: String::new(),
            agent: String::new(),
            reader: String::new(),
            arch: "x86_64".into(),
            name: "editor-test".into(),
            publish_lock: Default::default(),
            source_locks: Default::default(),
        });
        app.db()?.execute_batch(
            "create table if not exists drafts(pkg text,file text,base text,body text,primary key(pkg,file));",
        )?;
        app.sync()?;
        Ok((cleanup, bare, checkout, app))
    }

    fn save_draft(app: &App, pkg: &str, file: &str, text: &str) -> Result<String> {
        let mut empty = Cursor::new(Vec::<u8>::new());
        let (view, status) = handle(app, app, pkg, &[file], true, true, "GET", &mut empty)?;
        assert_eq!(status, 200);
        let etag = view["etag"]
            .as_str()
            .context("missing initial etag")?
            .to_owned();
        let save_body = json!({"action": "save", "etag": etag, "text": text}).to_string();
        let mut input = Cursor::new(save_body.into_bytes());
        let (saved, status) = handle(app, app, pkg, &[file], true, true, "POST", &mut input)?;
        assert_eq!(status, 200);
        Ok(saved["etag"]
            .as_str()
            .context("missing saved etag")?
            .to_owned())
    }

    #[test]
    fn editor_commit_concurrent_with_sync_lock_order_does_not_deadlock() -> Result<()> {
        let (_cleanup, bare, _checkout, app) = setup_git_editor_app("concurrent")?;
        let etag = save_draft(&app, "example", "PKGBUILD", "pkgver=2\n")?;

        let git_held = Arc::new(Barrier::new(2));
        let (sync_tx, sync_rx) = mpsc::channel();
        let (commit_tx, commit_rx) = mpsc::channel();

        // Simulate App::sync holding git.lock() across a slow fetch and then acquiring
        // snapshot.write() while still holding git.lock().
        let sync_app = app.clone();
        let sync_barrier = git_held.clone();
        let sync_thread = thread::spawn(move || {
            let _git_guard = sync_app.source_locks.lock_git();
            sync_barrier.wait();
            thread::sleep(Duration::from_millis(150));
            let _snap_guard = sync_app
                .source_locks
                .snapshot
                .write()
                .expect("snapshot write lock");
            let _ = sync_tx.send(());
        });

        let commit_app = app.clone();
        let commit_barrier = git_held.clone();
        let commit_thread = thread::spawn(move || {
            commit_barrier.wait();
            let body = json!({
                "action": "commit",
                "etag": etag,
                "message": "Bump example to 2",
            })
            .to_string();
            let mut input = Cursor::new(body.into_bytes());
            let res = handle(
                &commit_app,
                &commit_app,
                "example",
                &["PKGBUILD"],
                true,
                true,
                "POST",
                &mut input,
            );
            let _ = commit_tx.send(res);
        });

        sync_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("simulated sync deadlocked waiting for snapshot.write()");
        let (resp, status) = commit_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("editor commit deadlocked waiting for git.lock()")?;
        sync_thread.join().expect("sync thread panicked");
        commit_thread.join().expect("commit thread panicked");

        assert_eq!(status, 200);
        assert_eq!(resp["text"], "pkgver=2\n");
        assert!(resp["draft"].is_null());
        assert_eq!(
            git_cmd(&bare, &["show", "main:packages/example/PKGBUILD"])?,
            "pkgver=2"
        );
        assert_eq!(
            fs::read_to_string(app.sources().join("example/PKGBUILD"))?,
            "pkgver=2\n"
        );
        assert!(!app.state.join("commit-stage").exists());
        Ok(())
    }

    #[test]
    fn editor_commit_git_push_failure_preserves_recipe_and_does_not_block_sync() -> Result<()> {
        let (_cleanup, bare, checkout, app) = setup_git_editor_app("push-fail")?;
        let etag = save_draft(&app, "example", "PKGBUILD", "pkgver=2\n")?;
        let rev_before = app.revision().context("missing baseline revision")?;

        // Force git push to fail cleanly while leaving git fetch functional.
        git_cmd(&bare, &["config", "receive.maxInputSize", "1"])?;

        let body = json!({
            "action": "commit",
            "etag": etag,
            "message": "Should fail push",
        })
        .to_string();
        let mut input = Cursor::new(body.into_bytes());
        let err = handle(
            &app,
            &app,
            "example",
            &["PKGBUILD"],
            true,
            true,
            "POST",
            &mut input,
        )
        .expect_err("expected git push failure");
        assert!(
            err.to_string().contains("git push failed"),
            "unexpected error: {err:#}"
        );

        // Staging dir is cleaned up, original recipe directory and revision are untouched,
        // and the saved draft is still intact.
        assert!(!app.state.join("commit-stage").exists());
        assert_eq!(app.revision().as_deref(), Some(rev_before.as_str()));
        assert_eq!(
            fs::read_to_string(app.sources().join("example/PKGBUILD"))?,
            "pkgver=1\n"
        );
        let draft_body: String = app.db()?.query_row(
            "select body from drafts where pkg='example' and file='PKGBUILD'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(draft_body, "pkgver=2\n");

        // Subsequent sync must not be locked out and must pull new upstream commits.
        git_cmd(&bare, &["config", "--unset", "receive.maxInputSize"])?;
        fs::write(checkout.join("packages/example/PKGBUILD"), "pkgver=3\n")?;
        git_cmd(&checkout, &["add", "."])?;
        git_cmd(&checkout, &["commit", "-qm", "upstream bump"])?;
        git_cmd(&checkout, &["push", bare.to_str().unwrap(), "main"])?;
        let synced = app.sync()?;
        assert_eq!(synced["changed"], json!(["example"]));
        assert_eq!(
            fs::read_to_string(app.sources().join("example/PKGBUILD"))?,
            "pkgver=3\n"
        );
        Ok(())
    }
}
