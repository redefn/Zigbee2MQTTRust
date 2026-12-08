//! Network map: the neighbour tables (ZDO Mgmt LQI) of the coordinator and of
//! every router reachable from it.
//!
//! The scan starts at the coordinator and asks each router it finds for its
//! table, breadth first. End devices have no table worth asking for (sleepy
//! ones would not even answer): they appear as their parents' and neighbours'
//! entries. Every entry becomes a link from the neighbour to the device whose
//! table lists it, with the link quality that device measured. Known devices
//! found in no table are listed too, without links, so a missing one shows.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use serde_json::{json, Value as Json};
use znp::mt::Eui64;
use znp::zdo::{LogicalType, Neighbor, Relationship, Zdo};

/// Each router's table is asked for this many times before it counts as failed.
const ATTEMPTS: usize = 2;

/// Where the scan gets neighbour tables from: the coordinator, or a fake in tests.
pub trait NeighborTables {
    async fn neighbors(&self, nwk_addr: u16) -> Result<Vec<Neighbor>, znp::Error>;
}

impl NeighborTables for Zdo {
    async fn neighbors(&self, nwk_addr: u16) -> Result<Vec<Neighbor>, znp::Error> {
        Zdo::neighbors(self, nwk_addr).await
    }
}

/// A device from the database, to name what the tables list.
#[derive(Debug, Clone)]
pub struct Known {
    pub ieee: Eui64,
    pub nwk_addr: u16,
    pub name: String,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Coordinator,
    Router,
    EndDevice,
    Unknown,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Coordinator => "Coordinator",
            Kind::Router => "Router",
            Kind::EndDevice => "EndDevice",
            Kind::Unknown => "Unknown",
        }
    }
}

impl From<LogicalType> for Kind {
    fn from(t: LogicalType) -> Self {
        match t {
            LogicalType::Coordinator => Kind::Coordinator,
            LogicalType::Router => Kind::Router,
            LogicalType::EndDevice => Kind::EndDevice,
            LogicalType::Unknown(_) => Kind::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub ieee: Eui64,
    pub nwk_addr: u16,
    pub kind: Kind,
    /// The configured name, the IEEE address for devices not in the database.
    pub name: String,
    pub model: Option<String>,
    /// In the database.
    pub known: bool,
    /// Why its neighbour table could not be read (routers and the coordinator).
    pub failed: Option<String>,
    /// For drawing: the device it was found through, or its parent.
    pub parent: Option<Eui64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    /// The neighbour.
    pub source: Eui64,
    /// The device whose table lists it.
    pub target: Eui64,
    pub lqi: u8,
    pub depth: u8,
    pub relationship: Relationship,
}

#[derive(Debug, Clone)]
pub struct NetworkMap {
    /// The coordinator first.
    pub nodes: Vec<Node>,
    pub links: Vec<Link>,
    pub took: Duration,
}

fn relationship(r: Relationship) -> &'static str {
    match r {
        Relationship::Parent => "parent",
        Relationship::Child => "child",
        Relationship::Sibling => "sibling",
        Relationship::None => "none",
        Relationship::PreviousChild => "previous_child",
        Relationship::Unknown(_) => "unknown",
    }
}

impl NetworkMap {
    #[cfg(test)]
    pub fn node(&self, ieee: Eui64) -> Option<&Node> {
        self.nodes.iter().find(|n| n.ieee == ieee)
    }

