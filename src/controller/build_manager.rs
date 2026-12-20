use crate::updates::Preparation;
use crate::*;
use rusqlite::{OptionalExtension, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};

pub fn initialize(app: &App) -> Result<()> {
    app.db()?.execute_batch(
        "create table if not exists managed_jobs (
            job integer primary key, recipe text not null, fingerprint text not null, automatic integer not null,
            batch integer not null, publish_error text, publish_after integer not null default 0
         );
         create table if not exists job_inputs (
            job integer not null, dependency integer not null, base text not null, package text not null,
            runtime integer not null, primary key(job,base,package)
         );
         create index if not exists input_dependents on job_inputs(dependency,job);
         create table if not exists build_inputs (job integer primary key, manifest text not null, digest text not null);
         create table if not exists transport_retries (job integer primary key, retries integer not null, ready integer not null);
         create table if not exists worker_samples (worker text primary key, sample text not null, checked integer not null, slots integer not null);
         delete from worker_samples;
         create table if not exists build_runs (
            job integer primary key, worker text not null, started integer not null, elapsed real
         );"
    )?;
    Ok(())
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn queue_batch(
        &self,
        batch: i64,
        automatic: bool,
        force: bool,
        plans: &BTreeMap<String, Vec<String>>,
        prepared: &BTreeMap<&String, &Preparation>,
        revisions: &BTreeMap<String, Option<String>>,
        graph: &V,
    ) -> Result<V> {
        let mut queued = BTreeMap::<String, Option<i64>>::new();
        for name in plans.values().flatten().collect::<BTreeSet<_>>() {
            if !plans.contains_key(name)
                && let Some(previous) = self.latest_available(name)?
            {
                queued.insert(name.clone(), Some(previous));
            }
        }
        let mut result = BTreeMap::new();
        for (root, packages) in plans {
            let mut required = BTreeSet::new();
            let mut stack = vec![root.clone()];
            while let Some(name) = stack.pop() {
                if required.insert(name.clone()) && !queued.contains_key(&name) {
                    stack.extend(
                        local_inputs(&name, graph)?
                            .into_keys()
                            .map(|(base, _)| base),
                    );
                }
            }
            if let Some(missing) = required
                .iter()
                .find(|n| !queued.contains_key(*n) && !prepared.contains_key(n))
            {
                result.insert(
                    root,
                    json!({"skipped":"recipe update failed","package":missing}),
                );
                continue;
            }
            if let Some((package, error)) = required
                .iter()
                .filter(|n| !queued.contains_key(*n))
                .find_map(|n| {
                    arch_supported(&prepared[n].path, &self.arch)
                        .err()
                        .map(|e| (n, e))
                })
            {
                result.insert(root, json!({"skipped":format!("{package}: {error:#}")}));
                continue;
            }
            for name in packages.iter().filter(|n| required.contains(*n)) {
                if queued.contains_key(name) {
                    continue;
                }
                let inputs = local_inputs(name, graph)?;
                let dependencies = inputs
                    .iter()
                    .map(|((base, package), runtime)| {
                        (base, package, *runtime, queued.get(base).copied().flatten())
                    })
                    .collect::<Vec<_>>();
                if dependencies.iter().any(|(_, _, _, id)| id.is_none()) {
                    queued.insert(name.clone(), None);
                    continue;
                }
                let scheduled = self.queue_package(
                    batch,
                    name,
                    automatic,
                    force && plans.contains_key(name),
                    prepared[name],
                    &dependencies,
                    &revisions[name],
                )?;
                queued.insert(name.clone(), scheduled["id"].as_i64());
                if plans.contains_key(name) {
                    result.insert(name, scheduled);
                }
            }
            result
                .entry(root)
                .or_insert_with(|| json!({"skipped":"dependency unavailable"}));
        }
        Ok(json!(result))
    }

    fn latest_available(&self, name: &str) -> Result<Option<i64>> {
        let latest: Option<(i64, String)> = self
            .db()?
            .query_row(
                "select id,artifacts from jobs where name=? and status='success'
             and id not in (select job from trials) order by id desc limit 1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, raw)) = latest {
            let files: V = serde_json::from_str(&raw)?;
            let files = json!(
                files
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|a| a["source"] == name)
                    .collect::<Vec<_>>()
            );
            if self.artifacts_available(id, &files) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn queue_package(
        &self,
        batch: i64,
        package: &str,
        automatic: bool,
        force: bool,
        prep: &Preparation,
        dependencies: &[(&String, &String, bool, Option<i64>)],
        revision: &Option<String>,
    ) -> Result<V> {
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let refs = dependencies
            .iter()
            .map(|(base, package, _, dep)| json!([base, package, dep]))
            .collect::<Vec<_>>();
        let mut input = json!({
            "recipe_sha256":prep.digest,"pkgbuild_sha256":build::checksum(&prep.path.join("PKGBUILD"))?,
            "version":prep.version,"upstream":prep.versions,"architecture":self.arch,
            "builder":self.config["builder"],"environment":self.config["build_environment"],
            "prefix_map":self.config["prefix_map"],"profiles":self.config["profiles"],
            "rootfs":self.config["rootfs"],"mirror_dir":self.config["mirror_dir"],"plugin":self.config["plugin"],
            "dependency_jobs":refs,"hooks_prepared":prep.hooks_prepared
        });
        if let Some(url) = self.config["builder_service"]["url"].as_str() {
            input["builder_service"] = json!(url);
        }
        if let Some(pins) = prep.git_sources.as_ref()
            && pins.as_array().is_some_and(|pins| !pins.is_empty())
        {
            input["git_sources"] = pins.clone();
        }
        let digest = format!("{:x}", Sha256::digest(input.to_string()));
        if !force {
            let mut q = tx.prepare(
                "select j.id,j.status,j.artifacts,m.automatic,m.batch from jobs j join managed_jobs m on j.id=m.job
                 where j.name=?1 and m.fingerprint=?2 order by j.id desc limit 1"
            )?;
            let previous: Option<(i64, String, String, bool, i64)> = q
                .query_row(params![package, digest], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .optional()?;
            if let Some((id, status, files, previous_auto, previous_batch)) = previous {
                if status == "success"
                    && self.artifacts_available(id, &serde_json::from_str(&files)?)
                {
                    return Ok(json!({"id":id,"unchanged":true}));
                }
                if matches!(status.as_str(), "queued" | "running")
                    && (previous_auto == automatic || previous_batch == batch)
                {
                    return Ok(json!({"id":id,"existing":true}));
                }
                if status == "failed" && automatic && self.config["retry_failed"] != true {
                    return Ok(json!({"skipped":"previous build failed","previous":id}));
                }
                if status == "success" && self.config["rebuild_missing"] == false {
                    return Ok(json!({"skipped":"artifact missing","previous":id}));
                }
            } else if automatic && self.config["build_new"] == false && !tx.query_row(
                "select exists(select 1 from jobs where name=? and id not in (select job from trials))", [package], |r| r.get::<_,bool>(0)
            )? {
                return Ok(json!({"skipped":"new package"}));
            }
        }
        let mut recipe_hash = Sha256::new();
        recipe_hash.update(package);
        copy_tree(&prep.path, None, &mut recipe_hash)?;
        tx.execute(
            "insert into jobs(name,status,digest,plan) values(?,'queued',?,?)",
            params![
                package,
                format!("{:x}", recipe_hash.finalize()),
                json!([package]).to_string()
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "insert into managed_jobs(job,recipe,fingerprint,automatic,batch) values(?,?,?,?,?)",
            params![id, input.to_string(), digest, automatic, batch],
        )?;
        if let Some(rev) = revision {
            tx.execute("insert into revisions values(?,?)", params![id, rev])?;
        }
        for (base, pkg, runtime, dep) in dependencies {
            tx.execute(
                "insert into job_inputs values(?,?,?,?,?)",
                params![id, dep, base, pkg, runtime],
            )?;
        }
        let dir = self.reserve_job(id)?;
        copy_tree(
            &prep.path,
            Some(&dir.join("source").join(package)),
            &mut Sha256::new(),
        )?;
        tx.commit()?;
        Ok(json!({"id":id,"plan":[package]}))
    }
}

fn local_inputs(name: &str, graph: &V) -> Result<BTreeMap<(String, String), bool>> {
    let runtime = build::local_deps(name, graph, false)?;
    Ok(build::local_deps(name, graph, true)?
        .into_iter()
        .map(|dep| {
            let needed = runtime.contains(&dep);
            (dep, needed)
        })
        .collect())
}

fn arch_supported(path: &Path, arch: &str) -> Result<()> {
    let text = fs::read_to_string(path.join("PKGBUILD"))?;
    if let Some(line) = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("arch=("))
        && let Some((values, _)) = line.split_once(')')
        && !values.contains(['$', '`'])
    {
        ensure!(
            values
                .split_whitespace()
                .any(|value| matches!(value.trim_matches(['\'', '"']), "any")
                    || value.trim_matches(['\'', '"']) == arch),
            "unsupported architecture {arch}"
        );
    }
    Ok(())
}
