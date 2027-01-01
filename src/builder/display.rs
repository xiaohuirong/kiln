use super::*;

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct ListFilters {
    pub status: Option<String>,
    pub arch: Option<String>,
    pub tags: Vec<String>,
    pub limit: Option<u64>,
}

pub(super) enum View {
    Health,
    Workers,
    List(ListFilters),
    Job { show_download_urls: bool },
    Wait,
    Diagnosis,
    Gc,
}

impl View {
    pub(super) fn print(self, data: V, json: bool) -> Result<()> {
        self.write(&mut std::io::stdout().lock(), &data, json)
    }

    fn write(self, out: &mut impl Write, data: &V, json: bool) -> Result<()> {
        if json {
            serde_json::to_writer_pretty(&mut *out, data)?;
            writeln!(out)?;
            return Ok(());
        }
        match self {
            Self::Health => table(
                out,
                ["STATUS", "API VERSION"],
                &[[cell(&data["status"]), cell(&data["api_version"])]],
            )?,
            Self::Workers => workers(out, data)?,
            Self::List(filters) => jobs(out, data, &filters)?,
            Self::Job { show_download_urls } => job(out, data, show_download_urls)?,
            Self::Wait => wait_view(out, data)?,
            Self::Diagnosis => diagnosis_view(out, data)?,
            Self::Gc => gc_view(out, data)?,
        }
        Ok(())
    }
}

fn cell(value: &V) -> String {
    match value {
        V::String(text) if !text.is_empty() => text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
        V::Number(value) => value.to_string(),
        V::Bool(b) => b.to_string(),
        _ => "-".into(),
    }
}

fn list_cell(value: &V) -> String {
    value
        .as_array()
        .filter(|items| !items.is_empty())
        .map_or_else(
            || "-".into(),
            |items| items.iter().map(cell).collect::<Vec<_>>().join(", "),
        )
}

fn namcap_compact_cell(namcap: &V) -> String {
    let mode = cell(&namcap["mode"]);
    let status = cell(&namcap["status"]);
    let errors = namcap["error_count"].as_u64().unwrap_or(0);
    let warnings = namcap["warning_count"].as_u64().unwrap_or(0);
    let info = namcap["info_count"].as_u64().unwrap_or(0);
    let suffix = if namcap["truncated"] == true {
        ", truncated"
    } else {
        ""
    };
    format!("{mode} / {status} ({errors}E, {warnings}W, {info}I{suffix})")
}

fn table<const N: usize>(
    out: &mut impl Write,
    headers: [&str; N],
    rows: &[[String; N]],
) -> std::io::Result<()> {
    let widths: [usize; N] = std::array::from_fn(|index| {
        rows.iter()
            .map(|row| row[index].chars().count())
            .fold(headers[index].len(), usize::max)
    });
    let mut line = |row: [&str; N]| -> std::io::Result<()> {
        for (index, field) in row.into_iter().enumerate() {
            if index + 1 == N {
                writeln!(out, "{field}")?;
            } else {
                write!(out, "{field:width$}  ", width = widths[index])?;
            }
        }
        Ok(())
    };
    line(headers)?;
    for row in rows {
        line(std::array::from_fn(|index| row[index].as_str()))?;
    }
    Ok(())
}

fn duration(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {}s", seconds / 60, seconds % 60),
        3600..=86399 => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d {}h", seconds / 86400, seconds % 86400 / 3600),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn age(job: &V, now: u64) -> String {
    job["created"].as_u64().map_or_else(
        || "-".into(),
        |created| duration(now.saturating_sub(created)),
    )
}

fn elapsed(job: &V, now: u64) -> String {
    job["started"].as_u64().map_or_else(
        || "-".into(),
        |started| {
            duration(
                job["finished"]
                    .as_u64()
                    .unwrap_or(now)
                    .saturating_sub(started),
            )
        },
    )
}

