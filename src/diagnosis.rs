use crate::*;
use std::collections::BTreeSet;

/// Strip ANSI CSI / OSC escape sequences so logs are clean for pattern matching and AI agents.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' || (ch == '\x1b' && chars.peek() == Some(&'\\')) {
                            if ch == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// Produce backward-compatible `code` plus structured `analysis` from job metadata and log tail.
pub fn analyze(status: &str, error: &str, log_text: &str) -> V {
    analyze_with_namcap(status, error, log_text, "off", None)
}

/// Analyze job failure with explicit namcap mode and persisted namcap summary context.
pub(crate) fn analyze_with_namcap(
    status: &str,
    error: &str,
    log_text: &str,
    namcap_mode: &str,
    namcap_summary: Option<&V>,
) -> V {
    let legacy_code = match status {
        "failed" if error.contains("hooks") => "HOOK_UNSUPPORTED",
        "failed" => "BUILD_FAILED",
        "interrupted" => "SERVER_RESTART",
        "skipped" => "DEPENDENCY_FAILED",
        _ => "NONE",
    };

    if !matches!(status, "failed" | "interrupted" | "skipped") {
        return json!({
            "code": legacy_code,
            "category": "NONE",
            "stage": V::Null,
            "summary": format!("Job status is {status}"),
            "missing_dependencies": [],
            "failed_files": [],
            "error_excerpt": "",
            "suggested_actions": [],
        });
    }

    let lines: Vec<&str> = log_text.lines().collect();
    let error_lower = error.to_ascii_lowercase();
    let strict = namcap_mode == "strict";
    let has_explicit_namcap_error = error_lower.starts_with("namcap check failed:");
    let has_strict_failed_summary =
        strict && namcap_summary.is_some_and(|summary| !namcap::strict_passed(summary));
    // Build logs can contain arbitrary text. Recognize namcap only with worker metadata.
    let namcap_range = (namcap_mode != "off"
        && (namcap_summary.is_some() || (strict && has_explicit_namcap_error)))
        .then(|| namcap_section(&lines))
        .flatten();
    let is_namcap_failure = status == "failed"
        && strict
        && !is_worker_transport_error(&error_lower)
        && (has_strict_failed_summary || has_explicit_namcap_error);

    if is_namcap_failure {
        let clean = namcap_range
            .map(|range| strip_ansi(&lines[range].join("\n")))
            .unwrap_or_default();
        let excerpt_source: Vec<&str> = clean.lines().collect();
        let summary = if error.trim().is_empty() {
            "namcap package validation failed in strict mode".to_owned()
        } else {
            error.to_owned()
        };
        let excerpt = extract_namcap_excerpt(&excerpt_source, error);
        return json!({
            "code": "NAMCAP_FAILED",
            "category": "NAMCAP_FAILED",
            "stage": "namcap",
            "summary": summary,
            "missing_dependencies": [],
            "failed_files": [],
            "error_excerpt": excerpt,
            "suggested_actions": [
                "Inspect the namcap E: findings in error_excerpt or job.namcap.messages",
                "Fix the packaging issue in PKGBUILD or re-submit with --namcap warn if non-fatal checks are desired",
            ],
        });
    }

    let analysis_clean = if let Some(range) = namcap_range {
        let mut text = lines[..range.start].join("\n");
        text.push('\n');
        text.push_str(&lines[range.end..].join("\n"));
        strip_ansi(&text)
    } else {
        strip_ansi(log_text)
    };
    let analysis_lines: Vec<&str> = analysis_clean.lines().collect();
    let stage = detect_stage(&analysis_lines);
    let missing_deps = extract_missing_deps(&analysis_lines);
    let failed_files = extract_failed_files(&analysis_lines);
    let combined_lower = format!("{}\n{}", error, analysis_clean).to_ascii_lowercase();
    let compiler_error = find_compiler_error(&analysis_lines);

    let (category, summary, actions) = classify(
        status,
        error,
        &combined_lower,
        stage,
        &missing_deps,
        &failed_files,
        compiler_error.as_ref(),
    );

    let (excerpt, failed_files) = match (category, compiler_error) {
        ("COMPILE_ERROR", Some(CompilerError::CmakePolicy(block))) => {
            (block.join("\n"), extract_failed_files(block))
        }
        ("COMPILE_ERROR", Some(CompilerError::Other { index, .. })) => (
            extract_error_excerpt(&analysis_lines, error, Some(index)),
            failed_files,
        ),
        _ => (
            extract_error_excerpt(&analysis_lines, error, None),
            failed_files,
        ),
    };

    json!({
        "code": legacy_code,
        "category": category,
        "stage": stage,
        "summary": summary,
        "missing_dependencies": missing_deps,
        "failed_files": failed_files,
        "error_excerpt": excerpt,
        "suggested_actions": actions,
    })
}

fn makepkg_function_stage(function: &str) -> Option<&'static str> {
    let (name, _) = function.split_once("()")?;
    match name {
        "prepare" => Some("prepare"),
        "pkgver" => Some("pkgver"),
        "build" => Some("build"),
        "check" => Some("check"),
        "package" => Some("package"),
        _ if name.starts_with("package_") => Some("package"),
        _ => None,
    }
}

fn stage_marker(line: &str) -> Option<&str> {
    line.trim()
        .strip_prefix("==> [kiln:stage=")
        .and_then(|rest| rest.strip_suffix(']'))
        .filter(|stage| !stage.is_empty())
}

