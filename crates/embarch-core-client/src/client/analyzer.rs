use anyhow::Result;
use serde::Serialize;
use std::time::Duration;

use super::{urlencode, CoreClient};

const STOP_SLACK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default, Serialize)]
pub struct AnalyzerStart {
    pub cc2: bool,
    pub scope: bool,
    pub rp_monitor: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debounce_units: Option<u16>,
    pub raw: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<u64>,
    pub open_wait_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyzerRead {
    pub after: Option<u64>,
    pub limit: Option<u64>,
    pub kind: Option<String>,
    pub scope_every: Option<u64>,
    pub id: Option<String>,
}

impl AnalyzerRead {
    fn query(&self) -> Vec<(&'static str, String)> {
        let mut q = Vec::new();
        if let Some(a) = self.after {
            q.push(("after", a.to_string()));
        }
        if let Some(l) = self.limit {
            q.push(("limit", l.to_string()));
        }
        if let Some(k) = &self.kind {
            q.push(("kind", k.clone()));
        }
        if let Some(e) = self.scope_every {
            q.push(("scope_every", e.to_string()));
        }
        if let Some(i) = &self.id {
            q.push(("id", i.clone()));
        }
        q
    }
}

impl CoreClient {
    async fn analyzer_url(&self, name: &str, what: &str) -> Result<String> {
        Ok(format!("{}/instruments/{}/{what}", self.base_url().await?, urlencode(name)))
    }

    pub async fn analyzer_version(&self, name: &str, open_wait_ms: u64) -> Result<serde_json::Value> {
        let url = self.analyzer_url(name, "version").await?;
        let body = serde_json::json!({ "open_wait_ms": open_wait_ms });
        self.send(self.client.post(url).json(&body), self.status_timeout + Duration::from_millis(open_wait_ms)).await
    }

    pub async fn analyzer_reading(&self, name: &str, open_wait_ms: u64) -> Result<serde_json::Value> {
        let url = self.analyzer_url(name, "reading").await?;
        let body = serde_json::json!({ "open_wait_ms": open_wait_ms });
        self.send(self.client.post(url).json(&body), self.status_timeout + Duration::from_millis(open_wait_ms)).await
    }

    pub async fn analyzer_capture_start(&self, name: &str, start: &AnalyzerStart) -> Result<serde_json::Value> {
        let url = self.analyzer_url(name, "capture").await?;
        self.send(self.client.post(url).json(start), self.status_timeout + Duration::from_millis(start.open_wait_ms)).await
    }

    pub async fn analyzer_capture_read(&self, name: &str, read: &AnalyzerRead) -> Result<serde_json::Value> {
        let url = self.analyzer_url(name, "capture").await?;
        self.send(self.client.get(url).query(&read.query()), self.status_timeout).await
    }

    pub async fn analyzer_capture_stop(&self, name: &str, read: &AnalyzerRead) -> Result<serde_json::Value> {
        let url = self.analyzer_url(name, "capture").await?;
        self.send(self.client.delete(url).query(&read.query()), self.status_timeout + STOP_SLACK).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_sends_only_the_options_given_and_a_read_only_its_set_fields() {
        let start = AnalyzerStart { cc2: true, scope: true, rp_monitor: true, max_s: Some(30), ..Default::default() };
        let v = serde_json::to_value(&start).unwrap();
        assert_eq!(v, serde_json::json!({"cc2": true, "scope": true, "rp_monitor": true, "raw": false, "max_s": 30, "open_wait_ms": 0}));
        let read = AnalyzerRead { after: Some(12), kind: Some("pd,event".into()), ..Default::default() };
        assert_eq!(read.query(), vec![("after", "12".to_string()), ("kind", "pd,event".to_string())]);
        assert!(AnalyzerRead::default().query().is_empty());
    }
}
