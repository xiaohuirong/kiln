use crate::*;

pub fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("native-build") => return native::build(false),
        Some("native-build-aarch64") => return native::build(true),
        Some("native-build-arch") => {
            let arch = args.get(2).context("missing architecture")?;
            let emulated = args.get(3).map(String::as_str) == Some("--emulated");
            return native::build_for_arch(emulated, arch);
        }
        Some("--help" | "-h" | "help") => {
            println!(
                "kiln <command> CONFIG [ARGS]\n\
                 Commands:\n\
                 \x20 serve CONFIG                       Start Kiln server for all repositories\n\
                 \x20 scan CONFIG [REPOSITORY]           List discovered recipes\n\
                 \x20 audit CONFIG [REPOSITORY]          Audit Lilac recipe compatibility\n\
                 \x20 mcp CONFIG [REPOSITORY] [--allow-trial]  Start MCP JSON-RPC stdio server\n\
                 \x20 config-check CONFIG                Validate configuration schema\n\
                 \x20 doctor CONFIG [--json]             Check config, binaries, chroots, signing\n\
                 \x20 gc CONFIG [REPOSITORY] [--dry-run] Garbage-collect old jobs, sources, releases\n\
                 \x20 worker|worker-connect|worker-status WORKER_CONFIG\n\
                 \x20 init-worker DIR                    Write starter worker.toml and qemu-user helpers"
            );
            return Ok(());
        }
        Some("init-worker") => {
            let dir = Path::new(args.get(2).map(String::as_str).unwrap_or("."));
            return scaffold_worker(dir);
        }
        _ => {}
    }
    let cfg_path = PathBuf::from(args.get(2).map(String::as_str).unwrap_or("kiln.toml"));
    let cfg = read_config(&cfg_path)?;
    if args.get(1).map(String::as_str) == Some("worker") {
        return remote::worker(cfg);
    }
    if args.get(1).map(String::as_str) == Some("worker-connect") {
        return remote::connect(&cfg);
    }
    if args.get(1).map(String::as_str) == Some("worker-status") {
        if !remote::uses_devtools(&cfg) {
            let root = Path::new(cfg["rootfs"].as_str().context("missing rootfs")?);
            ensure!(
                root.join("usr/bin/makepkg").is_file() && Path::new("/usr/bin/bwrap").is_file(),
                "missing worker tools"
            );
        }
        println!("{}", remote::status(&cfg)?);
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("config-check") {
        config::validate_server_config(&cfg)?;
        let configs = repository_configs(&cfg)?;
        println!(
            "{}",
            json!({"ok": true, "repositories": configs.iter().map(repository_name).collect::<Vec<_>>()})
        );
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("doctor") {
        let as_json = args.iter().any(|a| a == "--json");
        let report = config::doctor_server(&cfg);
        config::print_doctor(&report, as_json)?;
        ensure!(report["ok"] == true, "doctor found issues");
        return Ok(());
    }
    config::validate_server_config(&cfg)?;
    let configs = repository_configs(&cfg)?;
    let positional_repo = args.get(3).filter(|a| !a.starts_with('-'));
    let selected = match positional_repo {
        Some(name) => configs
            .iter()
            .find(|value| repository_name(value) == name)
            .context("unknown repository")?,
        None => &configs[0],
    };
    match args.get(1).map(String::as_str) {
        Some("mcp") => {
            let prefix =
                positional_repo.map_or_else(String::new, |name| format!("/repositories/{name}"));
            let allow_trial =
                args.iter().any(|a| a == "--allow-trial") || selected["mcp_allow_trial"] == true;
            return mcp::serve_with_options(selected, &prefix, allow_trial);
        }
        Some("gc") => {
            let dry_run = args.iter().any(|a| a == "--dry-run");
            let mut app = App::from_config(selected.clone())?;
            app.source_state = app.state.clone();
            let mut reports = vec![app.gc(true, dry_run)?];
            if let Some(targets) = app.config.get("targets").and_then(V::as_object) {
                for (arch, tcfg) in targets {
                    let mut target = app.clone();
                    target.arch = arch.clone();
                    target.state = app.state.join("targets").join(arch);
                    target.config = tcfg.clone();
                    if target.state.join("kiln.db").is_file() {
                        reports.push(target.gc(false, dry_run)?);
                    }
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"results": reports}))?
            );
            return Ok(());
        }
        Some("audit") => {
            println!("{}", json!(App::from_config(selected.clone())?.audit()?));
            return Ok(());
        }
        Some("scan") => {
            println!("{}", App::from_config(selected.clone())?.inventory()?);
            return Ok(());
        }
        Some("serve") => ensure!(
            args.get(3).is_none(),
            "serve starts every configured repository"
        ),
        _ => bail!(
            "kiln serve|scan|audit|mcp|doctor|config-check|gc|init-worker CONFIG [REPOSITORY]"
        ),
    }
    let canonical_cfg = fs::canonicalize(&cfg_path).unwrap_or(cfg_path);
    let mut locks = Vec::new();
    let mut repositories = Vec::new();
    for config in configs {
        let mut app = App::from_config(config)?;
        app.config_path = canonical_cfg.clone();
        repositories.push(initialize_repository(app, &mut locks)?);
    }
    start_retention_gc(&repositories);
    web::serve(repositories)
}

