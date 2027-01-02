use std::num::{NonZeroU32, NonZeroU64};

use kiln_build_protocol::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const IMAGE: &str = include_str!("fixtures/arch-image.json");
const PACKAGE: &str = include_str!("fixtures/arch-package.json");

fn wire<T: Serialize + DeserializeOwned>(golden: &Value, key: &str) -> T {
    let value = T::deserialize(&golden[key]).unwrap();
    assert_eq!(serde_json::to_value(&value).unwrap(), golden[key], "{key}");
    value
}

// An in-memory stand-in for the controller and worker exchange. Important
// side effects (authentication, persistence, and actual processes) are PR-B.
struct FakeExecutor {
    claim: Claim,
    log: String,
    staged: Option<Artifact>,
    job: Job,
}

impl FakeExecutor {
    fn new(claim: Claim) -> Self {
        let attempt = claim.lease.attempt;
        Self {
            claim,
            log: String::new(),
            staged: None,
            job: Job {
                id: attempt.job_id,
                state: JobState::Running {
                    generation: attempt.generation,
                },
            },
        }
    }

    fn append(
        &mut self,
        attempt: AttemptRef,
        now: u64,
        chunk: &LogAppend,
    ) -> Result<LogAck, BuildError> {
        self.claim.lease.check(attempt, now)?;
        if !matches!(
            self.job.state,
            JobState::Running { .. } | JobState::Cancelling { .. }
        ) {
            return Err(BuildError::new(
                ErrorCode::Conflict,
                "attempt log is sealed",
            ));
        }
        let end = chunk.end_cursor()?;
        let cursor = self.log.len() as u64;
        if chunk.cursor == cursor {
            self.log.push_str(&chunk.text);
        } else if end > cursor
            || self.log.get(chunk.cursor as usize..end as usize) != Some(&chunk.text)
        {
            return Err(BuildError::new(
                ErrorCode::Conflict,
                "invalid log replay or gap",
            ));
        }
        Ok(LogAck {
            next_cursor: self.log.len() as u64,
        })
    }

    fn stage(
        &mut self,
        attempt: AttemptRef,
        now: u64,
        artifact: Artifact,
    ) -> Result<(), BuildError> {
        self.claim.lease.check(attempt, now)?;
        if !matches!(self.job.state, JobState::Running { .. }) {
            return Err(BuildError::new(
                ErrorCode::Conflict,
                "job cannot stage artifacts",
            ));
        }
        if self
            .staged
            .as_ref()
            .is_some_and(|staged| *staged != artifact)
        {
            return Err(BuildError::new(
                ErrorCode::Conflict,
                "staging receipt already set",
            ));
        }
        self.staged = Some(artifact);
        Ok(())
    }

    fn complete(
        &mut self,
        attempt: AttemptRef,
        now: u64,
        completion: Completion,
    ) -> Result<(), BuildError> {
        if let (JobState::Succeeded { manifest }, Completion::Succeeded { manifest: replay }) =
            (&self.job.state, &completion)
        {
            if manifest == replay && attempt == manifest.attempt {
                return Ok(());
            }
            return Err(BuildError::new(
                ErrorCode::Conflict,
                "manifest already published",
            ));
        }
        self.claim.lease.check(attempt, now)?;
        if !matches!(
            (&self.job.state, &completion),
            (JobState::Running { .. }, _) | (JobState::Cancelling { .. }, Completion::Cancelled {})
        ) {
            return Err(BuildError::new(
                ErrorCode::Conflict,
                "completion conflicts with job state",
            ));
        }
        let generation = attempt.generation;
        self.job.state = match completion {
            Completion::Succeeded { manifest } => {
                manifest.validate_for(&self.claim.request, attempt)?;
                if self.staged.as_slice() != manifest.artifacts {
                    return Err(BuildError::new(
                        ErrorCode::Conflict,
                        "manifest and staged bytes differ",
                    ));
                }
                JobState::Succeeded { manifest }
            }
            Completion::Failed { error } => JobState::Failed { generation, error },
            Completion::Cancelled {} => JobState::Cancelled {
                generation: Some(generation),
            },
        };
        self.staged = None;
        Ok(())
    }
}

