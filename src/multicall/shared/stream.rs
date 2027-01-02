//! Upgrade the authenticated HTTP connection in place. Work travels down the
//! stream, while reports and heartbeats can travel up at any time.
use super::Work;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

pub(crate) const PROTOCOL: &str = "gflow-leases";
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(5);
pub(crate) const GRACE: Duration = Duration::from_secs(15);

#[derive(Serialize, Deserialize)]
pub(crate) enum Update {
    Work(Work),
    Ack,
}

pub(crate) struct Channel<T>(Framed<T, LengthDelimitedCodec>);

impl<T: AsyncRead + AsyncWrite + Unpin> Channel<T> {
    pub fn new(io: T) -> Self {
        Self(
            LengthDelimitedCodec::builder()
                .max_frame_length(64 * 1024 * 1024)
                .new_framed(io),
        )
    }

    // Framed retains partially read messages when another select arm wins.
    pub async fn receive<M: DeserializeOwned>(&mut self) -> Result<M> {
        let frame = self.0.next().await.context("Lease stream closed")??;
        Ok(serde_json::from_slice(&frame)?)
    }

    pub async fn send(&mut self, value: &impl Serialize) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        tokio::time::timeout(GRACE, self.0.send(bytes.into())).await??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn interrupted_read_keeps_the_partial_frame() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let mut channel = Channel::new(rx);
        tx.write_all(b"\0\0\0\x05\"Ac").await.unwrap();
        tokio::select! {
            biased;
            _ = channel.receive::<Update>() => panic!("incomplete frame"),
            _ = std::future::ready(()) => {}
        }
        tx.write_all(b"k\"").await.unwrap();
        assert!(matches!(channel.receive().await.unwrap(), Update::Ack));
        // Reject an oversized header before waiting for any payload.
        tx.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        assert!(channel.receive::<Update>().await.is_err());
    }
}
