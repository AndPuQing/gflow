use super::{Client, UsageStats};
use crate::core::info::{DaemonStatus, SchedulerInfo};
use anyhow::Context;
use reqwest::StatusCode;

impl Client {
    pub async fn get_stats(
        &self,
        user: Option<&str>,
        since: Option<i64>,
    ) -> anyhow::Result<UsageStats> {
        let mut params = vec![];
        if let Some(u) = user {
            params.push(("user", u.to_string()));
        }
        if let Some(s) = since {
            params.push(("since", s.to_string()));
        }
        let mut request = self.client.get(format!("{}/stats", self.base_url));
        if !params.is_empty() {
            request = request.query(&params);
        }
        let stats = self
            .send(request)
            .await?
            .json::<UsageStats>()
            .await
            .context("Failed to parse stats from response")?;
        Ok(stats)
    }

    pub async fn get_info(&self) -> anyhow::Result<SchedulerInfo> {
        tracing::debug!("Getting scheduler info");
        let info = self
            .send(self.client.get(format!("{}/info", self.base_url)))
            .await?
            .json::<SchedulerInfo>()
            .await
            .context("Failed to parse info from response")?;
        Ok(info)
    }

    async fn health_response(&self) -> anyhow::Result<reqwest::Response> {
        tracing::debug!("Getting health status");
        self.send(self.client.get(format!("{}/health", self.base_url)))
            .await
    }

    pub async fn get_health(&self) -> anyhow::Result<StatusCode> {
        Ok(self.health_response().await?.status())
    }

    /// A recovering scheduler is reachable but cannot yet accept jobs.
    pub(crate) async fn is_ready(&self) -> anyhow::Result<bool> {
        let body = self
            .health_response()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        Ok(body["status"] == "ok")
    }

    /// Fetch the rich daemon summary (`GET /status`) used by `gflowd status`.
    pub async fn get_daemon_status(&self) -> anyhow::Result<DaemonStatus> {
        tracing::debug!("Getting daemon status");
        let status = self
            .send(self.client.get(format!("{}/status", self.base_url)))
            .await?
            .error_for_status()
            .context("daemon status request failed")?
            .json::<DaemonStatus>()
            .await
            .context("Failed to parse daemon status from response")?;
        Ok(status)
    }

    pub async fn get_health_with_pid(&self) -> anyhow::Result<Option<u32>> {
        tracing::debug!("Getting health status with PID");
        let response = self.health_response().await?;

        if !response.status().is_success() {
            return Ok(None);
        }

        let health_data: serde_json::Value = response
            .json()
            .await
            .context("Failed to parse health response")?;

        let pid = health_data
            .get("pid")
            .and_then(|p| p.as_u64())
            .map(|p| p as u32);

        Ok(pid)
    }
}