fn namcap_section(lines: &[&str]) -> Option<std::ops::Range<usize>> {
    if let Some(end) = lines
        .iter()
        .rposition(|line| stage_marker(line) == Some("namcap:end"))
    {
        // A tail read can begin after the opening marker.
        let start = lines[..end]
            .iter()
            .rposition(|line| stage_marker(line) == Some("namcap"))
            .unwrap_or(0);
        return Some(start..end + 1);
    }
    // Logs written before the end marker was added use the next stage as the boundary.
    let start = lines
        .iter()
        .rposition(|line| stage_marker(line) == Some("namcap"))?;
    let end = (start + 1..lines.len())
        .find(|&index| stage_marker(lines[index]).is_some())
        .unwrap_or(lines.len());
    Some(start..end)
}

fn is_namcap_error_signal(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("E:")
        || trimmed.split_once(' ').is_some_and(|(p, r)| {
            !p.is_empty() && !p.ends_with(':') && r.trim_start().starts_with("E:")
        })
        || trimmed.starts_with("Traceback (most recent call last):")
        || trimmed.starts_with("Error: ")
        || trimmed.starts_with("==> namcap error:")
        || trimmed.starts_with("==> namcap check failed")
}

fn extract_namcap_excerpt(lines: &[&str], error: &str) -> String {
    if lines.is_empty() {
        return error.to_owned();
    }
    let signal = lines.iter().position(|line| is_namcap_error_signal(line));
    let (start, end) = match signal {
        Some(idx) => {
            let s = idx.saturating_sub(4);
            let e = (idx + 24).min(lines.len());
            (s, e)
        }
        None => {
            let s = lines.len().saturating_sub(30);
            (s, lines.len())
        }
    };
    lines[start..end].join("\n")
}

fn detect_stage<'a>(lines: &[&'a str]) -> Option<&'a str> {
    let mut current = None;
    let mut failed_stage = None;
    for line in lines {
        let trimmed = line.trim();
        if let Some(stage) = stage_marker(trimmed) {
            if !matches!(stage, "namcap" | "namcap:end") {
                current = Some(stage);
            }
        } else if let Some(message) = trimmed.strip_prefix("==> ") {
            if let Some(stage) = message
                .strip_prefix("ERROR: A failure occurred in ")
                .and_then(makepkg_function_stage)
            {
                failed_stage = Some(stage);
            } else if let Some(stage) = message
                .strip_prefix("Starting ")
                .and_then(makepkg_function_stage)
            {
                current = Some(stage);
            } else if message.starts_with("Retrieving sources...") {
                current = Some("fetch");
            } else if is_source_verification(trimmed) {
                current = Some("verify");
            } else if message.starts_with("Extracting sources...") {
                current = Some("extract");
            } else if [
                "Installing missing dependencies...",
                "Checking buildtime dependencies...",
                "Checking runtime dependencies...",
                "Installing missing ARM build dependencies",
            ]
            .iter()
            .any(|prefix| message.starts_with(prefix))
            {
                current = Some("deps");
            }
        }
    }
    failed_stage.or(current)
}

fn is_source_verification(line: &str) -> bool {
    line.starts_with("==> Validating source")
        || line.starts_with("==> Verifying source file signatures")
}

fn extract_missing_deps(lines: &[&str]) -> Vec<String> {
    let mut deps = BTreeSet::new();
    let mut in_missing_block = false;
    for line in lines {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("error: target not found: ") {
            let pkg = rest.trim();
            if !pkg.is_empty() {
                deps.insert(pkg.to_owned());
            }
        } else if let Some(idx) = trimmed.find("unable to satisfy dependency '") {
            let rest = &trimmed[idx + "unable to satisfy dependency '".len()..];
            if let Some((pkg, _)) = rest.split_once('\'')
                && !pkg.is_empty()
            {
                deps.insert(pkg.to_owned());
            }
        } else if trimmed.contains("Missing dependencies:") {
            in_missing_block = true;
            continue;
        } else if in_missing_block {
            if let Some(rest) = trimmed.strip_prefix("-> ") {
                let pkg = rest.trim();
                if !pkg.is_empty() {
                    deps.insert(pkg.to_owned());
                }
            } else if trimmed.starts_with("==>") || trimmed.is_empty() {
                in_missing_block = false;
            }
        }
    }
    deps.into_iter().collect()
}

fn extract_failed_files(lines: &[&str]) -> Vec<String> {
    let mut files = BTreeSet::new();
    let mut verifying = false;
    let mut patch_file = None;
    let mut after_rust_error = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with("==>") {
            verifying = is_source_verification(trimmed);
            patch_file = None;
        }
        if let Some(path) = trimmed.strip_prefix("patching file ") {
            patch_file = Some(path.trim_matches(['\'', '"']));
        }
        let path = if verifying {
            trimmed
                .strip_suffix(" ... FAILED")
                .or_else(|| trimmed.split_once(" ... FAILED (").map(|(path, _)| path))
        } else if trimmed.starts_with("Hunk #") && trimmed.contains(" FAILED at ") {
            patch_file
        } else if let Some(location) = trimmed.strip_prefix("CMake Error at ") {
            let (pos, _) = location.split_once(" (").unwrap_or((location, ""));
            source_path(pos.trim_end_matches(':'))
        } else if let Some(path) = trimmed.strip_prefix("CMake Error in ") {
            path.strip_suffix(':')
        } else if let Some(location) = trimmed.strip_prefix("error: patch failed: ") {
            source_path(location)
        } else if after_rust_error && let Some(location) = trimmed.strip_prefix("--> ") {
            source_path(location)
        } else {
            trimmed.split_once(": ").and_then(|(location, message)| {
                (message.starts_with("error:")
                    || message.starts_with("error[E")
                    || message.starts_with("fatal error:"))
                .then(|| source_path(location))
                .flatten()
            })
        };
        if let Some(path) = path.filter(|p| !p.is_empty()) {
            files.insert(path.to_owned());
        }
        after_rust_error = trimmed.starts_with("error[") || trimmed.starts_with("error:");
    }
    files.into_iter().collect()
}

