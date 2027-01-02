//! Local IPC via the existing atomic markers. Watch the directory before
//! checking state, so a rename racing setup is either visible or queued.
use anyhow::{ensure, Result};
use nix::sys::inotify::{AddWatchFlags as Mask, InitFlags, Inotify};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::path::Path;
use tokio::io::unix::AsyncFd;

struct Descriptor(Inotify);

impl AsRawFd for Descriptor {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_fd().as_raw_fd()
    }
}

pub(super) struct Watch(AsyncFd<Descriptor>);

impl Watch {
    pub fn new(dir: &Path, completion: bool) -> Result<Self> {
        let fd = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?;
        let mut mask = Mask::IN_MOVED_TO | Mask::IN_DELETE_SELF | Mask::IN_MOVE_SELF;
        if completion {
            // A supervisor publishes .done before closing the .started lock.
            mask |= Mask::IN_CLOSE_WRITE;
        }
        fd.add_watch(dir, mask)?;
        Ok(Self(AsyncFd::new(Descriptor(fd))?))
    }

    pub async fn changed(&self, cancel: Option<&Path>) -> Result<()> {
        loop {
            let mut ready = self.0.readable().await?;
            let Ok(events) =
                ready.try_io(|fd| fd.get_ref().0.read_events().map_err(std::io::Error::from))
            else {
                continue;
            };
            let events = match events {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            for event in events {
                ensure!(
                    !event
                        .mask
                        .intersects(Mask::IN_DELETE_SELF | Mask::IN_MOVE_SELF | Mask::IN_IGNORED),
                    "Lease directory removed"
                );
                if event.mask.contains(Mask::IN_Q_OVERFLOW) {
                    return Ok(());
                }
                let Some(name) = event.name.as_deref().map(Path::new) else {
                    continue;
                };
                let matches = match cancel {
                    Some(path) => name.file_name() == path.file_name(),
                    None => matches!(
                        name.extension().and_then(|s| s.to_str()),
                        Some("started" | "done")
                    ),
                };
                if matches {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn queued_renames_and_final_close_wake_the_right_observer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.json");
        let cancel = path.with_extension("cancel");
        let runner = Watch::new(dir.path(), true).unwrap();
        let supervisor = Watch::new(dir.path(), false).unwrap();
        let marker = File::create(path.with_extension("started")).unwrap();
        super::super::write_private(&dir.path().join("2.cancel"), &[]).unwrap();
        let wait = |future| timeout(Duration::from_secs(2), future);
        assert!(
            timeout(Duration::from_millis(20), supervisor.changed(Some(&cancel)))
                .await
                .is_err()
        );
        super::super::write_private(&cancel, &[]).unwrap();
        wait(supervisor.changed(Some(&cancel)))
            .await
            .unwrap()
            .unwrap();
        super::super::write_json(&path.with_extension("done"), &0).unwrap();
        wait(runner.changed(None)).await.unwrap().unwrap();
        drop(marker);
        wait(runner.changed(None)).await.unwrap().unwrap();
    }
}
