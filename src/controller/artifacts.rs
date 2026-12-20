use crate::*;
use rusqlite::OptionalExtension;
use std::collections::BTreeMap;

impl App {
    pub fn artifact_file(&self, id: i64, a: &V) -> Result<PathBuf> {
        let name = a["file"].as_str().context("missing artifact filename")?;
        ensure!(valid(name), "invalid artifact filename");
        let path = self.job(id).join("out").join(name);
        let metadata = path
            .symlink_metadata()
            .with_context(|| format!("missing artifact {id}/{name}"))?;
        ensure!(
            metadata.is_file()
                && a["size"].as_u64() == Some(metadata.len())
                && a["sha256"] == build::checksum(&path)?,
            "invalid artifact {id}/{name}"
        );
        Ok(path)
    }

    pub fn artifacts_available(&self, id: i64, artifacts: &V) -> bool {
        artifacts.as_array().is_some_and(|files| {
            !files.is_empty()
                && files
                    .iter()
                    .all(|entry| self.artifact_file(id, entry).is_ok())
        })
    }

    pub fn compare_artifacts(
        &self,
        db: &Connection,
        id: i64,
        files: &V,
        log: &fs::File,
    ) -> Result<()> {
        let previous: Option<(i64, String)> = db.query_row(
            "select old.id,old.artifacts from jobs old join jobs current on current.id=?1
             left join build_inputs older on older.job=old.id
             left join build_inputs newer on newer.job=current.id
             where old.id<>current.id and old.name=current.name and
               (older.digest=newer.digest or (older.digest is null and newer.digest is null and old.digest=current.digest))
             and old.status='success' and not exists(select 1 from trials where job in (old.id,current.id))
             order by old.id desc limit 1",
            [id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        if let Some((earlier, raw)) = previous {
            let manifest = |value: &V| {
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| {
                        Some((
                            a["file"].as_str()?.to_owned(),
                            a["sha256"].as_str()?.to_owned(),
                        ))
                    })
                    .collect::<BTreeMap<_, _>>()
            };
            let same = manifest(&serde_json::from_str(&raw)?) == manifest(files);
            writeln!(
                &*log,
                "artifact comparison with job {earlier}: {}",
                if same { "identical" } else { "different" }
            )?;
        }
        Ok(())
    }
}

impl App {
    pub fn stage_inputs(&self, id: i64, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        let db = self.db()?;
        let mut query = db.prepare(
            "select j.id,j.artifacts,i.base,i.package from job_inputs i
             join jobs j on j.id=i.dependency where i.job=? and j.status='success' order by i.base,i.package"
        )?;
        let mut rows = query.query([id])?;
        while let Some(row) = rows.next()? {
            let dependency: i64 = row.get(0)?;
            let artifacts: V = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let base: String = row.get(2)?;
            let pkg: String = row.get(3)?;
            let mut found = artifacts
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| a["source"] == base && a["pkgname"] == pkg);
            let a = found
                .next()
                .with_context(|| format!("job {dependency} did not produce {base}/{pkg}"))?;
            ensure!(found.next().is_none(), "ambiguous dependency {base}/{pkg}");
            let path = self.artifact_file(dependency, a)?;
            fs::copy(&path, dir.join(filename(&path)?))?;
        }
        Ok(())
    }
}