fn scaffold_worker(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir.join("qemu-user"))?;
    let worker_toml = dir.join("worker.toml");
    if !worker_toml.exists() {
        fs::write(
            &worker_toml,
            format!(
                "# Kiln Worker Configuration\n\
                 arch = \"{}\"\n\
                 executor = \"devtools\"\n\
                 # For local Unix socket mode:\n\
                 socket = \"/run/kiln-native/worker.sock\"\n\
                 group_socket = true\n\
                 # For distributed outbound pull mode (`kilnd agent -c worker.toml`):\n\
                 # server = \"https://builder.example.org\"\n\
                 # key_file = \"/etc/kiln-builder/worker.key\"\n\
                 # kinds = [\"arch-pkg\", \"image\"]\n\
                 # labels = [\"native\", \"fast\"]\n\
                 # [drivers]\n\
                 # image = \"/usr/local/bin/kiln-image-driver\"\n\
                 timeout = 1800\n",
                std::env::consts::ARCH
            ),
        )?;
    }
    let nspawn = dir.join("qemu-user/arch-nspawn");
    fs::write(&nspawn, native::EMBEDDED_QEMU_NSPAWN)?;
    fs::set_permissions(&nspawn, fs::Permissions::from_mode(0o755))?;
    let prep = dir.join("qemu-user/prepare-build");
    fs::write(&prep, native::EMBEDDED_QEMU_PREPARE)?;
    fs::set_permissions(&prep, fs::Permissions::from_mode(0o755))?;
    println!("Initialized worker templates in {}", dir.display());
    Ok(())
}

fn start_retention_gc(repositories: &[Vec<Arc<App>>]) {
    for apps in repositories {
        let hours = apps[0].config["retention"]["interval_hours"]
            .as_u64()
            .unwrap_or(0);
        if hours == 0 {
            continue;
        }
        let apps = apps.clone();
        thread::spawn(move || {
            let sleep_dur = Duration::from_secs(hours.max(1) * 3600);
            loop {
                thread::sleep(sleep_dur);
                for (idx, target) in apps.iter().enumerate() {
                    match target.gc(idx == 0, false) {
                        Ok(report) => {
                            let _ = target.service_event(
                                logs::Component::Manager,
                                json!({"event": "gc", "report": report}),
                            );
                        }
                        Err(e) => {
                            let _ = target.service_event(
                                logs::Component::Manager,
                                json!({"event": "gc_failed", "error": format!("{e:#}")}),
                            );
                        }
                    }
                }
            }
        });
    }
}

