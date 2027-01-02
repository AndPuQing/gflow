//! A trusted queue stores submissions. Each member executes only their own jobs.
pub(crate) mod exec;
pub(crate) mod runner;
pub(crate) mod stream;
mod watch;

use anyhow::{ensure, Context, Result};
use nix::unistd::{Uid, User};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) const VERSION: &str = "4";
pub(crate) const JOIN: &str = "/queue/join";
pub(crate) const LEASE: &str = "/queue/lease";
pub(crate) const MEMBERS: &str = "/queue/members";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Queue {
    pub owner: u32,
    pub id: Uuid,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Role {
    Owner,
    Admin,
    Member,
    Pending,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Membership {
    pub queue: Queue,
    pub role: Role,
    #[serde(default)]
    pub has_active_jobs: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ChangeMember {
    pub uid: u32,
    pub role: Option<Role>,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(crate) enum Report {
    Running,
    Exited(Option<i32>),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub(crate) struct LeaseReport {
    pub id: u32,
    pub token: Uuid,
    pub report: Report,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Action {
    Launch(Box<gflow::core::job::Job>),
    Watch,
    Cancel { unconfirmed: bool },
}

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct Work {
    pub pending: bool,
    pub assignments: Vec<(u32, Uuid, Action)>,
    pub environments: std::collections::HashMap<Uuid, gflow::core::scheduler::Environment>,
}

pub(crate) fn socket(token: Uuid, id: u32) -> String {
    format!("gflow-{}-{id}", token.simple())
}

pub(super) fn directory(queue: Queue) -> Result<PathBuf> {
    Ok(gflow::paths::get_data_dir()?
        .join("leases")
        .join(queue.id.to_string()))
}

pub(crate) fn record(queue: Queue, token: Uuid, id: u32) -> Result<PathBuf> {
    Ok(directory(queue)?.join(format!("{id}-{token}.json")))
}

pub(crate) fn uid() -> u32 {
    Uid::effective().as_raw()
}

pub(crate) fn username(id: u32) -> String {
    User::from_uid(Uid::from_raw(id))
        .ok()
        .flatten()
        .map(|u| u.name)
        .unwrap_or_else(|| id.to_string())
}

pub(crate) fn user_id(name: &str) -> Result<u32> {
    let id = User::from_name(name)?
        .context("Unknown local account")?
        .uid
        .as_raw();
    ensure!(id != 0, "Shared queues require a regular user account");
    Ok(id)
}

// A home directory may be shared by multiple workstations over NFS.
fn node() -> Result<String> {
    for path in [
        "/etc/machine-id",
        "/etc/hostname",
        "/proc/sys/kernel/hostname",
    ] {
        if let Ok(value) = fs::read_to_string(path) {
            let name = value.trim();
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && !matches!(name, "." | "..")
            {
                return Ok(name.into());
            }
        }
    }
    anyhow::bail!("Cannot identify this workstation")
}

pub(crate) fn queue_dir() -> Result<PathBuf> {
    Ok(gflow::paths::get_data_dir()?.join("shared").join(node()?))
}

pub(crate) fn private_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o077 == 0,
        "Expected a private directory (0700) at {}",
        dir.display()
    );
    Ok(())
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_private(path, &serde_json::to_vec(value)?)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("Missing parent directory")?;
    fs::create_dir_all(parent)?;
    let tmp = path.with_extension(Uuid::new_v4().to_string());
    let mut file = fs::OpenOptions::new()
        .mode(0o600)
        .create_new(true)
        .write(true)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

type Connection = hyper::client::conn::http1::SendRequest<reqwest::Body>;

impl Queue {
    fn selection() -> Result<PathBuf> {
        Ok(gflow::paths::get_config_dir()?.join(format!("queue-{}.json", node()?)))
    }

    pub(crate) fn selected() -> Result<Option<Self>> {
        match fs::read(Self::selection()?) {
            Ok(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).context("Invalid queue selection")?,
            )),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) fn select(self) -> Result<()> {
        ensure!(
            self.owner != 0 && !self.id.is_nil(),
            "Invalid queue identity"
        );
        write_json(&Self::selection()?, &self)
    }

    pub(crate) fn leave() -> Result<()> {
        fs::remove_file(Self::selection()?)?;
        Ok(())
    }

    pub(crate) fn listen() -> Result<tokio::net::UnixListener> {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener};
        let addr = SocketAddr::from_abstract_name(format!("gflow-{}", uid()))?;
        let listener = UnixListener::bind_addr(&addr).context("Shared socket already in use")?;
        listener.set_nonblocking(true)?;
        Ok(tokio::net::UnixListener::from_std(listener)?)
    }

    /// Authenticate the *same* connection used for HTTP, including reconnects.
    async fn connect(self) -> Result<Connection> {
        let stream = tokio::net::UnixStream::connect(format!("\0gflow-{}", self.owner))
            .await
            .with_context(|| {
                format!(
                    "Cannot reach {}'s shared queue. Ask them to run 'gflowd up --share'",
                    username(self.owner)
                )
            })?;
        ensure!(
            stream.peer_cred()?.uid() == self.owner,
            "Unexpected shared queue owner"
        );
        let (http, conn) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        Ok(http)
    }

    pub(crate) async fn send(self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        self.send_on(&mut self.connect().await?, request).await
    }

    async fn send_on(
        self,
        http: &mut Connection,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let mut req: hyper::Request<reqwest::Body> = request
            .header("host", "localhost")
            .header("x-gflow-version", VERSION)
            .header("x-gflow-queue", self.id.to_string())
            .build()?
            .try_into()?;
        *req.uri_mut() = req
            .uri()
            .path_and_query()
            .context("Missing API path")?
            .as_str()
            .parse()?;
        let response = http.send_request(req).await?;
        Ok(response.map(reqwest::Body::wrap).into())
    }
}