fn size(bytes: Option<u64>) -> String {
    let Some(bytes) = bytes else {
        return "-".into();
    };
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64 / 1024.;
    let mut index = 0;
    while value >= 1024. && index + 1 < units.len() {
        value /= 1024.;
        index += 1;
    }
    format!("{value:.1} {}", units[index])
}

fn workers(out: &mut impl Write, data: &V) -> Result<()> {
    let workers = data["workers"].as_array().context("missing worker list")?;
    if workers.is_empty() {
        writeln!(out, "No workers.")?;
        return Ok(());
    }
    let mut notes = Vec::new();
    let mut rows = Vec::new();
    for worker in workers {
        let status = &worker["status"];
        let online = status["online"] == true || worker["online"] == true;
        let state = if !online {
            "offline"
        } else if worker["paused"] == true {
            "paused"
        } else if !status["blocked"].is_null() {
            "blocked"
        } else if status["busy"] == true {
            "busy"
        } else {
            "ready"
        };
        if let Some(detail) = status
            .get("blocked")
            .filter(|v| v.is_string())
            .or_else(|| status.get("error").filter(|v| v.is_string()))
        {
            notes.push([cell(&worker["id"]), cell(detail)]);
        }
        let mode = worker["mode"].as_str().unwrap_or("socket").to_owned();
        let kinds = worker
            .get("kinds")
            .map(list_cell)
            .filter(|s| s != "-")
            .unwrap_or_else(|| "arch-pkg".into());
        let labels = list_cell(&worker["labels"]);
        let profiles = list_cell(&worker["profiles"]);
        rows.push([
            cell(&worker["id"]),
            mode,
            cell(&worker["arch"]),
            state.into(),
            kinds,
            labels,
            status["load"]
                .as_f64()
                .map_or_else(|| "-".into(), |load| format!("{load:.2}")),
            size(
                status["available"]
                    .as_u64()
                    .map(|memory| memory.saturating_mul(MIB)),
            ),
            profiles,
        ]);
    }
    table(
        out,
        [
            "WORKER", "MODE", "ARCH", "STATE", "KINDS", "LABELS", "LOAD", "FREE MEM", "PROFILES",
        ],
        &rows,
    )?;
    if !notes.is_empty() {
        writeln!(out)?;
        table(out, ["WORKER", "DETAIL"], &notes)?;
    }
    Ok(())
}

fn jobs(out: &mut impl Write, data: &V, filters: &ListFilters) -> Result<()> {
    let jobs = data["jobs"].as_array().context("missing job list")?;
    if jobs.is_empty() {
        writeln!(out, "No jobs.")?;
        return Ok(());
    }
    let now = now();
    let rows = jobs
        .iter()
        .map(|job| {
            let kind = job["kind"].as_str().unwrap_or("arch-pkg").to_owned();
            [
                cell(&job["id"]),
                cell(&job["name"]),
                cell(&job["status"]),
                kind,
                cell(&job["arch"]),
                cell(&job["worker"]),
                list_cell(&job["tags"]),
                age(job, now),
                elapsed(job, now),
            ]
        })
        .collect::<Vec<_>>();
    table(
        out,
        [
            "ID", "NAME", "STATUS", "KIND", "ARCH", "WORKER", "TAGS", "AGE", "DURATION",
        ],
        &rows,
    )?;
    if let Some(before) = data["next_before"].as_u64() {
        let mut cmd = String::from("kilnc list");
        if let Some(status) = &filters.status {
            cmd.push_str(&format!(" --status {status}"));
        }
        if let Some(arch) = &filters.arch {
            cmd.push_str(&format!(" --arch {arch}"));
        }
        for tag in &filters.tags {
            if tag.starts_with('-') {
                cmd.push_str(&format!(" --tag={tag}"));
            } else {
                cmd.push_str(&format!(" --tag {tag}"));
            }
        }
        if let Some(limit) = filters.limit {
            cmd.push_str(&format!(" --limit {limit}"));
        }
        cmd.push_str(&format!(" --before {before}"));
        writeln!(out, "\nNext page: {cmd}")?;
    }
    Ok(())
}

