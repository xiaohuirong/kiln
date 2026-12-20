use super::*;

pub fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).collect::<Vec<_>>();
    let config = take_config(&mut args)?;
    if args.is_empty() || matches!(args.as_slice(), [arg] if arg == "--help" || arg == "-h") {
        println!("kilnc [-c FILE] <submit|status|list|cancel|attach|download|workers|health>");
        println!(
            "Default config: XDG_CONFIG_HOME (or ~/.config)/kiln-builder/client.toml, then /etc/kiln-builder/client.toml"
        );
        return Ok(());
    }
    let path = match config {
        Some(path) => path,
        None => default_client_config()?,
    };
    let mut config = read_config(&path)?;
    let key = config_path(&config, "key_file")?;
    if key.is_relative() {
        config["key_file"] = json!(path.parent().unwrap_or(Path::new(".")).join(key));
    }
    cli(&config, &args)
}

fn default_client_config() -> Result<PathBuf> {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .map(|home| home.join(".config"))
        });
    if let Some(path) = config_dir.map(|dir| dir.join("kiln-builder/client.toml")) {
        match path.symlink_metadata() {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e).with_context(|| format!("checking config {}", path.display())),
        }
    }
    Ok(PathBuf::from("/etc/kiln-builder/client.toml"))
}

fn print(value: V) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

fn job_id(id: &str) -> Result<i64> {
    id.parse().ok().filter(|i| *i > 0).context("invalid job ID")
}

fn url_dependency(value: &str) -> Option<V> {
    let pair = if http_url(value) {
        (None, value)
    } else {
        let (name, url) = value.split_once('=')?;
        (Some(name), url)
    };
    if !http_url(pair.1) {
        return None;
    }
    let name = pair.0.unwrap_or_else(|| {
        pair.1
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("")
    });
    Some(json!({"name":name,"url":pair.1}))
}

fn cli(config: &V, args: &[String]) -> Result<()> {
    let client = Client::from_config(config)?;
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    match args.as_slice() {
        ["health"] => print(client.get("/api/v1/health")?),
        ["workers"] => print(client.get("/api/v1/workers")?),
        ["list"] => print(client.get("/api/v1/jobs")?),
        ["list", "--before", id] => {
            print(client.get(&format!("/api/v1/jobs?before={}", job_id(id)?))?)
        }
        ["status", id] => print(client.status(job_id(id)?)?),
        ["cancel", id] => print(client.cancel(job_id(id)?)?),
        ["attach", id, rest @ ..] => {
            let id = job_id(id)?;
            let mut offset = match *rest {
                [] => 0,
                ["--offset", offset] => offset.parse()?,
                _ => bail!("attach ID [--offset BYTES]"),
            };
            let mut stdout = std::io::stdout().lock();
            loop {
                let (next, status) = client.logs(id, offset, &mut stdout)?;
                if next == offset {
                    if is_terminal(&status) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(600));
                }
                offset = next;
            }
            Ok(())
        }
        ["download", id, rest @ ..] => {
            let id = job_id(id)?;
            let mut output = PathBuf::from(".");
            let mut selected = None;
            let mut rest = rest.iter();
            while let Some(&option) = rest.next() {
                match option {
                    "--output" => {
                        output = PathBuf::from(rest.next().context("missing output directory")?)
                    }
                    "--artifact" => selected = Some(*rest.next().context("missing artifact name")?),
                    _ => bail!("unknown download option {option}"),
                }
            }
            let status = client.status(id)?;
            ensure!(
                status["status"] == "success",
                "job did not complete successfully"
            );
            let files = status["artifacts"]
                .as_array()
                .context("missing artifact list")?;
            fs::create_dir_all(&output)?;
            let mut count = 0;
            for file in files {
                if selected.is_none_or(|name| file["name"] == name) {
                    println!("{}", client.download(id, file, &output)?.display());
                    count += 1;
                }
            }
            ensure!(count > 0, "artifact not found");
            Ok(())
        }
        ["submit", options @ ..] => {
            let (options, remainder) = options.as_chunks::<2>();
            ensure!(remainder.is_empty(), "each submit option needs a value");
            let mut file = None;
            let mut spec = json!({});
            let mut deps = Vec::new();
            let mut recipe = json!({});
            for option in options {
                let value = option[1];
                match option[0] {
                    "--pkgbuild" => file = Some(Path::new(value)),
                    "--arch" => spec["arch"] = json!(value),
                    "--profile" => spec["profile"] = json!(value),
                    "--timeout" => spec["timeout_seconds"] = json!(value.parse::<u64>()?),
                    "--source" => recipe["source"] = json!(value),
                    "--revision" => recipe["revision"] = json!(value),
                    "--directory" => recipe["directory"] = json!(value),
                    "--dep" | "--dependency" => deps.push(match url_dependency(value) {
                        Some(v) => v,
                        None => client.file_dependency(Path::new(value))?,
                    }),
                    option => bail!("unknown submit option {option}"),
                }
            }
            if recipe != json!({}) {
                spec["recipe"] = recipe;
            }
            spec["dependencies"] = json!(deps);
            ensure!(spec["arch"].is_string(), "missing --arch");
            println!(
                "{}",
                client.submit(file.context("missing --pkgbuild")?, spec)?
            );
            Ok(())
        }
        _ => bail!(
            "builder client supports submit, status, list, cancel, attach, download, workers and health"
        ),
    }
}
