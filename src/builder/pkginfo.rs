use super::*;
use std::{collections::BTreeSet, os::fd::OwnedFd, os::unix::net::UnixStream, time::Instant};

const MAX_BYTES: usize = 64 * 1024;
const MAX_VALUE_BYTES: usize = 2048;
const MAX_LIST_ITEMS: usize = 128;
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) const CORE_FIELDS: [&str; 3] = ["pkgname", "pkgver", "arch"];

pub(super) fn read(path: &Path, warn: impl FnMut(&str)) -> Result<serde_json::Map<String, V>> {
    let mut command = Command::new("bsdtar");
    command.arg("-xOf").arg(path).arg(".PKGINFO");
    Ok(parse(&extract(command, EXTRACT_TIMEOUT)?, warn))
}

fn extract(mut command: Command, timeout: Duration) -> Result<Vec<u8>> {
    // Use a socket so stalled output can be interrupted without blocking a reader thread.
    let (mut output, writer) = UnixStream::pair()?;
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::null())
        .spawn()
        .context("start bsdtar")?;
    drop(command);

    let remaining = || {
        let time = deadline.saturating_duration_since(Instant::now());
        ensure!(!time.is_zero(), "extraction timed out");
        Ok(time)
    };
    let result = (|| -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut buf = [0; 8192];
        loop {
            output.set_read_timeout(Some(remaining()?))?;
            let limit = buf.len().min(MAX_BYTES + 1 - data.len());
            let n = match output.read(&mut buf[..limit]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    bail!("extraction timed out");
                }
                result => result?,
            };
            if n == 0 {
                break;
            }
            ensure!(
                data.len() + n <= MAX_BYTES,
                "exceeds the {MAX_BYTES}-byte extraction limit"
            );
            data.extend_from_slice(&buf[..n]);
        }
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "bsdtar failed ({status})");
                return Ok(data);
            }
            thread::sleep(remaining()?.min(Duration::from_millis(10)));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        child.wait().context("reap bsdtar")?;
    }
    result
}

fn parse(data: &[u8], mut warn: impl FnMut(&str)) -> serde_json::Map<String, V> {
    let mut fields = serde_json::Map::new();
    let mut rejected = BTreeSet::new();
    for line in data.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let decoded = std::str::from_utf8(line);
        // Identify the field even when UTF-8 decoding fails partway through its value.
        let prefix = match decoded {
            Ok(text) => text,
            Err(e) => std::str::from_utf8(&line[..e.valid_up_to()]).expect("valid UTF-8 prefix"),
        };
        let key = prefix
            .trim_start()
            .split(|c: char| c.is_ascii_whitespace() || c == '=')
            .next()
            .unwrap_or_default();
        let (max_bytes, repeated) = match key {
            "pkgname" | "arch" => (255, false),
            "pkgver" => (512, false),
            "pkgdesc" | "url" => (MAX_VALUE_BYTES, false),
            "license" | "depend" | "optdepend" | "provides" | "conflicts" => {
                (MAX_VALUE_BYTES, true)
            }
            _ => continue,
        };
        if rejected.contains(key) {
            continue;
        }
        let value = decoded
            .ok()
            .and_then(|text| text.split_once(" = "))
            .filter(|(field, _)| *field == key)
            .map(|(_, value)| value);
        let reason = match value {
            None => "malformed line",
            Some(value) if value.len() > max_bytes => "value exceeds the byte limit",
            Some(value) if !valid_value(key, value) => "invalid value",
            Some(value) if repeated => {
                let values = fields.entry(key).or_insert_with(|| json!([]));
                let list = values.as_array_mut().expect("list field");
                if list.len() < MAX_LIST_ITEMS {
                    list.push(json!(value));
                    continue;
                }
                "too many values"
            }
            Some(_) if fields.contains_key(key) => "duplicate field",
            Some(value) => {
                fields.insert(key.to_owned(), json!(value));
                continue;
            }
        };
        fields.remove(key);
        rejected.insert(key);
        warn(&format!("omitted {key}: {reason}"));
    }
    fields
}

fn valid_value(key: &str, value: &str) -> bool {
    match key {
        "pkgname" | "arch" => valid(value),
        "pkgver" => valid_pkgver(value),
        _ => !value.trim().is_empty() && !value.chars().any(char::is_control),
    }
}