fn job(out: &mut impl Write, job: &V, show_download_urls: bool) -> Result<()> {
    let now = now();
    let kind = job["kind"].as_str().unwrap_or("arch-pkg").to_owned();
    let mut rows = vec![
        ["ID".into(), cell(&job["id"])],
        ["Name".into(), cell(&job["name"])],
        ["Status".into(), cell(&job["status"])],
        ["Kind".into(), kind],
        ["Architecture".into(), cell(&job["arch"])],
        ["Profile".into(), cell(&job["profile"])],
        ["Worker".into(), cell(&job["worker"])],
        ["Tags".into(), list_cell(&job["tags"])],
        ["Age".into(), age(job, now)],
        ["Duration".into(), elapsed(job, now)],
    ];
    let labels = list_cell(&job["labels"]);
    if labels != "-" {
        rows.push(["Labels".into(), labels]);
    }
    if job["retries"].as_u64().unwrap_or(0) > 0 {
        rows.push(["Retries".into(), cell(&job["retries"])]);
    }
    if job["error"].as_str().is_some_and(|error| !error.is_empty()) {
        rows.push(["Error".into(), cell(&job["error"])]);
    }
    if let Some(namcap) = job.get("namcap").filter(|v| v.is_object()) {
        rows.push(["Namcap".into(), namcap_compact_cell(namcap)]);
    }
    table(out, ["FIELD", "VALUE"], &rows)?;
    if show_download_urls && let Some(namcap) = job.get("namcap").filter(|v| v.is_object()) {
        writeln!(out, "\nNamcap Summary")?;
        let summary_rows = [
            ["Mode".into(), cell(&namcap["mode"])],
            ["Status".into(), cell(&namcap["status"])],
            ["Errors".into(), cell(&namcap["error_count"])],
            ["Warnings".into(), cell(&namcap["warning_count"])],
            ["Info".into(), cell(&namcap["info_count"])],
            ["Truncated".into(), cell(&namcap["truncated"])],
        ];
        table(out, ["FIELD", "VALUE"], &summary_rows)?;
        if let Some(messages) = namcap["messages"]
            .as_array()
            .filter(|items| !items.is_empty())
        {
            writeln!(out, "\nNamcap messages:")?;
            for message in messages {
                writeln!(out, "  - {}", cell(message))?;
            }
        }
    }
    if let Some(artifacts) = job["artifacts"]
        .as_array()
        .filter(|files| !files.is_empty())
    {
        let files = artifacts
            .iter()
            .map(|file| {
                [
                    cell(&file["name"]),
                    size(file["size"].as_u64()),
                    match file["url"].as_str() {
                        Some(url) if !url.is_empty() && show_download_urls => cell(&file["url"]),
                        Some(url) if !url.is_empty() => "Hidden (use --verbose)".into(),
                        _ => "-".into(),
                    },
                ]
            })
            .collect::<Vec<_>>();
        writeln!(out)?;
        table(out, ["ARTIFACT", "SIZE", "DOWNLOAD URL"], &files)?;
        if show_download_urls {
            const PKGINFO_FIELD_ORDER: [&str; 10] = [
                "pkgname",
                "pkgver",
                "pkgdesc",
                "url",
                "arch",
                "license",
                "depend",
                "optdepend",
                "provides",
                "conflicts",
            ];
            let format_row = |key: &str, value: &V| {
                let value = if value.is_array() {
                    list_cell(value)
                } else {
                    cell(value)
                };
                [cell(&json!(key)), value]
            };
            for file in artifacts {
                if let Some(pkginfo) = file["pkginfo"].as_object().filter(|m| !m.is_empty()) {
                    let mut rows = Vec::with_capacity(pkginfo.len());
                    for key in PKGINFO_FIELD_ORDER {
                        if let Some(value) = pkginfo.get(key) {
                            rows.push(format_row(key, value));
                        }
                    }
                    for (key, value) in pkginfo {
                        if !PKGINFO_FIELD_ORDER.contains(&key.as_str()) {
                            rows.push(format_row(key, value));
                        }
                    }
                    writeln!(out, "\n.PKGINFO for {}", cell(&file["name"]))?;
                    table(out, ["FIELD", "VALUE"], &rows)?;
                }
            }
        }
    }
    Ok(())
}

