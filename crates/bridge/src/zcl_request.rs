//! Sends ZCL requests to a device endpoint and waits for the answer.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use devices::Request;
use zcl::global::{GlobalCommand, ReadRecord};
use zcl::types::Value;
use zcl::{Direction, FrameType};
use znp::af::{Address, Af, DataRequest, IncomingMsg};
use znp::client::wait_for;
use znp::Client;

/// How long a device has to answer a ZCL request.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// The coordinator's endpoint registered with `--start`.
const COORDINATOR_ENDPOINT: u8 = 1;

#[derive(Clone)]
pub struct ZclClient {
    client: Client,
    af: Af,
    seq: Arc<AtomicU8>,
    timeout: Duration,
}

impl ZclClient {
    pub fn new(client: Client) -> Self {
        Self {
            af: Af::new(client.clone()),
            client,
            seq: Arc::new(AtomicU8::new(1)),
            timeout: RESPONSE_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Runs one request. Returns the attributes a read returned, so
    /// they can go through `from_zigbee`; commands and writes return none.
    pub async fn execute(
        &self,
        addr: u16,
        endpoint: u8,
        request: &Request,
    ) -> anyhow::Result<Vec<(u16, Value)>> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let (cluster, frame, expected) = match request {
            Request::Command {
                cluster,
                command,
                payload,
            } => (
                *cluster,
                zcl::Frame::cluster(seq, *command, payload.clone()),
                // Commands answer with a Default Response (no command here has a response of its own).
                zcl::global::id::DEFAULT_RESPONSE,
            ),
            Request::Write {
                cluster,
                attributes,
            } => (
                *cluster,
                zcl::Frame::global(seq, &GlobalCommand::WriteAttributes(attributes.clone()))?,
                zcl::global::id::WRITE_ATTRIBUTES_RESPONSE,
            ),
            Request::ConfigureReporting { cluster, configs } => (
                *cluster,
                zcl::Frame::global(seq, &GlobalCommand::ConfigureReporting(configs.clone()))?,
                zcl::global::id::CONFIGURE_REPORTING_RESPONSE,
            ),
            Request::Read {
                cluster,
                attributes,
            } => (
                *cluster,
                zcl::Frame::global(seq, &GlobalCommand::ReadAttributes(attributes.clone()))?,
                zcl::global::id::READ_ATTRIBUTES_RESPONSE,
            ),
        };
        let answer = self
            .exchange(addr, endpoint, cluster, frame, expected)
            .await
            .with_context(|| format!("{request:?} to 0x{addr:04x}/{endpoint}"))?;
        match answer {
            GlobalCommand::DefaultResponse { status, .. }
                if expected == zcl::global::id::DEFAULT_RESPONSE =>
            {
                // Logged only: not yet seen on hardware whether devices answer
                // working commands with an error status.
                if !status.is_success() {
                    tracing::warn!(?status, "device answered the command with an error status");
                }
                Ok(vec![])
            }
            GlobalCommand::DefaultResponse { status, .. } => {
                bail!("device refused the request: {status:?}")
            }
            GlobalCommand::WriteAttributesResponse(failed) => match failed.first() {
                None => Ok(vec![]),
                Some(first) => bail!(
                    "write failed: attribute 0x{:04x} {:?}",
                    first.attribute,
                    first.status
                ),
            },
            GlobalCommand::ConfigureReportingResponse(failed) => match failed.first() {
                None => Ok(vec![]),
                Some(first) => bail!(
                    "configure reporting failed: attribute 0x{:04x} {:?}",
                    first.attribute,
                    first.status
                ),
            },
            GlobalCommand::ReadAttributesResponse(records) => Ok(records
                .into_iter()
                .filter_map(|ReadRecord { attribute, result }| match result {
                    Ok(value) => Some((attribute, value)),
                    Err(status) => {
                        tracing::warn!(
                            attribute = format!("0x{attribute:04x}"),
                            ?status,
                            "attribute not read"
                        );
                        None
                    }
                })
                .collect()),
            other => bail!("unexpected answer {other:?}"),
        }
    }

    /// Sends `frame` and waits for the device's answer with the same sequence
    /// number: the expected response, or a Default Response reporting an error.
    /// Reports never match, though a device may reuse the number in its own frames.
    async fn exchange(
        &self,
        addr: u16,
        endpoint: u8,
        cluster: u16,
        frame: zcl::Frame,
        expected: u8,
    ) -> anyhow::Result<GlobalCommand> {
        let seq = frame.header.seq;
        let mut events = self.client.subscribe();
        self.af
            .send(&DataRequest {
                dst_addr: addr,
                dst_endpoint: endpoint,
                src_endpoint: COORDINATOR_ENDPOINT,
                cluster,
                data: frame.encode(),
            })
            .await?;
        let matches = |f: &znp::Frame| {
            let Some(Ok(msg)) = IncomingMsg::parse(f) else {
                return false;
            };
            if msg.src != Address::Short(addr)
                || msg.src_endpoint != endpoint
                || msg.cluster != cluster
            {
                return false;
            }
            let Ok(answer) = zcl::Frame::parse(&msg.data) else {
                return false;
            };
            let h = &answer.header;
            h.seq == seq
                && h.direction == Direction::ServerToClient
                && h.frame_type == FrameType::Global
                && (h.command == expected || h.command == zcl::global::id::DEFAULT_RESPONSE)
        };
        let reply =
            wait_for(&mut events, self.timeout, matches)
                .await
                .map_err(|err| match err {
                    znp::Error::EventTimeout { .. } => {
                        anyhow::anyhow!("no answer within {} s", self.timeout.as_secs())
                    }
                    other => other.into(),
                })?;
        let msg = IncomingMsg::parse(&reply).expect("matched above")?;
        let answer = zcl::Frame::parse(&msg.data)?;
        Ok(answer.global_command().expect("global frame")?)
    }
}
