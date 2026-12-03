use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

const CONTAINER_TOML: &str = "etc/embarch-agent/container.toml";
const CORE_ADDR_FILE: &str = "etc/embarch-agent/start/core-addr";
const FINGERPRINT_FILE: &str = "etc/embarch-agent/core-fingerprint";
const AGENT_TOKEN_FILE: &str = "run/embarch/token";
const DEV_TOKEN_FILE: &str = "run/embarch/dev-token";

pub const PERSON_TOKEN_REFUSAL: &str = "the person's token is never in the agent's container";

#[derive(Debug, Deserialize)]
struct Record {
    name: String,
    #[serde(default)]
    core_port: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct ContainerMode {
    root: PathBuf,
    name: String,
    core_port: Option<u16>,
}

pub fn detect(root: &Path) -> Result<Option<ContainerMode>> {
    let path = root.join(CONTAINER_TOML);
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let record: Record = toml::from_str(&text).with_context(|| format!("{} is not a valid container.toml", path.display()))?;
    Ok(Some(ContainerMode { root: root.to_path_buf(), name: record.name, core_port: record.core_port }))
}

impl ContainerMode {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn agent_token_path(&self) -> PathBuf {
        self.root.join(AGENT_TOKEN_FILE)
    }

    pub fn dev_token_path(&self) -> PathBuf {
        self.root.join(DEV_TOKEN_FILE)
    }

    pub fn fingerprint_path(&self) -> PathBuf {
        self.root.join(FINGERPRINT_FILE)
    }

    pub fn core_base_url(&self, default_port: u16) -> Result<String> {
        let path = self.root.join(CORE_ADDR_FILE);
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("container mode: cannot read Core's address at {}", path.display()))?;
        let addr = raw.trim().trim_end_matches('/');
        if addr.is_empty() {
            bail!("container mode: {} is empty", path.display());
        }
        if addr.contains("://") {
            return Ok(addr.to_string());
        }
        let port = self.core_port.unwrap_or(default_port);
        Ok(format!("http://{addr}:{port}"))
    }

    pub fn agent_token(&self) -> Result<String> {
        let path = self.agent_token_path();
        let raw = std::fs::read_to_string(&path).map_err(|e| anyhow!("container mode: cannot read the agent token at {}: {e}", path.display()))?;
        let token = raw.trim();
        if token.is_empty() {
            bail!("container mode: the agent token at {} is empty", path.display());
        }
        Ok(token.to_string())
    }
}
