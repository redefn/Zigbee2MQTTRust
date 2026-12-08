//! Interview and configure against a scripted fake coordinator that plays a
//! two-channel Tuya dimmer (made-up addresses).
//!
//! The fake drops the first `silent` requests of each ZDO kind, to exercise retries.

use std::sync::{Arc, Mutex};

use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio_util::codec::Framed;
use znp::mt::{af, zdo};
use znp::{Frame, FrameType, Subsystem, ZnpCodec};

use super::*;

const DIMMER_NWK: u16 = 0x1a2b;
const DIMMER: &str = "0xa4c1380123456789";
const COORDINATOR: &str = "0x00124b0012345678";

#[derive(Default)]
struct Log {
    /// (cluster, ZCL command, ZCL payload) of every AF request.
    zcl: Vec<(u16, u8, Vec<u8>)>,
    /// (source endpoint, cluster) of every bind request.
    binds: Vec<(u8, u16)>,
    /// ZDO requests per command, answered or not.
    zdo: Vec<u8>,
}

struct Fake {
    /// Unanswered ZDO requests per kind before the fake answers.
    silent: usize,
    /// Never answer active endpoint requests.
    no_endpoints: bool,
    log: Arc<Mutex<Log>>,
}

fn areq(subsystem: Subsystem, command: u8, data: Vec<u8>) -> Frame {
    Frame::new(FrameType::Areq, subsystem, command, data)
}

fn zdo_answer(command: u8, nwk: u16, body: &[u8]) -> Frame {
    let mut data = nwk.to_le_bytes().to_vec();
    data.push(0); // success
    data.extend_from_slice(&nwk.to_le_bytes());
    data.extend_from_slice(body);
    areq(Subsystem::Zdo, command, data)
}

fn simple_desc(ep: u8) -> Vec<u8> {
    let (profile, device, ins, outs): (u16, u16, &[u16], &[u16]) = match ep {
        1 => (
            0x0104,
            0x0101,
            &[0x0000, 0x0004, 0x0005, 0x0006, 0x0008],
            &[0x0019],
        ),
        2 => (0x0104, 0x0101, &[0x0004, 0x0005, 0x0006, 0x0008], &[]),
        _ => (0xa1e0, 0x0061, &[], &[0x0021]),
    };
    let mut body = vec![0, ep];
    body.extend_from_slice(&profile.to_le_bytes());
    body.extend_from_slice(&device.to_le_bytes());
    body.push(0);
    for list in [ins, outs] {
        body.push(list.len() as u8);
        for c in list {
            body.extend_from_slice(&c.to_le_bytes());
        }
    }
    body[0] = (body.len() - 1) as u8;
    body
}

/// A Basic attribute as the dimmer answers it: (type, value) or unsupported.
fn basic_attribute(id: u16) -> Option<(u8, Vec<u8>)> {
    let text = |s: &str| {
        let mut v = vec![s.len() as u8];
        v.extend_from_slice(s.as_bytes());
        (0x42, v)
    };
    Some(match id {
        0x0000 => (0x20, vec![3]),
        0x0001 => (0x20, vec![69]),
        0x0002 => (0x20, vec![0]),
        0x0003 => (0x20, vec![1]),
        0x0004 => text("_TZ3210_pagajpog"),
        0x0005 => text("TS110E"),
        0x0006 => text(""),
        0x0007 => (0x30, vec![1]),
        _ => return None,
    })
}

/// The dimmer's ZCL answer (server to client, no default response) to `request`.
fn zcl_answer(request: &[u8]) -> Vec<u8> {
    let (seq, command, payload) = (request[1], request[2], &request[3..]);
    let mut out = vec![0x18, seq];
    match command {
        // Read Attributes.
        0x00 => {
            out.push(0x01);
            for id in payload.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])) {
                out.extend_from_slice(&id.to_le_bytes());
                match basic_attribute(id) {
                    Some((ty, value)) => {
                        out.extend_from_slice(&[0x00, ty]);
                        out.extend_from_slice(&value);
                    }
                    None => out.push(0x86),
                }
            }
        }
        // Configure Reporting: all succeeded.
        0x06 => out.extend_from_slice(&[0x07, 0x00]),
        other => panic!("unexpected ZCL command 0x{other:02x}"),
    }
    out
}

impl Fake {
    fn new() -> Self {
        Self {
            silent: 0,
            no_endpoints: false,
            log: Default::default(),
        }
    }

    fn start(self) -> (Interviewer, Arc<Mutex<Log>>) {
        let (host, coordinator) = tokio::io::duplex(4096);
        let log = self.log.clone();
        tokio::spawn(async move {
            let mut framed = Framed::new(coordinator, ZnpCodec);
            while let Some(Ok(req)) = framed.next().await {
                let srsp = Frame::new(FrameType::Srsp, req.subsystem, req.command, vec![0]);
                framed.send(srsp).await.unwrap();
                for answer in self.answer(&req) {
                    framed.send(answer).await.unwrap();
                }
            }
        });
        let (client, _task) = Client::spawn(host);
        let interviewer = Interviewer::new(&client, COORDINATOR.parse().unwrap())
            .with_timeouts(Duration::from_millis(200), Duration::from_millis(10));
        (interviewer, log)
    }

