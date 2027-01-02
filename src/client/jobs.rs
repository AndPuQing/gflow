use super::{
    Client, JobSubmitResponse, ListJobsQuery, PaginatedJobsResponse, UpdateJobRequest,
    UpdateJobResponse, LIST_JOBS_TOTAL_HEADER,
};
use crate::core::job::Job;
#[cfg(target_os = "linux")]
use crate::multicall::shared;
use anyhow::{anyhow, Context};
use reqwest::StatusCode;

impl Client {
    /// List jobs with optional query parameters.
    ///
    /// If no parameters are provided, returns jobs from memory (active jobs only).
    /// If parameters are provided, queries from database with pagination support.
    pub async fn list_jobs(&self) -> anyhow::Result<Vec<Job>> {
        let jobs = self
            .send(self.client.get(format!("{}/jobs", self.base_url)))
            .await?
            .json::<Vec<Job>>()
            .await
            .context("Failed to parse jobs from response")?;
        self.local_jobs(jobs)
    }

    /// List jobs using the daemon's query parameters:
    /// - State filtering (e.g., "Running,Finished")
    /// - User filtering (e.g., "user1,user2")
    /// - Pagination (limit and offset)
    /// - Time filtering (created_after timestamp)
    /// - Ordering (`asc` or `desc`)
    pub async fn list_jobs_with_query(
        &self,
        states: Option<String>,
        user: Option<String>,
        limit: Option<usize>,
        offset: Option<usize>,
        created_after: Option<i64>,
        order: Option<String>,
    ) -> anyhow::Result<Vec<Job>> {
        let query = ListJobsQuery {
            state: states,
            user,
            limit,
            offset,
            created_after,
            order,
            include_total: false,
        };
        let response_text = self.request_jobs(&query).await?.text().await?;

        // Try to parse as PaginatedJobsResponse first
        if let Ok(paginated) = serde_json::from_str::<PaginatedJobsResponse>(&response_text) {
            self.local_jobs(paginated.jobs)
        } else {
            // Fall back to direct Vec<Job> for backward compatibility
            self.local_jobs(
                serde_json::from_str::<Vec<Job>>(&response_text)
                    .context("Failed to parse jobs from response")?,
            )
        }
    }

    /// Request a page with its total match count. Older daemons omit the header.
    pub(crate) async fn list_jobs_with_total(
        &self,
        mut query: ListJobsQuery,
    ) -> anyhow::Result<Option<(Vec<Job>, usize)>> {
        query.include_total = true;
        let response = self.request_jobs(&query).await?.error_for_status()?;
        let Some(total) = response.headers().get(LIST_JOBS_TOTAL_HEADER) else {
            return Ok(None);
        };
        let total = total
            .to_str()
            .context("Invalid job count header")?
            .parse::<usize>()
            .context("Invalid job count header")?;
        let jobs = response
            .json::<Vec<Job>>()
            .await
            .context("Failed to parse jobs from response")?;
        Ok(Some((self.local_jobs(jobs)?, total)))
    }

    async fn request_jobs(&self, query: &ListJobsQuery) -> anyhow::Result<reqwest::Response> {
        self.send(
            self.client
                .get(format!("{}/jobs", self.base_url))
                .query(query),
        )
        .await
    }

    pub async fn get_job(&self, job_id: u32) -> anyhow::Result<Option<Job>> {
        tracing::debug!("Getting job {job_id}");
        let response = self
            .send(
                self.client
                    .get(format!("{}/jobs/{}", self.base_url, job_id)),
            )
            .await?;

        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        let job = response
            .json::<Job>()
            .await
            .context("Failed to parse job from response")?;
        anyhow::ensure!(
            !self.is_shared() || (job.id == job_id && job.shared.is_some()),
            "Shared job identity mismatch"
        );
        Ok(Some(self.local_job(job)?))
    }

