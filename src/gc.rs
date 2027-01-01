use crate::*;
use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

/// Retention policy for Kiln repository state directories.
#[derive(Clone, Copy)]
pub struct RetentionPolicy {
    pub jobs_per_package: usize,
    pub releases: usize,
    pub sources: usize,
}

impl RetentionPolicy {
    pub fn from_config(cfg: &V) -> Self {
        let ret = &cfg["retention"];
        Self {
            jobs_per_package: ret["jobs_per_package"].as_u64().unwrap_or(20) as usize,
            releases: ret["releases"].as_u64().unwrap_or(5) as usize,
            sources: ret["sources"].as_u64().unwrap_or(10) as usize,
        }
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if meta.is_symlink() || meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        return fs::read_dir(path)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| dir_size(&e.path()))
            .sum();
    }
    0
}

impl App {
    /// Run safe garbage collection on this architecture target's jobs, mirrors, and (if primary) sources/prepared cache.
    pub fn gc(&self, primary: bool, dry_run: bool) -> Result<V> {
        let policy = RetentionPolicy::from_config(&self.config);
        let mut removed_jobs = Vec::new();
        let mut removed_releases = Vec::new();
        let mut removed_sources = Vec::new();
        let mut removed_prepared = Vec::new();
        let mut freed_bytes: u64 = 0;

        // 1. Identify protected job IDs: active jobs, latest N per package, published/active release jobs, and dependency inputs of active jobs.
        let mut keep_jobs = BTreeSet::<i64>::new();
        let db = self.db()?;
        {
            let mut q = db.prepare("select id,name,status,published from jobs order by id desc")?;
            let mut per_pkg = BTreeMap::<String, usize>::new();
            let mut latest_success = BTreeSet::<String>::new();
            let mut rows = q.query([])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let name: String = row.get(1)?;
                let status: String = row.get(2)?;
                let published: bool = row.get(3)?;
                let count = per_pkg.entry(name.clone()).or_insert(0);
                let active = matches!(status.as_str(), "queued" | "running" | "cancelling");
                let keep_latest_ok = status == "success" && latest_success.insert(name);
                if active || published || keep_latest_ok || *count < policy.jobs_per_package {
                    keep_jobs.insert(id);
                }
                *count += 1;
            }
        }
        // Protect dependency jobs referenced by any kept job.
        {
            let mut q = db.prepare("select job,dependency from job_inputs")?;
            let mut rows = q.query([])?;
            while let Some(row) = rows.next()? {
                let job: i64 = row.get(0)?;
                let dep: i64 = row.get(1)?;
                if keep_jobs.contains(&job) {
                    keep_jobs.insert(dep);
                }
            }
        }

        let jobs_dir = self.state.join("jobs");
        if jobs_dir.is_dir() {
            for entry in entries(&jobs_dir)? {
                let Ok(name) = filename(&entry) else {
                    continue;
                };
                let Ok(id) = name.parse::<i64>() else {
                    continue;
                };
                if !keep_jobs.contains(&id) {
                    let bytes = dir_size(&entry);
                    if !dry_run {
                        let _ = fs::remove_dir_all(&entry);
                    }
                    freed_bytes += bytes;
                    removed_jobs.push(id);
                }
            }
        }

        // 2. Prune old mirror generations while ALWAYS keeping mirror/current and the newest `policy.releases` generations.
        let mirror_dir = self.state.join("mirror");
        if mirror_dir.is_dir() && policy.releases > 0 {
            let current = fs::read_link(mirror_dir.join("current")).ok();
            let mut gens = Vec::new();
            for entry in entries(&mirror_dir)? {
                if !entry.is_dir() || entry.is_symlink() {
                    continue;
                }
                let Ok(name) = filename(&entry) else {
                    continue;
                };
                if let Some((id_str, ts_str)) = name.split_once('-')
                    && let (Ok(id), Ok(ts)) = (id_str.parse::<i64>(), ts_str.parse::<u128>())
                {
                    gens.push((ts, id, entry));
                }
            }
            gens.sort_by_key(|(ts, id, _)| (*ts, *id));
            let keep_from = gens.len().saturating_sub(policy.releases);
            for (_, _, path) in gens.into_iter().take(keep_from) {
                if current.as_ref() == Some(&path) {
                    continue;
                }
                let bytes = dir_size(&path);
                let label = filename(&path).unwrap_or("").to_owned();
                if !dry_run {
                    let _ = fs::remove_dir_all(&path);
                }
                freed_bytes += bytes;
                removed_releases.push(label);
            }
        }