pub(crate) fn validate_full_config(config: &V) -> Result<Vec<String>> {
    config::validate_server_config(config)?;
    let configs = repository_configs(config)?;
    for cfg in &configs {
        ensure!(
            matches!(cfg["builder"].as_str(), Some("arch" | "plugin" | "archive")),
            "builder must be arch, plugin or archive"
        );
        ensure!(
            cfg.get("publish").is_none()
                || matches!(cfg["publish"].as_str(), Some("auto" | "manual")),
            "publish must be auto or manual"
        );
        if let Some(bs) = cfg.get("builder_service") {
            ensure!(
                cfg["builder"] == "arch",
                "builder_service requires builder=arch"
            );
            builder::validate_client(bs)?;
        }
        if let Some(targets) = cfg.get("targets") {
            let primary_arch = cfg["arch"].as_str().unwrap_or(std::env::consts::ARCH);
            for (arch, tcfg) in targets.as_object().context("expected targets table")? {
                ensure!(
                    valid(arch) && arch != primary_arch && tcfg.is_object(),
                    "invalid target {arch}"
                );
                ensure!(
                    matches!(
                        tcfg["builder"].as_str(),
                        Some("arch" | "plugin" | "archive")
                    ),
                    "target {arch}: builder must be arch, plugin or archive"
                );
            }
        }
    }
    Ok(configs
        .iter()
        .map(|c| repository_name(c).to_owned())
        .collect())
}

fn repository_name(config: &V) -> &str {
    config["name"]
        .as_str()
        .or(config["repository"]["name"].as_str())
        .unwrap_or("kiln")
}

fn repository_configs(config: &V) -> Result<Vec<V>> {
    let Some(table) = config.get("repositories") else {
        return Ok(vec![config.clone()]);
    };
    let entries = table
        .as_object()
        .filter(|table| !table.is_empty())
        .context("repositories must be a nonempty table")?;
    let state = Path::new(config["state"].as_str().unwrap_or("state"));
    let listen = config["listen"].as_str().unwrap_or("127.0.0.1:8787");
    let default = config["default_repository"]
        .as_str()
        .unwrap_or_else(|| entries.keys().next().unwrap());
    ensure!(
        entries.contains_key(default),
        "unknown default repository {default}"
    );
    let mut result = Vec::new();
    for (name, value) in entries {
        ensure!(
            valid(name) && value.is_object(),
            "invalid repository {name}"
        );
        ensure!(
            value.get("name").is_none() && value.get("listen").is_none(),
            "repository {name} uses its table name and the shared listen address"
        );
        let mut value = value.clone();
        value["name"] = json!(name);
        value["listen"] = json!(listen);
        if value.get("state").is_none() {
            value["state"] = json!(state.join(name));
        }
        if name == default {
            result.insert(0, value);
        } else {
            result.push(value);
        }
    }
    Ok(result)
}

fn initialize_repository(mut app: App, locks: &mut Vec<fs::File>) -> Result<Vec<Arc<App>>> {
    let mut apps = vec![];
    locks.push(app.initialize(true)?);
    app.source_state = app.state.clone();
    if let Some(targets) = app.config.get("targets") {
        for (arch, cfg) in targets.as_object().context("expected targets table")? {
            ensure!(
                valid(arch) && arch != &app.arch && cfg.is_object(),
                "invalid target {arch}"
            );
            ensure!(
                ["interval", "schedule", "watch", "git_url", "build_changes"]
                    .iter()
                    .all(|k| cfg.get(k).is_none()),
                "only the primary target schedules sync"
            );
            let mut target_config = cfg.clone();
            for key in [
                "publish",
                "signing_key",
                "build_new",
                "rebuild_missing",
                "retry_failed",
                "rebuild_dependents",
                "scheduler",
                "builder_service",
                "retention",
                "network_isolation",
            ] {
                if target_config.get(key).is_none()
                    && let Some(value) = app.config.get(key)
                {
                    target_config[key] = value.clone();
                }
            }
            let mut target = App {
                root: app.root.clone(),
                source_state: app.state.clone(),
                state: app.state.join("targets").join(arch),
                config_path: app.config_path.clone(),
                config: target_config,
                token: app.token.clone(),
                agent: app.agent.clone(),
                reader: app.reader.clone(),
                arch: arch.clone(),
                name: app.name.clone(),
                publish_lock: Default::default(),
                source_locks: app.source_locks.clone(),
            };
            locks.push(target.initialize(false)?);
            recipes::migrate(&app, &target)?;
            apps.push(Arc::new(target));
        }
    }
    apps.insert(0, Arc::new(app));
    Ok(apps)
}
impl App {
    fn from_config(cfg: V) -> Result<Self> {
        let root = fs::canonicalize(
            cfg["source"]
                .as_str()
                .or(cfg["repository"]["repodir"].as_str())
                .context("source or repository.repodir required")?,
        )?;
        let name = repository_name(&cfg).to_owned();
        let arch = cfg["arch"]
            .as_str()
            .unwrap_or(std::env::consts::ARCH)
            .to_owned();
        ensure!(valid(&name) && valid(&arch), "invalid repository/arch");
        let state = PathBuf::from(cfg["state"].as_str().unwrap_or("state"));
        Ok(Self {
            root,
            source_state: state.clone(),
            state,
            config_path: PathBuf::new(),
            config: cfg,
            token: String::new(),
            agent: String::new(),
            reader: String::new(),
            arch,
            name,
            publish_lock: Default::default(),
            source_locks: Default::default(),
        })
    }

