use crate::*;

pub(crate) const INFO_SCRIPT: &str = include_str!("pkgbuild-info.sh");
pub(crate) const PIN_SCRIPT: &str = include_str!("pin-git.sh");

pub(crate) fn full_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn git_source(value: &str) -> bool {
    let url = value.split_once("::").map_or(value, |(_, url)| url);
    url.starts_with("git://") || url.starts_with("git+") && url.contains("://")
}

fn pinned_source(source: &str, commit: &str) -> String {
    let base = source.split(['#', '?']).next().unwrap_or(source);
    let query = source
        .split_once('?')
        .map_or("", |(_, query)| query.split('#').next().unwrap_or(""));
    let mut pinned = base.to_owned();
    if !query.is_empty() {
        pinned.push('?');
        pinned.push_str(query);
    }
    pinned.push_str("#commit=");
    pinned.push_str(commit);
    pinned
}

pub(crate) fn validate_pins(pins: &V) -> Result<&Vec<V>> {
    let entries = pins.as_array().context("git_sources must be an array")?;
    ensure!(entries.len() <= 128, "too many Git sources");
    let mut keys = std::collections::BTreeSet::new();
    for entry in entries {
        let source = entry["source"]
            .as_str()
            .filter(|value| {
                value.len() <= 4096 && !value.chars().any(char::is_control) && git_source(value)
            })
            .context("invalid Git source")?;
        ensure!(keys.insert(source), "duplicate Git source");
        ensure!(
            entry["commit"].as_str().is_some_and(full_commit),
            "Git source requires a full commit hash"
        );
        ensure!(
            entry["ref"].as_str().is_some_and(|value| {
                !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
            }),
            "invalid Git source ref"
        );
        let tag = source
            .split_once('#')
            .is_some_and(|(_, fragment)| fragment.starts_with("tag="));
        let signed = source
            .split_once('?')
            .is_some_and(|(_, query)| query.split('#').next() == Some("signed"));
        ensure!(
            !(tag && signed),
            "cannot replace a signed Git tag with a commit"
        );
    }
    Ok(entries)
}

pub(crate) fn apply_pins(path: &Path, pins: &V) -> Result<()> {
    let entries = validate_pins(pins)?;
    if entries.is_empty() {
        return Ok(());
    }
    let mut file = fs::OpenOptions::new().append(true).open(path)?;
    write!(file, "\n{PIN_SCRIPT}\n_kiln_pin_git_sources")?;
    for entry in entries {
        let source = entry["source"].as_str().context("missing Git source")?;
        let commit = entry["commit"].as_str().context("missing Git commit")?;
        for arg in [source, &pinned_source(source, commit)] {
            write!(file, " '{}'", arg.replace('\'', "'\\''"))?;
        }
    }
    writeln!(file, " || return 1\nunset -f _kiln_pin_git_sources")?;
    Ok(())
}

pub(crate) fn expected_version(value: &str) -> &str {
    value.strip_prefix("0:").unwrap_or(value)
}