fn diagnosis_view(out: &mut impl Write, data: &V) -> Result<()> {
    let analysis = &data["analysis"];
    let mut rows = vec![
        ["Job".into(), cell(&data["id"])],
        ["Status".into(), cell(&data["status"])],
        ["Category".into(), cell(&analysis["category"])],
        ["Stage".into(), cell(&analysis["stage"])],
        ["Summary".into(), cell(&analysis["summary"])],
    ];
    let missing = list_cell(&analysis["missing_dependencies"]);
    if missing != "-" {
        rows.push(["Missing Deps".into(), missing]);
    }
    let failed_files = list_cell(&analysis["failed_files"]);
    if failed_files != "-" {
        rows.push(["Failed Files".into(), failed_files]);
    }
    table(out, ["FIELD", "VALUE"], &rows)?;
    if let Some(actions) = analysis["suggested_actions"]
        .as_array()
        .filter(|a| !a.is_empty())
    {
        writeln!(out, "\nSuggested actions:")?;
        for action in actions {
            writeln!(out, "  - {}", cell(action))?;
        }
    }
    if let Some(excerpt) = analysis["error_excerpt"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        writeln!(out, "\nError excerpt:\n{excerpt}")?;
    }
    Ok(())
}

fn wait_view(out: &mut impl Write, data: &V) -> Result<()> {
    let jobs = data["jobs"].as_array().context("missing job list")?;
    if jobs.is_empty() {
        writeln!(out, "No jobs.")?;
        return Ok(());
    }
    let now = now();
    let mut errors = Vec::new();
    for job in jobs {
        if job["error"].as_str().is_some_and(|err| !err.is_empty()) {
            errors.push([cell(&job["id"]), cell(&job["error"])]);
        }
    }
    let format_duration = |job: &V| -> String {
        job["duration_seconds"]
            .as_u64()
            .map_or_else(|| elapsed(job, now), duration)
    };
    let rows = jobs
        .iter()
        .map(|job| {
            [
                cell(&job["id"]),
                cell(&job["name"]),
                cell(&job["status"]),
                cell(&job["arch"]),
                format_duration(job),
            ]
        })
        .collect::<Vec<_>>();
    table(out, ["ID", "NAME", "STATUS", "ARCH", "DURATION"], &rows)?;
    if !errors.is_empty() {
        writeln!(out)?;
        table(out, ["ID", "ERROR"], &errors)?;
    }
    Ok(())
}

