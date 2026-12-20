use crate::*;

fn read(path: &str) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_owned()
}
pub fn sample() -> V {
    let mem = read("/proc/meminfo");
    let mb = |label: &str| {
        mem.lines()
            .find_map(|line| {
                line.strip_prefix(label)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .map(|n| n / 1024)
    };
    let load = read("/proc/loadavg")
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok());
    let temp = read("/sys/class/thermal/thermal_zone0/temp")
        .parse::<f64>()
        .ok()
        .map(|n| n / 1000.);
    json!({"online":true,"host":read("/proc/sys/kernel/hostname"),"arch":std::env::consts::ARCH,
    "version":env!("CARGO_PKG_VERSION"),"protocol":1,"load":load,"temp":temp,
    "available":mb("MemAvailable:"),"total":mb("MemTotal:")})
}

impl App {
    pub fn worker_capacity(&self) -> u64 {
        let count = |config: &V| {
            let value = |key: &str| config.get(key).unwrap_or(&self.config[key]);
            if *value("daemon_worker") == true {
                1
            } else {
                value("workers").as_u64().unwrap_or(1).clamp(1, 16)
            }
        };
        self.config["worker_pool"].as_object().map_or_else(
            || count(&self.config),
            |pool| pool.values().map(count).sum(),
        )
    }

    pub fn ssh_node(&self) -> Option<&str> {
        if self.config["builder_service"].is_object() {
            return None;
        }
        self.config["node"]
            .as_str()
            .filter(|n| *n != "local" || self.config["daemon_worker"] == true)
    }
    pub fn remote_sample(&self, node: &str) -> Result<V> {
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.args(["-k", "2", "12"]);
        if node == "local" {
            cmd.arg(std::env::current_exe()?).arg("worker-status").arg(
                self.config["worker_config"]
                    .as_str()
                    .context("worker_config required")?,
            );
        } else {
            self.ssh_command(&mut cmd, node, "worker-status")?;
        }
        let out = cmd.output()?;
        ensure!(out.status.success(), "Worker 探测失败 ({})", out.status);
        let v: V = serde_json::from_slice(&out.stdout).context("invalid worker response")?;
        ensure!(
            v["arch"] == self.arch && v["protocol"] == 1 && v["online"] == true,
            "Worker 架构或协议不匹配"
        );
        ensure!(
            self.config["daemon_worker"] != true || v["daemon_pid"].is_u64(),
            "worker daemon unavailable"
        );
        Ok(v)
    }
    fn probe(&self) -> Result<()> {
        let Some(node) = self.ssh_node() else {
            return Ok(());
        };
        let c = self.db()?;
        if c.execute(
            "update node set attempted=unixepoch() where attempted<=unixepoch()-15",
            [],
        )? == 0
        {
            return Ok(());
        }
        let v = self
            .remote_sample(node)
            .unwrap_or_else(|e| json!({"online":false,"error":e.to_string()}));
        c.execute(
            "update node set sample=?,checked=unixepoch(),ready=?",
            params![v.to_string(), v["online"] == true && v["blocked"].is_null()],
        )?;
        Ok(())
    }
    pub fn start_monitor(self: &Arc<Self>) -> Result<()> {
        let db = self.db()?;
        db.execute_batch("create table if not exists node(id integer primary key,paused integer default 0,attempted integer default 0,checked integer default 0,sample text default '{}',ready integer default 1);
        insert or ignore into node(id) values(1);")?;
        let interval = self.config["probe_interval"]
            .as_u64()
            .filter(|_| self.ssh_node().is_some());
        db.execute(
            "update node set attempted=0,checked=0,sample='{}',ready=?",
            [interval.is_none()],
        )?;
        if let Some(seconds) = interval {
            let app = self.clone();
            thread::spawn(move || {
                loop {
                    if let Err(e) = app.probe() {
                        eprintln!("node probe: {e}")
                    }
                    thread::sleep(Duration::from_secs(seconds.clamp(30, 3600)))
                }
            });
        }
        Ok(())
    }
    pub fn manage(&self, action: &str) -> Result<V> {
        match action {
            "pause" | "resume" => {
                self.db()?
                    .execute("update node set paused=?", [action == "pause"])?;
            }
            "probe" => self.probe()?,
            _ => bail!("unknown node action"),
        }
        self.node_info()
    }
    pub fn node_info(&self) -> Result<V> {
        let c = self.db()?;
        let (paused, mut checked, raw, now): (bool, i64, String, i64) = c.query_row(
            "select paused,checked,sample,unixepoch() from node",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let sample = if self.ssh_node().is_some() {
            serde_json::from_str(&raw)?
        } else {
            checked = now;
            sample()
        };
        let mut workers = Vec::new();
        let mut states =
            c.prepare("select worker,sample,checked,slots from worker_samples order by worker")?;
        let mut rows = states.query([])?;
        while let Some(r) = rows.next()? {
            workers.push(json!({"worker":r.get::<_,String>(0)?,"sample":serde_json::from_str::<V>(&r.get::<_,String>(1)?)?,
                "checked":r.get::<_,i64>(2)?,"slots":r.get::<_,u64>(3)?}));
        }
        let in_pool = self.config.get("worker_pool").is_some();
        let slots = if in_pool && !workers.is_empty() {
            workers.iter().filter_map(|w| w["slots"].as_u64()).sum()
        } else {
            self.worker_capacity()
        };
        let mut sample = sample;
        if self.config["builder_service"].is_object() {
            sample = workers
                .first()
                .map(|w| w["sample"].clone())
                .unwrap_or(json!({}));
            checked = workers
                .first()
                .and_then(|w| w["checked"].as_i64())
                .unwrap_or(0);
        }
        let mut q = c.prepare(
            "select j.id,j.name,r.worker from jobs j left join build_runs r on j.id=r.job where j.status in ('running','cancelling') order by j.id",
        )?;
        let active = q
            .query_map([], |r| {
                Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?,"worker":r.get::<_,Option<String>>(2)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let queued: i64 =
            c.query_row("select count(*) from jobs where status='queued'", [], |r| {
                r.get(0)
            })?;
        Ok(
            json!({"arch":self.arch,"node":self.ssh_node().unwrap_or(if self.config["builder_service"].is_object() { "builder-service" } else { "local" }),"slots":slots,"paused":paused,"pool":in_pool,"workers":workers,
            "checked":checked,"sample":sample,"active":active,"queued":queued,"note":self.config["target_note"]}),
        )
    }
}
