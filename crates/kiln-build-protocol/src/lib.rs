//! Wire types and local validation for Kiln build protocol v1.
//!
//! See `docs/image-build-openapi.yaml` for HTTP, admission, and persistence
//! requirements. Validation here does not authenticate a worker, query a
//! package index, grant a lease, or prove that uploaded bytes match a receipt.

use std::num::{NonZeroU32, NonZeroU64};

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_EXTRA_PACKAGES: usize = 64;
pub const MAX_LOG_CHUNK_BYTES: usize = 64 * 1024;

pub type JobId = NonZeroU64;
pub type Generation = NonZeroU32;
pub type RecipeSchema = NonZeroU32;
pub type LogCursor = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidRequest,
    UnsupportedVersion,
    UnsupportedTarget,
    UnknownRecipe,
    UnknownPackage,
    PackageGroup,
    LeaseLost,
    Conflict,
    Unauthenticated,
    Forbidden,
    NotFound,
    PayloadTooLarge,
    RangeNotSatisfiable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

impl BuildError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            field: None,
        }
    }

    pub fn at(mut self, json_pointer: impl Into<String>) -> Self {
        self.field = Some(json_pointer.into());
        self
    }
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BuildError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FailureCode {
    BackendFailed,
    TransportFailed,
    LeaseLost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildFailure {
    pub code: FailureCode,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Sha256(String);

impl TryFrom<String> for Sha256 {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 64
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            Ok(Self(value))
        } else {
            Err("expected 64 lowercase hexadecimal SHA-256 digits")
        }
    }
}

