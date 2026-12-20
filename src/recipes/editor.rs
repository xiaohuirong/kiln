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

pub fn handle(
    a: &App,
    target: &App,
    pkg: &str,
    tail: &[&str],
    admin: bool,
    method: &str,
    input: &mut dyn Read,
) -> Result<(V, u16)> {
    let req: V = match method {
        "GET" => V::Null,
        "POST" if admin => {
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
    let _source = a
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
    if !admin {
        return Ok((view, 200));
    }
    let db = a.db()?;
    let load = || -> Result<V> {
        let row: Option<(String, String)> = db
            .query_row(
                "select base,body from drafts where pkg=? and file=?",
                params![pkg, file],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let mut v = view.clone();
        v["etag"] = json!(format!(
            "{:x}",
            Sha256::digest(json!([pkg, file, rev, text, row]).to_string())
        ));
        v["draft"] = json!(row.as_ref().map(|r| &r.1));
        v["conflict"] = json!(row.is_some_and(|(base, body)| base != text && body != text));
        v["github"] = json!(github(a));
        v["folder"] = a.config["git_path"].clone();
        Ok(v)
    };
    let current = load()?;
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
    Ok((load()?, 200))
}