    fn answer(&self, req: &Frame) -> Vec<Frame> {
        let mut log = self.log.lock().unwrap();
        let d = &req.data;
        if req.subsystem == Subsystem::Af && req.command == af::DATA_REQUEST {
            let dst_ep = d[2];
            let cluster = u16::from_le_bytes([d[4], d[5]]);
            let transid = d[6];
            let zcl = &d[10..10 + d[9] as usize];
            log.zcl.push((cluster, zcl[2], zcl[3..].to_vec()));
            let reply = zcl_answer(zcl);
            let mut msg = vec![0, 0];
            msg.extend_from_slice(&cluster.to_le_bytes());
            msg.extend_from_slice(&DIMMER_NWK.to_le_bytes());
            msg.extend_from_slice(&[dst_ep, 1, 0, 200, 0, 0, 0, 0, 0, 0, reply.len() as u8]);
            msg.extend_from_slice(&reply);
            return vec![
                areq(Subsystem::Af, af::DATA_CONFIRM, vec![0, dst_ep, transid]),
                areq(Subsystem::Af, af::INCOMING_MSG, msg),
            ];
        }
        if req.subsystem != Subsystem::Zdo {
            return vec![];
        }
        log.zdo.push(req.command);
        let tries = log.zdo.iter().filter(|c| **c == req.command).count();
        if tries <= self.silent {
            return vec![];
        }
        let answer = match req.command {
            zdo::NODE_DESC_REQ => zdo_answer(
                zdo::NODE_DESC_RSP,
                DIMMER_NWK,
                &[
                    0x01, 0x40, 0x8e, 0x41, 0x11, 0x52, 0x52, 0, 0, 0x2c, 0x52, 0, 0,
                ],
            ),
            zdo::ACTIVE_EP_REQ if self.no_endpoints => return vec![],
            // Unsorted and with endpoint 0, as some devices answer.
            zdo::ACTIVE_EP_REQ => zdo_answer(zdo::ACTIVE_EP_RSP, DIMMER_NWK, &[4, 242, 0, 2, 1]),
            zdo::SIMPLE_DESC_REQ => {
                zdo_answer(zdo::SIMPLE_DESC_RSP, DIMMER_NWK, &simple_desc(d[4]))
            }
            zdo::BIND_REQ => {
                log.binds.push((d[10], u16::from_le_bytes([d[11], d[12]])));
                let mut data = DIMMER_NWK.to_le_bytes().to_vec();
                data.push(0);
                areq(Subsystem::Zdo, zdo::BIND_RSP, data)
            }
            other => panic!("unexpected ZDO request 0x{other:02x}"),
        };
        vec![answer]
    }
}

#[tokio::test]
async fn joins_a_dimmer_and_records_it_as_zigbee2mqtt_does() {
    let (interviewer, log) = Fake::new().start();
    let device = interviewer
        .join(DIMMER_NWK, DIMMER.parse().unwrap())
        .await
        .unwrap();

    assert_eq!(device.device_type, DeviceType::Router);
    assert_eq!(device.nwk_addr, DIMMER_NWK);
    assert_eq!(device.manuf_id, Some(0x1141));
    assert_eq!(device.model_id.as_deref(), Some("TS110E"));
    assert_eq!(device.manuf_name.as_deref(), Some("_TZ3210_pagajpog"));
    assert_eq!(device.power_source.as_deref(), Some("Mains (single phase)"));
    assert_eq!(device.ep_list, [1, 2, 242]);
    assert_eq!(
        (
            device.app_version,
            device.stack_version,
            device.hw_version,
            device.zcl_version
        ),
        (Some(69), Some(0), Some(1), Some(3))
    );
    assert_eq!(device.date_code.as_deref(), Some(""));
    assert_eq!(device.sw_build_id, None);
    assert!(device.interview_completed);
    assert_eq!(device.interview_state.as_deref(), Some("SUCCESSFUL"));
    assert_eq!(device.meta["configured"], json!(1));

    let ep1 = &device.endpoints[&1];
    assert_eq!((ep1.prof_id, ep1.dev_id), (Some(0x0104), Some(0x0101)));
    assert_eq!(
        ep1.in_cluster_list,
        [0x0000, 0x0004, 0x0005, 0x0006, 0x0008]
    );
    assert_eq!(ep1.out_cluster_list, [0x0019]);
    assert_eq!(
        ep1.clusters["genBasic"]["attributes"],
        json!({"modelId": "TS110E", "manufacturerName": "_TZ3210_pagajpog", "powerSource": 1,
               "zclVersion": 3, "appVersion": 69, "stackVersion": 0, "hwVersion": 1, "dateCode": ""})
    );
    assert_eq!(
        Json::Array(ep1.binds.clone()),
        json!([
            {"cluster": 6, "type": "endpoint", "deviceIeeeAddress": COORDINATOR, "endpointID": 1},
            {"cluster": 8, "type": "endpoint", "deviceIeeeAddress": COORDINATOR, "endpointID": 1},
        ])
    );
    assert_eq!(
        Json::Array(ep1.configured_reportings.clone()),
        json!([{"cluster": 6, "attrId": 0, "minRepIntval": 0, "maxRepIntval": 3600, "repChange": 0}])
    );
    assert!(device.endpoints[&2].binds.is_empty());
    assert_eq!(device.endpoints[&242].prof_id, Some(0xa1e0));

    let log = log.lock().unwrap();
    assert_eq!(log.binds, [(1, 0x0006), (1, 0x0008)]);
    let commands: Vec<_> = log
        .zcl
        .iter()
        .map(|(cluster, cmd, _)| (*cluster, *cmd))
        .collect();
    // Identity, details, magic packet, reporting.
    assert_eq!(commands, [(0, 0x00), (0, 0x00), (0, 0x00), (6, 0x06)]);
    assert_eq!(log.zcl[2].2, [4, 0, 0, 0, 1, 0, 5, 0, 7, 0, 0xfe, 0xff]);
    // Direction 0, attribute 0, bool, min 0, max 3600.
    assert_eq!(log.zcl[3].2, [0, 0, 0, 0x10, 0, 0, 0x10, 0x0e]);
}