    /// `bridge/response/networkmap`'s data.
    pub fn to_json(&self) -> Json {
        let nodes: Vec<Json> = self
            .nodes
            .iter()
            .map(|n| {
                json!({
                    "ieee_address": n.ieee.to_string(),
                    "network_address": n.nwk_addr,
                    "type": n.kind.as_str(),
                    "name": n.name,
                    "model": n.model,
                    "failed": n.failed,
                })
            })
            .collect();
        let links: Vec<Json> = self
            .links
            .iter()
            .map(|l| {
                json!({
                    "source": l.source.to_string(),
                    "target": l.target.to_string(),
                    "lqi": l.lqi,
                    "depth": l.depth,
                    "relationship": relationship(l.relationship),
                })
            })
            .collect();
        json!({"nodes": nodes, "links": links})
    }
}

/// A table entry's IEEE address, or the known device with its network address
/// when the router did not know it.
fn resolve(n: &Neighbor, known: &[Known]) -> Option<Eui64> {
    if n.ieee.0 != [0; 8] && n.ieee.0 != [0xff; 8] {
        return Some(n.ieee);
    }
    known
        .iter()
        .find(|k| k.nwk_addr == n.nwk_addr)
        .map(|k| k.ieee)
}

pub async fn scan(tables: &impl NeighborTables, coordinator: Eui64, known: &[Known]) -> NetworkMap {
    let started = tokio::time::Instant::now();
    let by_ieee: HashMap<Eui64, &Known> = known.iter().map(|k| (k.ieee, k)).collect();
    let new_node = |ieee: Eui64, nwk_addr: u16, kind: Kind, parent: Option<Eui64>| {
        let k = by_ieee.get(&ieee);
        Node {
            ieee,
            nwk_addr,
            kind,
            name: k.map_or_else(|| ieee.to_string(), |k| k.name.clone()),
            model: k.and_then(|k| k.model.clone()),
            known: k.is_some(),
            failed: None,
            parent,
        }
    };
    let mut nodes = vec![Node {
        name: "Coordinator".into(),
        ..new_node(coordinator, 0x0000, Kind::Coordinator, None)
    }];
    let mut index: HashMap<Eui64, usize> = HashMap::from([(coordinator, 0)]);
    let mut links = Vec::new();
    let mut queued = HashSet::from([coordinator]);
    let mut queue = VecDeque::from([coordinator]);

    while let Some(ieee) = queue.pop_front() {
        let nwk_addr = nodes[index[&ieee]].nwk_addr;
        let mut result = tables.neighbors(nwk_addr).await;
        for _ in 1..ATTEMPTS {
            if result.is_ok() {
                break;
            }
            result = tables.neighbors(nwk_addr).await;
        }
        let table = match result {
            Ok(table) => table,
            Err(err) => {
                tracing::warn!(%ieee, nwk = format!("0x{nwk_addr:04x}"), %err, "neighbour table not read");
                nodes[index[&ieee]].failed = Some(err.to_string());
                continue;
            }
        };
        for n in table {
            // A device that moved to another parent: not a link any more.
            if n.relationship == Relationship::PreviousChild {
                continue;
            }
            let Some(neighbor) = resolve(&n, known) else {
                tracing::debug!(
                    nwk = format!("0x{:04x}", n.nwk_addr),
                    "neighbour without an IEEE address"
                );
                continue;
            };
            if neighbor == ieee {
                continue;
            }
            let i = *index.entry(neighbor).or_insert_with(|| {
                nodes.push(new_node(
                    neighbor,
                    n.nwk_addr,
                    n.logical_type.into(),
                    Some(ieee),
                ));
                nodes.len() - 1
            });
            match n.relationship {
                Relationship::Child => nodes[i].parent = Some(ieee),
                Relationship::Parent if ieee != coordinator => {
                    let me = index[&ieee];
                    nodes[me].parent = Some(neighbor);
                }
                _ => {}
            }
            links.push(Link {
                source: neighbor,
                target: ieee,
                lqi: n.lqi,
                depth: n.depth,
                relationship: n.relationship,
            });
            if nodes[i].kind == Kind::Router && queued.insert(neighbor) {
                queue.push_back(neighbor);
            }
        }
    }

    for k in known {
        if let std::collections::hash_map::Entry::Vacant(e) = index.entry(k.ieee) {
            e.insert(nodes.len());
            nodes.push(new_node(k.ieee, k.nwk_addr, Kind::Unknown, None));
        }
    }
    NetworkMap {
        nodes,
        links,
        took: started.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const COORDINATOR: Eui64 = Eui64([0x78, 0x56, 0x34, 0x12, 0x00, 0x4b, 0x12, 0x00]);
    const DIMMER: Eui64 = Eui64([0x89, 0x67, 0x45, 0x23, 0x01, 0x38, 0xc1, 0xa4]);
    const PLUG: Eui64 = Eui64([2; 8]);
    const SENSOR: Eui64 = Eui64([3; 8]);
    const GONE: Eui64 = Eui64([4; 8]);

    /// Tables by network address; an address without one fails, and every
    /// request is recorded.
    struct Fake {
        tables: HashMap<u16, Vec<Neighbor>>,
        asked: RefCell<Vec<u16>>,
    }

    impl NeighborTables for Fake {
        async fn neighbors(&self, nwk_addr: u16) -> Result<Vec<Neighbor>, znp::Error> {
            self.asked.borrow_mut().push(nwk_addr);
            self.tables
                .get(&nwk_addr)
                .cloned()
                .ok_or(znp::Error::Invalid("no answer"))
        }
    }

    fn entry(ieee: Eui64, nwk_addr: u16, t: LogicalType, r: Relationship, lqi: u8) -> Neighbor {
        Neighbor {
            ext_pan_id: Eui64([0xdd; 8]),
            ieee,
            nwk_addr,
            logical_type: t,
            rx_on_when_idle: Some(true),
            relationship: r,
            depth: 1,
            lqi,
        }
    }

    fn known(ieee: Eui64, nwk_addr: u16, name: &str) -> Known {
        Known {
            ieee,
            nwk_addr,
            name: name.into(),
            model: Some("TS110E".into()),
        }
    }

    #[tokio::test]
    async fn walks_routers_and_links_neighbours() {
        use LogicalType::*;
        use Relationship as R;
        let fake = Fake {
            tables: HashMap::from([
                (
                    0x0000,
                    vec![
                        entry(DIMMER, 0x1a2b, Router, R::Child, 180),
                        // A sensor that moved to the plug: stale.
                        entry(SENSOR, 0x5e6f, EndDevice, R::PreviousChild, 0),
                    ],
                ),
                (
                    0x1a2b,
                    vec![
                        entry(COORDINATOR, 0x0000, Coordinator, R::Parent, 170),
                        entry(PLUG, 0x3c4d, Router, R::Sibling, 90),
                    ],
                ),
                // The plug answers with its child, whose IEEE address it does not know.
                (
                    0x3c4d,
                    vec![entry(Eui64([0; 8]), 0x5e6f, EndDevice, R::Child, 60)],
                ),
            ]),
            asked: Default::default(),
        };
        let known = [
            known(DIMMER, 0x1a2b, "Living room dimmer"),
            known(SENSOR, 0x5e6f, "Sensor"),
            known(GONE, 0x7a8b, "Gone"),
        ];
        let map = scan(&fake, COORDINATOR, &known).await;

        // Routers once each; end devices never.
        assert_eq!(*fake.asked.borrow(), [0x0000, 0x1a2b, 0x3c4d]);
        let names: Vec<&str> = map.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Coordinator",
                "Living room dimmer",
                "0x0202020202020202",
                "Sensor",
                "Gone"
            ]
        );
        let sensor = map.node(SENSOR).unwrap();
        assert_eq!(sensor.parent, Some(PLUG));
        assert_eq!(sensor.kind, Kind::EndDevice);
        assert!(!map.node(PLUG).unwrap().known);
        let gone = map.node(GONE).unwrap();
        assert_eq!((gone.kind, gone.parent), (Kind::Unknown, None));

        let links: Vec<(Eui64, Eui64, u8)> = map
            .links
            .iter()
            .map(|l| (l.source, l.target, l.lqi))
            .collect();
        assert_eq!(
            links,
            [
                (DIMMER, COORDINATOR, 180),
                (COORDINATOR, DIMMER, 170),
                (PLUG, DIMMER, 90),
                (SENSOR, PLUG, 60),
            ]
        );

        let json = map.to_json();
        assert_eq!(json["nodes"][0]["type"], "Coordinator");
        assert_eq!(json["nodes"][1]["network_address"], 0x1a2b);
        assert_eq!(json["links"][0]["source"], "0xa4c1380123456789");
        assert_eq!(json["links"][0]["relationship"], "child");
    }

    #[tokio::test]
    async fn a_silent_router_is_asked_again_then_marked_failed() {
        let fake = Fake {
            tables: HashMap::from([(
                0x0000,
                vec![entry(
                    DIMMER,
                    0x1a2b,
                    LogicalType::Router,
                    Relationship::Child,
                    150,
                )],
            )]),
            asked: Default::default(),
        };
        let map = scan(&fake, COORDINATOR, &[]).await;
        assert_eq!(*fake.asked.borrow(), [0x0000, 0x1a2b, 0x1a2b]);
        assert!(map.nodes[0].failed.is_none());
        assert!(map.node(DIMMER).unwrap().failed.is_some());
        assert_eq!(map.links.len(), 1);
    }
}
