//! ZDO requests against a scripted fake coordinator.
//!
//! The target address picks the behaviour: 0x0001 answers (after unrelated
//! answers that must be ignored), 0x0002 answers with "not supported",
//! 0x0003 never answers, 0x0004 is a sleepy end device whose parent 0x0001
//! answers for it.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio_util::codec::Framed;
use znp::mt::{zdo, Eui64};
use znp::zdo::{status, BindTarget, Binding, LogicalType, Zdo};
use znp::{Client, Frame, FrameType, Subsystem, ZnpCodec};

fn areq(command: u8, data: Vec<u8>) -> Frame {
    Frame::new(FrameType::Areq, Subsystem::Zdo, command, data)
}

fn node_desc(src: u16, nwk: u16, logical_type: u8) -> Vec<u8> {
    let mut data = src.to_le_bytes().to_vec();
    data.push(0);
    data.extend_from_slice(&nwk.to_le_bytes());
    data.extend_from_slice(&[
        logical_type,
        0x40,
        0x80,
        0x02,
        0x10,
        0x52,
        0x52,
        0,
        0,
        0,
        0x52,
        0,
        0,
    ]);
    data
}

fn start() -> Zdo {
    let (host, coordinator) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let mut framed = Framed::new(coordinator, ZnpCodec);
        while let Some(Ok(req)) = framed.next().await {
            let addr = u16::from_le_bytes([req.data[0], req.data[1]]);
            let srsp = Frame::new(FrameType::Srsp, req.subsystem, req.command, vec![0]);
            framed.send(srsp).await.unwrap();
            if addr == 0x0003 {
                continue;
            }
            let answers = match req.command {
                zdo::NODE_DESC_REQ if addr == 0x0004 => {
                    vec![areq(zdo::NODE_DESC_RSP, node_desc(0x0001, 0x0004, 2))]
                }
                zdo::NODE_DESC_REQ => vec![
                    // Another device's descriptor first.
                    areq(zdo::NODE_DESC_RSP, node_desc(0x0099, 0x0099, 1)),
                    areq(zdo::NODE_DESC_RSP, node_desc(addr, addr, 1)),
                ],
                zdo::ACTIVE_EP_REQ => vec![areq(
                    zdo::ACTIVE_EP_RSP,
                    vec![
                        req.data[0],
                        req.data[1],
                        0,
                        req.data[0],
                        req.data[1],
                        2,
                        1,
                        2,
                    ],
                )],
                zdo::BIND_REQ => {
                    let st = if addr == 0x0002 {
                        status::NOT_SUPPORTED
                    } else {
                        status::SUCCESS
                    };
                    vec![areq(zdo::BIND_RSP, vec![req.data[0], req.data[1], st])]
                }
                // Three neighbours, at most two per page; 0x0002's table is empty
                // but claims one entry, which must not loop.
                zdo::MGMT_LQI_REQ => {
                    let start = req.data[2];
                    let (total, count) = match addr {
                        0x0002 => (1, 0),
                        _ => (3, (3 - start).min(2)),
                    };
                    let mut data = vec![req.data[0], req.data[1], 0, total, start, count];
                    for i in start..start + count {
                        data.extend_from_slice(&[0xdd; 8]);
                        data.extend_from_slice(&[i + 1; 8]);
                        data.extend_from_slice(&[i + 1, 0x10]);
                        data.extend_from_slice(&[0x25, 0x02, 1, 100 + i]);
                    }
                    vec![areq(zdo::MGMT_LQI_RSP, data)]
                }
                _ => vec![],
            };
            for answer in answers {
                framed.send(answer).await.unwrap();
            }
        }
    });
    let (client, _task) = Client::spawn(host);
    Zdo::new(client.with_timeout(Duration::from_millis(500)))
        .with_timeout(Duration::from_millis(300))
}

fn binding() -> Binding {
    Binding {
        src_ieee: Eui64([1; 8]),
        src_endpoint: 1,
        cluster: 0x0006,
        target: BindTarget::Endpoint {
            ieee: Eui64([2; 8]),
            endpoint: 1,
        },
    }
}

#[tokio::test]
async fn matches_answer_to_the_requested_device() {
    let zdo = start();
    let desc = zdo.node_descriptor(0x0001).await.unwrap();
    assert_eq!(desc.nwk_addr, 0x0001);
    assert_eq!(desc.logical_type, LogicalType::Router);
    assert_eq!(zdo.active_endpoints(0x0001).await.unwrap(), [1, 2]);
}

#[tokio::test]
async fn accepts_descriptor_sent_by_the_parent() {
    let zdo = start();
    let desc = zdo.node_descriptor(0x0004).await.unwrap();
    assert_eq!(desc.logical_type, LogicalType::EndDevice);
}

#[tokio::test]
async fn binds_and_reports_failed_bind() {
    let zdo = start();
    zdo.bind(0x0001, &binding()).await.unwrap();
    let err = zdo.bind(0x0002, &binding()).await.unwrap_err();
    assert!(
        matches!(
            err,
            znp::Error::Status {
                command: zdo::BIND_RSP,
                status: status::NOT_SUPPORTED,
                ..
            }
        ),
        "{err}"
    );
}

#[tokio::test]
async fn silent_device_times_out() {
    let zdo = start();
    let err = zdo.active_endpoints(0x0003).await.unwrap_err();
    assert!(
        matches!(
            err,
            znp::Error::Timeout {
                command: zdo::ACTIVE_EP_RSP,
                ..
            }
        ),
        "{err}"
    );
}

#[tokio::test]
async fn broadcast_permit_join_needs_only_the_coordinator() {
    let zdo = start();
    zdo.permit_join(None, 60).await.unwrap();
    zdo.permit_join(None, 0).await.unwrap();
    assert!(matches!(
        zdo.permit_join(None, 255).await,
        Err(znp::Error::Invalid(_))
    ));
}

#[tokio::test]
async fn reads_the_whole_neighbour_table() {
    let zdo = start();
    let neighbors = zdo.neighbors(0x0001).await.unwrap();
    let lqis: Vec<u8> = neighbors.iter().map(|n| n.lqi).collect();
    assert_eq!(lqis, [100, 101, 102]);
    assert_eq!(neighbors[2].ieee, Eui64([3; 8]));
    assert_eq!(neighbors[2].nwk_addr, 0x1003);
    assert_eq!(zdo.neighbors(0x0002).await.unwrap(), []);
}