fn source_path(location: &str) -> Option<&str> {
    let (path, line_or_column) = location.rsplit_once(':')?;
    line_or_column.parse::<u32>().ok()?;
    Some(match path.rsplit_once(':') {
        Some((path, line)) if line.parse::<u32>().is_ok() => path,
        _ => path,
    })
}

fn is_compiler_error(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("CMake Error")
        || line.starts_with("error[E")
        || line.starts_with("error: could not compile ")
        || line.starts_with("error: failed to run custom build command ")
        || line.starts_with("error: failed to select a version for ")
        || line.starts_with("error: no matching package named ")
        || line.contains("undefined reference to")
        || line.contains("fatal error:")
        || line.split_once(": ").is_some_and(|(location, message)| {
            (message.starts_with("error:") || message.starts_with("error[E"))
                && source_path(location).is_some()
        })
}

enum CompilerError<'a> {
    CmakePolicy(&'a [&'a str]),
    Other { index: usize, line: &'a str },
}

fn find_compiler_error<'a>(lines: &'a [&'a str]) -> Option<CompilerError<'a>> {
    for (end, line) in lines.iter().enumerate().rev() {
        if !line
            .to_ascii_lowercase()
            .contains("-dcmake_policy_version_minimum=")
        {
            continue;
        }
        let mut version_hint = None;
        for (start, line) in lines[..end].iter().enumerate().rev().take(19) {
            let line = line.trim_start();
            if line.starts_with("CMake Error") {
                return Some(CompilerError::CmakePolicy(&lines[start..=end]));
            }
            if is_error_signal(line) || line.starts_with("==>") || line.starts_with("-- ") {
                break;
            }
            if line.starts_with("Update the VERSION argument") {
                version_hint = Some(start);
            }
        }
        if let Some(start) = version_hint {
            return Some(CompilerError::CmakePolicy(&lines[start..=end]));
        }
    }
    lines.iter().enumerate().find_map(|(index, line)| {
        is_compiler_error(line).then(|| CompilerError::Other {
            index,
            line: line.trim(),
        })
    })
}

fn transport_message(line: &str) -> &str {
    let line = line.trim();
    let line = line.strip_prefix("==> ").unwrap_or(line);
    line.strip_prefix("error: ").unwrap_or(line)
}

fn is_worker_transport_error(line: &str) -> bool {
    let line = transport_message(line);
    matches!(line, "connect worker socket" | "worker unavailable")
        || line.starts_with("connect worker socket:")
        || line.starts_with("read worker socket frame:")
}

fn is_ssh_auth_error(line: &str, ssh_exit: bool) -> bool {
    let Some((target, methods)) = line.split_once("permission denied (") else {
        return false;
    };
    let Some((methods, _)) = methods.split_once(')') else {
        return false;
    };
    let target = target.trim_end_matches(": ");
    methods.split(',').any(|method| method == "publickey")
        && (line.starts_with("ssh: ")
            || ssh_exit
                && (target.is_empty()
                    || target.contains('@') && !target.contains(char::is_whitespace)))
}

fn is_ssh_transport_error(line: &str, ssh_exit: bool) -> bool {
    let line = transport_message(line);
    line.starts_with("ssh: connect to host ")
        || line.starts_with("ssh: could not resolve hostname ")
        || line.starts_with("kex_exchange_identification: connection closed")
        || line.starts_with("kex_exchange_identification: read: connection reset")
        || is_ssh_auth_error(line, ssh_exit)
}

fn is_source_fetch_failure(lower: &str) -> bool {
    lower.contains("failure while downloading")
        || lower.contains("could not resolve host:")
        || lower.contains("could not resolve host ")
        || lower.contains("the requested url returned error")
        || lower.contains("unable to access 'http")
        || lower.contains("fatal: repository '")
        || lower.contains("fatal: could not read from remote repository")
        || lower.contains("failed to connect to ")
}

fn classify(
    status: &str,
    error: &str,
    lower: &str,
    stage: Option<&str>,
    missing_deps: &[String],
    failed_files: &[String],
    compiler_error: Option<&CompilerError<'_>>,
) -> (&'static str, String, Vec<String>) {
    if status == "skipped" {
        return (
            "DEPENDENCY_FAILED",
            if error.is_empty() {
                "Skipped because an upstream repository dependency failed".into()
            } else {
                error.to_owned()
            },
            vec![
                "Inspect the blocking dependency job referenced in the error".into(),
                "Fix and rebuild the upstream dependency before retrying this package".into(),
            ],
        );
    }
    if status == "interrupted" {
        return (
            "SERVER_RESTART",
            "Build was interrupted by a server or worker restart".into(),
            vec![
                "Retry the job once the worker is back online".into(),
                "Check service logs if restarts happen repeatedly".into(),
            ],
        );
    }
    if error.contains("hooks") {
        return (
            "HOOK_UNSUPPORTED",
            error.to_owned(),
            vec![
                "Enable compat for this package with a local sandbox or migrate its Lilac hook"
                    .into(),
            ],
        );
    }
    if lower.contains("expected package version") {
        return (
            "VERSION_MISMATCH",
            error.to_owned(),
            vec![
                "Compare pkgver() output against the pinned Git source commit".into(),
                "Re-sync recipe metadata or trigger a fresh batch update".into(),
            ],
        );
    }
    if lower.contains("unsupported architecture")
        || lower.contains("is not available for the '")
        || lower.contains("artifact architecture mismatch")
    {
        return (
            "ARCH_UNSUPPORTED",
            "Package does not support the target architecture".into(),
            vec![
                "Check the arch=() array in PKGBUILD".into(),
                "Adjust target architecture selection or prefix_map".into(),
            ],
        );
    }
    let source_fetch_failed = is_source_fetch_failure(lower);
    let error_lower = error.to_ascii_lowercase();
    let ssh_exit = error_lower
        .split(": ")
        .any(|cause| cause == "ssh transport exited with status 255");
    // A remote process can also exit with 255. Require a connection diagnostic.
    if is_worker_transport_error(&error_lower)
        || (compiler_error.is_none()
            && missing_deps.is_empty()
            && !source_fetch_failed
            && !lower.contains("==> error: a failure occurred in ")
            && lower.lines().any(|line| {
                is_worker_transport_error(line) || is_ssh_transport_error(line, ssh_exit)
            }))
    {
        return (
            "TRANSPORT_ERROR",
            "Communication with the build worker failed".into(),
            vec![
                "Inspect worker health via GET /api/v1/nodes or kilnc workers".into(),
                "Verify SSH connectivity, worker daemon status, and socket permissions".into(),
            ],
        );
    }
    if lower.contains("exit status: 124")
        || lower.contains("timed out")
        || lower.contains("timeout:")
    {
        return (
            "TIMEOUT",
            format!(
                "Build exceeded its time limit{}",
                stage.map_or(String::new(), |s| format!(" during {s}"))
            ),
            vec![
                "Increase timeout in server/worker config or time_limit_hours in lilac.yaml".into(),
                "Check whether compilation hung or ran on an underpowered/QEMU worker".into(),
            ],
        );
    }
    if lower.contains("cannot allocate memory")
        || lower.contains("std::bad_alloc")
        || lower.contains("out of memory")
        || lower.contains("oom-killer")
        || (lower.contains("killed") && lower.contains("cc1"))
    {
        return (
            "OOM_KILLED",
            format!(
                "Build ran out of memory{}",
                stage.map_or(String::new(), |s| format!(" during {s}"))
            ),
            vec![
                "Reduce parallel jobs (MAKEFLAGS/NINJA/CARGO_BUILD_JOBS) for this package".into(),
                "Route the build to a worker with higher min_memory_mb".into(),
            ],
        );
    }
    if !missing_deps.is_empty()
        || lower.contains("could not satisfy dependencies")
        || lower.contains("failed to install all missing dependencies")
    {
        let summary = if missing_deps.is_empty() {
            "Missing or unsatisfiable build/runtime dependencies".into()
        } else {
            format!("Missing dependencies: {}", missing_deps.join(", "))
        };
        return (
            "DEPENDENCY_MISSING",
            summary,
            vec![
                "Add missing repo packages to repo_depends / repo_makedepends in lilac.yaml".into(),
                "Verify target architecture repositories and profile configuration provide these packages".into(),
            ],
        );
    }
    if lower.contains("pgp signatures could not be verified")
        || lower.contains("unknown public key")
        || lower.contains("bad signature")
    {
        return (
            "SIGNATURE_FAILED",
            "Source PGP signature verification failed".into(),
            vec![
                "Verify validpgpkeys in PKGBUILD and ensure the key is imported in the build keyring".into(),
            ],
        );
    }
    if lower.contains("did not pass the validity check") || lower.contains("checksum mismatch") {
        let summary = if failed_files.is_empty() {
            "Source integrity/checksum verification failed".into()
        } else {
            format!(
                "Checksum verification failed for: {}",
                failed_files.join(", ")
            )
        };
        return (
            "CHECKSUM_MISMATCH",
            summary,
            vec![
                "Refresh checksums (updpkgsums) after verifying upstream release integrity".into(),
                "Confirm whether upstream silently re-tagged or replaced the source archive".into(),
            ],
        );
    }
    if source_fetch_failed {
        return (
            "SOURCE_FETCH_FAILED",
            "Failed to fetch upstream source or dependency over the network".into(),
            vec![
                "Check upstream URL availability or mirror status".into(),
                "If building in isolated sandbox mode, check whether the package needs network allowlisting".into(),
            ],
        );
    }
    if lower.lines().any(|line| {
        let line = line.trim_start();
        (line.starts_with("hunk #") && line.contains(" failed at "))
            || line.starts_with("error: patch failed: ")
    }) || lower.contains("can't find file to patch")
        || lower.contains("patch: ****")
    {
        return (
            "PATCH_FAILED",
            "Applying a patch in prepare() failed".into(),
            vec![
                "Rebase or remove obsolete patches against the new upstream version".into(),
                "Save a draft edit and verify with an isolated trial build".into(),
            ],
        );
    }
    if stage == Some("check") {
        return (
            "TEST_CHECK_FAILED",
            "Package test suite failed in check()".into(),
            vec![
                "Inspect the failing test case in error_excerpt".into(),
                "Check for architecture-specific or sandbox-specific test assumptions".into(),
            ],
        );
    }
    if stage == Some("package")
        || lower.contains("returned no packages")
        || lower.contains("no artifacts")
    {
        return (
            "PACKAGE_ERROR",
            "Packaging failed in package() or produced no valid artifacts".into(),
            vec!["Verify install paths and $pkgdir layout in package()".into()],
        );
    }
    if matches!(compiler_error, Some(CompilerError::CmakePolicy(_))) {
        return (
            "COMPILE_ERROR",
            "CMake configuration failed because the project requests an unsupported policy version".into(),
            vec!["Update cmake_minimum_required() in the project or pass the CMAKE_POLICY_VERSION_MINIMUM value shown in the build log".into()],
        );
    }
    let compiler_line = match compiler_error {
        Some(CompilerError::Other { line, .. }) => Some(*line),
        _ => None,
    };
    if stage == Some("build") || compiler_line.is_some() {
        return (
            "COMPILE_ERROR",
            compiler_line.unwrap_or("Compilation failed during build()").into(),
            vec![
                "Review the compiler/linker diagnostics in error_excerpt".into(),
                "Check toolchain version compatibility, missing headers, or build flags in PKGBUILD".into(),
            ],
        );
    }

    (
        "BUILD_FAILED",
        if stage == Some("prepare") {
            "Source preparation failed in prepare stage".into()
        } else if error.is_empty() {
            format!(
                "Build failed{}",
                stage.map_or(String::new(), |s| format!(" in stage {s}"))
            )
        } else {
            error.to_owned()
        },
        vec!["Read error_excerpt and full build log to pinpoint the failure".into()],
    )
}

fn is_error_signal(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error:")
        || lower.contains("error[e")
        || lower.contains("fatal error")
        || lower.contains("cmake error")
        || lower.contains("a failure occurred in ")
        || lower.contains("failed (")
        || lower.ends_with("... failed")
        || lower.contains("target not found:")
        || lower.contains("cannot allocate memory")
        || lower.contains("undefined reference to")
        || lower.contains("hunk #")
        || lower.contains("failure while downloading")
        || lower.contains("command failed:")
        || is_worker_transport_error(&lower)
        || is_ssh_transport_error(&lower, true)
}

fn extract_error_excerpt(lines: &[&str], error: &str, compiler_error: Option<usize>) -> String {
    if lines.is_empty() {
        return error.to_owned();
    }
    let signal = compiler_error.or_else(|| lines.iter().rposition(|line| is_error_signal(line)));
    let (start, end) = match signal {
        Some(idx) => {
            let s = idx.saturating_sub(12);
            let e = (idx + 20).min(lines.len());
            (s, e)
        }
        None => {
            let s = lines.len().saturating_sub(30);
            (s, lines.len())
        }
    };
    lines[start..end].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnoses_missing_dependencies_and_strips_ansi() {
        let log = "\x1b[1;32m==>\x1b[0m Checking buildtime dependencies...\n\
                   \x1b[1;32m==>\x1b[0m Installing missing dependencies...\n\
                   \x1b[1;31merror:\x1b[0m target not found: foo-devel\n\
                   error: target not found: bar-libs\n\
                   ==> ERROR: 'pacman' failed to install missing dependencies.\n";
        let result = analyze("failed", "build demo: command failed: exit status: 8", log);
        assert_eq!(result["code"], "BUILD_FAILED");
        assert_eq!(result["category"], "DEPENDENCY_MISSING");
        assert_eq!(result["stage"], "deps");
        assert_eq!(
            result["missing_dependencies"],
            json!(["bar-libs", "foo-devel"])
        );
        assert!(!result["error_excerpt"].as_str().unwrap().contains('\x1b'));
    }

    #[test]
    fn diagnoses_checksum_and_compile_and_oom_and_stage_markers() {
        let checksum_log = "==> Validating source files with sha256sums...\n\
                            app-1.0.tar.gz ... FAILED\n\
                            ==> ERROR: One or more files did not pass the validity check!\n";
        let res = analyze("failed", "makepkg failed", checksum_log);
        assert_eq!(res["category"], "CHECKSUM_MISMATCH");
        assert_eq!(res["stage"], "verify");
        assert_eq!(res["failed_files"], json!(["app-1.0.tar.gz"]));

        let compile_log = "==> [kiln:stage=build]\n\
                           src/main.rs:10:5: error[E0425]: cannot find value `x`\n\
                           ==> ERROR: A failure occurred in build().\n";
        let res = analyze("failed", "build failed", compile_log);
        assert_eq!(res["category"], "COMPILE_ERROR");
        assert_eq!(res["stage"], "build");
        assert_eq!(res["failed_files"], json!(["src/main.rs"]));

        let oom_log = "==> Starting build()...\n\
                       virtual memory exhausted: Cannot allocate memory\n";
        let res = analyze("failed", "killed", oom_log);
        assert_eq!(res["category"], "OOM_KILLED");

        let timeout_res = analyze(
            "failed",
            "command failed: exit status: 124",
            "==> Starting check()...",
        );
        assert_eq!(timeout_res["category"], "TIMEOUT");
        assert_eq!(timeout_res["stage"], "check");
    }

    #[test]
    fn cmake_policy_failure_beats_exit_wrappers_and_ignores_ordinary_files() {
        let log = "==> Starting build()...\n\
                   patching file .clang-format\n\
                   .clang-format ... FAILED\n\
                   CMake Error at CMakeLists.txt:2 (cmake_minimum_required):\n\
                     Compatibility with CMake < 3.5 has been removed from CMake.\n\
                     Update the VERSION argument <min> value.\n\
                     Or, add -DCMAKE_POLICY_VERSION_MINIMUM=3.5 to try configuring anyway.\n\
                   ==> ERROR: A failure occurred in build().\n\
                   Error: makechrootpkg: exit status: 255\n\
                   ==> worker failed exit status: 1";
        for error in [
            "worker failed exit status: 1",
            "SSH transport exited with status 255: command failed: exit status: 255",
        ] {
            let result = analyze("failed", error, log);
            assert_eq!(result["code"], "BUILD_FAILED");
            assert_eq!(result["category"], "COMPILE_ERROR");
            assert_eq!(result["stage"], "build");
            assert_eq!(result["failed_files"], json!(["CMakeLists.txt"]));
            assert!(result["summary"].as_str().unwrap().contains("CMake"));
            assert!(
                result["error_excerpt"]
                    .as_str()
                    .unwrap()
                    .contains("-DCMAKE_POLICY_VERSION_MINIMUM=3.5")
            );
        }
    }

    #[test]
    fn transport_requires_connection_evidence() {
        for (error, log) in [
            (
                "SSH transport exited with status 255: command failed: exit status: 255",
                "ssh: connect to host worker.example.invalid port 22: Connection timed out",
            ),
            (
                "connect Worker socket: Connection refused (os error 111)",
                "==> [kiln:stage=build]",
            ),
        ] {
            assert_eq!(analyze("failed", error, log)["category"], "TRANSPORT_ERROR");
        }
        let source_log = "==> Retrieving sources...\n\
                          ssh: Could not resolve hostname upstream.example.invalid\n\
                          fatal: Could not read from remote repository.";
        assert_eq!(
            analyze("failed", "worker failed", source_log)["category"],
            "SOURCE_FETCH_FAILED"
        );
        for error in [
            "worker failed exit status: 1",
            "makechrootpkg: exit status: 255",
            "SSH transport exited with status 255",
        ] {
            assert_eq!(analyze("failed", error, "")["category"], "BUILD_FAILED");
        }
    }

    #[test]
    fn diagnoses_worker_unavailability_and_supported_ssh_auth_failure() {
        let build = "==> [kiln:stage=build]";
        let ssh_exit =
            "build demo: SSH transport exited with status 255: command failed: exit status: 255";
        let auth = "builder@worker.example.invalid: Permission denied (publickey).";
        for (error, log) in [
            ("worker unavailable", build.to_owned()),
            (
                "worker failed",
                format!("{build}\nError: worker unavailable"),
            ),
            (ssh_exit, format!("{build}\n{auth}")),
            ("worker failed", format!("{build}\nssh: {auth}")),
        ] {
            assert_eq!(
                analyze("failed", error, &log)["category"],
                "TRANSPORT_ERROR",
                "{error}: {log}"
            );
        }
        for (error, log) in [
            ("worker failed exit status: 1", format!("{build}\n{auth}")),
            (ssh_exit, build.to_owned()),
            (
                "worker failed: local input unavailable",
                format!("{build}\nworker unavailable for a feature probe"),
            ),
        ] {
            assert_eq!(
                analyze("failed", error, &log)["category"],
                "COMPILE_ERROR",
                "{error}: {log}"
            );
        }
        let upstream =
            format!("{build}\nssh: {auth}\nfatal: Could not read from remote repository.");
        assert_eq!(
            analyze("failed", "worker failed", &upstream)["category"],
            "SOURCE_FETCH_FAILED"
        );
    }

    #[test]
    fn excerpt_selects_cmake_policy_error_after_a_recovered_probe() {
        for intervening_lines in [2, 24] {
            let log = format!(
                concat!(
                    "==> Starting build()...\n",
                    "probe.c:2:1: fatal error: probe-only.h: No such file or directory\n",
                    "{}",
                    "CMake Error at CMakeLists.txt:2 (cmake_minimum_required):\n",
                    "  Compatibility with CMake < 3.5 has been removed from CMake.\n\n",
                    "  Update the VERSION argument <min> value.\n\n",
                    "  Or, add -DCMAKE_POLICY_VERSION_MINIMUM=3.5 to try configuring anyway.\n",
                    "==> ERROR: A failure occurred in build().\n",
                ),
                "-- Trying fallback configuration\n".repeat(intervening_lines)
            );
            let result = analyze("failed", "worker failed exit status: 1", &log);
            assert_eq!(result["category"], "COMPILE_ERROR");
            assert_eq!(result["failed_files"], json!(["CMakeLists.txt"]));
            assert!(
                result["summary"]
                    .as_str()
                    .unwrap()
                    .contains("CMake configuration failed")
            );
            let excerpt = result["error_excerpt"].as_str().unwrap();
            assert!(excerpt.contains("CMakeLists.txt:2"));
            assert!(excerpt.contains("-DCMAKE_POLICY_VERSION_MINIMUM=3.5"));
            assert!(!excerpt.contains("probe-only.h"));
        }
    }

    #[test]
    fn diagnoses_makepkg_function_failures_with_generic_worker_error() {
        for (function, stage, category) in [
            ("prepare", "prepare", "BUILD_FAILED"),
            ("build", "build", "COMPILE_ERROR"),
            ("check", "check", "TEST_CHECK_FAILED"),
            ("package", "package", "PACKAGE_ERROR"),
            ("package_demo", "package", "PACKAGE_ERROR"),
        ] {
            let log = format!(
                "==> Starting {function}()...\n\
                               ==> ERROR: A failure occurred in {function}().\n\
                               Downloading unrelated cache entry"
            );
            let result = analyze("failed", "worker failed exit status: 1", &log);
            assert_eq!(result["category"], category);
            assert_eq!(result["stage"], stage);
            assert!(result["summary"].as_str().unwrap().contains(stage));
        }
    }

    #[test]
    fn preserves_gcc_and_cargo_diagnostics_with_source_paths() {
        for (diagnostics, file, message) in [
            (
                "src/main.c:12:3: error: incompatible pointer type",
                "src/main.c",
                "incompatible pointer type",
            ),
            (
                "    Downloading crates ...\n\
                 error[E0425]: cannot find value `x` in this scope\n\
                 --> src/main.rs:10:5\n\
                 warning: unused import\n\
                 --> src/other.rs:1:1\n\
                 error: could not compile `demo`",
                "src/main.rs",
                "cannot find value",
            ),
        ] {
            let log = format!("==> Starting build()...\n{diagnostics}");
            let result = analyze("failed", "worker failed exit status: 1", &log);
            assert_eq!(result["category"], "COMPILE_ERROR");
            assert_eq!(result["stage"], "build");
            assert_eq!(result["failed_files"], json!([file]));
            assert!(result["summary"].as_str().unwrap().contains(message));
        }
    }

    #[test]
    fn records_only_failed_patch_files() {
        let log = "==> Starting prepare()...\n\
                   patching file .clang-format\n\
                   Hunk #1 succeeded at 1 with fuzz 1.\n\
                   patching file src/main.c\n\
                   Hunk #1 FAILED at 4.\n\
                   ==> ERROR: A failure occurred in prepare().";
        let result = analyze("failed", "worker failed exit status: 1", log);
        assert_eq!(result["category"], "PATCH_FAILED");
        assert_eq!(result["stage"], "prepare");
        assert_eq!(result["failed_files"], json!(["src/main.c"]));
    }

    #[test]
    fn preserves_legacy_codes_for_non_failed_states() {
        assert_eq!(analyze("success", "", "ok")["code"], "NONE");
        assert_eq!(
            analyze("skipped", "dep failed", "")["category"],
            "DEPENDENCY_FAILED"
        );
        assert_eq!(
            analyze("interrupted", "server restarted", "")["category"],
            "SERVER_RESTART"
        );
    }

    #[test]
    fn diagnoses_strict_namcap_failures_without_transport_or_timeout_misclassification() {
        for (error, log) in [
            (
                "namcap check failed: 2 error(s) detected",
                "==> [kiln:stage=build]\n\
                 build ok\n\
                 ==> [kiln:stage=namcap]\n\
                 demo W: No ELF files\n\
                 demo E: Missing license\n\
                 demo E: Dependency foo not included\n\
                 ==> namcap finished (mode=strict, status=failed, errors=2, warnings=1, info=0)\n",
            ),
            (
                "namcap check failed: exceeded namcap time budget",
                "==> [kiln:stage=build]\n\
                 build ok\n\
                 ==> [kiln:stage=namcap]\n\
                 ==> namcap notice: demo.pkg.tar.zst reached the 30s time budget\n",
            ),
            (
                "namcap check failed: namcap tool unavailable",
                "==> [kiln:stage=build]\n\
                 ==> [kiln:stage=namcap]\n\
                 ==> namcap notice: namcap binary not found: /usr/bin/namcap (mode=strict)\n",
            ),
            (
                "namcap check failed: Traceback (most recent call last):",
                "==> [kiln:stage=build]\n\
                 ==> [kiln:stage=namcap]\n\
                 Traceback (most recent call last):\n\
                   File \"/usr/bin/namcap\", line 1\n\
                 RuntimeError: connect worker socket\n",
            ),
        ] {
            let result = analyze_with_namcap("failed", error, log, "strict", None);
            assert_eq!(result["code"], "NAMCAP_FAILED", "{error}: {result}");
            assert_eq!(result["category"], "NAMCAP_FAILED", "{error}: {result}");
            assert_eq!(result["stage"], "namcap", "{error}: {result}");
            assert_ne!(result["category"], "TRANSPORT_ERROR");
            assert_ne!(result["category"], "TIMEOUT");
        }
        let summary = json!({"mode": "strict", "status": "failed", "error_count": 1});
        let log = "==> [kiln:stage=build]\n\
                   ==> [kiln:stage=namcap]\n\
                   example E: missing dependency\n\
                   ==> [kiln:stage=namcap:end]\n";
        let result = analyze_with_namcap("failed", "worker failed", log, "strict", Some(&summary));
        assert_eq!(result["category"], "NAMCAP_FAILED", "{result}");
        let result = analyze_with_namcap(
            "failed",
            "namcap check failed: forged error",
            log,
            "off",
            Some(&summary),
        );
        assert_ne!(result["category"], "NAMCAP_FAILED", "{result}");
        assert_eq!(result["stage"], "build", "{result}");
    }

    #[test]
    fn isolates_warn_namcap_section_from_subsequent_non_namcap_failures() {
        let log = "==> [kiln:stage=build]\n\
                   build ok\n\
                   ==> [kiln:stage=namcap]\n\
                   demo E: something timed out and exit status: 124\n\
                   connect worker socket\n\
                   CMake Error at fake.txt:1 (project):\n\
                   ==> [kiln:stage=verify]\n\
                   ==> demo: expected package version 1-1, built 2-1\n";
        let warn_summary = json!({"mode": "warn", "status": "warnings"});
        let result = analyze_with_namcap(
            "failed",
            "demo: expected package version 1-1, built 2-1",
            log,
            "warn",
            Some(&warn_summary),
        );
        assert_eq!(result["category"], "VERSION_MISMATCH", "{result}");
        assert_ne!(result["category"], "TIMEOUT");
        assert_ne!(result["category"], "TRANSPORT_ERROR");
        assert!(
            !result["error_excerpt"]
                .as_str()
                .unwrap()
                .contains("fake.txt")
        );

        // Warn namcap section containing timeout/transport keywords does not trigger TIMEOUT on upload failure.
        let upload_log = "==> [kiln:stage=build]\n\
                          src/app.c:12:4: error: expected ';'\n\
                          ==> [kiln:stage=namcap]\n\
                          demo W: timed out exit status: 124 connect worker socket\n\
                          ==> [kiln:stage=upload]\n\
                          ==> Artifact verification failed: invalid Arch package\n";
        let upload_res = analyze_with_namcap(
            "failed",
            "invalid Arch package demo.pkg.tar.zst",
            upload_log,
            "warn",
            Some(&warn_summary),
        );
        assert_ne!(upload_res["category"], "TIMEOUT", "{upload_res}");
        assert_ne!(upload_res["category"], "TRANSPORT_ERROR", "{upload_res}");
        assert_ne!(upload_res["category"], "NAMCAP_FAILED", "{upload_res}");
        assert!(
            !upload_res["error_excerpt"]
                .as_str()
                .unwrap()
                .contains("timed out")
        );

        // Tail-truncated window that starts mid-namcap and sees `namcap:end` before any
        // `namcap` start marker must discard the leading namcap fragment.
        let tail_truncated = "over-128k-warn W: timed out exit status: 124\n\
                              connect worker socket\n\
                              ==> [kiln:stage=namcap:end]\n\
                              ==> [kiln:stage=transfer]\n\
                              ==> [kiln:stage=verify]\n\
                              ==> invalid Arch package corrupt-1-1-x86_64.pkg.tar.zst\n";
        let warn_summary = json!({
            "mode": "warn",
            "status": "warnings",
            "error_count": 0,
            "warning_count": 1,
            "info_count": 0,
            "truncated": false,
            "messages": ["over-128k-warn W: filler"],
        });
        let tail_res = analyze_with_namcap(
            "failed",
            "invalid Arch package corrupt-1-1-x86_64.pkg.tar.zst: bsdtar failed (exit status: 1)",
            tail_truncated,
            "warn",
            Some(&warn_summary),
        );
        assert_ne!(tail_res["category"], "TIMEOUT", "{tail_res}");
        assert_ne!(tail_res["category"], "TRANSPORT_ERROR", "{tail_res}");
        assert_ne!(tail_res["category"], "NAMCAP_FAILED", "{tail_res}");
        assert_eq!(tail_res["stage"], "verify", "{tail_res}");
        assert!(
            !tail_res["error_excerpt"]
                .as_str()
                .unwrap()
                .contains("over-128k-warn"),
            "{tail_res}"
        );
    }

    #[test]
    fn handles_forged_namcap_markers_and_socket_disconnects() {
        // Forged marker in build() with namcap=off + compile error must keep COMPILE_ERROR & failed_files.
        let forged_compile = "==> [kiln:stage=build]\n\
                              ==> Starting build()...\n\
                              ==> [kiln:stage=namcap]\n\
                              src/main.c:42:5: error: expected ';'\n\
                              ==> ERROR: A failure occurred in build().\n";
        for mode in ["off", "warn", "strict"] {
            let res = analyze_with_namcap(
                "failed",
                "worker failed exit status: 1",
                forged_compile,
                mode,
                None,
            );
            assert_eq!(res["category"], "COMPILE_ERROR", "mode={mode}: {res}");
            assert_eq!(res["stage"], "build", "mode={mode}: {res}");
            assert_eq!(res["failed_files"], json!(["src/main.c"]), "mode={mode}");
            assert!(
                res["error_excerpt"]
                    .as_str()
                    .unwrap()
                    .contains("src/main.c:42:5"),
                "mode={mode}: {res}"
            );
        }

        // Forged marker in build() + timeout (exit 124) must be TIMEOUT, never NAMCAP_FAILED.
        let forged_timeout = "==> [kiln:stage=build]\n\
                              ==> Starting build()...\n\
                              ==> [kiln:stage=namcap]\n";
        for mode in ["off", "warn", "strict"] {
            let res = analyze_with_namcap(
                "failed",
                "worker failed exit status: 124",
                forged_timeout,
                mode,
                None,
            );
            assert_eq!(res["category"], "TIMEOUT", "mode={mode}: {res}");
            assert_eq!(res["stage"], "build", "mode={mode}: {res}");
            assert_ne!(res["category"], "NAMCAP_FAILED");
        }

        // Post-namcap socket drop during transfer must be TRANSPORT_ERROR, never NAMCAP_FAILED.
        let warn_summary = json!({
            "mode": "warn",
            "status": "warnings",
            "error_count": 0,
            "warning_count": 1,
            "info_count": 0,
            "truncated": false,
            "messages": ["demo W: minor"],
        });
        let drop_log = "==> [kiln:stage=build]\n\
                        build ok\n\
                        ==> [kiln:stage=namcap]\n\
                        demo W: minor\n\
                        ==> [kiln:stage=namcap:end]\n\
                        ==> [kiln:stage=transfer]\n";
        let drop_res = analyze_with_namcap(
            "failed",
            "read Worker socket frame: incomplete file",
            drop_log,
            "warn",
            Some(&warn_summary),
        );
        assert_eq!(drop_res["category"], "TRANSPORT_ERROR", "{drop_res}");
        assert_eq!(drop_res["stage"], "transfer", "{drop_res}");
        assert_ne!(drop_res["category"], "NAMCAP_FAILED");
    }
}
