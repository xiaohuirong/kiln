use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};
mod builder;
mod config;
mod controller;
mod diagnosis;
mod gc;
mod interface;
mod recipes;
mod worker;

use controller::{build, build_manager, history, logs, manager};
use interface::{mcp, web};
use recipes::{lilac, source, updates};
use worker::{executor, namcap, native, nodes, protocol as remote};

#[derive(Clone)]
struct App {
    root: PathBuf,
    state: PathBuf,
    source_state: PathBuf,
    config_path: PathBuf,
    config: V,
    token: String,
    agent: String,
    reader: String,
    arch: String,
    name: String,
    publish_lock: Arc<std::sync::Mutex<()>>,
    source_locks: Arc<source::Locks>,
}

pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ha.iter()
        .zip(hb.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

pub(crate) fn allowed_artifact_name(name: &str, kind: &str) -> bool {
    if name.len() > 255 || !valid(name) {
        return false;
    }
    if kind == "arch-pkg" {
        return build::package(name);
    }
    const ALLOWED_EXTS: &[&str] = &[
        ".pkg.tar.zst",
        ".pkg.tar.xz",
        ".iso",
        ".qcow2",
        ".raw",
        ".raw.zst",
        ".raw.xz",
        ".img",
        ".img.zst",
        ".img.xz",
        ".tar.gz",
        ".tar.zst",
        ".tar.xz",
        ".efi",
        ".vmlinuz",
        ".sha256",
        ".sig",
        ".json",
        ".bin",
    ];
    ALLOWED_EXTS.iter().any(|ext| name.ends_with(ext))
}

pub(crate) fn artifact_media_type(name: &str) -> &'static str {
    if name.ends_with(".pkg.tar.zst") {
        "application/vnd.archlinux.package+zstd"
    } else if name.ends_with(".pkg.tar.xz") {
        "application/vnd.archlinux.package+xz"
    } else if name.ends_with(".iso") {
        "application/x-iso9660-image"
    } else if name.ends_with(".qcow2") {
        "application/x-qemu-disk"
    } else if name.ends_with(".json") {
        "application/json"
    } else if name.ends_with(".sha256") {
        "text/plain"
    } else if name.ends_with(".sig") {
        "application/pgp-signature"
    } else {
        "application/octet-stream"
    }
}

fn read_config(path: &Path) -> Result<V> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading config {}", path.display()))?;
    let table = contents.parse::<toml::Table>().map_err(|error| {
        // TOML errors can include source lines containing credentials.
        if let Some(span) = error.span() {
            let line = contents.as_bytes()[..span.start.min(contents.len())]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count()
                + 1;
            anyhow::anyhow!("invalid TOML in {} at line {line}", path.display())
        } else {
            anyhow::anyhow!("invalid TOML in {}", path.display())
        }
    })?;
    Ok(serde_json::to_value(table)?)
}

