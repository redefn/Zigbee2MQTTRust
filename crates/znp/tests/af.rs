//! AF_DATA_REQUEST / AF_DATA_CONFIRM against a scripted fake coordinator.
//!
//! The destination address picks the coordinator's behaviour:
//! 0x0001 delivers, 0x0002 fails once with "no route", 0x0003 always expires,
//! 0x0004 never confirms, 0x0005 confirms slowly.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_util::codec::Framed;
use znp::af::{status, Af, DataRequest};
use znp::mt::{af, zdo};
use znp::{Client, Frame, FrameType, Subsystem, ZnpCodec};

#[derive(Default)]
struct Counters {
    route_discoveries: AtomicUsize,
    no_route_sent: AtomicUsize,
}

fn start(counters: Arc<Counters>) -> Af {
    let (host, coordinator) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let (mut sink, mut stream) = Framed::new(coordinator, ZnpCodec).split();
        let (delayed_tx, mut delayed_rx) = tokio::sync::mpsc::unbounded_channel::<Frame>();
        loop {
            let req = tokio::select! {
                Some(Ok(req)) = stream.next() => req,
                Some(frame) = delayed_rx.recv() => {
                    sink.send(frame).await.unwrap();
                    continue;
                }
                else => break,
            };
            let srsp = |data| Frame::new(FrameType::Srsp, req.subsystem, req.command, data);
            match (req.subsystem, req.command) {
                (Subsystem::Af, af::DATA_REQUEST) => {
                    let dst = u16::from_le_bytes([req.data[0], req.data[1]]);
                    let (endpoint, transid) = (req.data[3], req.data[6]);
                    sink.send(srsp(vec![0])).await.unwrap();
                    let confirm = |st| {
                        Frame::new(
                            FrameType::Areq,
                            Subsystem::Af,
                            af::DATA_CONFIRM,
                            vec![st, endpoint, transid],
                        )
                    };
                    let st = match dst {
                        0x0001 => status::SUCCESS,
                        0x0002 if counters.no_route_sent.fetch_add(1, Ordering::SeqCst) == 0 => {
                            status::NWK_NO_ROUTE
                        }
                        0x0002 => status::SUCCESS,
                        0x0003 => status::MAC_TRANSACTION_EXPIRED,
                        0x0005 => {
                            let tx = delayed_tx.clone();
                            let frame = confirm(status::SUCCESS);
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                let _ = tx.send(frame);
                            });
                            continue;
                        }
                        _ => continue,
                    };
                    // A confirm for another transaction first must be ignored.
                    sink.send(Frame::new(
                        FrameType::Areq,
                        Subsystem::Af,
                        af::DATA_CONFIRM,
                        vec![status::MAC_NO_ACK, endpoint, transid.wrapping_add(100)],
                    ))
                    .await
                    .unwrap();
                    sink.send(confirm(st)).await.unwrap();
                }
                (Subsystem::Zdo, zdo::EXT_ROUTE_DISC) => {
                    counters.route_discoveries.fetch_add(1, Ordering::SeqCst);
                    sink.send(srsp(vec![0])).await.unwrap();
                }
                _ => {}
            }
        }
    });
    let (client, _task) = Client::spawn(host);
    Af::new(client.with_timeout(Duration::from_millis(500)))
        .with_confirm_timeout(Duration::from_millis(500))
}

fn request(dst_addr: u16) -> DataRequest {
    DataRequest {
        dst_addr,
        dst_endpoint: 1,
        src_endpoint: 1,
        cluster: 0x0006,
        // ZCL On/Off "toggle".
        data: vec![0x01, 0x01, 0x02],
    }
}

#[tokio::test]
async fn delivers_and_ignores_other_confirms() {
    let af = start(Default::default());
    af.send(&request(0x0001)).await.unwrap();
}

#[tokio::test]
async fn retries_once_after_route_discovery() {
    let counters = Arc::new(Counters::default());
    let af = start(counters.clone());
    af.send(&request(0x0002)).await.unwrap();
    assert_eq!(counters.route_discoveries.load(Ordering::SeqCst), 1);
    assert_eq!(counters.no_route_sent.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn reports_delivery_failure_without_retry() {
    let counters = Arc::new(Counters::default());
    let af = start(counters.clone());
    let err = af.send(&request(0x0003)).await.unwrap_err();
    assert!(
        matches!(
            err,
            znp::Error::Status {
                command: af::DATA_CONFIRM,
                status: status::MAC_TRANSACTION_EXPIRED,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(counters.route_discoveries.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_confirm_times_out() {
    let af = start(Default::default());
    let err = af.send(&request(0x0004)).await.unwrap_err();
    assert!(
        matches!(
            err,
            znp::Error::Timeout {
                command: af::DATA_CONFIRM,
                ..
            }
        ),
        "{err}"
    );
}

#[tokio::test]
async fn slow_device_does_not_block_others() {
    let af = start(Default::default());
    let slow = {
        let af = af.clone();
        tokio::spawn(async move {
            let started = tokio::time::Instant::now();
            af.send(&request(0x0005)).await.unwrap();
            started.elapsed()
        })
    };
    // Let the slow send reach its confirm wait first.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let started = tokio::time::Instant::now();
    af.send(&request(0x0001)).await.unwrap();
    let fast = started.elapsed();
    let slow = slow.await.unwrap();
    assert!(fast < Duration::from_millis(80), "fast send took {fast:?}");
    assert!(
        slow >= Duration::from_millis(100),
        "slow send took {slow:?}"
    );
}
