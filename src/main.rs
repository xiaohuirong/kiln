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
mod build;
mod executor;
mod history;
mod lilac;
mod mcp;
mod native;
mod nodes;
mod recipes;
mod release;
mod remote;
mod source;
mod updates;
mod web;
struct App {
    root: PathBuf,
    state: PathBuf,
    source_state: PathBuf,
    config: V,
    token: String,
    reader: String,
    arch: String,
    name: String,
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
        let _guard = source::SOURCE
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
    fn jobs(&self, id: i64) -> Result<V> {
        let c = self.db()?;
        let mut q=c.prepare("select id,name,status,created,finished,digest,plan,error,artifacts,published,(select rev from revisions where job=jobs.id),exists(select 1 from trials where job=jobs.id) from jobs where ?1=0 or id=?1 order by id desc limit 100")?;
        let rows=q.query_map([id],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?,"created":r.get::<_,i64>(3)?,"finished":r.get::<_,Option<i64>>(4)?,"sha256":r.get::<_,String>(5)?,"plan":serde_json::from_str::<V>(&r.get::<_,String>(6)?).unwrap_or_default(),"error":r.get::<_,String>(7)?,"artifacts":serde_json::from_str::<V>(&r.get::<_,String>(8)?).unwrap_or_default(),"published":r.get::<_,bool>(9)?,"trial":r.get::<_,bool>(11)?,"revision":r.get::<_,Option<String>>(10)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if id == 0 {
            Ok(json!(rows))
        } else {
            rows.into_iter().next().context("job not found")
        }
    }
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("native-build") => return native::build(false),
        Some("native-build-aarch64") => return native::build(true),
        _ => {}
    }
    let cfg: V = serde_json::to_value(
        fs::read_to_string(args.get(2).map(String::as_str).unwrap_or("kiln.toml"))?
            .parse::<toml::Table>()?,
    )?;
    if args.get(1).map(String::as_str) == Some("mcp") {
        return mcp::serve(&cfg);
    }
    if args.get(1).map(String::as_str) == Some("worker") {
        return remote::worker(cfg);
    }
    if args.get(1).map(String::as_str) == Some("worker-connect") {
        return remote::connect(&cfg);
    }
    if args.get(1).map(String::as_str) == Some("worker-status") {
        if !remote::uses_devtools(&cfg) {
            let root = Path::new(cfg["rootfs"].as_str().context("missing rootfs")?);
            ensure!(
                root.join("usr/bin/makepkg").is_file() && Path::new("/usr/bin/bwrap").is_file(),
                "missing worker tools"
            );
        }
        println!("{}", remote::status(&cfg)?);
        return Ok(());
    }
    let root = fs::canonicalize(
        cfg["source"]
            .as_str()
            .or(cfg["repository"]["repodir"].as_str())
            .context("source or repository.repodir required")?,
    )?;
    let name = cfg["name"]
        .as_str()
        .or(cfg["repository"]["name"].as_str())
        .unwrap_or("kiln")
        .to_owned();
    let arch = cfg["arch"]
        .as_str()
        .unwrap_or(std::env::consts::ARCH)
        .to_owned();
    ensure!(valid(&name) && valid(&arch), "invalid repository/arch");
    let state = PathBuf::from(cfg["state"].as_str().unwrap_or("state"));
    let mut app = App {
        root,
        source_state: state.clone(),
        state,
        config: cfg,
        token: String::new(),
        reader: String::new(),
        arch,
        name,
    };
    if args.get(1).map(String::as_str) == Some("audit") {
        println!("{}", json!(app.audit()?));
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("scan") {
        println!("{}", app.inventory()?);
        return Ok(());
    }
    ensure!(
        args.get(1).map(String::as_str) == Some("serve"),
        "kiln serve|scan|audit CONFIG"
    );
    let mut apps = vec![];
    let mut locks = vec![];
    locks.push(app.initialize(true)?);
    app.source_state = app.state.clone();
    if let Some(targets) = app.config.get("targets") {
        for (arch, cfg) in targets.as_object().context("expected targets table")? {
            ensure!(
                valid(arch) && arch != &app.arch && cfg.is_object(),
                "invalid target {arch}"
            );
            ensure!(
                ["interval", "watch", "git_url", "build_changes"]
                    .iter()
                    .all(|k| cfg.get(k).is_none()),
                "only the primary target schedules sync"
            );
            let mut target = App {
                root: app.root.clone(),
                source_state: app.state.clone(),
                state: app.state.join("targets").join(arch),
                config: cfg.clone(),
                token: app.token.clone(),
                reader: app.reader.clone(),
                arch: arch.clone(),
                name: app.name.clone(),
            };
            locks.push(target.initialize(false)?);
            recipes::migrate(&app, &target)?;
            apps.push(Arc::new(target));
        }
    }
    apps.insert(0, Arc::new(app));
    web::serve(apps)
}
impl App {
    fn initialize(&mut self, primary: bool) -> Result<fs::File> {
        let app = self;
        ensure!(
            matches!(
                app.config["builder"].as_str(),
                Some("arch" | "plugin" | "archive")
            ),
            "builder must be arch, plugin or archive"
        );
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&app.state)?;
        app.state = app.state.canonicalize()?;
        ensure!(!app.state.starts_with(&app.root), "state inside sources");
        let lock = fs::File::create(app.state.join("lock"))?;
        lock.try_lock().context("state in use")?;
        if primary {
            for (file, secret) in [("token", &mut app.token), ("reader-token", &mut app.reader)] {
                let key = app.state.join(file);
                if !key.exists() {
                    use std::os::unix::fs::OpenOptionsExt;
                    let mut bytes = [0; 32];
                    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
                    writeln!(
                        fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&key)?,
                        "{:x}",
                        Sha256::digest(bytes)
                    )?;
                }
                *secret = fs::read_to_string(&key)?.trim().to_owned();
                ensure!(secret.len() >= 32, "invalid token");
            }
        }
        let db = app.db()?;
        if primary {
            db.execute_batch("create table if not exists drafts(pkg text,file text,base text,body text,primary key(pkg,file));")?;
        }
        db.execute_batch("pragma journal_mode=WAL;
 create table if not exists revisions(job integer primary key,rev text);
 create table if not exists checks(job integer primary key,versions text);
 create table if not exists trials(job integer primary key);
 create table if not exists jobs(id integer primary key autoincrement,name text,status text,created integer default(unixepoch()),finished integer,digest text,plan text,error text default '',artifacts text default '[]',published integer default 0);
 create index if not exists jobs_by_package on jobs(name,id);
 update jobs set status='interrupted',error='server restarted',finished=unixepoch() where status in ('running','cancelling');")?;
        let identity = json!([
            app.root,
            app.name,
            app.arch,
            app.config["builder"],
            app.config["plugin"],
            app.config["format"]
        ])
        .to_string();
        db.execute_batch("create table if not exists identity(value text unique);")?;
        db.execute(
            "insert into identity select ? where not exists(select 1 from identity)",
            [&identity],
        )?;
        ensure!(
            db.query_row("select value from identity", [], |r| r.get::<_, String>(0))? == identity,
            "repository or executor changed, use separate state"
        );
        app.import_history()?;
        app.reconcile()?;
        Ok(lock)
    }
}