fn exercise_golden(input: &str) {
    let golden: Value = serde_json::from_str(input).unwrap();
    let request: BuildRequest = wire(&golden, "request");
    request.validate().unwrap();
    let worker: WorkerCapabilities = wire(&golden, "worker");
    assert!(worker.supports(&request));
    let claim: Claim = wire(&golden, "claim");
    assert_eq!(claim.request, request);
    let heartbeat: Heartbeat = wire(&golden, "heartbeat");
    assert_eq!(heartbeat.lease, claim.lease);
    assert!(!heartbeat.cancellation_requested);

    let attempt = claim.lease.attempt;
    let now = claim.lease.expires_at.get() - 1;
    let mut executor = FakeExecutor::new(claim);
    let append: LogAppend = wire(&golden, "append");
    let ack: LogAck = wire(&golden, "ack");
    assert_eq!(executor.append(attempt, now, &append).unwrap(), ack);
    assert_eq!(executor.append(attempt, now, &append).unwrap(), ack);

    let artifact: Artifact = wire(&golden, "artifact");
    executor.stage(attempt, now, artifact).unwrap();
    assert!(matches!(executor.job.state, JobState::Running { .. }));
    let completion: Completion = wire(&golden, "completion");
    executor.complete(attempt, now, completion.clone()).unwrap();
    executor.complete(attempt, now + 1, completion).unwrap();
    assert_eq!(
        executor.append(attempt, now, &append).unwrap_err().code,
        ErrorCode::Conflict
    );
    let job: Job = wire(&golden, "job");
    assert_eq!(executor.job, job);
    let JobState::Succeeded { mut manifest } = job.state else {
        panic!("expected published manifest")
    };
    manifest.artifacts[0].bytes = NonZeroU64::new(1).unwrap();
    assert_eq!(
        executor
            .complete(attempt, now, Completion::Succeeded { manifest })
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let page: LogPage = wire(&golden, "page");
    assert_eq!(page.text, executor.log);
    assert_eq!(page.next_cursor, ack.next_cursor);
    assert!(page.sealed);
    let _: BuildError = wire(&golden, "error");
    let failure: Completion = wire(&golden, "failure");
    let mut failed = FakeExecutor::new(executor.claim);
    failed.complete(attempt, now, failure).unwrap();
    assert!(matches!(
        failed.job.state,
        JobState::Failed {
            error: BuildFailure {
                code: FailureCode::BackendFailed,
                ..
            },
            ..
        }
    ));
}

#[test]
fn image_wire_and_fake_execution() {
    exercise_golden(IMAGE);
}

#[test]
fn package_wire_and_fake_execution() {
    exercise_golden(PACKAGE);
}

#[test]
fn input_shapes_reject_cross_backend_fields_and_unknown_values() {
    let image: Value = serde_json::from_str(IMAGE).unwrap();
    let package: Value = serde_json::from_str(PACKAGE).unwrap();
    for (fixture, field, value) in [
        (&image, "/target/target_format", json!("vhdx")),
        (&image, "/target/arch", json!("armv7")),
        (&image, "/target/namcap", json!("warn")),
        (&image, "/target/entrypoint", json!("build.sh")),
        (&image, "/target/disk_gib", json!(128)),
        (&package, "/target/packages", json!(["tree"])),
        (&package, "/target/target_format", json!("iso")),
        (&package, "/recipe/schema", json!(0)),
        (&package, "/recipe/sha256", json!("F".repeat(64))),
    ] {
        let mut request = fixture["request"].clone();
        let (parent, key) = field.rsplit_once('/').unwrap();
        request.pointer_mut(parent).unwrap()[key] = value;
        assert!(
            serde_json::from_value::<BuildRequest>(request).is_err(),
            "{field}"
        );
    }
    assert!(
        serde_json::from_value::<Completion>(json!({"outcome":"cancelled", "manifest":{}}))
            .is_err()
    );
    assert!(serde_json::from_value::<Job>(json!({"id":0,"state":{"status":"queued"}})).is_err());
    assert!(
        serde_json::from_value::<JobState>(json!({"status":"queued", "generation":1})).is_err()
    );
    assert!(
        serde_json::from_value::<Completion>(json!({"outcome":"failed", "error":image["error"]}))
            .is_err()
    );
}

#[test]
fn validation_and_capability_match_are_exact() {
    let image: Value = serde_json::from_str(IMAGE).unwrap();
    let package: Value = serde_json::from_str(PACKAGE).unwrap();
    let mut request: BuildRequest = wire(&image, "request");
    let worker: WorkerCapabilities = wire(&image, "worker");
    let other: BuildRequest = wire(&package, "request");
    assert!(!worker.supports(&other));
    request.recipe.schema = NonZeroU32::new(2).unwrap();
    assert!(!worker.supports(&request));
    request.recipe.schema = NonZeroU32::MIN;
    request.target = BuildTarget::ArchImage {
        arch: Architecture::Aarch64,
        target_format: ImageFormat::Iso,
        packages: vec![],
    };
    assert!(!worker.supports(&request));
    let package_worker: WorkerCapabilities = wire(&package, "worker");
    let mut variant = other;
    if let BuildTarget::ArchPackage { target_format, .. } = &mut variant.target {
        *target_format = PackageFormat::PkgTarXz;
    }
    assert!(!package_worker.supports(&variant));

    request.version += 1;
    assert_eq!(
        request.validate().unwrap_err().code,
        ErrorCode::UnsupportedVersion
    );
}

#[test]
fn request_validation_rejects_invalid_package_names_and_identifiers() {
    let image: Value = serde_json::from_str(IMAGE).unwrap();
    let package: Value = serde_json::from_str(PACKAGE).unwrap();
    for (fixture, field, invalid) in [
        (&image, "/target/packages/0", ""),
        (&image, "/target/packages/0", "tree\n"),
        (&image, "/target/packages/0", "bad name"),
        (&image, "/target/packages/0", "../foo"),
        (&image, "/target/packages/0", "--noconfirm"),
        (&image, "/target/packages/0", "https://example.invalid/foo"),
        (&image, "/target/packages/0", "tree=2"),
        (&image, "/target/packages/0", "Tree"),
        (&image, "/recipe/id", ""),
        (&image, "/recipe/id", "../arch-minimal"),
        (&image, "/recipe/revision", "v1\r"),
        (&package, "/target/profile", "-extra"),
        (&package, "/target/profile", "arch/extra"),
    ] {
        let mut request = fixture["request"].clone();
        *request.pointer_mut(field).unwrap() = json!(invalid);
        let request: BuildRequest = serde_json::from_value(request).unwrap();
        let error = request.validate().unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{invalid:?}");
        assert_eq!(error.field.as_deref(), Some(field), "{invalid:?}");
    }

    let mut request: BuildRequest = wire(&image, "request");
    for (packages, field) in [
        (vec!["tree".into(), "tree".into()], "/target/packages/1"),
        (vec!["a".repeat(129)], "/target/packages/0"),
        (
            (0..=MAX_EXTRA_PACKAGES).map(|i| format!("p{i}")).collect(),
            "/target/packages",
        ),
    ] {
        request.target = BuildTarget::ArchImage {
            arch: Architecture::X86_64,
            target_format: ImageFormat::Iso,
            packages,
        };
        let error = request.validate().unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(error.field.as_deref(), Some(field));
    }

    let BuildTarget::ArchImage { packages, .. } = &mut request.target else {
        panic!("expected an image target")
    };
    *packages = (0..MAX_EXTRA_PACKAGES).map(|i| format!("p{i}")).collect();
    packages[0] = "a".repeat(128);
    request.validate().unwrap();
}

#[test]
fn manifest_validation_rejects_invalid_artifact_names_counts_and_provenance() {
    let image: Value = serde_json::from_str(IMAGE).unwrap();
    let request: BuildRequest = wire(&image, "request");
    let Completion::Succeeded { manifest } = wire(&image, "completion") else {
        panic!("expected a successful image completion")
    };
    let attempt = manifest.attempt;
    manifest.validate_for(&request, attempt).unwrap();
    for (names, field) in [
        (vec!["../live.iso"], "/artifacts/0/name"),
        (vec!["boot/live.iso"], "/artifacts/0/name"),
        (vec!["arch live.iso"], "/artifacts/0/name"),
        (vec!["live.iso\n"], "/artifacts/0/name"),
        (vec!["live.img"], "/artifacts/0/name"),
        (vec![], "/artifacts"),
        (vec!["live.iso", "other.iso"], "/artifacts"),
    ] {
        let mut invalid = manifest.clone();
        invalid.artifacts = names
            .iter()
            .map(|name| Artifact {
                name: (*name).into(),
                ..manifest.artifacts[0].clone()
            })
            .collect();
        let error = invalid.validate_for(&request, attempt).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{names:?}");
        assert_eq!(error.field.as_deref(), Some(field), "{names:?}");
    }

    let package: Value = serde_json::from_str(PACKAGE).unwrap();
    let package_request: BuildRequest = wire(&package, "request");
    for (kind, recipe, capability) in [
        (
            "recipe",
            package_request.recipe.clone(),
            manifest.capability,
        ),
        (
            "capability",
            manifest.recipe.clone(),
            package_request.capability(),
        ),
    ] {
        let invalid = ArtifactManifest {
            recipe,
            capability,
            ..manifest.clone()
        };
        let error = invalid.validate_for(&request, attempt).unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict, "{kind}");
    }

    let Completion::Succeeded { mut manifest } = wire(&package, "completion") else {
        panic!("expected a successful package completion")
    };
    manifest.artifacts.push(manifest.artifacts[0].clone());
    let error = manifest
        .validate_for(&package_request, manifest.attempt)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.field.as_deref(), Some("/artifacts/1/name"));
    manifest.artifacts[1].name = "kiln-hello-docs-1-1-any.pkg.tar.zst".into();
    manifest
        .validate_for(&package_request, manifest.attempt)
        .unwrap();
}

