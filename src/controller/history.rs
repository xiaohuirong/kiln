use crate::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};

pub fn recipe_version(path: &Path) -> Option<String> {
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(128 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    let literal = |key: &str| {
        let mut values = text.lines().filter_map(|line| line.strip_prefix(key));
        let value = values.next()?.trim_end();
        if values.next().is_some() {
            return None;
        }
        let value = value
            .strip_prefix('\'')
            .and_then(|v| v.strip_suffix('\''))
            .or_else(|| value.strip_prefix('"').and_then(|v| v.strip_suffix('"')))
            .unwrap_or(value);
        (!value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-~".contains(&b)))
        .then_some(value)
    };
    let (version, release) = (literal("pkgver=")?, literal("pkgrel=")?);
    if text.lines().any(|line| line.starts_with("epoch=")) {
        let epoch = literal("epoch=")?.parse::<u64>().ok()?;
        if epoch != 0 {
            return Some(format!("{epoch}:{version}-{release}"));
        }
    }
    Some(format!("{version}-{release}"))
}

impl App {
    pub fn build_packages(&self) -> Result<V> {
        let c = self.db()?;
        let mut q = c.prepare(
            "select j.name,j.status,s.total from
             (select name,max(id) latest,count(*) total from jobs group by name) s
             join jobs j on j.id=s.latest order by j.id desc",
        )?;
        let packages = q
            .query_map([], |r| {
                Ok(json!({
                    "name":r.get::<_,String>(0)?,"status":r.get::<_,String>(1)?,
                    "count":r.get::<_,i64>(2)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut q = c.prepare("select pkg,count(*) from history group by pkg order by pkg")?;
        let archive = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        Ok(
            json!({"repo":self.name,"arch":self.arch,"builder":self.config["builder"],"packages":packages,"archive":archive}),
        )
    }
    pub fn package_builds(&self, name: &str, before: i64) -> Result<V> {
        ensure!(valid(name) && before >= 0, "invalid build history request");
        let db = self.db()?;
        let mut q = db.prepare(
            "select id,status,created,finished,artifacts,exists(select 1 from trials where job=jobs.id)
             from jobs where name=?1 and id<?2 order by id desc limit 21",
        )?;
        let mut rows = q.query(params![name, if before == 0 { i64::MAX } else { before }])?;
        let mut builds = Vec::new();
        let mut next = None;
        while let Some(row) = rows.next()? {
            if builds.len() == 20 {
                next = builds.last().and_then(|j: &V| j["id"].as_i64());
                break;
            }
            let id = row.get::<_, i64>(0)?;
            let artifacts: V = serde_json::from_str(&row.get::<_, String>(4)?)?;
            let mut versions: BTreeSet<_> = artifacts
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| a["source"] == name)
                .filter_map(|a| {
                    a["pkgver"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                })
                .collect();
            let mut from_recipe = false;
            if versions.is_empty()
                && let Some(version) =
                    recipe_version(&self.job(id).join("source").join(name).join("PKGBUILD"))
            {
                versions.insert(version);
                from_recipe = true;
            }
            builds.push(json!({
                "id":id,"status":row.get::<_,String>(1)?,"created":row.get::<_,i64>(2)?,
                "finished":row.get::<_,Option<i64>>(3)?,"trial":row.get::<_,bool>(5)?,
                "versions":versions,"recipe_version":from_recipe
            }));
        }
        Ok(json!({"builds":builds,"next":next}))
    }
    pub fn import_history(&self) -> Result<()> {
        let mut db = self.db()?;
        db.execute_batch("create table if not exists history(id integer primary key,pkg text not null,record text not null);create index if not exists by_package on history(pkg,id);")?;
        if let Some(path) = self.config["history"].as_str() {
            let file = BufReader::new(fs::File::open(path)?);
            let tx = db.transaction()?;
            {
                let mut insert = tx.prepare("insert or ignore into history values(?,?,?)")?;
                for row in file.lines() {
                    let row = row?;
                    let v: V = serde_json::from_str(&row)?;
                    insert.execute(params![
                        v["id"].as_i64().context("missing historical id")?,
                        v["pkgbase"]
                            .as_str()
                            .context("missing historical package")?,
                        row
                    ])?;
                }
            }
            tx.commit()?;
        }
        Ok(())
    }
    pub fn history(&self, before: i64, n: Option<&str>) -> Result<V> {
        let c = self.db()?;
        let count = c.query_row(
            "select count(*) from history where ?1 is null or pkg=?1",
            [n],
            |r| r.get::<_, i64>(0),
        )?;
        let mut q=c.prepare("select id,record from history where (?1 is null or pkg=?1) and id<?2 order by id desc limit 101")?;
        let mut rows = q
            .query_map(
                params![n, if before == 0 { i64::MAX } else { before }],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let next = if rows.len() > 100 {
            rows.pop();
            rows.last().map(|(id, _)| *id)
        } else {
            None
        };
        let records = rows
            .into_iter()
            .map(|(_, record)| serde_json::from_str::<V>(&record))
            .collect::<serde_json::Result<Vec<_>>>()?;
        Ok(json!({"rows":records,"count":count,"next":next}))
    }
}
