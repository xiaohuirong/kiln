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

    let clean = strip_ansi(log_text);
    let lines: Vec<&str> = clean.lines().collect();
    let stage = detect_stage(&lines);
    let missing_deps = extract_missing_deps(&lines);
    let failed_files = extract_failed_files(&lines);
    let combined_lower = format!("{}\n{}", error, clean).to_ascii_lowercase();

    let (category, summary, actions) = classify(
        status,
        error,
        &clean,
        &combined_lower,
        stage.as_deref(),
        &missing_deps,
        &failed_files,
    );

    let excerpt = extract_error_excerpt(&lines, error);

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

fn detect_stage(lines: &[&str]) -> Option<String> {
    let mut current: Option<String> = None;
    for line in lines {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("==> [kiln:stage=")
            && let Some(stage) = rest.strip_suffix(']')
            && !stage.is_empty()
        {
            current = Some(stage.to_owned());
            continue;
        }
        if trimmed.contains("A failure occurred in prepare()")
            || trimmed.contains("Starting prepare()...")
        {
            current = Some("prepare".into());
        } else if trimmed.contains("A failure occurred in pkgver()")
            || trimmed.contains("Starting pkgver()...")
        {
            current = Some("pkgver".into());
        } else if trimmed.contains("A failure occurred in build()")
            || trimmed.contains("Starting build()...")
        {
            current = Some("build".into());
        } else if trimmed.contains("A failure occurred in check()")
            || trimmed.contains("Starting check()...")
        {
            current = Some("check".into());
        } else if trimmed.contains("A failure occurred in package")
            || trimmed.contains("Starting package")
        {
            current = Some("package".into());
        } else if trimmed.contains("Retrieving sources...")
            || trimmed.contains("Downloading ")
            || trimmed.contains("Cloning into ")
        {
            current = Some("fetch".into());
        } else if trimmed.contains("Validating source")
            || trimmed.contains("Verifying source file signatures")
        {
            current = Some("verify".into());
        } else if trimmed.contains("Extracting sources...") {
            current = Some("extract".into());
        } else if trimmed.contains("Installing missing dependencies...")
            || trimmed.contains("Checking buildtime dependencies...")
            || trimmed.contains("Checking runtime dependencies...")
            || trimmed.contains("Installing missing ARM build dependencies")
        {
            current = Some("deps".into());
        }
    }
    current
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
    for line in lines {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_suffix(" ... FAILED") {
            let name = rest.trim();
            if !name.is_empty() && !name.contains(' ') {
                files.insert(name.to_owned());
            }
        } else if let Some(idx) = trimmed.find(" ... FAILED (") {
            let name = trimmed[..idx].trim();
            if !name.is_empty() && !name.contains(' ') {
                files.insert(name.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("can't find file to patch at input line") {
            let _ = rest;
        } else if let Some(rest) = trimmed.strip_prefix("patching file ") {
            let name = rest.trim().trim_matches(['\'', '"']);
            if !name.is_empty() {
                files.insert(name.to_owned());
            }
        }
    }
    files.into_iter().collect()
}

fn classify(
    status: &str,
    error: &str,
    clean: &str,
    lower: &str,
    stage: Option<&str>,
    missing_deps: &[String],
    failed_files: &[String],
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
    if lower.contains("ssh transport")
        || lower.contains("worker unavailable")
        || lower.contains("connect worker socket")
        || lower.contains("worker 探测失败")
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
    if lower.contains("failure while downloading")
        || lower.contains("could not resolve host")
        || lower.contains("the requested url returned error")
        || lower.contains("unable to access 'http")
        || lower.contains("fatal: repository '")
        || lower.contains("failed to connect to ")
    {
        return (
            "SOURCE_FETCH_FAILED",
            "Failed to fetch upstream source or dependency over the network".into(),
            vec![
                "Check upstream URL availability or mirror status".into(),
                "If building in isolated sandbox mode, check whether the package needs network allowlisting".into(),
            ],
        );
    }
    if lower.contains("hunk #")
        || lower.contains("can't find file to patch")
        || lower.contains("patch: ****")
        || lower.contains("failed at ")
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
    if stage == Some("check") || clean.contains("A failure occurred in check()") {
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
        || clean.contains("A failure occurred in package")
        || lower.contains("returned no packages")
        || lower.contains("no artifacts")
    {
        return (
            "PACKAGE_ERROR",
            "Packaging step failed or produced no valid artifacts".into(),
            vec!["Verify install paths and $pkgdir layout in package()".into()],
        );
    }
    if stage == Some("build")
        || clean.contains("A failure occurred in build()")
        || lower.contains("undefined reference to")
        || lower.contains("fatal error:")
        || lower.contains("error[e")
        || lower.contains("cmake error")
    {
        return (
            "COMPILE_ERROR",
            "Compilation failed during build()".into(),
            vec![
                "Review the compiler/linker diagnostics in error_excerpt".into(),
                "Check toolchain version compatibility, missing headers, or build flags in PKGBUILD".into(),
            ],
        );
    }

    (
        "BUILD_FAILED",
        if error.is_empty() {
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
}

fn extract_error_excerpt(lines: &[&str], error: &str) -> String {
    if lines.is_empty() {
        return error.to_owned();
    }
    let last_signal = lines.iter().rposition(|line| is_error_signal(line));
    let (start, end) = match last_signal {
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
}
