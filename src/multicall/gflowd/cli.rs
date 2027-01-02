use std::path::PathBuf;

use clap::{Args, Parser};
use clap_complete::Shell;
use clap_verbosity_flag::Verbosity;

#[derive(Debug, Parser)]
#[command(name = "gflowd", author, version = gflow::build_info::version(), about = "GFlow Daemon")]
#[command(styles=gflow::utils::STYLES)]
pub struct GFlowd {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// The configuration file to use
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,

    /// Clean up the configuration file
    #[arg(long, global = true)]
    pub cleanup: bool,

    /// GPU indices restriction (internal use, set by 'gflowd up --gpus')
    #[arg(long, hide = true)]
    pub gpus_internal: Option<String>,

    /// GPU allocation strategy override (internal use, set by 'gflowd up --gpu-allocation-strategy')
    #[arg(long, hide = true)]
    pub gpu_allocation_strategy_internal: Option<String>,

    /// GPU poll interval override (internal use, set by 'gflowd up --gpu-poll-interval-secs')
    #[arg(long, hide = true)]
    pub gpu_poll_interval_secs_internal: Option<u64>,

    /// Mark this daemon as directly-hosted (no tmux/systemd). The daemon
    /// holds an exclusive flock on the daemon lock file for its lifetime.
    #[arg(long, hide = true)]
    pub direct_internal: bool,

    #[arg(long, hide = true, requires = "direct_internal")]
    pub share_internal: bool,

    #[command(flatten)]
    pub verbosity: Verbosity,
}

#[derive(Debug, Clone, Default, Args)]
pub struct DaemonOverrideArgs {
    /// Limit which GPUs the scheduler can use (e.g., "0,2" or "0-2")
    #[arg(long, value_name = "INDICES")]
    pub gpus: Option<String>,

    /// Choose topology (default), sequential or random GPU allocation
    #[arg(long, value_name = "STRATEGY")]
    pub gpu_allocation_strategy: Option<String>,

    /// Poll interval in seconds for GPU occupancy detection (default: 10)
    #[arg(long, value_name = "SECONDS")]
    pub gpu_poll_interval_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Args)]
pub struct ServiceArgs {
    /// Host a shared local queue via systemd user service (Linux)
    #[cfg_attr(target_os = "linux", arg(long))]
    #[cfg_attr(not(target_os = "linux"), arg(skip))]
    pub share: bool,

    #[command(flatten)]
    pub daemon_overrides: DaemonOverrideArgs,
}

#[derive(Debug, Clone, Parser)]
pub enum ServiceAction {
    /// Install the gflowd systemd user service and enable it
    Install(ServiceArgs),
    /// Stop and remove the gflowd systemd user service
    Uninstall,
}

#[derive(Debug, Parser)]
pub enum Commands {
    /// Create or update the configuration file via a guided wizard
    Init {
        /// Accept all defaults (non-interactive)
        #[arg(long)]
        yes: bool,

        /// Overwrite existing configuration file
        #[arg(long)]
        force: bool,

        /// Configure advanced options (notifications, etc.)
        #[arg(long)]
        advanced: bool,

        /// Daemon host (default: localhost)
        #[arg(long, value_name = "HOST")]
        host: Option<String>,

        /// Daemon port (default: 59000)
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,

        /// Timezone to store in config (e.g., "Asia/Shanghai", "UTC"). Use "local" to leave unset.
        #[arg(long, value_name = "TZ")]
        timezone: Option<String>,

        #[command(flatten)]
        daemon_overrides: DaemonOverrideArgs,
    },
    /// Start the daemon (systemd user service if installed, else direct process)
    #[command(visible_alias = "up")]
    Start {
        /// Coordinate a shared local queue without root (Linux)
        #[cfg_attr(target_os = "linux", arg(long))]
        #[cfg_attr(not(target_os = "linux"), arg(skip))]
        share: bool,
        #[command(flatten)]
        overrides: DaemonOverrideArgs,
    },
    /// Join a trusted local user's queue. The owner can supply commands that run as you.
    #[cfg(target_os = "linux")]
    Join { owner: String },
    /// Switch back to personal mode without cancelling shared jobs
    #[cfg(target_os = "linux")]
    Leave,
    /// Stop the daemon
    #[command(visible_alias = "down")]
    Stop,
    /// Restart the daemon
    Restart(DaemonOverrideArgs),
    /// Reload the daemon (briefly reconnects shared clients)
    Reload(DaemonOverrideArgs),
    /// Show the daemon status and how it is hosted
    Status,
    /// Manage the optional systemd user service
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Generate shell completion scripts
    Completion {
        /// The shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },
}
