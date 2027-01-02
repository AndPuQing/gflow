use super::Client;
use crate::core::info::IgnoredGpuProcess;

impl Client {
    pub async fn set_allowed_gpus(&self, allowed_indices: Option<Vec<u32>>) -> anyhow::Result<()> {
        tracing::debug!("Setting allowed GPU indices: {:?}", allowed_indices);

        let request_body = serde_json::json!({
            "allowed_indices": allowed_indices
        });

        self.send_expect_success(
            self.client
                .post(format!("{}/gpus", self.base_url))
                .json(&request_body),
            "set GPU configuration",
        )
        .await
    }

    pub async fn list_ignored_gpu_processes(&self) -> anyhow::Result<Vec<IgnoredGpuProcess>> {
        tracing::debug!("Listing ignored GPU processes");
        self.send_json(
            self.client.get(format!("{}/gpu-processes", self.base_url)),
            "list ignored GPU processes",
            "Failed to parse ignored GPU processes from response",
        )
        .await
    }

    pub async fn ignore_gpu_process(&self, gpu_index: u32, pid: u32) -> anyhow::Result<()> {
        tracing::debug!("Ignoring GPU process pid={} on gpu={}", pid, gpu_index);
        self.post_gpu_process_action("ignore", gpu_index, pid).await
    }

    pub async fn unignore_gpu_process(&self, gpu_index: u32, pid: u32) -> anyhow::Result<()> {
        tracing::debug!(
            "Removing ignored GPU process pid={} on gpu={}",
            pid,
            gpu_index
        );
        self.post_gpu_process_action("unignore", gpu_index, pid)
            .await
    }

    async fn post_gpu_process_action(
        &self,
        action: &str,
        gpu_index: u32,
        pid: u32,
    ) -> anyhow::Result<()> {
        let request_body = serde_json::json!({
            "gpu_index": gpu_index,
            "pid": pid
        });

        self.send_expect_success(
            self.client
                .post(format!("{}/gpu-processes/{}", self.base_url, action))
                .json(&request_body),
            &format!("{action} GPU process"),
        )
        .await
    }
}
