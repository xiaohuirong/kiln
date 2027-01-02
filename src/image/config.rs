use anyhow::{Context, Result, ensure};
use kiln_build_protocol::Sha256;
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

pub(crate) const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Controller {
    pub storage: PathBuf,
    #[serde(default = "listen")]
    pub listen: SocketAddr,
    pub client_token_file: PathBuf,
    pub workers: Vec<Credential>,
    #[serde(default = "lease")]
    pub lease_seconds: u64,
    #[serde(default = "min_free")]
    pub min_free_bytes: u64,
    #[serde(default = "max_artifact")]
    pub max_artifact_bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credential {
    pub id: String,
    pub token_file: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Worker {
    pub storage: PathBuf,
    #[serde(default = "system_account")]
    pub system_account: String,
    pub inputs: Option<PathBuf>,
    pub verification_pause: Option<VerificationPhase>,
    pub controller: String,
    pub token_file: PathBuf,
    pub snapshot_sha256: Sha256,
    #[serde(default = "min_free")]
    pub min_free_bytes: u64,
    #[serde(default = "max_artifact")]
    pub max_artifact_bytes: u64,
    #[serde(default = "build_seconds")]
    pub build_seconds: u64,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VerificationPhase {
    Pacstrap,
    Xorriso,
}

fn system_account() -> String {
    "kiln-image-worker".into()
}

fn listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 7196))
}
fn lease() -> u64 {
    60
}
fn min_free() -> u64 {
    10 * GIB
}
fn max_artifact() -> u64 {
    8 * GIB
}
fn build_seconds() -> u64 {
    1800
}

pub(super) fn load<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&contents)
        .map_err(|_| anyhow::anyhow!("invalid image configuration in {}", path.display()))
}

pub(super) fn token(path: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_file() && m.len() <= 512 && m.mode() & 0o077 == 0,
        "expected a private token file"
    );
    let input = fs::read_to_string(path)?;
    let token = input.trim_end_matches(['\n', '\r']);
    ensure!(
        (32..=256).contains(&token.len())
            && token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.~+/=".contains(&c)),
        "invalid image token"
    );
    Ok(token.to_owned())
}
