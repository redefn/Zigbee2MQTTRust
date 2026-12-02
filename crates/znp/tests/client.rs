//! Drives the client against a scripted fake coordinator over an in-memory pipe.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_util::codec::Framed;
use znp::mt;
use znp::{Client, Frame, FrameType, Subsystem, ZnpCodec};

/// Answers SREQs the way a running CC2652P coordinator would.
fn reply(req: &Frame) -> Vec<Frame> {
    let srsp = |data: Vec<u8>| Frame::new(FrameType::Srsp, req.subsystem, req.command, data);
    match (req.subsystem, req.command) {
        (Subsystem::Sys, mt::sys::PING) => vec![srsp(vec![0x79, 0x01])],
        (Subsystem::Sys, mt::sys::VERSION) => {
            vec![srsp(vec![2, 1, 2, 7, 1, 0x86, 0x0b, 0x35, 0x01])]
        }
        (Subsystem::Sys, mt::sys::OSAL_NV_READ) if req.data[..2] == [0x60, 0x00] => {
            vec![srsp(vec![0x00, 0x01, 0x55])]
        }
        // Unknown NV item.
        (Subsystem::Sys, mt::sys::OSAL_NV_READ) => vec![srsp(vec![0x0a, 0x00])],
        (Subsystem::Zdo, mt::zdo::STARTUP_FROM_APP) => vec![
            // An unrelated AREQ before the SRSP must not confuse the client.
            Frame::new(
                FrameType::Areq,
                Subsystem::Zdo,
                mt::zdo::STATE_CHANGE_IND,
                vec![8],
            ),
            srsp(vec![0x00]),
            Frame::new(
                FrameType::Areq,
                Subsystem::Zdo,
                mt::zdo::STATE_CHANGE_IND,
                vec![mt::DEV_ZB_COORD],
            ),
        ],
        (Subsystem::Af, mt::af::REGISTER) => vec![srsp(vec![0x00])],
        // Swallow everything else so the client times out.
        _ => vec![],
    }
}

fn start() -> Client {
    let (host, coordinator) = tokio::io::duplex(1024);
    tokio::spawn(async move {
        let mut framed = Framed::new(coordinator, ZnpCodec);
        while let Some(Ok(req)) = framed.next().await {
            for frame in reply(&req) {
                framed.send(frame).await.unwrap();
            }
        }
    });
    let (client, _task) = Client::spawn(host);
    client.with_timeout(Duration::from_millis(200))
}

#[tokio::test]
async fn reads_version_and_configuration() {
    let client = start();
    assert_eq!(mt::ping(&client).await.unwrap(), 0x0179);
    let version = mt::version(&client).await.unwrap();
    assert_eq!((version.major, version.minor, version.maint), (2, 7, 1));
    assert!(mt::has_configured(&client).await.unwrap());
    assert_eq!(mt::nv_read(&client, 0x0021, 0).await.unwrap(), None);
}

#[tokio::test]
async fn startup_waits_past_unrelated_events() {
    let client = start();
    let mut events = client.subscribe();
    assert_eq!(mt::startup_from_app(&client, 100).await.unwrap(), 0);
    let started = znp::client::wait_for(&mut events, Duration::from_millis(200), |f| {
        f.subsystem == Subsystem::Zdo
            && f.command == mt::zdo::STATE_CHANGE_IND
            && f.data == [mt::DEV_ZB_COORD]
    });
    assert!(started.await.is_ok());
    mt::af_register(&client, 1, mt::PROFILE_HA, 0x0005)
        .await
        .unwrap();
}

#[tokio::test]
async fn unanswered_request_times_out() {
    let client = start();
    let err = mt::network_info(&client).await.unwrap_err();
    assert!(
        matches!(
            err,
            znp::Error::Timeout {
                subsystem: Subsystem::Zdo,
                ..
            }
        ),
        "{err}"
    );
}
