use super::*;
use std::io::{BufRead, BufReader};

impl App {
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
        let mut q=c.prepare("select record from history where (?1 is null or pkg=?1) and id<?2 order by id desc limit 100")?;
        let rows = q
            .query_map(
                params![n, if before == 0 { i64::MAX } else { before }],
                |r| r.get::<_, String>(0),
            )?
            .map(|row| Ok(serde_json::from_str::<V>(&row?)?))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"rows":rows,"count":count}))
    }
}