#[tokio::test]
async fn retries_zdo_requests_a_busy_device_ignores() {
    let fake = Fake {
        silent: 2,
        ..Fake::new()
    };
    let (interviewer, log) = fake.start();
    let device = interviewer
        .interview(DIMMER_NWK, DIMMER.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(device.ep_list, [1, 2, 242]);
    let node_requests = log
        .lock()
        .unwrap()
        .zdo
        .iter()
        .filter(|c| **c == zdo::NODE_DESC_REQ)
        .count();
    assert_eq!(node_requests, 3);
}

#[tokio::test]
async fn fails_when_a_required_step_never_answers() {
    let fake = Fake {
        no_endpoints: true,
        ..Fake::new()
    };
    let (interviewer, _log) = fake.start();
    let err = interviewer
        .interview(DIMMER_NWK, DIMMER.parse().unwrap())
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("active endpoints (3 attempts)"),
        "{err:#}"
    );
}

#[tokio::test]
async fn compares_a_fresh_interview_with_the_stored_record() {
    let (interviewer, _log) = Fake::new().start();
    let fresh = interviewer
        .interview(DIMMER_NWK, DIMMER.parse().unwrap())
        .await
        .unwrap();
    let mut stored = fresh.clone();
    stored.id = 7;
    stored.last_seen = Some(1);
    stored.meta.insert("configured".into(), json!(1));
    assert!(differences(&stored, &fresh).unwrap().is_empty());

    stored.app_version = Some(70);
    stored
        .endpoints
        .get_mut(&2)
        .unwrap()
        .in_cluster_list
        .push(0x0300);
    let found: Vec<_> = differences(&stored, &fresh)
        .unwrap()
        .into_iter()
        .map(|(field, _, _)| field)
        .collect();
    assert_eq!(found, ["endpoints.2.inClusterList", "appVersion"]);
}

#[tokio::test]
async fn configures_again_when_the_key_differs() {
    let (interviewer, log) = Fake::new().start();
    let mut device = interviewer
        .interview(DIMMER_NWK, DIMMER.parse().unwrap())
        .await
        .unwrap();
    // Never configured.
    assert!(needs_configure(&device).is_some());

    // Zigbee2MQTT's hash of its configure function.
    device.meta.insert("configured".into(), json!(-123456789));
    let def = needs_configure(&device).expect("a foreign key is configured again");
    interviewer.configure(&mut device, def).await.unwrap();
    assert_eq!(device.meta["configured"], json!(def.configure_key));
    assert!(needs_configure(&device).is_none());
    assert_eq!(log.lock().unwrap().binds, [(1, 0x0006), (1, 0x0008)]);

    // Configuring twice records each bind and reporting once.
    interviewer.configure(&mut device, def).await.unwrap();
    assert_eq!(device.endpoints[&1].binds.len(), 2);
    assert_eq!(device.endpoints[&1].configured_reportings.len(), 1);

    let mut unfinished = device.clone();
    unfinished.meta.clear();
    unfinished.interview_completed = false;
    assert!(needs_configure(&unfinished).is_none());
    let mut unknown = device;
    unknown.meta.clear();
    unknown.model_id = Some("other".into());
    assert!(needs_configure(&unknown).is_none());
}