impl Sha256 {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<Sha256> for String {
    fn from(value: Sha256) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Architecture {
    X86_64,
    Aarch64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    Iso,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageFormat {
    PkgTarZst,
    PkgTarXz,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamcapMode {
    Off,
    Warn,
    Strict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeRef {
    pub id: String,
    pub revision: String,
    pub schema: RecipeSchema,
    pub sha256: Sha256,
}

fn valid_name(value: &str, max: usize, package_name: bool) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    let alphanumeric = |byte: u8| {
        byte.is_ascii_digit()
            || byte.is_ascii_lowercase()
            || (!package_name && byte.is_ascii_uppercase())
    };
    value.len() <= max
        && alphanumeric(first)
        && bytes.all(|byte| {
            alphanumeric(byte)
                || matches!(byte, b'.' | b'_' | b'-')
                || (package_name && matches!(byte, b'@' | b'+'))
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case", deny_unknown_fields)]
pub enum Capability {
    ArchImage {
        arch: Architecture,
        target_format: ImageFormat,
        recipe_schema: RecipeSchema,
    },
    ArchPackage {
        arch: Architecture,
        target_format: PackageFormat,
        recipe_schema: RecipeSchema,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuildTarget {
    ArchImage {
        arch: Architecture,
        target_format: ImageFormat,
        packages: Vec<String>,
    },
    ArchPackage {
        arch: Architecture,
        target_format: PackageFormat,
        profile: String,
        namcap: NamcapMode,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRequest {
    pub version: u32,
    pub recipe: RecipeRef,
    pub target: BuildTarget,
}

impl BuildRequest {
    /// Structural validation after decoding. Admission must also check the
    /// exact recipe reference, deployment policy, and approved package index.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.version != PROTOCOL_VERSION {
            return Err(BuildError::new(
                ErrorCode::UnsupportedVersion,
                "unsupported build protocol version",
            )
            .at("/version"));
        }
        for (field, value) in [
            ("/recipe/id", &self.recipe.id),
            ("/recipe/revision", &self.recipe.revision),
        ] {
            if !valid_name(value, 128, false) {
                return Err(BuildError::new(
                    ErrorCode::InvalidRequest,
                    "invalid recipe identifier or revision",
                )
                .at(field));
            }
        }
        match &self.target {
            BuildTarget::ArchImage { packages, .. } => {
                if packages.len() > MAX_EXTRA_PACKAGES {
                    return Err(BuildError::new(
                        ErrorCode::InvalidRequest,
                        "too many extra packages",
                    )
                    .at("/target/packages"));
                }
                let mut seen = std::collections::BTreeSet::new();
                for (index, name) in packages.iter().enumerate() {
                    if !valid_name(name, 128, true) || !seen.insert(name) {
                        return Err(BuildError::new(
                            ErrorCode::InvalidRequest,
                            "invalid or duplicate package name",
                        )
                        .at(format!("/target/packages/{index}")));
                    }
                }
            }
            BuildTarget::ArchPackage { profile, .. } if !valid_name(profile, 128, false) => {
                return Err(BuildError::new(
                    ErrorCode::InvalidRequest,
                    "invalid package build profile",
                )
                .at("/target/profile"));
            }
            BuildTarget::ArchPackage { .. } => {}
        }
        Ok(())
    }

    pub fn capability(&self) -> Capability {
        let recipe_schema = self.recipe.schema;
        match self.target {
            BuildTarget::ArchImage {
                arch,
                target_format,
                ..
            } => Capability::ArchImage {
                arch,
                target_format,
                recipe_schema,
            },
            BuildTarget::ArchPackage {
                arch,
                target_format,
                ..
            } => Capability::ArchPackage {
                arch,
                target_format,
                recipe_schema,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerCapabilities {
    pub capabilities: Vec<Capability>,
}

impl WorkerCapabilities {
    pub fn supports(&self, request: &BuildRequest) -> bool {
        self.capabilities.contains(&request.capability())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptRef {
    pub job_id: JobId,
    pub generation: Generation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptLease {
    pub attempt: AttemptRef,
    pub expires_at: NonZeroU64,
}

impl AttemptLease {
    /// Check the generation and deadline against the server's active lease and
    /// clock. The server must also check worker identity and the current state,
    /// atomically with the operation being fenced.
    pub fn check(&self, requested: AttemptRef, now: u64) -> Result<(), BuildError> {
        if requested != self.attempt || now >= self.expires_at.get() {
            return Err(BuildError::new(
                ErrorCode::LeaseLost,
                "attempt lease is stale or expired",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub request: BuildRequest,
    pub lease: AttemptLease,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    pub lease: AttemptLease,
    pub cancellation_requested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogAppend {
    pub cursor: LogCursor,
    pub text: String,
}

impl LogAppend {
    pub fn end_cursor(&self) -> Result<LogCursor, BuildError> {
        if self.text.is_empty() || self.text.len() > MAX_LOG_CHUNK_BYTES {
            return Err(
                BuildError::new(ErrorCode::InvalidRequest, "invalid log chunk size").at("/text"),
            );
        }
        self.cursor
            .checked_add(self.text.len() as u64)
            .ok_or_else(|| {
                BuildError::new(ErrorCode::InvalidRequest, "log cursor overflow").at("/cursor")
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogAck {
    pub next_cursor: LogCursor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogPage {
    pub next_cursor: LogCursor,
    pub text: String,
    pub sealed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    pub bytes: NonZeroU64,
    pub sha256: Sha256,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactManifest {
    pub attempt: AttemptRef,
    pub recipe: RecipeRef,
    pub capability: Capability,
    pub artifacts: Vec<Artifact>,
}

impl ArtifactManifest {
    /// Check provenance and names. The server must verify each entry against
    /// durable upload receipts before committing an immutable manifest.
    pub fn validate_for(
        &self,
        request: &BuildRequest,
        attempt: AttemptRef,
    ) -> Result<(), BuildError> {
        if self.attempt != attempt {
            return Err(BuildError::new(
                ErrorCode::LeaseLost,
                "manifest belongs to another attempt",
            )
            .at("/attempt"));
        }
        if self.recipe != request.recipe || self.capability != request.capability() {
            return Err(BuildError::new(
                ErrorCode::Conflict,
                "manifest does not match the admitted build request",
            ));
        }
        let suffix = match self.capability {
            Capability::ArchImage {
                target_format: ImageFormat::Iso,
                ..
            } => ".iso",
            Capability::ArchPackage {
                target_format: PackageFormat::PkgTarZst,
                ..
            } => ".pkg.tar.zst",
            Capability::ArchPackage {
                target_format: PackageFormat::PkgTarXz,
                ..
            } => ".pkg.tar.xz",
        };
        if self.artifacts.is_empty()
            || (matches!(self.capability, Capability::ArchImage { .. })
                && self.artifacts.len() != 1)
        {
            return Err(BuildError::new(
                ErrorCode::InvalidRequest,
                "unexpected number of artifacts",
            )
            .at("/artifacts"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for (index, artifact) in self.artifacts.iter().enumerate() {
            if !valid_name(&artifact.name, 255, false)
                || !artifact.name.ends_with(suffix)
                || !seen.insert(&artifact.name)
            {
                return Err(BuildError::new(
                    ErrorCode::InvalidRequest,
                    "invalid or duplicate artifact name",
                )
                .at(format!("/artifacts/{index}/name")));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum Completion {
    Succeeded { manifest: ArtifactManifest },
    Failed { error: BuildFailure },
    Cancelled {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum JobState {
    Queued {},
    Running {
        generation: Generation,
    },
    Cancelling {
        generation: Generation,
    },
    Succeeded {
        manifest: ArtifactManifest,
    },
    Failed {
        generation: Generation,
        error: BuildFailure,
    },
    Cancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<Generation>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub id: JobId,
    pub state: JobState,
}
