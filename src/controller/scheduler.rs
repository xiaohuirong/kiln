use crate::*;
use rusqlite::OptionalExtension;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

struct Worker {
    id: String,
    app: Arc<App>,
    sample: Arc<std::sync::RwLock<V>>,
}

impl App {
    pub fn start(self: &Arc<Self>, primary: &Arc<Self>) -> Result<()> {
        let mut workers = Vec::new();
        if let Some(pool) = self.config.get("worker_pool") {
            for (id, entry) in pool.as_object().context("worker_pool must be a table")? {
                ensure!(valid(id) && entry.is_object(), "invalid worker {id}");
                let mut app = (**self).clone();
                let cfg = app.config.as_object_mut().unwrap();
                for (key, value) in entry.as_object().unwrap() {
                    ensure!(
                        matches!(
                            key.as_str(),
                            "node"
                                | "user_worker"
                                | "daemon_worker"
                                | "worker_config"
                                | "workers"
                                | "min_memory_mb"
                                | "max_load"
                                | "rootfs"
                                | "mirror_dir"
                                | "profiles"
                                | "prefix_map"
                                | "timeout"
                        ),
                        "invalid worker option {key}"
                    );
                    cfg.insert(key.clone(), value.clone());
                }
                if app.config["daemon_worker"] == true {
                    app.config["workers"] = json!(1);
                }
                workers.push(Worker {
                    id: id.clone(),
                    app: Arc::new(app),
                    sample: Default::default(),
                });
            }
            ensure!(!workers.is_empty(), "empty worker pool");
        } else {
            let mut app = (**self).clone();
            if app.config["daemon_worker"] == true {
                app.config["workers"] = json!(1);
            }
            workers.push(Worker {
                id: if self.config["builder_service"].is_object() {
                    "builder-service".into()
                } else {
                    self.config["node"].as_str().unwrap_or("local").to_owned()
                },
                app: Arc::new(app),
                sample: Default::default(),
            });
        }
        let interval = Duration::from_secs(
            self.config["scheduler"]["sample_interval"]
                .as_u64()
                .unwrap_or(30)
                .max(5),
        );
        for worker in &workers {
            worker.monitor(interval);
        }
        let log = self.service_log(logs::Component::Scheduler)?;
        let app = self.clone();
        let primary = primary.clone();
        thread::spawn(move || {
            loop {
                match dispatch(&app, &primary, &workers, &log) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => {
                        let _ = writeln!(&log, "{}", json!({"error":format!("{e:#}")}));
                    }
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
        self.start_publisher()
    }
}

impl Worker {
    fn monitor(&self, interval: Duration) {
        let app = self.app.clone();
        let data = self.sample.clone();
        let name = self.id.clone();
        thread::spawn(move || {
            loop {
                let sample = if app.config["builder_service"].is_object() {
                    app.builder_status()
                        .unwrap_or_else(|e| json!({"online":false,"error":e.to_string()}))
                } else {
                    app.ssh_node().map_or_else(nodes::sample, |node| {
                        app.remote_sample(node)
                            .unwrap_or_else(|e| json!({"online":false,"error":e.to_string()}))
                    })
                };
                if let Ok(mut value) = data.write() {
                    *value = sample.clone();
                }
                if let Ok(db) = app.db() {
                    let _ = db.execute(
                        "insert or replace into worker_samples values(?,?,unixepoch(),?)",
                        params![name, sample.to_string(), app.workers()],
                    );
                }
                thread::sleep(interval);
            }
        });
    }
}

fn dispatch(
    app: &Arc<App>,
    primary: &Arc<App>,
    workers: &[Worker],
    log: &fs::File,
) -> Result<bool> {
    let mut db = app.db()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let paused: bool = tx.query_row("select paused from node", [], |r| r.get(0))?;
    if paused {
        return Ok(false);
    }
    let skipped = tx.execute(
        "update jobs as j set status='skipped',finished=unixepoch(),error=(
            select 'dependency job #' || d.id || ' (' || d.name || ') ' || d.status
            from job_inputs i join jobs d on d.id=i.dependency where i.job=j.id
            and d.status not in ('queued','running','cancelling','success') order by d.id limit 1
         ) where j.status='queued' and exists(
             select 1 from job_inputs i join jobs d on d.id=i.dependency where i.job=j.id
             and d.status not in ('queued','running','cancelling','success')
         )",
        [],
    )?;
    if skipped > 0 {
        tx.commit()?;
        writeln!(&*log, "{}", json!({"skipped_dependencies":skipped}))?;
        return Ok(true);
    }
    let queued = {
        let mut q =
            tx.prepare("select id,name from jobs where status='queued' order by id desc")?;
        q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if queued.is_empty() {
        return Ok(false);
    }
    let running = {
        let mut q = tx.prepare(
            "select r.worker,j.name,unixepoch()-r.started from build_runs r join jobs j on j.id=r.job
             where j.status in ('running','cancelling')"
        )?;
        q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let history = {
        let mut q = tx.prepare(
            "select name,worker,avg(elapsed) from (
                select j.name,r.worker,r.elapsed,row_number() over(partition by j.name,r.worker order by r.job desc) recent
                from build_runs r join jobs j on j.id=r.job where j.status='success' and r.elapsed is not null
             ) where recent<=8 group by name,worker"
        )?;
        q.query_map([], |r| {
            Ok((
                (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                r.get::<_, f64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
    };
    let typical = history.values().copied().sum::<f64>() / history.len().max(1) as f64;
    let baseline = app.config["scheduler"]["default_seconds"]
        .as_f64()
        .unwrap_or(60.)
        .max(1.);
    let exploration = app.config["scheduler"]["exploration_factor"]
        .as_f64()
        .unwrap_or(0.65)
        .clamp(0.1, 1.0);
    let estimate = |package: &str, worker: &str| {
        let own = history
            .iter()
            .filter(|((name, _), _)| name == package)
            .map(|(_, seconds)| *seconds)
            .min_by(f64::total_cmp)
            .unwrap_or(typical.max(baseline));
        let key = (package.to_owned(), worker.to_owned());
        history
            .get(&key)
            .map_or((own * exploration, true), |value| (*value, false))
    };
    let edges = {
        let mut q = tx.prepare("select distinct i.job,i.dependency from job_inputs i join jobs j on j.id=i.job
            join jobs d on d.id=i.dependency where j.status='queued' and d.status in ('queued','running','cancelling')")?;
        q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut requirements = BTreeMap::<i64, Vec<i64>>::new();
    for (job, dependency) in edges {
        requirements.entry(job).or_default().push(dependency);
    }
    let mut rank = BTreeMap::<i64, f64>::new();
    for (id, name) in &queued {
        let priority = rank.get(id).copied().unwrap_or(0.)
            + workers
                .iter()
                .map(|w| estimate(name, &w.id).0)
                .min_by(f64::total_cmp)
                .unwrap_or(baseline);
        rank.insert(*id, priority);
        for dep in requirements.get(id).into_iter().flatten() {
            let score = rank.entry(*dep).or_default();
            *score = score.max(priority);
        }
    }
    let delayed = {
        let mut query = tx.prepare("select job from transport_retries where ready>unixepoch()")?;
        query
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<BTreeSet<_>>>()?
    };
    let mut ready = queued
        .iter()
        .filter(|(id, _)| !requirements.contains_key(id) && !delayed.contains(id))
        .collect::<Vec<_>>();
    ready.sort_by(|a, b| rank[&b.0].total_cmp(&rank[&a.0]).then(a.0.cmp(&b.0)));
    for (id, name) in ready {
        let mut candidates = Vec::new();
        let mut available = Vec::new();
        let mut soonest = f64::INFINITY;
        let yaml = recipe(&app.job(*id).join("source").join(name))?["yaml"].clone();
        for worker in workers {
            let sample = worker
                .sample
                .read()
                .map_err(|_| anyhow::anyhow!("worker sample unavailable"))?;
            let active = running
                .iter()
                .filter(|(w, _, _)| w == &worker.id)
                .collect::<Vec<_>>();
            let (seconds, unknown) = estimate(name, &worker.id);
            let min_memory = worker.app.config["min_memory_mb"].as_u64().unwrap_or(0);
            let max_load = worker.app.config["max_load"].as_f64();
            let profile = lilac::profile(&worker.app.config, &yaml, &worker.app.arch);
            let reason = if sample["online"] != true || !sample["blocked"].is_null() {
                Some("offline_or_blocked")
            } else if sample["available"].as_u64().unwrap_or(0) < min_memory
                || max_load.is_some_and(|max| sample["load"].as_f64().is_none_or(|load| load > max))
            {
                Some("resource_limit")
            } else if worker.app.arch_build()
                && !profile.as_ref().is_ok_and(|prefix| {
                    prefix == &format!("extra-{}", app.arch)
                        || worker.app.allowed("profiles", prefix)
                })
            {
                Some("unsupported_profile")
            } else if active.len() >= worker.app.workers() as usize {
                Some("slots_full")
            } else if workers.len() > 1
                && unknown
                && !active.is_empty()
                && !history.keys().any(|(_, id)| id == &worker.id)
            {
                Some("exploration_slot_full")
            } else {
                None
            };
            let load_factor = app.config["scheduler"]["load_weight"]
                .as_f64()
                .unwrap_or(0.15)
                .max(0.);
            let score = seconds * (1. + load_factor * sample["load"].as_f64().unwrap_or(0.));
            let wait = match reason {
                None => Some(0.),
                Some("slots_full" | "exploration_slot_full") => active
                    .iter()
                    .map(|(_, pkg, elapsed)| (estimate(pkg, &worker.id).0 - elapsed).max(0.1))
                    .min_by(f64::total_cmp),
                _ => None,
            };
            if let Some(wait) = wait {
                soonest = soonest.min(wait + score);
            }
            candidates.push(json!({"worker":worker.id,"eligible":reason.is_none(),"reason":reason,
                "estimated_seconds":seconds,"score":score,"estimated_wait_seconds":wait,
                "estimated_finish_seconds":wait.map(|wait|wait+score),"exploration":unknown,"slots_used":active.len()}));
            if reason.is_none() {
                available.push((worker, score));
            }
        }
        let Some((worker, finish)) = available
            .into_iter()
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
        else {
            continue;
        };
        let tolerance = app.config["scheduler"]["wait_tolerance_seconds"]
            .as_f64()
            .unwrap_or(10.)
            .max(0.);
        if finish > soonest + tolerance {
            continue;
        }
        tx.execute("update jobs set status='running' where id=?", [id])?;
        tx.execute(
            "insert or replace into build_runs values(?,?,unixepoch(),null)",
            params![id, worker.id],
        )?;
        tx.commit()?;
        writeln!(
            &*log,
            "{}",
            json!({"job":id,"package":name,"worker":worker.id,"critical_path":rank[id],"candidates":candidates})
        )?;
        let executor = worker.app.clone();
        let primary = primary.clone();
        let app_for_trigger = app.clone();
        let id = *id;
        thread::spawn(move || {
            if let Err(e) = execute(&executor, &primary, &app_for_trigger, id) {
                if let Ok(db) = executor.db() {
                    let _ = db.execute("update jobs set status='failed',error=?,finished=unixepoch() where id=? and status='running'",
                        params![format!("{e:#}"),id]);
                }
                eprintln!("worker {} job {id}: {e:#}", executor.arch);
            }
        });
        return Ok(true);
    }
    Ok(false)
}

fn execute(app: &App, primary: &App, target: &App, id: i64) -> Result<()> {
    let clock = Instant::now();
    let result = fs::File::options()
        .append(true)
        .create(true)
        .open(app.job(id).join("log"))
        .map_err(anyhow::Error::from)
        .and_then(|log| {
            app.record_inputs(id)?;
            app.build(id, &log)
        });
    if result
        .as_ref()
        .is_err_and(|e| e.downcast_ref::<remote::TransportError>().is_some())
        && app.retry_transport(id)?
    {
        return Ok(());
    }
    let (status, error, files) = match result {
        Ok(files) => ("success", String::new(), files),
        Err(e) => ("failed", format!("{e:#}"), json!([])),
    };
    let mut db = app.db()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if status == "success" {
        let log = fs::File::options()
            .append(true)
            .open(app.job(id).join("log"))?;
        app.compare_artifacts(&tx, id, &files, &log)?;
    }
    let status: String = tx.query_row(
        "update jobs set status=case when status='cancelling' then 'cancelled' else ? end,error=?,artifacts=?,finished=unixepoch()
         where id=? returning status", params![status,error,files.to_string(),id], |r| r.get(0)
    )?;
    tx.execute(
        "update build_runs set elapsed=? where job=?",
        params![clock.elapsed().as_secs_f64(), id],
    )?;
    tx.commit()?;
    let mut log = app.service_log(logs::Component::Scheduler)?;
    writeln!(
        log,
        "{}",
        json!({"job":id,"status":status,"elapsed_seconds":clock.elapsed().as_secs_f64()})
    )?;
    if status == "success" && target.config["rebuild_dependents"] == true {
        manager::follow_build(primary, target, id)?;
    }
    Ok(())
}

impl App {
    fn retry_transport(&self, id: i64) -> Result<bool> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let tries: i64 = tx
            .query_row(
                "select coalesce((select retries from transport_retries where job=?1),0)
             from managed_jobs m join jobs j on m.job=j.id where m.job=?1 and j.status='running'",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(-1);
        let limit = self.config["scheduler"]["transport_retries"]
            .as_u64()
            .unwrap_or(1)
            .min(5) as i64;
        if tries < 0 || tries >= limit {
            return Ok(false);
        }
        let dir = self.job(id);
        let attempt = dir.join(format!("transport-attempt-{}", tries + 1));
        fs::create_dir(&attempt)?;
        for name in ["out", "work", "deps"] {
            let path = dir.join(name);
            if path.exists() {
                fs::rename(path, attempt.join(name))?;
            }
        }
        tx.execute(
            "insert or replace into transport_retries values(?,?,unixepoch()+?)",
            params![id, tries + 1, 5_i64 << tries],
        )?;
        tx.execute(
            "update jobs set status='queued',error='SSH transport retry pending' where id=?",
            [id],
        )?;
        tx.commit()?;
        let mut log = fs::File::options().append(true).open(dir.join("log"))?;
        writeln!(log, "SSH connection failed; queued retry {}", tries + 1)?;
        Ok(true)
    }

    fn record_inputs(&self, job: i64) -> Result<()> {
        let db = self.db()?;
        let input: Option<String> = db
            .query_row("select recipe from managed_jobs where job=?", [job], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(input) = input else {
            return Ok(());
        };
        let mut input: V = serde_json::from_str(&input)?;
        let mut archives = Vec::new();
        let mut seen = BTreeSet::new();
        let mut q = db.prepare("select i.dependency,i.base,i.package,j.artifacts from job_inputs i join jobs j on j.id=i.dependency
            where i.job=? and j.status='success' order by i.base,i.package")?;
        let mut rows = q.query([job])?;
        while let Some(r) = rows.next()? {
            let job: i64 = r.get(0)?;
            let base: String = r.get(1)?;
            let package: String = r.get(2)?;
            let manifest: V = serde_json::from_str(&r.get::<_, String>(3)?)?;
            let include =
                |a: &&V| a["source"] == base && (a["pkgname"] == package || !self.arch_build());
            let mut found = false;
            for a in manifest.as_array().into_iter().flatten().filter(include) {
                found = true;
                self.artifact_file(job, a)?;
                if seen.insert((base.clone(), a["file"].to_string())) {
                    archives.push(json!({"base":base,"package":a["pkgname"],"version":a["pkgver"],"file":a["file"],"sha256":a["sha256"]}));
                }
            }
            ensure!(
                found,
                "dependency job {job} did not produce {base}/{package}"
            );
        }
        input
            .as_object_mut()
            .context("invalid input record")?
            .remove("dependency_jobs");
        let mut input = json!({"recipe":input,"dependencies":archives,"executor": {
            "rootfs":self.config["rootfs"],"mirror_dir":self.config["mirror_dir"],"profiles":self.config["profiles"],
            "prefix_map":self.config["prefix_map"],"version":env!("CARGO_PKG_VERSION")
        }});
        if let Some(url) = self.config["builder_service"]["url"].as_str() {
            input["executor"]["builder_service"] = json!(url);
        }
        let input = input.to_string();
        let digest = format!("{:x}", Sha256::digest(&input));
        db.execute(
            "insert or replace into build_inputs values(?,?,?)",
            params![job, input, digest],
        )?;
        Ok(())
    }
}
