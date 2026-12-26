use crate::updates::{VersionCheck, prepare};
use crate::*;
use rusqlite::OptionalExtension;
use std::collections::{BTreeMap, BTreeSet};

struct Workspace(PathBuf);
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn initialize_updates(app: &App) -> Result<()> {
    let db = app.db()?;
    db.execute_batch(
        "create table if not exists batches (
            id integer primary key, created integer not null default(unixepoch()), automatic integer not null
         );
         create table if not exists recipe_versions (
            batch integer not null, package text not null, original text not null, digest text not null,
            upstream text not null, version text, revision text, git_sources text,
            checked integer not null default(unixepoch()),
            primary key(batch,package)
         );
         create index if not exists recipe_versions_package on recipe_versions(package,batch);
         create table if not exists pending_recipes (package text primary key);
         create table if not exists batch_reports (
            batch integer primary key, force integer not null, status text not null, finished integer, report text
         );
         update batch_reports set status='interrupted',finished=unixepoch() where status='running';"
    )?;
    let has_git_sources: bool = db.query_row(
        "select exists(select 1 from pragma_table_info('recipe_versions') where name='git_sources')",
        [], |row| row.get(0),
    )?;
    if !has_git_sources {
        db.execute(
            "alter table recipe_versions add column git_sources text",
            [],
        )?;
    }
    Ok(())
}

pub fn start(apps: &[Arc<App>]) -> Result<()> {
    let primary = &apps[0];
    initialize_updates(primary)?;
    if let Some(seconds) = primary.config["interval"].as_u64().filter(|s| *s >= 60) {
        let apps = apps.to_vec();
        thread::spawn(move || {
            loop {
                if let Err(e) = sync(&apps, true) {
                    let _ = apps[0].service_event(
                        logs::Component::Manager,
                        json!({"event":"scheduled_update_failed","error":format!("{e:#}")}),
                    );
                }
                thread::sleep(Duration::from_secs(seconds));
            }
        });
    }
    Ok(())
}