fn valid_pkgver(value: &str) -> bool {
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let Some((version, release)) = value.split_once('-') else {
        return false;
    };
    let version = match version.split_once(':') {
        Some((epoch, version)) if numeric(epoch) => version,
        Some(_) => return false,
        None => version,
    };
    !version.is_empty()
        && version
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"/:".contains(&b))
        && release.split_once('.').map_or_else(
            || numeric(release),
            |(major, minor)| numeric(major) && numeric(minor),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORE: &[u8] = b"pkgname = demo\npkgver = 2:1.3-1.2\narch = any\n";

    #[test]
    fn parses_allowed_fields_and_preserves_list_values() {
        let mut data = CORE.to_vec();
        data.extend_from_slice(
            b"# Generated by makepkg\r\npkgdesc = left = right\r\nurl = https://example.org\nlicense = MIT\nlicense = BSD-2-Clause\ndepend = glibc>=2\ndepend = glibc>=2\noptdepend = python: optional scripting\nprovides = demo-api=2\nconflicts = demo-old\nsize = 1234\npackager = ignored",
        );
        assert_eq!(
            V::Object(parse(&data, |warning| panic!("{warning}"))),
            json!({
                "pkgname": "demo", "pkgver": "2:1.3-1.2", "arch": "any",
                "pkgdesc": "left = right", "url": "https://example.org",
                "license": ["MIT", "BSD-2-Clause"], "depend": ["glibc>=2", "glibc>=2"],
                "optdepend": ["python: optional scripting"], "provides": ["demo-api=2"],
                "conflicts": ["demo-old"],
            })
        );
    }

    #[test]
    fn rejects_bad_fields_without_losing_valid_fields() {
        let mut data = CORE.to_vec();
        data.extend_from_slice(b"pkgdesc = junk\xff\nurl=https://example.org\nlicense = MIT\n");
        data.extend_from_slice(b"optdepend = old\noptdepend = \x1b[31m\n");
        data.extend_from_slice(b"provides = ");
        data.extend(vec![b'a'; MAX_VALUE_BYTES + 1]);
        data.push(b'\n');
        data.extend(b"depend = demo\n".repeat(MAX_LIST_ITEMS + 1));
        let mut warnings = Vec::new();
        assert_eq!(
            V::Object(parse(&data, |warning| warnings.push(warning.to_owned()))),
            json!({"pkgname": "demo", "pkgver": "2:1.3-1.2", "arch": "any", "license": ["MIT"]})
        );
        assert_eq!(warnings.len(), 5);
        for key in ["pkgdesc", "url", "optdepend", "provides", "depend"] {
            assert!(warnings.iter().any(|warning| warning.contains(key)));
        }
    }

    #[test]
    fn validates_core_fields_and_rejects_duplicates() {
        let fields = parse(
            b"pkgname = demo\npkgname = other\npkgver = 1-\narch = x86 64\n",
            |_| {},
        );
        assert!(fields.is_empty());
        for version in ["1.0-1", "1:1.2+r17-1.1", "0:r34.abcd-2"] {
            assert!(valid_pkgver(version), "{version}");
        }
        for version in ["1.0", "1.0-1 ", "../1-1", ":1-1", "1-1.2.3", "1:x:y-2"] {
            assert!(!valid_pkgver(version), "{version}");
        }
    }

    #[test]
    fn enforces_extraction_limit() -> Result<()> {
        let read_bytes = |count: usize| {
            let mut command = Command::new("head");
            command.args(["-c", &count.to_string(), "/dev/zero"]);
            extract(command, Duration::from_secs(2))
        };
        assert_eq!(read_bytes(MAX_BYTES)?.len(), MAX_BYTES);
        assert!(
            read_bytes(MAX_BYTES + 1)
                .unwrap_err()
                .to_string()
                .contains("limit")
        );
        Ok(())
    }

    #[test]
    fn times_out_waiting_for_output_and_exit() {
        for script in ["exec sleep 30", "exec 1>&-; exec sleep 30"] {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            let start = Instant::now();
            let error = extract(command, Duration::from_millis(100)).unwrap_err();
            assert!(error.to_string().contains("timed out"), "{error:#}");
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }
}
