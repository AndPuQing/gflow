mod gpus;
mod jobs;
mod quotas;
mod reservations;
mod system;
#[cfg(test)]
mod tests;
mod types;

pub use jobs::get_job_or_warn;
pub(crate) use types::{JobBatch, ListJobsQuery, LIST_JOBS_TOTAL_HEADER};
pub use types::{
    JobSubmitResponse, PaginatedJobsResponse, TopJob, UpdateJobRequest, UpdateJobResponse,
    UsageStats,
};

use crate::core::job::Job;
#[cfg(target_os = "linux")]
use crate::multicall::shared::{self, Queue};
use anyhow::{anyhow, Context};
use reqwest::{Client as ReqwestClient, StatusCode};
use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Client {
    client: ReqwestClient,
    base_url: String,
    #[cfg(target_os = "linux")]
    pub(crate) queue: Option<Queue>,
    #[cfg(target_os = "linux")]
    tmux: bool,
}

impl Client {
    pub fn build(config: &crate::config::Config) -> anyhow::Result<Self> {
        crate::tls::ensure_rustls_provider_installed();
        let host = &config.daemon.host;
        let port = config.daemon.port;
        #[cfg(target_os = "linux")]
        let queue = Queue::selected()?;
        let builder = ReqwestClient::builder();
        #[cfg(target_os = "linux")]
        let builder = if queue.is_some() {
            builder.no_proxy().tls_certs_only([])
        } else {
            builder
        };
        Ok(Self {
            client: builder.build()?,
            base_url: format!("http://{host}:{port}"),
            #[cfg(target_os = "linux")]
            queue,
            #[cfg(target_os = "linux")]
            tmux: config.executor.r#type == crate::config::ExecutorType::Tmux,
        })
    }

    pub(crate) fn is_shared(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.queue.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
        #[cfg(target_os = "linux")]
        if let Some(queue) = self.queue {
            let response =
                tokio::time::timeout(Duration::from_secs(15), queue.send(request)).await??;
            if matches!(
                response.status(),
                StatusCode::FORBIDDEN | StatusCode::CONFLICT | StatusCode::UPGRADE_REQUIRED
            ) {
                return Err(anyhow!(
                    "{}: {}",
                    response.status(),
                    Self::extract_error_message(response).await
                ));
            }
            return Ok(response);
        }
        request
            .send()
            .await
            .map_err(|err| self.connection_error_context(err))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn manage_queue<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        value: &impl Serialize,
    ) -> anyhow::Result<T> {
        anyhow::ensure!(
            self.is_shared(),
            "Use 'gflowd up --share' or 'gflowd join USER' first"
        );
        let response = self
            .send(
                self.client
                    .post(format!("http://localhost{path}"))
                    .json(value),
            )
            .await?;
        if !response.status().is_success() {
            return Err(anyhow!("{}", Self::extract_error_message(response).await));
        }
        Ok(response.json().await?)
    }

    fn local_job(&self, mut job: Job) -> anyhow::Result<Job> {
        #[cfg(target_os = "linux")]
        if let Some(queue) = self.queue {
            if let Some(meta) = job.shared.as_mut() {
                anyhow::ensure!(meta.owner_uid == shared::uid(), "Unexpected job owner");
                meta.log_path = shared::record(queue, meta.token, job.id)?.with_extension("log");
            }
        }
        Ok(job)
    }
    fn local_jobs(&self, jobs: Vec<Job>) -> anyhow::Result<Vec<Job>> {
        if !self.is_shared() {
            return Ok(jobs);
        }
        jobs.into_iter().map(|j| self.local_job(j)).collect()
    }

    fn connection_error_context(&self, err: reqwest::Error) -> anyhow::Error {
        if !err.is_connect() {
            return err.into();
        }
        anyhow!(
            "Could not connect to gflowd server. Is the server running?\n\
             Hint: Start the server with 'gflowd up'"
        )
    }

    pub(crate) fn current_username(&self) -> String {
        #[cfg(target_os = "linux")]
        if self.is_shared() {
            use nix::unistd::{Uid, User};
            if let Ok(Some(user)) = User::from_uid(Uid::effective()) {
                return user.name;
            }
        }
        crate::platform::get_current_username()
    }

    /// Helper to extract error message from response
    async fn extract_error_message(response: reqwest::Response) -> String {
        let error_body = response
            .text()
            .await
            .unwrap_or_else(|_| String::from("Unknown error"));

        // Try to parse as JSON with error field
        if let Ok(json_error) = serde_json::from_str::<serde_json::Value>(&error_body) {
            if let Some(error_msg) = json_error.get("error").and_then(|e| e.as_str()) {
                return error_msg.to_string();
            }
        }

        error_body
    }

    async fn send_expect_success(
        &self,
        request: reqwest::RequestBuilder,
        action: &str,
    ) -> anyhow::Result<()> {
        let response = self.send(request).await?;
        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!("Failed to {action}: {error_msg}"));
        }
        Ok(())
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        action: &str,
        parse_context: &str,
    ) -> anyhow::Result<T> {
        let response = self.send(request).await?;
        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!("Failed to {action}: {error_msg}"));
        }
        response.json().await.context(parse_context.to_string())
    }

    async fn get_optional_json<T: DeserializeOwned>(
        &self,
        path: String,
        action: &str,
        parse_context: &str,
    ) -> anyhow::Result<Option<T>> {
        let response = self.send(self.client.get(path)).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!("Failed to {action}: {error_msg}"));
        }
        response
            .json()
            .await
            .context(parse_context.to_string())
            .map(Some)
    }

    async fn post_expect_success(&self, path: String, action: &str) -> anyhow::Result<()> {
        let response = self.send(self.client.post(path)).await?;

        if !response.status().is_success() {
            let status = response.status();
            let error_msg = Self::extract_error_message(response).await;
            let detail = if error_msg.trim().is_empty() {
                status.to_string()
            } else {
                format!("{status}: {error_msg}")
            };
            return Err(anyhow!("Failed to {action}: {detail}"));
        }

        Ok(())
    }
}