    fn initialize(&mut self, primary: bool) -> Result<fs::File> {
        let app = self;
        ensure!(
            matches!(
                app.config["builder"].as_str(),
                Some("arch" | "plugin" | "archive")
            ),
            "builder must be arch, plugin or archive"
        );
        ensure!(
            app.config.get("publish").is_none()
                || matches!(app.config["publish"].as_str(), Some("auto" | "manual")),
            "publish must be auto or manual"
        );
        if let Some(builder) = app.config.get("builder_service") {
            ensure!(
                app.config["builder"] == "arch",
                "builder_service requires builder=arch"
            );
            builder::validate_client(builder)?;
        }
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&app.state)?;
        app.state = app.state.canonicalize()?;
        ensure!(!app.state.starts_with(&app.root), "state inside sources");
        let lock = fs::File::create(app.state.join("lock"))?;
        lock.try_lock().context("state in use")?;
        if primary {
            for (file, secret) in [
                ("token", &mut app.token),
                ("agent-token", &mut app.agent),
                ("reader-token", &mut app.reader),
            ] {
                let key = app.state.join(file);
                if !key.exists() {
                    use std::os::unix::fs::OpenOptionsExt;
                    let mut bytes = [0; 32];
                    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
                    writeln!(
                        fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&key)?,
                        "{:x}",
                        Sha256::digest(bytes)
                    )?;
                }
                *secret = fs::read_to_string(&key)?.trim().to_owned();
                ensure!(secret.len() >= 32, "invalid token");
            }
        }
        let db = app.db()?;
        if primary {
            db.execute_batch("create table if not exists drafts(pkg text,file text,base text,body text,primary key(pkg,file));")?;
        }
        db.execute_batch("pragma journal_mode=WAL;
 create table if not exists revisions(job integer primary key,rev text);
 create table if not exists checks(job integer primary key,versions text);
 create table if not exists trials(job integer primary key);
 create table if not exists external_builds(job integer not null,package text not null,external integer not null,primary key(job,package));
 create table if not exists jobs(id integer primary key autoincrement,name text,status text,created integer default(unixepoch()),finished integer,digest text,plan text,error text default '',artifacts text default '[]',published integer default 0);
 create index if not exists jobs_by_package on jobs(name,id);
 update jobs set status='interrupted',error='server restarted',finished=unixepoch() where status in ('running','cancelling');")?;
        let identity = json!([
            app.root,
            app.name,
            app.arch,
            app.config["builder"],
            app.config["plugin"],
            app.config["format"]
        ])
        .to_string();
        db.execute_batch("create table if not exists identity(value text unique);")?;
        db.execute(
            "insert into identity select ? where not exists(select 1 from identity)",
            [&identity],
        )?;
        ensure!(
            db.query_row("select value from identity", [], |r| r.get::<_, String>(0))? == identity,
            "repository or executor changed, use separate state"
        );
        build_manager::initialize(app)?;
        app.import_history()?;
        app.reconcile()?;
        Ok(lock)
    }
}
