//! `--permit-join <seconds>`: lets new devices join for a bounded time.
//!
//! Joining is opened by a broadcast to every router and the coordinator, which
//! all close it again by themselves when the time is up, so it is never left
//! open even if z2m-rs dies. z2m-rs also closes it explicitly when the time is
//! up or on Ctrl-C, so its own view of the state is certain.
//!
//! The coordinator's own timer is not observable: Z-Stack 3.x (checked on
//! firmware 20221226) sends no permit-join indication (ZDO 0xCB) when joining
//! opens or closes, only a `MGMT_PERMIT_JOIN_RSP` from itself to the broadcast.

use std::time::Duration;

use anyhow::{bail, Context};
use tokio::sync::broadcast::error::RecvError;
use znp::zdo::{Indication, Zdo};
use znp::Client;

use crate::listen::log_indication;

pub async fn open(client: &Client, seconds: u8) -> anyhow::Result<()> {
    Zdo::new(client.clone())
        .permit_join(None, seconds)
        .await
        .context("opening joining")?;
    tracing::info!(seconds, "joining open");
    Ok(())
}

pub async fn close(client: &Client) -> anyhow::Result<()> {
    Zdo::new(client.clone())
        .permit_join(None, 0)
        .await
        .context("closing joining")?;
    tracing::info!("joining closed");
    Ok(())
}

/// Opens joining, logs devices joining, and closes joining when the time is up
/// or on Ctrl-C, whichever comes first.
pub async fn run(client: &Client, seconds: u8) -> anyhow::Result<()> {
    // Subscribe first: a quick join could otherwise be missed.
    let mut events = client.subscribe();
    open(client, seconds).await?;
    let deadline = tokio::time::sleep(Duration::from_secs(seconds.into()));
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(deadline, ctrl_c);
    loop {
        tokio::select! {
            result = &mut ctrl_c => {
                result?;
                return close(client).await;
            }
            () = &mut deadline => return close(client).await,
            frame = events.recv() => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "events dropped, the log could not keep up");
                        continue;
                    }
                    Err(RecvError::Closed) => bail!("connection to the coordinator closed"),
                };
                match Indication::parse(&frame) {
                    // Firmware that reports the state (not Z-Stack 3.x): only closing matters.
                    Some(Ok(Indication::PermitJoin { duration })) if duration > 0 => {}
                    Some(Ok(Indication::PermitJoin { .. })) => {
                        tracing::info!("joining closed by the coordinator");
                        return Ok(());
                    }
                    Some(Ok(indication)) => log_indication(indication),
                    Some(Err(err)) => tracing::warn!(%err, "unparseable ZDO indication"),
                    None => {}
                }
            }
        }
    }
}
