mod process;
#[cfg(test)]
mod tests;
mod tmux;

pub use process::ProcessExecutor;
pub use tmux::TmuxExecutor;

use gflow::core::executor::ExitCheck;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// How long to wait for a SIGTERM'd process group to exit before escalating
/// to SIGKILL.
const TERMINATE_GRACE: Duration = Duration::from_secs(5);

fn group_exit_check(pgid: i32, wake: &Option<Arc<Notify>>) -> Option<ExitCheck> {
    wake.as_ref()
        .map(|_| Box::new(move || !ProcessExecutor::group_is_alive(pgid)) as ExitCheck)
}

/// Reuse the cancellation worker for timeouts. A tmux job starts with
/// C-c, a process job with SIGTERM. Neither signal proves the group exited.
fn escalate_group(
    pgid: i32,
    signals: &'static [i32],
    wake: Option<Arc<Notify>>,
) -> Option<ExitCheck> {
    let check = group_exit_check(pgid, &wake);
    std::thread::spawn(move || {
        'escalate: for &signal in signals {
            let deadline = Instant::now() + TERMINATE_GRACE;
            while Instant::now() < deadline {
                if !ProcessExecutor::group_is_alive(pgid) {
                    break 'escalate;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            tracing::warn!(
                pgid,
                signal,
                "Job process group still alive after stop request, sending signal"
            );
            if let Some(group) = gflow::platform::process::ProcessGroupId::new(pgid) {
                let _ = gflow::platform::process::signal_group(group, signal);
            }
        }
        if let Some(wake) = wake {
            wake.notify_one();
        }
    });
    check
}