pub fn sync(apps: &[Arc<App>], scheduled: bool) -> Result<V> {
    let app = &apps[0];
    let _guard = app
        .source_locks
        .batch
        .lock()
        .map_err(|_| anyhow::anyhow!("update manager unavailable"))?;
    let mut result = if app.config["git_url"].is_string() || !scheduled {
        refresh_source(app)?
    } else {
        json!({"changed":[]})
    };
    let mut packages = BTreeSet::new();
    if app.config["build_changes"] == true {
        let db = app.db()?;
        let mut query = db.prepare("select package from pending_recipes")?;
        packages.extend(
            query
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    if scheduled {
        if let Some(watch) = app.config["watch"].as_array().filter(|w| !w.is_empty()) {
            packages.extend(watch.iter().filter_map(V::as_str).map(str::to_owned));
        } else {
            packages.extend(
                app.inventory()?
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| entry["name"].as_str())
                    .map(str::to_owned),
            );
        }
    }
    let source = app.sources();
    packages.retain(|name| valid(name) && source.join(name).join("PKGBUILD").is_file());
    if !packages.is_empty() {
        let batch = run(app, apps.iter().map(Arc::as_ref), &packages, true, false)?;
        let db = app.db()?;
        for package in &packages {
            if batch["errors"].get(package).is_none()
                && batch["jobs"].as_object().is_some_and(|targets| {
                    targets.values().all(|v| {
                        v.get("error").is_none()
                            && v[package]["skipped"] != "recipe update failed"
                            && v[package]["skipped"] != "dependency unavailable"
                    })
                })
            {
                db.execute("delete from pending_recipes where package=?", [package])?;
            }
        }
        result["revision"] = json!(app.revision());
        result["batch"] = batch;
    }
    Ok(result)
}

fn refresh_source(app: &App) -> Result<V> {
    let result = app.sync()?;
    let db = app.db()?;
    for name in result["changed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(V::as_str)
    {
        db.execute("insert or ignore into pending_recipes values(?)", [name])?;
    }
    Ok(result)
}

pub fn manual(app: &App, targets: &[&App], packages: &BTreeSet<String>, force: bool) -> Result<V> {
    let _guard = app
        .source_locks
        .batch
        .lock()
        .map_err(|_| anyhow::anyhow!("update manager unavailable"))?;
    if app.config["git_url"].is_string() {
        refresh_source(app)?;
    }
    run(app, targets.iter().copied(), packages, false, force)
}

pub fn follow_build(primary: &App, target: &App, job: i64) -> Result<()> {
    let _guard = primary
        .source_locks
        .batch
        .lock()
        .map_err(|_| anyhow::anyhow!("update manager unavailable"))?;
    let mut packages = target.build_triggers(job)?;
    if packages.is_empty() {
        return Ok(());
    }
    let db = target.db()?;
    let input: Option<(String,String,bool)> = db.query_row(
        "select j.name,m.recipe,m.automatic from managed_jobs m join jobs j on j.id=m.job where m.job=?",
        [job], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional()?;
    let mut automatic = false;
    if let Some((name, recipe, mode)) = input {
        let newest: Option<String> = primary
            .db()?
            .query_row(
                "select digest from recipe_versions where package=? order by batch desc limit 1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(digest) = newest
            && serde_json::from_str::<V>(&recipe)?["recipe_sha256"] != digest
        {
            return Ok(());
        }
        automatic = mode;
    }
    let mut already_queued = db.prepare(
        "select exists(
        select 1 from jobs j join job_inputs i on j.id=i.job
        where j.name=? and i.dependency=? and j.status in ('queued','running','success')
    )",
    )?;
    let mut redundant = Vec::new();
    for package in &packages {
        if already_queued.query_row(params![package, job], |row| row.get::<_, bool>(0))? {
            redundant.push(package.clone());
        }
    }
    for package in redundant {
        packages.remove(&package);
    }
    if packages.is_empty() {
        return Ok(());
    }
    run(primary, std::iter::once(target), &packages, automatic, true)?;
    Ok(())
}

fn run<'a>(
    app: &App,
    targets: impl Iterator<Item = &'a App>,
    packages: &BTreeSet<String>,
    automatic: bool,
    force: bool,
) -> Result<V> {
    let mut db = app.db()?;
    let tx = db.transaction()?;
    let batch: i64 = tx.query_row(
        "insert into batches(automatic) values(?) returning id",
        [automatic],
        |r| r.get(0),
    )?;
    tx.execute(
        "insert into batch_reports(batch,force,status) values(?,?,'running')",
        params![batch, force],
    )?;
    tx.commit()?;
    let result = prepare_batch(app, targets, packages, automatic, force, batch);
    let (status, summary) = match &result {
        Ok(report) => ("finished", report.clone()),
        Err(error) => ("failed", json!({"error":format!("{error:#}")})),
    };
    db.execute(
        "update batch_reports set status=?,finished=unixepoch(),report=? where batch=?",
        params![status, summary.to_string(), batch],
    )?;
    app.service_event(logs::Component::Manager,
        json!({"batch":batch,"status":status,"automatic":automatic,"force":force,"packages":packages}))?;
    result
}

fn prepare_batch<'a>(
    app: &App,
    targets: impl Iterator<Item = &'a App>,
    packages: &BTreeSet<String>,
    automatic: bool,
    force: bool,
    batch: i64,
) -> Result<V> {
    let db = app.db()?;
    let work = Workspace(app.state.join(format!("update-{batch}")));
    fs::create_dir(&work.0)?;
    let logs = app.update_log_dir(batch);
    fs::create_dir_all(&logs)?;
    let source = app.sources();
    let revision = app.revision();
    let mut plans = BTreeMap::new();
    let mut errors = BTreeMap::new();
    for name in packages {
        let result = (|| -> Result<Option<Vec<String>>> {
            ensure!(valid(name), "invalid package name");
            if automatic && !lilac::managed(&source.join(name))? {
                return Ok(None);
            }
            let mut plan = Vec::new();
            app.plan(&|n| source.join(n), name, &mut Vec::new(), &mut plan)?;
            Ok(Some(plan))
        })();
        match result {
            Ok(Some(plan)) => {
                plans.insert(name.clone(), plan);
            }
            Ok(None) => {}
            Err(e) => {
                errors.insert(name.clone(), format!("{e:#}"));
            }
        }
    }
    let names: Vec<_> = plans
        .values()
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let threads = app.config["update_threads"]
        .as_u64()
        .unwrap_or(4)
        .clamp(1, 32) as usize;
    let mut prepared = BTreeMap::new();
    let next = std::sync::atomic::AtomicUsize::new(0);
    thread::scope(|scope| {
        let (send, recv) = std::sync::mpsc::channel();
        for _ in 0..threads.min(names.len()) {
            let (send, names, next, source, logs, work) =
                (send.clone(), &names, &next, &source, &logs, &work.0);
            scope.spawn(move || {
                while let Some(name) =
                    names.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    let check = if automatic && app.config["check_updates"] == false {
                        VersionCheck::Disabled
                    } else if packages.contains(name) {
                        VersionCheck::Requested
                    } else {
                        VersionCheck::RequiredByHook
                    };
                    let result = prepare(app, source, work, logs, name, check);
                    if send.send((name.clone(), result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(send);
        for (name, result) in recv {
            match result {
                Ok(value) => {
                    prepared.insert(name, value);
                }
                Err(e) => {
                    errors.insert(name, format!("{e:#}"));
                }
            }
        }
    });
    for (name, update) in &prepared {
        let cache = app.state.join("prepared").join(&update.digest);
        if !cache.exists() {
            fs::create_dir_all(cache.parent().unwrap())?;
            let temp = work.0.join(".cache");
            copy_tree(&update.path, Some(&temp), &mut Sha256::new())?;
            fs::rename(temp, &cache)?;
        }
        db.execute(
            "insert into recipe_versions(batch,package,original,digest,upstream,version,git_sources,checked) values(?,?,?,?,?,?,?,coalesce(?,unixepoch()))",
            params![batch, name, update.original, update.digest, update.versions.to_string(), update.version,
                update.git_sources.as_ref().map(V::to_string), update.checked],
        )?;
    }
    let mut revisions = BTreeMap::new();
    for (name, update) in &prepared {
        if update.digest == update.original
            || !app.config["git_url"].is_string()
            || app.config["git_push"] != true
        {
            revisions.insert(name.clone(), revision.clone());
        } else {
            let pushed = (|| -> Result<String> {
                let rev = app.push_recipe(
                    revision
                        .as_deref()
                        .context("missing synchronized revision")?,
                    name,
                    &source.join(name),
                    &update.path,
                )?;
                refresh_source(app)?;
                Ok(rev)
            })();
            match pushed {
                Ok(rev) => {
                    revisions.insert(name.clone(), Some(rev));
                }
                Err(e) => {
                    errors.insert(name.clone(), format!("recipe push: {e:#}"));
                }
            }
        }
    }
    for (name, rev) in &revisions {
        db.execute(
            "update recipe_versions set revision=? where batch=? and package=?",
            params![rev, batch, name],
        )?;
    }
    let mut graph = json!({});
    for name in &names {
        let dir = prepared
            .get(name)
            .filter(|_| !errors.contains_key(name))
            .map_or_else(|| source.join(name), |p| p.path.clone());
        graph[name] = recipe(&dir)?["yaml"].clone();
    }
    let mut jobs = BTreeMap::new();
    for target in targets {
        let available: BTreeMap<_, _> = prepared
            .iter()
            .filter(|(n, _)| !errors.contains_key(*n))
            .collect();
        let result = target.queue_batch(
            batch, automatic, force, &plans, &available, &revisions, &graph,
        );
        jobs.insert(
            target.arch.clone(),
            match result {
                Ok(result) => result,
                Err(e) => json!({"error":format!("{e:#}")}),
            },
        );
    }
    for (name, error) in &errors {
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(logs.join(name_for_log(name)))?
            .write_all(format!("{error}\n").as_bytes())?;
    }
    Ok(json!({"id":batch,"jobs":jobs,"errors":errors}))
}

fn name_for_log(name: &str) -> &str {
    if valid(name) { name } else { "invalid-package" }
}

impl App {
    pub fn batches(&self, id: Option<i64>) -> Result<V> {
        let db = self.db()?;
        let mut query = db.prepare(
            "select b.id,b.created,b.automatic,r.force,r.status,r.finished,r.report
            from batches b left join batch_reports r on r.batch=b.id
            where ?1 is null or b.id=?1 order by b.id desc limit 100",
        )?;
        let mut rows = query.query([id])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let report = row
                .get::<_, Option<String>>(6)?
                .map(|value| serde_json::from_str::<V>(&value))
                .transpose()?;
            result.push(json!({
                "id":row.get::<_,i64>(0)?,
                "created":row.get::<_,i64>(1)?,
                "automatic":row.get::<_,bool>(2)?,
                "force":row.get::<_,Option<bool>>(3)?,
                "status":row.get::<_,Option<String>>(4)?.as_deref().unwrap_or("report_unavailable"),
                "finished":row.get::<_,Option<i64>>(5)?,
                "report":report
            }));
        }
        if id.is_some() {
            result.pop().context("batch not found")
        } else {
            Ok(json!(result))
        }
    }
}
