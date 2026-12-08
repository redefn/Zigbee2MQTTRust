//! The network map page: a radial tree drawn as SVG on the server, the
//! coordinator in the middle, each device around the one it hangs from, and
//! a list of the same links for small screens and screen readers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::f64::consts::PI;

use askama::Template;
use tokio::time::Instant;
use znp::mt::Eui64;

use crate::network_map::{Kind, NetworkMap, Node};

/// Distance between rings of the tree.
const RING: f64 = 130.0;
/// Room around the outermost devices for their labels.
const MARGIN: f64 = 80.0;
const LABEL_CHARS: usize = 20;

/// Link quality bands, for colour; the number is always shown too.
const GOOD_LQI: u8 = 120;
const FAIR_LQI: u8 = 60;

#[derive(Debug, Default)]
pub struct Network {
    pub map: Option<(NetworkMap, Instant)>,
    pub scanning: bool,
}

pub struct SvgNode {
    pub x: String,
    pub y: String,
    pub r: u8,
    pub class: &'static str,
    pub label: String,
    pub label_y: String,
}

pub struct SvgLink {
    pub x1: String,
    pub y1: String,
    pub x2: String,
    pub y2: String,
    pub lx: String,
    pub ly: String,
    pub label: String,
    pub class: &'static str,
}

pub struct Svg {
    pub view_box: String,
    pub nodes: Vec<SvgNode>,
    pub links: Vec<SvgLink>,
}

pub struct Row {
    pub name: String,
    pub kind: &'static str,
    pub details: String,
    /// "Koordynator 180/170, Gniazdko 90".
    pub neighbors: String,
    pub problem: Option<String>,
}

#[derive(Template)]
#[template(path = "network_body.html")]
pub struct NetworkBody {
    pub scanning: bool,
    pub scanned: Option<String>,
    pub svg: Option<Svg>,
    pub rows: Vec<Row>,
}

#[derive(Template)]
#[template(path = "network.html")]
pub struct NetworkPage {
    pub active: &'static str,
    pub body: NetworkBody,
}

fn display_name(n: &Node) -> String {
    match n.kind {
        Kind::Coordinator => "Koordynator".into(),
        _ => n.name.clone(),
    }
}

fn kind_label(k: Kind) -> &'static str {
    match k {
        Kind::Coordinator => "Koordynator",
        Kind::Router => "Router",
        Kind::EndDevice => "Urządzenie końcowe",
        Kind::Unknown => "Nieznany",
    }
}

fn short(text: &str) -> String {
    if text.chars().count() <= LABEL_CHARS {
        return text.into();
    }
    let cut: String = text.chars().take(LABEL_CHARS - 1).collect();
    format!("{cut}…")
}

fn lqi_class(lqi: u8) -> &'static str {
    match lqi {
        l if l >= GOOD_LQI => "link-good",
        l if l >= FAIR_LQI => "link-fair",
        _ => "link-weak",
    }
}

/// One line per pair of devices, with the link quality each side measured:
/// `(a, b) -> (quality a measured of b, quality b measured of a)`.
fn pairs(map: &NetworkMap) -> BTreeMap<(usize, usize), (Option<u8>, Option<u8>)> {
    let index: HashMap<Eui64, usize> = map
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.ieee, i))
        .collect();
    let mut pairs: BTreeMap<(usize, usize), (Option<u8>, Option<u8>)> = BTreeMap::new();
    for l in &map.links {
        let (Some(&measured_by), Some(&of)) = (index.get(&l.target), index.get(&l.source)) else {
            continue;
        };
        let (a, b) = (measured_by.min(of), measured_by.max(of));
        let entry = pairs.entry((a, b)).or_default();
        if measured_by == a {
            entry.0 = Some(l.lqi);
        } else {
            entry.1 = Some(l.lqi);
        }
    }
    pairs
}

fn pair_label(q: (Option<u8>, Option<u8>)) -> (String, u8) {
    match q {
        (Some(a), Some(b)) if a == b => (a.to_string(), a),
        (Some(a), Some(b)) => (format!("{a}/{b}"), a.min(b)),
        (Some(a), None) | (None, Some(a)) => (a.to_string(), a),
        (None, None) => (String::new(), 0),
    }
}