fn valid(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-@".contains(&b))
}
fn entries(p: &Path) -> Result<Vec<PathBuf>> {
    let mut a = fs::read_dir(p)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    a.sort();
    Ok(a)
}
fn filename(p: &Path) -> Result<&str> {
    p.file_name()
        .and_then(|x| x.to_str())
        .context("invalid filename")
}
fn recipe(p: &Path) -> Result<V> {
    let y = p.join("lilac.yaml");
    ensure!(!y.is_symlink(), "linked recipe denied");
    let v: V = if y.exists() {
        serde_yaml::from_str(&fs::read_to_string(y)?)?
    } else {
        json!({})
    };
    ensure!(v.is_object(), "expected YAML mapping");
    let hooks = v
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with("pre_build") || k.starts_with("post_build"))
        .collect::<Vec<_>>();
    Ok(json!({"name":filename(p)?,"python":p.join("lilac.py").exists(),"hooks":hooks,"yaml":v}))
}
fn copy_tree(src: &Path, dst: Option<&Path>, hash: &mut Sha256) -> Result<()> {
    if let Some(d) = dst {
        fs::create_dir_all(d)?;
    }
    use std::os::unix::fs::PermissionsExt;
    for p in entries(src)? {
        let n = filename(&p)?;
        if matches!(n, ".git" | "src" | "pkg" | "__pycache__")
            || n.contains(".pkg.tar.")
            || n.ends_with(".log")
        {
            continue;
        }
        let to = dst.map(|d| d.join(n));
        let m = p.symlink_metadata()?;
        ensure!(!m.is_symlink(), "symlink refused: {n}");
        hash.update((n.len() as u64).to_le_bytes());
        hash.update(n);
        if m.is_dir() {
            hash.update(b"d");
            copy_tree(&p, to.as_deref(), hash)?;
            hash.update(b"/");
        } else {
            ensure!(m.is_file(), "special file");
            hash.update(b"f");
            hash.update((m.permissions().mode() & 0o777).to_le_bytes());
            hash.update(m.len().to_le_bytes());
            if let Some(d) = &to {
                fs::copy(&p, d)?;
            }
            std::io::copy(&mut fs::File::open(to.as_ref().unwrap_or(&p))?, hash)?;
        }
    }
    Ok(())
}
impl App {
    fn db(&self) -> Result<Connection> {
        let c = Connection::open(self.state.join("kiln.db"))?;
        c.busy_timeout(Duration::from_secs(10))?;
        Ok(c)
    }
    fn job(&self, id: i64) -> PathBuf {
        self.state.join("jobs").join(id.to_string())
    }
    fn inventory(&self) -> Result<V> {
        let mut list = vec![];
        for p in entries(&self.sources())? {
            if !p.is_symlink() && p.join("PKGBUILD").is_file() {
                list.push(recipe(&p).unwrap_or_else(|e|json!({"name":p.file_name().unwrap().to_string_lossy(),"error":e.to_string()})));
            }
        }
        Ok(json!(list))
    }
    fn plan(
        &self,
        root: &dyn Fn(&str) -> PathBuf,
        n: &str,
        stack: &mut Vec<String>,
        out: &mut Vec<String>,
    ) -> Result<()> {
        ensure!(valid(n), "invalid package name");
        if out.iter().any(|x| x == n) {
            return Ok(());
        }
        ensure!(
            stack.len() < 100 && !stack.iter().any(|x| x == n),
            "dependency cycle or depth exceeded: {stack:?} {n}"
        );
        let p = root(n);
        ensure!(
            !p.is_symlink() && p.join("PKGBUILD").is_file(),
            "unknown package {n}"
        );
        stack.push(n.into());
        let r = recipe(&p)?;
        for key in ["repo_depends", "repo_makedepends"] {
            if let Some(deps) = r["yaml"].get(key) {
                for d in deps.as_array().context("invalid dependencies")? {
                    let base = d
                        .as_str()
                        .or_else(|| {
                            d.as_object()
                                .filter(|m| m.len() == 1)
                                .and_then(|m| m.keys().next())
                                .map(String::as_str)
                        })
                        .context("unsupported dependency format")?;
                    self.plan(root, base, stack, out)?;
                }
            }
        }
        stack.pop();
        out.push(n.into());
        Ok(())
    }
    fn enqueue(&self, n: &str, changed_only: bool) -> Result<V> {
        let _guard = self
            .source_locks
            .snapshot
            .read()
            .map_err(|_| anyhow::anyhow!("source unavailable"))?;
        self.snapshot(n, changed_only, None, None)
    }
    fn snapshot(
        &self,
        n: &str,
        changed_only: bool,
        overlay: Option<&Path>,
        versions: Option<&V>,
    ) -> Result<V> {
        let sources = self.sources();
        let root = |x: &str| {
            if x == n
                && let Some(p) = overlay
            {
                p.to_owned()
            } else {
                sources.join(x)
            }
        };
        let mut order = vec![];
        self.plan(&root, n, &mut vec![], &mut order)?;
        let mut c = self.db()?;
        let t = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let active: i64 = t.query_row(
            "select coalesce(max(id),0) from jobs where id not in (select job from trials) and name=? and status in ('queued','running')",
            [n],
            |r| r.get(0),
        )?;
        if overlay.is_none() && active > 0 {
            return Ok(json!({"id":active,"existing":true}));
        }
        let mut h = Sha256::new();
        for x in &order {
            h.update(x);
            copy_tree(&root(x), None, &mut h)?
        }
        let digest = format!("{:x}", h.finalize());
        if changed_only
            && t.query_row(
                "select coalesce((select digest=?2 from jobs where id not in (select job from trials) and name=?1 and status='success' order by id desc limit 1),0)",
                params![n, digest],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(json!({"unchanged":true}));
        }
        t.execute(
            "insert into jobs(name,status,digest,plan) values(?,'queued',?,?)",
            params![n, digest, serde_json::to_string(&order)?],
        )?;
        let id = t.last_insert_rowid();
        if overlay.is_some() {
            t.execute("insert into trials values(?)", [id])?;
        }
        if let Some(versions) = versions {
            t.execute(
                "insert into checks(job,versions) values(?,?)",
                params![id, versions.to_string()],
            )?;
        }
        if let Some(rev) = self.revision() {
            t.execute("insert into revisions values(?,?)", params![id, rev])?;
        }
        let dir = self.reserve_job(id)?;
        let mut check = Sha256::new();
        for x in &order {
            check.update(x);
            copy_tree(&root(x), Some(&dir.join("source").join(x)), &mut check)?;
        }
        ensure!(
            format!("{:x}", check.finalize()) == digest,
            "source changed during snapshot"
        );
        t.commit()?;
        Ok(json!({"id":id,"plan":order}))
    }
    fn reserve_job(&self, id: i64) -> Result<PathBuf> {
        let dir = self.job(id);
        if dir.exists() {
            fs::rename(
                &dir,
                self.state.join(format!(
                    "orphan-{id}-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_nanos()
                )),
            )?
        }
        Ok(dir)
    }
    fn jobs(&self, id: i64) -> Result<V> {
        let c = self.db()?;
        let mut q=c.prepare("select id,name,status,created,finished,digest,plan,error,artifacts,published,(select rev from revisions where job=jobs.id),exists(select 1 from trials where job=jobs.id),(select digest from build_inputs where job=jobs.id),(select batch from managed_jobs where job=jobs.id),(select worker from build_runs where job=jobs.id),(select publish_error from managed_jobs where job=jobs.id),(select json_group_object(package,external) from external_builds where job=jobs.id) from jobs where ?1=0 or id=?1 order by id desc limit 100")?;
        let rows=q.query_map([id],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?,"created":r.get::<_,i64>(3)?,"finished":r.get::<_,Option<i64>>(4)?,"sha256":r.get::<_,String>(5)?,"plan":serde_json::from_str::<V>(&r.get::<_,String>(6)?).unwrap_or_default(),"error":r.get::<_,String>(7)?,"artifacts":serde_json::from_str::<V>(&r.get::<_,String>(8)?).unwrap_or_default(),"published":r.get::<_,bool>(9)?,"trial":r.get::<_,bool>(11)?,"revision":r.get::<_,Option<String>>(10)?,"input_sha256":r.get::<_,Option<String>>(12)?,"batch":r.get::<_,Option<i64>>(13)?,"worker":r.get::<_,Option<String>>(14)?,"publish_error":r.get::<_,Option<String>>(15)?,"builder_jobs":serde_json::from_str::<V>(&r.get::<_,String>(16)?).unwrap_or_default()})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if id == 0 {
            Ok(json!(rows))
        } else {
            rows.into_iter().next().context("job not found")
        }
    }
}
pub use builder::{client_main as builder_client_main, main as builder_main};
pub use controller::startup::main as manager_main;

mod image;
pub use image::{controller_main as image_controller_main, worker_main as image_worker_main};
