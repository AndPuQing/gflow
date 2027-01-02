#[derive(Debug, Clone)]
pub struct GPUSlot {
    pub index: u32,
    pub available: bool,
    /// Total GPU memory in MB, if known from NVML.
    pub total_memory_mb: Option<u64>,
    /// Reason why GPU is unavailable (e.g., occupied by non-gflow process)
    pub reason: Option<GpuSlotReason>,
}

pub type GpuUuid = String;

/// Keep telemetry failures distinct from a successful sample above a limit.
/// Only the existing GPU-info API renders the underlying diagnostic strings.
#[derive(Debug, Clone)]
pub enum GpuSlotReason {
    ProcessQueryFailed,
    SampleFailed(String),
    Threshold(String),
    Unmanaged(String),
    Ignored(String),
}

impl std::fmt::Display for GpuSlotReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProcessQueryFailed => f.write_str("nvml_query_failed"),
            Self::SampleFailed(error) => write!(f, "gpu_admission_sample_failed: {error}"),
            Self::Threshold(detail) => write!(f, "gpu_admission_threshold: {detail}"),
            Self::Unmanaged(message) | Self::Ignored(message) => f.write_str(message),
        }
    }
}
