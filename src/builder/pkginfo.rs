use super::*;
use std::{collections::BTreeSet, os::fd::OwnedFd, os::unix::net::UnixStream, time::Instant};

const MAX_BYTES: usize = 64 * 1024;
const MAX_VALUE_BYTES: usize = 2048;
const MAX_LIST_ITEMS: usize = 128;
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(5);

const CORE_FIELDS: [&str; 3] = ["pkgname", "pkgver", "arch"];

pub(super) struct PkgInfo {
    pub fields: serde_json::Map<String, V>,
    pub warnings: Vec<String>,
}

pub(super) fn read(path: &Path) -> Result<PkgInfo> {
    ensure!(
        !path.as_os_str().is_empty() && path != Path::new("-"),
        "invalid package path"
    );
    let mut command = Command::new("bsdtar");
    command.arg("-xqOf").arg(path).arg("--").arg(".PKGINFO");
    parse(&extract(command, EXTRACT_TIMEOUT)?)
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
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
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

fn parse(data: &[u8]) -> Result<PkgInfo> {
    let mut fields = serde_json::Map::new();
    let mut rejected = BTreeSet::new();
    let mut warnings = Vec::new();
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
        let (field_name, max_bytes, repeated, core) = match key {
            "pkgname" | "arch" => (key, 255, false, true),
            "pkgver" => (key, 512, false, true),
            "pkgdesc" | "url" => (key, MAX_VALUE_BYTES, false, false),
            "license" | "depend" | "optdepend" | "provides" => (key, MAX_VALUE_BYTES, true, false),
            "conflict" => ("conflicts", MAX_VALUE_BYTES, true, false),
            _ => continue,
        };
        if rejected.contains(field_name) {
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
            Some(value) if !valid_value(field_name, value) => "invalid value",
            Some(value) if repeated => {
                let values = fields.entry(field_name).or_insert_with(|| json!([]));
                let list = values.as_array_mut().expect("list field");
                if list.len() < MAX_LIST_ITEMS {
                    list.push(json!(value));
                    continue;
                }
                "too many values"
            }
            Some(_) if fields.contains_key(field_name) => "duplicate field",
            Some(value) => {
                fields.insert(field_name.to_owned(), json!(value));
                continue;
            }
        };
        if core {
            bail!("invalid {field_name}: {reason}");
        }
        fields.remove(field_name);
        rejected.insert(field_name);
        warnings.push(format!("omitted {field_name}: {reason}"));
    }
    for key in CORE_FIELDS {
        ensure!(fields.contains_key(key), "missing {key}");
    }
    Ok(PkgInfo { fields, warnings })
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
    fn parses_allowed_fields_and_preserves_list_values() -> Result<()> {
        let mut data = CORE.to_vec();
        data.extend_from_slice(
            b"# Generated by makepkg\r\npkgdesc = left = right\r\nurl = https://example.org\nlicense = MIT\nlicense = BSD-2-Clause\ndepend = glibc>=2\ndepend = glibc>=2\noptdepend = python: optional scripting\nprovides = demo-api=2\nconflict = demo-old\nconflict = legacy-demo\nconflicts = ignored-plural\nsize = 1234\npackager = ignored",
        );
        let parsed = parse(&data)?;
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(
            V::Object(parsed.fields),
            json!({
                "pkgname": "demo", "pkgver": "2:1.3-1.2", "arch": "any",
                "pkgdesc": "left = right", "url": "https://example.org",
                "license": ["MIT", "BSD-2-Clause"], "depend": ["glibc>=2", "glibc>=2"],
                "optdepend": ["python: optional scripting"], "provides": ["demo-api=2"],
                "conflicts": ["demo-old", "legacy-demo"],
            })
        );
        Ok(())
    }

    #[test]
    fn rejects_bad_fields_without_losing_valid_fields() -> Result<()> {
        let mut data = CORE.to_vec();
        data.extend_from_slice(b"pkgdesc = junk\xff\nurl=https://example.org\nlicense = MIT\n");
        data.extend_from_slice(b"optdepend = old\noptdepend = \x1b[31m\n");
        data.extend_from_slice(b"provides = ");
        data.extend(vec![b'a'; MAX_VALUE_BYTES + 1]);
        data.push(b'\n');
        data.extend(b"depend = demo\n".repeat(MAX_LIST_ITEMS + 1));
        data.extend(b"conflict = old-demo\n".repeat(MAX_LIST_ITEMS + 1));
        let parsed = parse(&data)?;
        assert_eq!(
            V::Object(parsed.fields),
            json!({"pkgname": "demo", "pkgver": "2:1.3-1.2", "arch": "any", "license": ["MIT"]})
        );
        assert_eq!(parsed.warnings.len(), 6, "{:?}", parsed.warnings);
        for key in [
            "pkgdesc",
            "url",
            "optdepend",
            "provides",
            "depend",
            "conflicts",
        ] {
            assert!(
                parsed.warnings.iter().any(|warning| warning.contains(key)),
                "missing warning for {key}: {:?}",
                parsed.warnings
            );
        }
        Ok(())
    }

    #[test]
    fn validates_core_fields_and_rejects_duplicates() {
        for (input, expected_err) in [
            (&b""[..], "missing pkgname"),
            (b"pkgname = demo\npkgver = 1.0-1\n", "missing arch"),
            (b"pkgname = demo\narch = any\n", "missing pkgver"),
            (
                b"pkgname = demo\npkgname = other\npkgver = 1.0-1\narch = any\n",
                "invalid pkgname: duplicate field",
            ),
            (
                b"pkgname = demo\npkgver = 1.0-1\npkgver = 2.0-1\narch = any\n",
                "invalid pkgver: duplicate field",
            ),
            (
                b"pkgname = demo\npkgver = 1.0-1\narch = x86_64\narch = aarch64\n",
                "invalid arch: duplicate field",
            ),
            (
                b"pkgname = bad/name\npkgver = 1.0-1\narch = any\n",
                "invalid pkgname: invalid value",
            ),
            (
                b"pkgname = demo\npkgver = 1-\narch = any\n",
                "invalid pkgver: invalid value",
            ),
            (
                b"pkgname = demo\npkgver = 1.0-1\narch = x86 64\n",
                "invalid arch: invalid value",
            ),
            (
                b"pkgname = demo\npkgver = 1.0-1\narch=x86_64\n",
                "invalid arch: malformed line",
            ),
        ] {
            let err = parse(input).err().expect("expected parse error");
            assert!(
                err.to_string().contains(expected_err),
                "expected {expected_err:?}, got {err:#}"
            );
        }
        for version in ["1.0-1", "1:1.2+r17-1.1", "0:r34.abcd-2"] {
            assert!(valid_pkgver(version), "{version}");
        }
        for version in ["1.0", "1.0-1 ", "../1-1", ":1-1", "1-1.2.3", "1:x:y-2"] {
            assert!(!valid_pkgver(version), "{version}");
        }
    }

    #[test]
    fn rejects_dash_package_path() {
        let err = read(Path::new("-")).err().expect("expected path error");
        assert!(err.to_string().contains("invalid package path"), "{err:#}");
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
