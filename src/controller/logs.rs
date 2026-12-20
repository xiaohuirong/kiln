use crate::*;

pub enum Component {
    Manager,
    Scheduler,
    Publisher,
}

impl Component {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "manager" => Ok(Self::Manager),
            "scheduler" => Ok(Self::Scheduler),
            "publish" => Ok(Self::Publisher),
            _ => bail!("unknown log component"),
        }
    }

    fn file(&self) -> &str {
        match self {
            Self::Manager => "manager.jsonl",
            Self::Scheduler => "scheduler.jsonl",
            Self::Publisher => "publish.jsonl",
        }
    }
}

impl App {
    pub fn service_log_path(&self, component: Component) -> PathBuf {
        self.state.join("logs").join(component.file())
    }

    pub fn service_log(&self, component: Component) -> Result<fs::File> {
        let path = self.service_log_path(component);
        fs::create_dir_all(path.parent().unwrap())?;
        Ok(fs::File::options().append(true).create(true).open(path)?)
    }

    pub fn service_event(&self, component: Component, event: V) -> Result<()> {
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let line = json!({"time":time,"event":event}).to_string() + "\n";
        self.service_log(component)?.write_all(line.as_bytes())?;
        Ok(())
    }

    pub fn update_log_dir(&self, batch: i64) -> PathBuf {
        self.state.join("logs/updates").join(batch.to_string())
    }
}

pub fn tail(path: &Path) -> Result<V> {
    let mut bytes = Vec::new();
    let offset = match fs::File::open(path) {
        Ok(mut file) => {
            let offset = file.metadata()?.len().saturating_sub(65536);
            file.seek(SeekFrom::Start(offset))?;
            file.take(65536).read_to_end(&mut bytes)?;
            offset
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    Ok(json!({"tail":String::from_utf8_lossy(&bytes),"offset":offset}))
}