#[test]
fn log_chunks_enforce_the_inclusive_byte_limit() {
    let limit = "é".repeat(32 * 1024);
    for text in [String::new(), format!("{limit}x")] {
        let error = LogAppend { cursor: 7, text }.end_cursor().unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(error.field.as_deref(), Some("/text"));
    }
    assert_eq!(
        LogAppend {
            cursor: 7,
            text: limit
        }
        .end_cursor()
        .unwrap(),
        7 + 64 * 1024
    );
}

#[test]
fn log_replay_rejects_gaps_partial_overlaps_and_non_utf8_boundaries() {
    let golden: Value = serde_json::from_str(IMAGE).unwrap();
    let claim: Claim = wire(&golden, "claim");
    let attempt = claim.lease.attempt;
    let now = claim.lease.expires_at.get() - 1;
    let mut executor = FakeExecutor::new(claim);
    let first = LogAppend {
        cursor: 0,
        text: "éabc".into(),
    };
    assert_eq!(
        executor.append(attempt, now, &first).unwrap().next_cursor,
        5
    );
    for (case, cursor, text) in [
        ("gap", 6, "d"),
        ("partial overlap", 4, "cd"),
        ("inside é", 1, "x"),
    ] {
        let chunk = LogAppend {
            cursor,
            text: text.into(),
        };
        assert_eq!(
            executor.append(attempt, now, &chunk).unwrap_err().code,
            ErrorCode::Conflict,
            "{case}"
        );
        assert_eq!(executor.log, first.text, "{case}");
    }
    for (cursor, text, next_cursor) in [(2, "ab", 5), (5, "d", 6)] {
        let chunk = LogAppend {
            cursor,
            text: text.into(),
        };
        assert_eq!(
            executor.append(attempt, now, &chunk).unwrap().next_cursor,
            next_cursor
        );
    }
    assert_eq!(executor.log, "éabcd");
}

