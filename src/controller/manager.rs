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

#[derive(Debug, Clone)]
pub(crate) struct CronSpec {
    minute: u64,
    hour: u32,
    dom: u32,
    dom_any: bool,
    month: u16,
    dow: u8,
    dow_any: bool,
}

fn parse_cron_field(field: &str, min: u32, max: u32, wrap_seven: bool) -> Result<(u64, bool)> {
    ensure!(!field.is_empty(), "empty cron field");
    let mut mask = 0u64;
    let mut any = false;
    for part in field.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let st: u32 = s.parse().context("invalid cron step")?;
                ensure!(st >= 1, "cron step must be >= 1");
                (r, st)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            if step == 1 {
                any = true;
            }
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a: u32 = a.parse().context("invalid cron range start")?;
            let b: u32 = b.parse().context("invalid cron range end")?;
            ensure!(a >= min && b <= max && a <= b, "cron range out of bounds");
            (a, b)
        } else {
            let v: u32 = range_part.parse().context("invalid cron value")?;
            let hi = if wrap_seven { max.max(7) } else { max };
            ensure!(v >= min && v <= hi, "cron value out of bounds");
            (v, if part.contains('/') { max } else { v })
        };
        for cur in (start..=end).step_by(step as usize) {
            let bit = if wrap_seven && cur == 7 { 0 } else { cur };
            mask |= 1u64 << bit;
        }
    }
    ensure!(mask != 0, "cron field matched no values");
    Ok((mask, any))
}

pub(crate) fn parse_cron(expr: &str) -> Result<CronSpec> {
    let fields: Vec<_> = expr.split_whitespace().collect();
    ensure!(
        fields.len() == 5,
        "cron schedule must have 5 fields: min hour dom month dow"
    );
    let (minute, _) = parse_cron_field(fields[0], 0, 59, false)?;
    let (hour, _) = parse_cron_field(fields[1], 0, 23, false)?;
    let (dom, dom_any) = parse_cron_field(fields[2], 1, 31, false)?;
    let (month, _) = parse_cron_field(fields[3], 1, 12, false)?;
    let (dow, dow_any) = parse_cron_field(fields[4], 0, 7, true)?;
    let spec = CronSpec {
        minute,
        hour: hour as u32,
        dom: dom as u32,
        dom_any,
        month: month as u16,
        dow: dow as u8,
        dow_any,
    };
    ensure!(
        spec.has_reachable_day(),
        "cron schedule never matches any calendar date: {expr}"
    );
    Ok(spec)
}

// Howard Hinnant's civil_from_days: converts days since 1970-01-01 to (year, month 1..=12, day 1..=31).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

