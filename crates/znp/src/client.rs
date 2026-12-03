//! Request/response layer on top of the frame codec.
//!
//! One background task owns the byte stream. Every incoming frame is
//! broadcast to subscribers; `request` sends an SREQ and waits for the SRSP
//! with the same subsystem and command. Z-Stack handles one SREQ at a time,
//! so requests are serialised.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::codec::Framed;

use crate::{Error, Frame, FrameType, Subsystem, ZnpCodec};

/// Default SREQ timeout, the same order as zigbee-herdsman uses.
pub const SREQ_TIMEOUT: Duration = Duration::from_secs(6);

const EVENT_BUFFER: usize = 64;

#[derive(Clone)]
pub struct Client {
    outgoing: mpsc::Sender<Frame>,
    events: broadcast::Sender<Frame>,
    sreq: std::sync::Arc<Mutex<()>>,
    timeout: Duration,
}

impl Client {
    /// Starts the I/O task on `io` (a TCP stream or a serial port). The task
    /// ends with an error when the stream closes or fails.
    pub fn spawn<T>(io: T) -> (Self, JoinHandle<Result<(), Error>>)
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, outgoing_rx) = mpsc::channel(16);
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let task = tokio::spawn(run(Framed::new(io, ZnpCodec), outgoing_rx, events.clone()));
        let client = Self {
            outgoing,
            events,
            sreq: Default::default(),
            timeout: SREQ_TIMEOUT,
        };
        (client, task)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Every frame received from the coordinator, SRSP and AREQ alike.
    /// Subscribe before triggering the event you wait for.
    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.events.subscribe()
    }

    /// Sends an SREQ and returns the matching SRSP.
    pub async fn request(
        &self,
        subsystem: Subsystem,
        command: u8,
        data: Vec<u8>,
    ) -> Result<Frame, Error> {
        let _guard = self.sreq.lock().await;
        let mut events = self.subscribe();
        self.send(Frame::new(FrameType::Sreq, subsystem, command, data))
            .await?;
        let reply = wait_for(&mut events, self.timeout, |f| {
            f.frame_type == FrameType::Srsp && f.subsystem == subsystem && f.command == command
        });
        reply.await.map_err(|err| match err {
            Error::EventTimeout { .. } => Error::Timeout {
                subsystem,
                command,
                timeout_ms: self.timeout.as_millis() as u64,
            },
            other => other,
        })
    }

    /// Sends an AREQ, which has no synchronous reply.
    pub async fn send_areq(
        &self,
        subsystem: Subsystem,
        command: u8,
        data: Vec<u8>,
    ) -> Result<(), Error> {
        self.send(Frame::new(FrameType::Areq, subsystem, command, data))
            .await
    }

    async fn send(&self, frame: Frame) -> Result<(), Error> {
        self.outgoing.send(frame).await.map_err(|_| Error::Closed)
    }
}

/// Waits for the first frame on `events` that matches `filter`.
pub async fn wait_for(
    events: &mut broadcast::Receiver<Frame>,
    timeout: Duration,
    filter: impl Fn(&Frame) -> bool,
) -> Result<Frame, Error> {
    let wait = async {
        loop {
            match events.recv().await {
                Ok(frame) if filter(&frame) => return Ok(frame),
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return Err(Error::Closed),
            }
        }
    };
    tokio::time::timeout(timeout, wait)
        .await
        .unwrap_or(Err(Error::EventTimeout {
            timeout_ms: timeout.as_millis() as u64,
        }))
}

/// Waits for the AREQ `subsystem`/`command` whose data matches `filter`. A
/// timeout is reported as [`Error::Timeout`] naming the awaited command.
pub async fn wait_for_areq(
    events: &mut broadcast::Receiver<Frame>,
    timeout: Duration,
    subsystem: Subsystem,
    command: u8,
    filter: impl Fn(&[u8]) -> bool,
) -> Result<Frame, Error> {
    wait_for(events, timeout, |f| {
        f.frame_type == FrameType::Areq
            && f.subsystem == subsystem
            && f.command == command
            && filter(&f.data)
    })
    .await
    .map_err(|err| match err {
        Error::EventTimeout { timeout_ms } => Error::Timeout {
            subsystem,
            command,
            timeout_ms,
        },
        other => other,
    })
}

async fn run<T>(
    mut framed: Framed<T, ZnpCodec>,
    mut outgoing: mpsc::Receiver<Frame>,
    events: broadcast::Sender<Frame>,
) -> Result<(), Error>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            incoming = framed.next() => match incoming {
                Some(frame) => {
                    let frame = frame?;
                    tracing::trace!(?frame, "<--");
                    // No subscribers is fine: nobody is waiting for this frame.
                    let _ = events.send(frame);
                }
                None => return Err(Error::Closed),
            },
            frame = outgoing.recv() => match frame {
                Some(frame) => {
                    tracing::trace!(?frame, "-->");
                    framed.send(frame).await?;
                }
                // Every Client handle was dropped.
                None => return Ok(()),
            },
        }
    }
}
