use super::Client;

impl Client {
    /// List quota subjects with effective limits and current usage.
    pub async fn list_quotas(&self) -> anyhow::Result<serde_json::Value> {
        self.send_json(
            self.client.get(format!("{}/quotas", self.base_url)),
            "list quotas",
            "Failed to parse quota response",
        )
        .await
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

        self.send_expect_success(
            self.client
                .put(format!("{}/quotas", self.base_url))
                .json(&request_body),
            "set quota",
        )
        .await
    }

    /// Remove a runtime quota override entry.
    pub async fn remove_quota(&self, scope: &str, name: Option<&str>) -> anyhow::Result<()> {
        let mut url = format!("{}/quotas?scope={}", self.base_url, scope);
        if let Some(name) = name {
            url.push_str(&format!("&name={}", name));
        }

        self.send_expect_success(self.client.delete(url), "remove quota")
            .await
    }
}