impl CronSpec {
    fn has_reachable_day(&self) -> bool {
        if !self.dom_any && !self.dow_any {
            // When both dom and dow are restricted, cron matches on either,
            // and every month contains all seven weekdays.
            return true;
        }
        const MAX_DAYS: [u32; 13] = [0, 31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        (1..=12).any(|month| {
            (self.month & (1u16 << month)) != 0
                && (1..=MAX_DAYS[month as usize]).any(|day| (self.dom & (1u32 << day)) != 0)
        })
    }

    fn matches_day(&self, days: i64) -> bool {
        let (_, month, day) = civil_from_days(days);
        if (self.month & (1u16 << month)) == 0 {
            return false;
        }
        // 1970-01-01 was Thursday (4); Sunday = 0.
        let dow = (days + 4).rem_euclid(7) as u32;
        let dom_ok = (self.dom & (1u32 << day)) != 0;
        let dow_ok = (self.dow & (1u8 << dow)) != 0;
        if !self.dom_any && !self.dow_any {
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        }
    }

    pub(crate) fn next_delay_secs(&self, now_unix: i64, tz_offset_secs: i64) -> Option<u64> {
        let now_local = now_unix + tz_offset_secs;
        let first_minute = now_local.div_euclid(60) + 1;
        let first_day = first_minute.div_euclid(1_440);
        // Feb 29 has the longest gap: eight years across a non-leap century.
        // A restricted weekday can also match independently of the day of month.
        for day in first_day..=first_day + 8 * 366 {
            if !self.matches_day(day) {
                continue;
            }
            let day_start = day * 1_440;
            let start = (first_minute - day_start).max(0);
            for minute in start..1_440 {
                if self.hour & (1u32 << (minute / 60)) != 0
                    && self.minute & (1u64 << (minute % 60)) != 0
                {
                    return Some(((day_start + minute) * 60 - now_local) as u64);
                }
            }
        }
        None
    }
}

pub(crate) fn schedule_clock() -> (i64, i64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    (now, local_tz_offset_secs())
}

fn local_tz_offset_secs() -> i64 {
    let Ok(out) = Command::new("date").arg("+%z").output() else {
        return 0;
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let s = s.trim();
    if s.len() != 5 {
        return 0;
    }
    let sign = match &s[0..1] {
        "+" => 1i64,
        "-" => -1i64,
        _ => return 0,
    };
    let Ok(hh) = s[1..3].parse::<i64>() else {
        return 0;
    };
    let Ok(mm) = s[3..5].parse::<i64>() else {
        return 0;
    };
    sign * (hh * 3600 + mm * 60)
}

pub(crate) fn configured_schedule(config: &V) -> Option<&str> {
    config["schedule"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn next_schedule_delay(app: &App, spec: &CronSpec, expr: &str, now: i64, tz: i64) -> Option<u64> {
    if let Some(wait) = spec.next_delay_secs(now, tz) {
        return Some(wait);
    }
    let error = format!("cron schedule '{expr}' has no upcoming run time; stopping scheduler");
    let _ = app.service_event(
        logs::Component::Manager,
        json!({
            "event": "scheduled_stopped",
            "schedule": expr,
            "error": error,
        }),
    );
    eprintln!("kiln manager ({}): {error}", app.name);
    None
}

pub fn start(apps: &[Arc<App>]) -> Result<()> {
    let primary = &apps[0];
    initialize_updates(primary)?;
    if let Some(expr) = configured_schedule(&primary.config) {
        let spec = parse_cron(expr)?;
        let expr = expr.to_owned();
        let apps = apps.to_vec();
        thread::spawn(move || {
            loop {
                let (now, tz) = schedule_clock();
                let Some(wait) = next_schedule_delay(&apps[0], &spec, &expr, now, tz) else {
                    break;
                };
                let _ = apps[0].service_event(
                    logs::Component::Manager,
                    json!({"event":"scheduled_next","schedule":expr,"sleep_seconds":wait,"next_run":now + wait as i64}),
                );
                thread::sleep(Duration::from_secs(wait));
                if let Err(e) = sync(&apps, true) {
                    let _ = apps[0].service_event(
                        logs::Component::Manager,
                        json!({"event":"scheduled_update_failed","error":format!("{e:#}")}),
                    );
                }
            }
        });
    } else if let Some(seconds) = primary.config["interval"].as_u64().filter(|s| *s >= 60) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_staggered_every_four_hours_matches_expected_local_slots() -> Result<()> {
        let spec = parse_cron("0 2-23/4 * * *")?;
        let cst = 8 * 3600; // UTC+8
        // 2026-12-27 00:45:00 CST = 2026-12-26 16:45:00 UTC
        // Next match should be 2026-12-27 02:00:00 CST (+75 min = 4500 s)
        let days_2026_12_26 = 20_813i64; // 1970-01-01 -> 2026-12-26
        assert_eq!(civil_from_days(days_2026_12_26), (2026, 12, 26));
        let now_utc = days_2026_12_26 * 86_400 + 16 * 3600 + 45 * 60;
        assert_eq!(spec.next_delay_secs(now_utc, cst), Some(75 * 60));

        // Exactly at 02:00:00 CST -> next match must be 06:00:00 CST (+4h = 14400 s)
        let at_0200 = now_utc + 75 * 60;
        assert_eq!(spec.next_delay_secs(at_0200, cst), Some(4 * 3600));

        assert!(parse_cron("0 25 * * *").is_err());
        assert!(parse_cron("* * *").is_err());
        Ok(())
    }

    #[test]
    fn cron_reaches_leap_days_beyond_one_year() -> Result<()> {
        let spec = parse_cron("0 0 29 2 *")?;
        let dec_2026 = 1_798_675_200; // 2026-12-31 00:00 UTC
        let feb_2028 = 1_835_395_200; // 2028-02-29 00:00 UTC
        assert_eq!(
            spec.next_delay_secs(dec_2026, 0),
            Some(feb_2028 - dec_2026 as u64)
        );

        let feb_2096 = 3_981_312_000; // 2096-02-29 00:00 UTC
        let feb_2104 = 4_233_686_400; // 2104-02-29 00:00 UTC
        assert_eq!(
            spec.next_delay_secs(feb_2096, 0),
            Some(feb_2104 - feb_2096 as u64)
        );
        Ok(())
    }

    #[test]
    fn cron_impossible_day_can_still_match_a_restricted_weekday() -> Result<()> {
        let feb_6 = 1_801_872_000; // Saturday, 2027-02-06 00:00 UTC
        assert_eq!(
            parse_cron("0 0 31 2 7")?.next_delay_secs(feb_6, 0),
            Some(86_400)
        );
        assert_eq!(
            parse_cron("1/4294967295 0 * * *")?.next_delay_secs(feb_6, 0),
            Some(60)
        );
        assert!(
            parse_cron("0 0 31 1,2 *")?
                .next_delay_secs(feb_6, 0)
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn cron_rejects_unreachable_calendar_dates() {
        for expr in [
            "0 0 31 2 *",
            "0 0 30 2 *",
            "0 0 31 4 *",
            "0 0 31 4,6,9,11 *",
            "0 0 30-31 2 *",
        ] {
            let err =
                parse_cron(expr).expect_err(&format!("expected unreachable cron '{expr}' to fail"));
            assert!(
                err.to_string().contains("never matches"),
                "expected clear reachability error for '{expr}', got: {err:#}"
            );
        }
    }

    #[test]
    fn scheduler_logs_error_instead_of_silently_stopping_when_no_next_run() -> Result<()> {
        let state = std::env::temp_dir().join(format!(
            "kiln-cron-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fs::create_dir_all(&state)?;
        let _cleanup = Cleanup(state.clone());
        let app = App {
            root: state.clone(),
            source_state: state.clone(),
            state: state.clone(),
            config_path: PathBuf::new(),
            config: json!({}),
            token: String::new(),
            agent: String::new(),
            reader: String::new(),
            arch: "x86_64".into(),
            name: "cron-test".into(),
            publish_lock: Default::default(),
            source_locks: Default::default(),
        };
        let unreachable = CronSpec {
            minute: 1,
            hour: 1,
            dom: 1u32 << 31,
            dom_any: false,
            month: 1u16 << 2,
            dow: 0x7f,
            dow_any: true,
        };
        assert_eq!(
            next_schedule_delay(&app, &unreachable, "0 0 31 2 *", 1_801_872_000, 0),
            None
        );
        let log_text = fs::read_to_string(app.service_log_path(logs::Component::Manager))?;
        assert!(
            log_text.contains("scheduled_stopped") && log_text.contains("no upcoming run time"),
            "expected explicit error log entry, got: {log_text}"
        );
        Ok(())
    }
}
