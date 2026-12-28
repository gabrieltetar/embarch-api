use anyhow::{anyhow, Result};
use std::time::Duration;

use crate::client::{urlencode, CoreClient};

pub const SCOPE_ACTIONS: &[&str] = &["identify", "measure", "arm", "wait", "waveform", "screenshot", "query", "run", "stop"];
pub const SCOPE_CALL_MARGIN: Duration = Duration::from_secs(30);
pub const SCOPE_RESOURCE_HEADER: &str = "x-embarch-scope-resource";

#[derive(Debug, Clone, PartialEq)]
pub enum ScopeAnswer {
    Json(serde_json::Value),
    Png { bytes: Vec<u8>, resource: Option<String> },
}

fn scope_route_missing(status: reqwest::StatusCode, body: &str) -> Option<anyhow::Error> {
    (status == reqwest::StatusCode::NOT_FOUND && body.trim().is_empty()).then(|| {
        anyhow!("embarch-core returned 404 with no body: this Core predates the scope routes (embarch-core decision 175); deploy a newer one")
    })
}

impl CoreClient {
    pub async fn scope_call(&self, name: &str, action: &str, body: &serde_json::Value, waits_ms: u64) -> Result<ScopeAnswer> {
        let url = format!("{}/instruments/{}/scope/{}", self.base_url().await?, urlencode(name), urlencode(action));
        let timeout = Duration::from_millis(waits_ms) + SCOPE_CALL_MARGIN;
        let response = self.dispatch(self.http().post(url).json(body), Some(timeout)).await?;
        let status = response.status();
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let png = header(reqwest::header::CONTENT_TYPE.as_str()).is_some_and(|t| t.starts_with("image/png"));
        let resource = header(SCOPE_RESOURCE_HEADER);
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(scope_route_missing(status, &text).unwrap_or_else(|| anyhow!("embarch-core returned {status}: {text}")));
        }
        if png {
            Ok(ScopeAnswer::Png { bytes: response.bytes().await?.to_vec(), resource })
        } else {
            Ok(ScopeAnswer::Json(response.json().await?))
        }
    }
}
