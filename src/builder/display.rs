use super::*;

pub(super) enum View {
    Health,
    Workers,
    List,
    Job,
}

impl View {
    pub(super) fn print(self, data: V, json: bool) -> Result<()> {
        let mut out = std::io::stdout().lock();
        if json {
            serde_json::to_writer_pretty(&mut out, &data)?;
            writeln!(out)?;
            return Ok(());
        }
        match self {
            Self::Health => table(
                &mut out,
                ["STATUS", "API VERSION"],
                &[[cell(&data["status"]), cell(&data["api_version"])]],
            )?,
            Self::Workers => workers(&mut out, &data)?,
            Self::List => jobs(&mut out, &data)?,
            Self::Job => job(&mut out, &data)?,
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
        _ => "-".into(),
    }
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
        let state = if status["online"] != true {
            "offline"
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
        let profiles = worker["profiles"]
            .as_array()
            .filter(|profiles| !profiles.is_empty())
            .map_or_else(
                || "-".into(),
                |profiles| profiles.iter().map(cell).collect::<Vec<_>>().join(", "),
            );
        rows.push([
            cell(&worker["id"]),
            cell(&worker["arch"]),
            state.into(),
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
        ["WORKER", "ARCH", "STATE", "LOAD", "FREE MEM", "PROFILES"],
        &rows,
    )?;
    if !notes.is_empty() {
        writeln!(out)?;
        table(out, ["WORKER", "DETAIL"], &notes)?;
    }
    Ok(())
}

fn jobs(out: &mut impl Write, data: &V) -> Result<()> {
    let jobs = data["jobs"].as_array().context("missing job list")?;
    if jobs.is_empty() {
        writeln!(out, "No jobs.")?;
        return Ok(());
    }
    let now = now();
    let rows = jobs
        .iter()
        .map(|job| {
            [
                cell(&job["id"]),
                cell(&job["status"]),
                cell(&job["arch"]),
                cell(&job["worker"]),
                age(job, now),
                elapsed(job, now),
            ]
        })
        .collect::<Vec<_>>();
    table(
        out,
        ["ID", "STATUS", "ARCH", "WORKER", "AGE", "DURATION"],
        &rows,
    )?;
    if let Some(before) = data["next_before"].as_u64() {
        writeln!(out, "\nNext page: kilnc list --before {before}")?;
    }
    Ok(())
}

fn job(out: &mut impl Write, job: &V) -> Result<()> {
    let now = now();
    let mut rows = vec![
        ["ID".into(), cell(&job["id"])],
        ["Status".into(), cell(&job["status"])],
        ["Architecture".into(), cell(&job["arch"])],
        ["Profile".into(), cell(&job["profile"])],
        ["Worker".into(), cell(&job["worker"])],
        ["Age".into(), age(job, now)],
        ["Duration".into(), elapsed(job, now)],
    ];
    if job["error"].as_str().is_some_and(|error| !error.is_empty()) {
        rows.push(["Error".into(), cell(&job["error"])]);
    }
    table(out, ["FIELD", "VALUE"], &rows)?;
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
                    cell(&file["url"]),
                ]
            })
            .collect::<Vec<_>>();
        writeln!(out)?;
        table(out, ["ARTIFACT", "SIZE", "DOWNLOAD URL"], &files)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_jobs_with_elapsed_time_and_a_page_cursor() -> Result<()> {
        let age = now();
        let data = json!({"jobs":[{"id":42,"arch":"aarch64","status":"success","worker":"qemu",
            "created":age-200,"started":age-130,"finished":age-5}],"next_before":42});
        let mut out = Vec::new();
        jobs(&mut out, &data)?;
        let output = String::from_utf8(out)?;
        assert!(output.starts_with("ID  STATUS"));
        assert!(output.contains("aarch64  qemu"));
        assert!(output.contains("2m 5s"));
        assert!(output.contains("kilnc list --before 42"));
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
}