fn gc_view(out: &mut impl Write, data: &V) -> Result<()> {
    let removed_jobs = data["removed_jobs"]
        .as_array()
        .map_or(0, std::vec::Vec::len);
    let removed_blobs = data["removed_blobs"]
        .as_array()
        .map_or(0, std::vec::Vec::len);
    let rows = [
        ["Dry Run".into(), cell(&data["dry_run"])],
        ["Freed".into(), size(data["freed_bytes"].as_u64())],
        ["Removed Jobs".into(), removed_jobs.to_string()],
        ["Removed Blobs".into(), removed_blobs.to_string()],
    ];
    table(out, ["FIELD", "VALUE"], &rows)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_hides_download_urls_unless_verbose_or_json() -> Result<()> {
        let url = "https://example.invalid/downloads/42/demo.pkg.tar.zst?token=fake-token";
        let data = json!({"id":42,"status":"success","artifacts":[
            {"name":"demo.pkg.tar.zst","size":2048,"url":url},
            {"name":"unlinked.pkg.tar.zst","size":512},
            {"name":"empty.pkg.tar.zst","size":512,"url":""},
        ]});
        let render = |show_download_urls, json| -> Result<String> {
            let mut out = Vec::new();
            View::Job { show_download_urls }.write(&mut out, &data, json)?;
            Ok(String::from_utf8(out)?)
        };
        let default = render(false, false)?;
        assert!(default.contains("demo.pkg.tar.zst") && default.contains("2.0 KiB"));
        assert!(default.contains("Hidden (use --verbose)"));
        assert!(!default.contains("example.invalid") && !default.contains("fake-token"));
        let verbose = render(true, false)?;
        assert!(verbose.contains(url));
        for text in [&default, &verbose] {
            for name in ["unlinked.pkg.tar.zst", "empty.pkg.tar.zst"] {
                assert!(
                    text.lines()
                        .any(|line| line.starts_with(name) && line.ends_with("  -"))
                );
            }
        }
        for show_download_urls in [false, true] {
            assert_eq!(
                serde_json::from_str::<V>(&render(show_download_urls, true)?)?,
                data
            );
        }
        Ok(())
    }

    #[test]
    fn status_verbose_sanitizes_package_metadata() -> Result<()> {
        let data = json!({"id":42,"status":"success","artifacts":[
            {"name":"empty.pkg.tar.zst","size":512,"pkginfo":{}},
            {"name":"demo.pkg.tar.zst","size":2048,"pkginfo":{
                "conflicts":["old-demo"],
                "provides":["demo-api=2"],
                "optdepend":["bash: shell"],
                "depend":["one\tline","two","two"],
                "license":["MIT"],
                "arch":"x86_64",
                "url":"https://example.org/demo",
                "pkgdesc":"demo\u{1b}[31m\nline",
                "pkgver":"2:1.4-3",
                "pkgname":"demo",
                "extra_field":"tail",
            }},
        ]});
        let render = |show_download_urls| -> Result<String> {
            let mut out = Vec::new();
            View::Job { show_download_urls }.write(&mut out, &data, false)?;
            Ok(String::from_utf8(out)?)
        };
        assert!(!render(false)?.contains(".PKGINFO"));
        let verbose = render(true)?;
        assert!(!verbose.contains(".PKGINFO for empty.pkg.tar.zst"));
        assert!(verbose.contains(".PKGINFO for demo.pkg.tar.zst"));
        assert!(verbose.contains("demo [31m line"));
        assert!(verbose.contains("one line, two, two"));
        assert!(!verbose.contains(['\u{1b}', '\t']));
        let section = verbose
            .split(".PKGINFO for demo.pkg.tar.zst\n")
            .nth(1)
            .context("missing pkginfo section")?;
        let rendered_fields = section
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .collect::<Vec<_>>();
        assert_eq!(
            rendered_fields,
            vec![
                "pkgname",
                "pkgver",
                "pkgdesc",
                "url",
                "arch",
                "license",
                "depend",
                "optdepend",
                "provides",
                "conflicts",
                "extra_field",
            ]
        );
        Ok(())
    }

    #[test]
    fn lists_jobs_with_elapsed_time_and_a_page_cursor() -> Result<()> {
        let age = now();
        let data = json!({"jobs":[
            {"id":42,"name":"linux-zen","arch":"aarch64","status":"success","worker":"qemu",
             "tags":["release","arm"],"created":age-200,"started":age-130,"finished":age-5},
            {"id":41,"name":null,"arch":"x86_64","status":"failed","worker":"native",
             "tags":[],"created":age-300,"started":age-290,"finished":age-280}
        ],"next_before":41});
        let mut out = Vec::new();
        jobs(&mut out, &data, &ListFilters::default())?;
        let output = String::from_utf8(out)?;
        assert!(output.starts_with("ID  NAME"));
        assert!(output.contains("TAGS"));
        assert!(output.contains("linux-zen"));
        assert!(output.contains("release, arm"));
        assert!(output.contains("aarch64  qemu"));
        assert!(output.contains("2m 5s"));
        assert!(output.contains("kilnc list --before 41"));
        let legacy_line = output
            .lines()
            .find(|line| line.starts_with("41 "))
            .context("missing legacy row")?;
        assert!(legacy_line.contains("41  - "));
        assert!(legacy_line.contains("native  - "));
        Ok(())
    }

    #[test]
    fn preserves_list_filters_in_next_page_hint_and_renders_status_name_and_tags() -> Result<()> {
        let age = now();
        let data = json!({"jobs":[
            {"id":10,"name":"demo","arch":"x86_64","status":"running","worker":"native",
             "tags":["nightly","ci"],"created":age-10,"started":age-5}
        ],"next_before":10});
        let filters = ListFilters {
            status: Some("running".into()),
            arch: Some("x86_64".into()),
            tags: vec!["nightly".into()],
            limit: Some(1),
        };
        let mut out = Vec::new();
        jobs(&mut out, &data, &filters)?;
        let list_text = String::from_utf8(out)?;
        assert!(
            list_text.contains(
                "Next page: kilnc list --status running --arch x86_64 --tag nightly --limit 1 --before 10"
            )
        );

        let mut status_out = Vec::new();
        View::Job {
            show_download_urls: false,
        }
        .write(&mut status_out, &data["jobs"][0], false)?;
        let status_text = String::from_utf8(status_out)?;
        assert!(status_text.contains("Name"));
        assert!(status_text.contains("demo"));
        assert!(status_text.contains("Tags"));
        assert!(status_text.contains("nightly, ci"));

        let legacy_job = json!({"id":5,"arch":"x86_64","status":"failed","artifacts":[]});
        let mut legacy_out = Vec::new();
        View::Job {
            show_download_urls: false,
        }
        .write(&mut legacy_out, &legacy_job, false)?;
        let legacy_text = String::from_utf8(legacy_out)?;
        assert!(
            legacy_text
                .lines()
                .any(|line| line.starts_with("Name") && line.ends_with("  -"))
        );
        assert!(
            legacy_text
                .lines()
                .any(|line| line.starts_with("Tags") && line.ends_with("  -"))
        );
        Ok(())
    }

    #[test]
    fn describes_offline_workers_without_terminal_controls() -> Result<()> {
        let data = json!({"workers":[{"id":"arm","arch":"aarch64","profiles":["extra-aarch64"],
            "status":{"online":false,"error":"connection lost\u{001b}[0m\nretrying"}}]});
        let mut out = Vec::new();
        workers(&mut out, &data)?;
        let output = String::from_utf8(out)?;
        assert!(output.contains("offline"));
        assert!(output.contains("connection lost [0m retrying"));
        assert!(!output.contains('\u{1b}'));
        Ok(())
    }

    #[test]
    fn renders_remote_workers_and_diagnosis_cleanly() -> Result<()> {
        let w = json!({"workers":[{
            "id":"arm-agent",
            "mode":"remote",
            "arch":"aarch64",
            "kinds":["arch-pkg","image"],
            "labels":["native","kvm"],
            "paused":true,
            "online":true,
            "profiles":["extra-aarch64"],
            "status":{"online":true,"load":0.42,"available":4096}
        }]});
        let mut out = Vec::new();
        workers(&mut out, &w)?;
        let text = String::from_utf8(out)?;
        assert!(text.starts_with("WORKER"));
        assert!(text.contains("remote"));
        assert!(text.contains("paused"));
        assert!(text.contains("arch-pkg, image"));
        assert!(text.contains("native, kvm"));

        let diag = json!({
            "id": 9,
            "status": "failed",
            "analysis": {
                "category": "DEPENDENCY_MISSING",
                "stage": "deps",
                "summary": "Missing dependencies: foo-devel",
                "missing_dependencies": ["foo-devel"],
                "failed_files": [],
                "suggested_actions": ["Add foo-devel"],
                "error_excerpt": "error: target not found: foo-devel"
            }
        });
        let mut out2 = Vec::new();
        diagnosis_view(&mut out2, &diag)?;
        let text2 = String::from_utf8(out2)?;
        assert!(text2.contains("DEPENDENCY_MISSING"));
        assert!(text2.contains("foo-devel"));
        assert!(text2.contains("Suggested actions:"));
        Ok(())
    }

    #[test]
    fn renders_wait_summary_with_and_without_names_and_errors() -> Result<()> {
        let plain = json!({
            "ok": true,
            "jobs": [
                {"id": 10, "name": null, "arch": "x86_64", "status": "success", "duration_seconds": 12},
                {"id": 11, "arch": "aarch64", "status": "success", "duration_seconds": 75}
            ]
        });
        let mut out = Vec::new();
        View::Wait.write(&mut out, &plain, false)?;
        let text = String::from_utf8(out)?;
        assert!(text.starts_with("ID  NAME"));
        assert!(text.contains("10  -     success  x86_64   12s"));
        assert!(text.contains("11  -     success  aarch64  1m 15s"));

        let named_with_error = json!({
            "ok": false,
            "jobs": [
                {"id": 20, "name": "linux-zen", "arch": "x86_64", "status": "success", "duration_seconds": 5},
                {"id": 21, "name": "mesa-git", "arch": "aarch64", "status": "failed", "duration_seconds": 9, "error": "build failed"}
            ]
        });
        let mut out2 = Vec::new();
        View::Wait.write(&mut out2, &named_with_error, false)?;
        let text2 = String::from_utf8(out2)?;
        assert!(text2.starts_with("ID  NAME"));
        assert!(text2.contains("linux-zen"));
        assert!(text2.contains("mesa-git"));
        assert!(text2.contains("ERROR"));
        assert!(text2.contains("build failed"));

        let mut out3 = Vec::new();
        View::Wait.write(&mut out3, &named_with_error, true)?;
        assert_eq!(serde_json::from_slice::<V>(&out3)?, named_with_error);
        Ok(())
    }

    #[test]
    fn status_renders_compact_namcap_by_default_and_sanitizes_verbose_messages() -> Result<()> {
        let url = "https://example.invalid/downloads/42/demo.pkg.tar.zst?token=secret-token";
        let data = json!({
            "id": 42,
            "status": "success",
            "artifacts": [{"name": "demo.pkg.tar.zst", "size": 1024, "url": url}],
            "namcap": {
                "mode": "warn",
                "status": "failed",
                "error_count": 1,
                "warning_count": 1,
                "info_count": 0,
                "truncated": true,
                "messages": [
                    "demo E: bad\u{1b}[31m\tcontrol\nline",
                    "demo W: clean warning"
                ]
            }
        });
        let render = |show_download_urls, json| -> Result<String> {
            let mut out = Vec::new();
            View::Job { show_download_urls }.write(&mut out, &data, json)?;
            Ok(String::from_utf8(out)?)
        };
        let default = render(false, false)?;
        assert!(default.contains("Namcap"));
        assert!(default.contains("warn / failed (1E, 1W, 0I, truncated)"));
        assert!(default.contains("Hidden (use --verbose)"));
        assert!(!default.contains("secret-token"));
        assert!(!default.contains("Namcap Summary"));
        assert!(!default.contains("clean warning"));

        let verbose = render(true, false)?;
        assert!(verbose.contains("Namcap Summary"));
        assert!(verbose.contains("Namcap messages:"));
        assert!(verbose.contains("demo E: bad [31m control line"));
        assert!(verbose.contains("demo W: clean warning"));
        assert!(verbose.contains(url));
        assert!(!verbose.contains(['\u{1b}', '\t']));

        assert_eq!(serde_json::from_str::<V>(&render(false, true)?)?, data);
        Ok(())
    }
}