    pub async fn add_job(&self, job: Job) -> anyhow::Result<JobSubmitResponse> {
        #[cfg(target_os = "linux")]
        if self.is_shared() {
            return self
                .add_jobs(vec![job])
                .await?
                .pop()
                .context("Missing shared job response");
        }
        let response = self
            .send(
                self.client
                    .post(format!("{}/jobs", self.base_url))
                    .json(&job),
            )
            .await?;

        // Check if the response is successful
        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow::anyhow!("Failed to add job: {}", error_msg));
        }

        response
            .json()
            .await
            .context("Failed to parse response json")
    }

    /// Submit multiple jobs in a batch
    pub async fn add_jobs(&self, jobs: Vec<Job>) -> anyhow::Result<Vec<JobSubmitResponse>> {
        if jobs.is_empty() {
            return Ok(Vec::new());
        }

        #[cfg(target_os = "linux")]
        if let Some(queue) = self.queue {
            let batch = shared::runner::submission(jobs, self.tmux)?;
            let ids: Vec<JobSubmitResponse> = self.manage_queue("/jobs/batch", &batch).await?;
            if let Err(error) = shared::runner::wake(queue).await {
                // The queue already owns this submission. Return the assigned
                // IDs so callers do not submit the same jobs again.
                eprintln!("Warning: jobs accepted, but the local runner could not start ({error:#}). Run 'gbatch true' to reconnect after fixing the problem.");
            }
            return Ok(ids);
        }
        let response = self
            .send(
                self.client
                    .post(format!("{}/jobs/batch", self.base_url))
                    .json(&jobs),
            )
            .await?;

        // Check if the response is successful
        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow::anyhow!("Failed to add batch jobs: {}", error_msg));
        }

        response
            .json()
            .await
            .context("Failed to parse batch response json")
    }

    pub async fn finish_job(&self, job_id: u32) -> anyhow::Result<()> {
        tracing::debug!("Finishing job {job_id}");
        self.post_expect_success(
            format!("{}/jobs/{}/finish", self.base_url, job_id),
            "finish job",
        )
        .await
    }

    pub async fn fail_job(&self, job_id: u32) -> anyhow::Result<()> {
        tracing::debug!("Failing job {job_id}");
        self.post_expect_success(
            format!("{}/jobs/{}/fail", self.base_url, job_id),
            "fail job",
        )
        .await
    }

    pub async fn cancel_job(&self, job_id: u32) -> anyhow::Result<()> {
        tracing::debug!("Cancelling job {job_id}");
        self.post_expect_success(
            format!("{}/jobs/{}/cancel", self.base_url, job_id),
            "cancel job",
        )
        .await
    }

    pub async fn hold_job(&self, job_id: u32) -> anyhow::Result<()> {
        tracing::debug!("Holding job {job_id}");
        self.post_expect_success(
            format!("{}/jobs/{}/hold", self.base_url, job_id),
            "hold job",
        )
        .await
    }

    pub async fn release_job(&self, job_id: u32) -> anyhow::Result<()> {
        tracing::debug!("Releasing job {job_id}");
        self.post_expect_success(
            format!("{}/jobs/{}/release", self.base_url, job_id),
            "release job",
        )
        .await
    }

    /// Release a held job back to the queue, deferred until `at` (delayed
    /// release — the job is queued now but won't start before `at`).
    pub async fn release_job_at(
        &self,
        job_id: u32,
        at: std::time::SystemTime,
    ) -> anyhow::Result<()> {
        tracing::debug!("Releasing job {job_id} at {at:?}");
        let unix = at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.post_expect_success(
            format!("{}/jobs/{}/release?at={}", self.base_url, job_id, unix),
            "release job",
        )
        .await
    }

    pub async fn update_job(
        &self,
        job_id: u32,
        request: UpdateJobRequest,
    ) -> anyhow::Result<UpdateJobResponse> {
        tracing::debug!("Updating job {job_id}");

        let response = self
            .send(
                self.client
                    .patch(format!("{}/jobs/{}", self.base_url, job_id))
                    .json(&request),
            )
            .await?;

        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!("Failed to update job: {}", error_msg));
        }

        let result: UpdateJobResponse = response
            .json()
            .await
            .context("Failed to parse update job response")?;

        Ok(result)
    }

    pub async fn get_job_log_path(&self, job_id: u32) -> anyhow::Result<Option<String>> {
        tracing::debug!("Getting log path for job {job_id}");
        if self.is_shared() {
            return Ok(self
                .get_job(job_id)
                .await?
                .and_then(|job| job.shared)
                .filter(|s| s.log_path.is_file())
                .map(|s| s.log_path.to_string_lossy().into_owned()));
        }
        let response = self
            .send(
                self.client
                    .get(format!("{}/jobs/{}/log", self.base_url, job_id)),
            )
            .await?;
        let status = response.status();
        if status == StatusCode::OK {
            response
                .json::<Option<String>>()
                .await
                .context("Failed to parse log path from response")
        } else if status == StatusCode::NOT_FOUND {
            Ok(None)
        } else {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| String::from("<failed to read body>"));
            Err(anyhow!(
                "Failed to get log path for job {} (status {}): {}",
                job_id,
                status,
                body
            ))
        }
    }

    pub async fn resolve_dependency(&self, username: &str, shorthand: &str) -> anyhow::Result<u32> {
        tracing::debug!(
            "Resolving dependency '{}' for user '{}'",
            shorthand,
            username
        );
        let response = self
            .send(
                self.client
                    .get(format!("{}/jobs/resolve-dependency", self.base_url))
                    .query(&[("username", username), ("shorthand", shorthand)]),
            )
            .await?;

        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow::anyhow!(
                "Failed to resolve dependency: {}",
                error_msg
            ));
        }

        let result: serde_json::Value = response
            .json()
            .await
            .context("Failed to parse response json")?;

        let job_id = result
            .get("job_id")
            .and_then(|v| v.as_u64())
            .context("Invalid response format: missing or invalid job_id")?
            as u32;

        Ok(job_id)
    }

    pub async fn set_group_max_concurrency(
        &self,
        group_id: &str,
        max_concurrent: usize,
    ) -> anyhow::Result<usize> {
        tracing::debug!(
            "Setting max_concurrency for group '{}' to {}",
            group_id,
            max_concurrent
        );

        let request_body = serde_json::json!({
            "max_concurrent": max_concurrent
        });

        let response = self
            .send(
                self.client
                    .post(format!(
                        "{}/groups/{}/max-concurrency",
                        self.base_url, group_id
                    ))
                    .json(&request_body),
            )
            .await?;

        if !response.status().is_success() {
            let error_msg = Self::extract_error_message(response).await;
            return Err(anyhow!(
                "Failed to set group max_concurrency: {}",
                error_msg
            ));
        }

        let result: serde_json::Value = response
            .json()
            .await
            .context("Failed to parse response json")?;

        let updated_jobs = result
            .get("updated_jobs")
            .and_then(|v| v.as_u64())
            .context("Invalid response format: missing or invalid updated_jobs")?
            as usize;

        Ok(updated_jobs)
    }
}

/// Helper function to get a job and print a warning if not found.
/// Returns Ok(Some(job)) if found, Ok(None) if not found (with warning printed).
///
/// This is a convenience function to reduce boilerplate in CLI tools.
pub async fn get_job_or_warn(client: &Client, job_id: u32) -> anyhow::Result<Option<Job>> {
    match client.get_job(job_id).await? {
        Some(job) => Ok(Some(job)),
        None => {
            eprintln!("Error: Job {} not found", job_id);
            Ok(None)
        }
    }
}