#[test]
fn superseded_attempt_cannot_mutate_and_cancel_blocks_publication() {
    let image: Value = serde_json::from_str(IMAGE).unwrap();
    let mut claim: Claim = wire(&image, "claim");
    let previous = claim.lease;
    let now = previous.expires_at.get();
    let old = previous.attempt;
    assert_eq!(
        previous.check(old, now).unwrap_err().code,
        ErrorCode::LeaseLost
    );
    claim.lease.expires_at = NonZeroU64::new(now + 60).unwrap();
    claim.lease.attempt.generation = NonZeroU32::new(old.generation.get() + 1).unwrap();
    let current = claim.lease.attempt;
    let mut executor = FakeExecutor::new(claim);
    let append: LogAppend = wire(&image, "append");
    let artifact: Artifact = wire(&image, "artifact");
    let completion: Completion = wire(&image, "completion");
    assert_eq!(
        executor.append(old, now, &append).unwrap_err().code,
        ErrorCode::LeaseLost
    );
    assert_eq!(
        executor.stage(old, now, artifact.clone()).unwrap_err().code,
        ErrorCode::LeaseLost
    );
    assert_eq!(
        executor
            .complete(old, now, completion.clone())
            .unwrap_err()
            .code,
        ErrorCode::LeaseLost
    );
    executor.append(current, now, &append).unwrap();
    let conflict = LogAppend {
        cursor: 0,
        text: "other bytes".into(),
    };
    assert_eq!(
        executor.append(current, now, &conflict).unwrap_err().code,
        ErrorCode::Conflict
    );
    let overflow = LogAppend {
        cursor: u64::MAX,
        text: "a".into(),
    };
    assert_eq!(
        overflow.end_cursor().unwrap_err().field.as_deref(),
        Some("/cursor")
    );

    executor.stage(current, now, artifact.clone()).unwrap();
    executor.stage(current, now, artifact.clone()).unwrap();
    let mut different = artifact.clone();
    different.bytes = NonZeroU64::new(1).unwrap();
    assert_eq!(
        executor.stage(current, now, different).unwrap_err().code,
        ErrorCode::Conflict
    );
    let Completion::Succeeded { mut manifest } = completion else {
        panic!("expected success")
    };
    assert_eq!(
        manifest
            .validate_for(&executor.claim.request, current)
            .unwrap_err()
            .code,
        ErrorCode::LeaseLost
    );
    manifest.attempt = current;
    manifest.artifacts[0].bytes = NonZeroU64::new(1).unwrap();
    assert_eq!(
        executor
            .complete(
                current,
                now,
                Completion::Succeeded {
                    manifest: manifest.clone()
                }
            )
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    manifest.artifacts[0] = artifact;
    executor.job.state = JobState::Cancelling {
        generation: current.generation,
    };
    assert_eq!(
        executor
            .complete(current, now, Completion::Succeeded { manifest })
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    executor
        .complete(current, now, Completion::Cancelled {})
        .unwrap();
    assert!(matches!(executor.job.state, JobState::Cancelled { .. }));
    assert!(executor.staged.is_none());
}