/// Positions of the devices hanging from the coordinator; devices in no
/// table are left out.
fn layout(map: &NetworkMap, linked: &HashSet<usize>) -> HashMap<usize, (f64, f64)> {
    let index: HashMap<Eui64, usize> = map
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.ieee, i))
        .collect();
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, n) in map.nodes.iter().enumerate().skip(1) {
        if let Some(p) = n.parent.and_then(|p| index.get(&p)) {
            children.entry(*p).or_default().push(i);
        }
    }
    // Devices the tree does not reach from the coordinator (odd tables can
    // name each other as parents) hang from it directly.
    let mut reached = HashSet::from([0]);
    let mut stack = vec![0];
    while let Some(i) = stack.pop() {
        for &c in children.get(&i).into_iter().flatten() {
            if reached.insert(c) {
                stack.push(c);
            }
        }
    }
    for &i in linked {
        if !reached.contains(&i) {
            children.entry(0).or_default().push(i);
            reached.insert(i);
        }
    }
    for list in children.values_mut() {
        list.sort_by_key(|&i| display_name(&map.nodes[i]).to_lowercase());
    }

    // Leaves below each device, for its share of the circle; the visited set
    // keeps a device that two others claim from being counted twice.
    fn leaves(
        i: usize,
        children: &BTreeMap<usize, Vec<usize>>,
        seen: &mut HashSet<usize>,
        out: &mut HashMap<usize, usize>,
    ) -> usize {
        seen.insert(i);
        let mut n = 0;
        for &c in children.get(&i).into_iter().flatten() {
            if !seen.contains(&c) {
                n += leaves(c, children, seen, out);
            }
        }
        let n = n.max(1);
        out.insert(i, n);
        n
    }
    let mut weight = HashMap::new();
    leaves(0, &children, &mut HashSet::new(), &mut weight);

    let mut positions = HashMap::new();
    // (device, depth, start angle, end angle); the first one is at the top.
    let mut todo = vec![(0usize, 0usize, -PI / 2.0, 1.5 * PI)];
    while let Some((i, depth, a0, a1)) = todo.pop() {
        if positions.contains_key(&i) {
            continue;
        }
        let mid = (a0 + a1) / 2.0;
        let r = depth as f64 * RING;
        positions.insert(i, (r * mid.cos(), r * mid.sin()));
        let kids: Vec<usize> = children
            .get(&i)
            .into_iter()
            .flatten()
            .copied()
            .filter(|c| weight.contains_key(c) && !positions.contains_key(c))
            .collect();
        let total: usize = kids.iter().map(|c| weight[c]).sum();
        let mut start = a0;
        for c in kids {
            let end = start + (a1 - a0) * weight[&c] as f64 / total as f64;
            todo.push((c, depth + 1, start, end));
            start = end;
        }
    }
    positions
}

fn num(v: f64) -> String {
    format!("{v:.0}")
}

pub fn body(network: &Network) -> NetworkBody {
    let Some((map, at)) = &network.map else {
        return NetworkBody {
            scanning: network.scanning,
            scanned: None,
            svg: None,
            rows: vec![],
        };
    };
    let pairs = pairs(map);
    let linked: HashSet<usize> = pairs.keys().flat_map(|&(a, b)| [a, b]).collect();
    let pos = layout(map, &linked);

    let (mut min_x, mut min_y, mut max_x, mut max_y) = (0f64, 0f64, 0f64, 0f64);
    for &(x, y) in pos.values() {
        (min_x, min_y, max_x, max_y) = (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y));
    }
    let view_box = format!(
        "{} {} {} {}",
        num(min_x - MARGIN),
        num(min_y - MARGIN),
        num(max_x - min_x + 2.0 * MARGIN),
        num(max_y - min_y + 2.0 * MARGIN)
    );
    let links = pairs
        .iter()
        .filter_map(|(&(a, b), &q)| {
            let (&(x1, y1), &(x2, y2)) = (pos.get(&a)?, pos.get(&b)?);
            let (label, lqi) = pair_label(q);
            Some(SvgLink {
                x1: num(x1),
                y1: num(y1),
                x2: num(x2),
                y2: num(y2),
                lx: num((x1 + x2) / 2.0),
                ly: num((y1 + y2) / 2.0),
                label,
                class: lqi_class(lqi),
            })
        })
        .collect();
    let nodes = map
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| {
            let &(x, y) = pos.get(&i)?;
            let (r, class) = match n.kind {
                Kind::Coordinator => (16, "node-coordinator"),
                Kind::Router => (12, "node-router"),
                _ => (8, "node-end"),
            };
            Some(SvgNode {
                x: num(x),
                y: num(y),
                r,
                class: if n.failed.is_some() {
                    "node-failed"
                } else {
                    class
                },
                label: short(&display_name(n)),
                label_y: num(y + r as f64 + 16.0),
            })
        })
        .collect();

    let rows = map
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let neighbors: Vec<String> = pairs
                .iter()
                .filter_map(|(&(a, b), &q)| {
                    let other = if a == i {
                        b
                    } else if b == i {
                        a
                    } else {
                        return None;
                    };
                    // Each side's measure from this device's point of view first.
                    let q = if a == i { q } else { (q.1, q.0) };
                    Some(format!(
                        "{} {}",
                        display_name(&map.nodes[other]),
                        pair_label(q).0
                    ))
                })
                .collect();
            let problem = match (&n.failed, linked.contains(&i)) {
                (Some(err), _) => Some(format!("Tablica sąsiadów nieodczytana: {err}")),
                (None, false) if i != 0 => Some("Nie ma w żadnej tablicy sąsiadów".into()),
                _ => None,
            };
            let mut details = format!("0x{:04x}", n.nwk_addr);
            if let Some(model) = &n.model {
                details = format!("{model} · {details}");
            }
            Row {
                name: display_name(n),
                kind: kind_label(n.kind),
                details,
                neighbors: if neighbors.is_empty() {
                    "—".into()
                } else {
                    neighbors.join(", ")
                },
                problem,
            }
        })
        .collect();

    NetworkBody {
        scanning: network.scanning,
        scanned: Some(format!(
            "Zeskanowano {} · {} s",
            crate::availability::ago(at.elapsed()),
            map.took.as_secs_f64().round() as u64
        )),
        svg: Some(Svg {
            view_box,
            nodes,
            links,
        }),
        rows,
    }
}