        // 3. Primary-only: prune old Git source checkouts and unreferenced prepared recipe snapshots.
        if primary {
            let current_rev = self.revision();
            let sources_dir = self.state.join("sources");
            if sources_dir.is_dir() && policy.sources > 0 {
                let mut checkouts = Vec::new();
                for entry in entries(&sources_dir)? {
                    if !entry.is_dir() || entry.is_symlink() {
                        continue;
                    }
                    let rev = filename(&entry).unwrap_or("").to_owned();
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    checkouts.push((mtime, rev, entry));
                }
                checkouts.sort_by_key(|(m, _, _)| *m);
                let keep_from = checkouts.len().saturating_sub(policy.sources);
                for (_, rev, path) in checkouts.into_iter().take(keep_from) {
                    if current_rev.as_deref() == Some(rev.as_str()) {
                        continue;
                    }
                    let bytes = dir_size(&path);
                    if !dry_run {
                        let _ = fs::remove_dir_all(&path);
                    }
                    freed_bytes += bytes;
                    removed_sources.push(rev);
                }
            }

            let prepared_dir = self.state.join("prepared");
            if prepared_dir.is_dir() {
                let mut referenced = BTreeSet::<String>::new();
                if let Ok(mut q) = db.prepare(
                    "select distinct digest from recipe_versions where batch in (select max(batch) from recipe_versions group by package)",
                ) && let Ok(mut rows) = q.query([])
                {
                    while let Ok(Some(row)) = rows.next() {
                        if let Ok(d) = row.get::<_, String>(0) {
                            referenced.insert(d);
                        }
                    }
                }
                for entry in entries(&prepared_dir)? {
                    let digest = filename(&entry).unwrap_or("").to_owned();
                    if !referenced.contains(&digest) {
                        let bytes = dir_size(&entry);
                        if !dry_run {
                            let _ = fs::remove_dir_all(&entry);
                        }
                        freed_bytes += bytes;
                        removed_prepared.push(digest);
                    }
                }
            }
        }

        Ok(json!({
            "arch": self.arch,
            "dry_run": dry_run,
            "freed_bytes": freed_bytes,
            "removed_jobs": removed_jobs,
            "removed_releases": removed_releases,
            "removed_sources": removed_sources,
            "removed_prepared": removed_prepared,
        }))
    }
}

/// Garbage-collect unreferenced blobs and old jobs for a `kilnd` builder storage directory.
pub fn gc_builder_storage(
    storage: &Path,
    db_path: &Path,
    keep_jobs: usize,
    blobs_days: u64,
    dry_run: bool,
) -> Result<V> {
    let db = Connection::open(db_path)?;
    db.busy_timeout(Duration::from_secs(10))?;

    let mut keep_job_ids = BTreeSet::<i64>::new();
    let mut active_blobs = BTreeSet::<String>::new();

    {
        let mut q = db.prepare("select id,status,spec from builder_jobs order by id desc")?;
        let mut rows = q.query([])?;
        let mut kept_finished = 0usize;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let status: String = row.get(1)?;
            let spec_raw: String = row.get(2)?;
            let active = matches!(status.as_str(), "queued" | "running" | "cancelling");
            if active || kept_finished < keep_jobs {
                keep_job_ids.insert(id);
                if !active {
                    kept_finished += 1;
                }
                if let Ok(spec) = serde_json::from_str::<V>(&spec_raw) {
                    collect_spec_blobs(&spec, &mut active_blobs);
                }
            }
        }
    }

    let mut removed_jobs = Vec::new();
    let mut removed_blobs = Vec::new();
    let mut freed_bytes: u64 = 0;

    let jobs_dir = storage.join("jobs");
    if jobs_dir.is_dir() {
        for entry in entries(&jobs_dir)? {
            let Ok(name) = filename(&entry) else {
                continue;
            };
            let Ok(id) = name.parse::<i64>() else {
                continue;
            };
            if !keep_job_ids.contains(&id) {
                let bytes = dir_size(&entry);
                if !dry_run {
                    let _ = fs::remove_dir_all(&entry);
                }
                freed_bytes += bytes;
                removed_jobs.push(id);
            }
        }
    }

    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(blobs_days.saturating_mul(86400)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let blobs_dir = storage.join("blobs");
    if blobs_dir.is_dir() {
        // Serialize mtime checks and removal with publication and refresh of uploaded blobs.
        let blob_dir = fs::File::open(&blobs_dir)?;
        blob_dir.lock()?;
        for entry in entries(&blobs_dir)? {
            let Ok(name) = filename(&entry) else {
                continue;
            };
            if name.starts_with('.') || active_blobs.contains(name) {
                continue;
            }
            let Ok(meta) = entry.symlink_metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if blobs_days == 0 || mtime <= cutoff {
                let bytes = meta.len();
                if !dry_run {
                    let _ = fs::remove_file(&entry);
                }
                freed_bytes += bytes;
                removed_blobs.push(name.to_owned());
            }
        }
    }

    Ok(json!({
        "dry_run": dry_run,
        "freed_bytes": freed_bytes,
        "removed_jobs": removed_jobs,
        "removed_blobs": removed_blobs,
    }))
}

fn collect_spec_blobs(spec: &V, out: &mut BTreeSet<String>) {
    if let Some(h) = spec["pkgbuild"].as_str() {
        out.insert(h.to_owned());
    }
    for file in spec["files"].as_array().into_iter().flatten() {
        if let Some(h) = file["sha256"].as_str() {
            out.insert(h.to_owned());
        }
    }
    for dep in spec["dependencies"].as_array().into_iter().flatten() {
        if let Some(h) = dep["sha256"].as_str() {
            out.insert(h.to_owned());
        }
    }
}
