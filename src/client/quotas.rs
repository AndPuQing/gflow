use super::Client;
use anyhow::{anyhow, Context};

impl Client {
    /// List quota subjects with effective limits and current usage.
    pub async fn list_quotas(&self) -> anyhow::Result<serde_json::Value> {
        let response = self
            .send(self.client.get(format!("{}/quotas", self.base_url)))
            .await?;

        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!("Failed to list quotas: {}", error_msg));
        }

        response
            .json()
            .await
            .context("Failed to parse quota response")
    }

    /// Merge a runtime quota override (persisted by the daemon).
    pub async fn set_quota(
        &self,
        scope: &str,
        name: Option<&str>,
        limits: crate::config::QuotaLimits,
    ) -> anyhow::Result<()> {
        let request_body = serde_json::json!({
            "scope": scope,
            "name": name,
            "limits": limits,
        });

        let response = self
            .send(
                self.client
                    .put(format!("{}/quotas", self.base_url))
                    .json(&request_body),
            )
            .await?;

        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!("Failed to set quota: {}", error_msg));
        }

        Ok(())
    }

    /// Remove a runtime quota override entry.
    pub async fn remove_quota(&self, scope: &str, name: Option<&str>) -> anyhow::Result<()> {
        let mut url = format!("{}/quotas?scope={}", self.base_url, scope);
        if let Some(name) = name {
            url.push_str(&format!("&name={}", name));
        }

        let response = self.send(self.client.delete(url)).await?;

        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!("Failed to remove quota: {}", error_msg));
        }

        Ok(())
    }
}
