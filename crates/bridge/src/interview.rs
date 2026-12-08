//! Interview and configure: what happens when a device joins.
//!
//! The interview asks the device what it is (node descriptor, endpoints and
//! their clusters, Basic attributes) and produces a `database.db` record.
//! Configure then runs the definition's steps (bind clusters to the
//! coordinator, set up reporting) and records them in the same record, so the
//! file stays usable by Zigbee2MQTT.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use devices::{Configure, Definition, Request};
use serde_json::{json, Map, Value as Json};
use zcl::global::ReportingConfig;
use zcl::types::{DataType, Value};
use znp::mt::Eui64;
use znp::zdo::{BindTarget, Binding, LogicalType, Zdo};
use znp::Client;

use crate::database::{Device, DeviceType, Endpoint};
use crate::zcl_request::ZclClient;

const BASIC: u16 = 0x0000;
const ON_OFF: u16 = 0x0006;
/// The coordinator endpoint registered with `--start`; binds point at it.
const COORDINATOR_ENDPOINT: u8 = 1;

/// Basic attributes that identify a device; without them no definition matches.
const IDENTITY: [u16; 2] = [0x0005, 0x0004];
/// The other Basic attributes recorded, nice to have.
const DETAILS: [u16; 7] = [0x0007, 0x0000, 0x0001, 0x0002, 0x0003, 0x0006, 0x4000];

/// Attribute names as Zigbee2MQTT caches them under `clusters.genBasic`.
fn basic_name(attribute: u16) -> Option<&'static str> {
    Some(match attribute {
        0x0000 => "zclVersion",
        0x0001 => "appVersion",
        0x0002 => "stackVersion",
        0x0003 => "hwVersion",
        0x0004 => "manufacturerName",
        0x0005 => "modelId",
        0x0006 => "dateCode",
        0x0007 => "powerSource",
        0x4000 => "swBuildId",
        _ => return None,
    })
}

/// Basic `powerSource` (bit 7 marks a backup battery) as Zigbee2MQTT names it.
fn power_source(value: i64) -> Option<&'static str> {
    Some(match value & 0x7f {
        1 => "Mains (single phase)",
        2 => "Mains (3 phase)",
        3 => "Battery",
        4 => "DC Source",
        5 => "Emergency mains constantly powered",
        6 => "Emergency mains and transfer switch",
        _ => return None,
    })
}

fn to_json(value: &Value) -> Option<Json> {
    match value {
        Value::CharStr(s) => Some(json!(s)),
        other => other.as_i64().map(|v| json!(v)),
    }
}

/// The definition to configure `device` with when its configure never
/// succeeded or the definition's steps changed since: `meta.configured`
/// differs from `configure_key`, the test Zigbee2MQTT makes. A record that
/// Zigbee2MQTT configured holds its own hash there, so z2m-rs configures such
/// a device once more; the steps are idempotent. Devices without a finished
/// interview or a definition have nothing to configure.
pub fn needs_configure(device: &Device) -> Option<&'static Definition> {
    if !device.interview_completed {
        return None;
    }
    let def = crate::control::definition(device)?;
    let configured = device.meta.get("configured").and_then(Json::as_i64);
    (configured != Some(def.configure_key)).then_some(def)
}

#[derive(Clone)]
pub struct Interviewer {
    zdo: Zdo,
    zcl: ZclClient,
    coordinator: Eui64,
    attempts: u32,
    retry_delay: Duration,
}

impl Interviewer {
    pub fn new(client: &Client, coordinator: Eui64) -> Self {
        Self {
            zdo: Zdo::new(client.clone()),
            zcl: ZclClient::new(client.clone()),
            coordinator,
            attempts: 3,
            retry_delay: Duration::from_secs(2),
        }
    }

    #[cfg(test)]
    fn with_timeouts(mut self, timeout: Duration, retry_delay: Duration) -> Self {
        self.zdo = self.zdo.with_timeout(timeout);
        self.zcl = self.zcl.with_timeout(timeout);
        self.retry_delay = retry_delay;
        self
    }

    /// Interviews a device that just joined and configures it if a definition
    /// matches. A configure failure is logged and leaves `meta.configured`
    /// unset; the record is still returned.
    pub async fn join(&self, nwk_addr: u16, ieee: Eui64) -> anyhow::Result<Device> {
        let mut device = self.interview(nwk_addr, ieee).await?;
        match crate::control::definition(&device) {
            Some(def) => {
                if let Err(err) = self.configure(&mut device, def).await {
                    tracing::warn!(%ieee, model = def.model, "configure failed: {err:#}");
                }
            }
            None => tracing::warn!(
                %ieee,
                model = ?device.model_id,
                manufacturer = ?device.manuf_name,
                "no definition for this device; it is stored but not supported"
            ),
        }
        Ok(device)
    }

    /// Asks the device what it is. Each ZDO step is tried a few times: devices
    /// that just joined are often busy with their own startup.
    pub async fn interview(&self, nwk_addr: u16, ieee: Eui64) -> anyhow::Result<Device> {
        let node = self
            .retry("node descriptor", || self.zdo.node_descriptor(nwk_addr))
            .await?;
        let mut ep_list = self
            .retry("active endpoints", || self.zdo.active_endpoints(nwk_addr))
            .await?;
        // Endpoint 0 is the ZDO itself; some devices list it anyway.
        ep_list.retain(|ep| *ep != 0);
        ep_list.sort_unstable();
        let mut endpoints = BTreeMap::new();
        for &ep in &ep_list {
            let desc = self
                .retry("simple descriptor", || {
                    self.zdo.simple_descriptor(nwk_addr, ep)
                })
                .await?;
            endpoints.insert(
                ep,
                Endpoint {
                    prof_id: Some(desc.profile),
                    ep_id: ep,
                    dev_id: Some(desc.device_id),
                    in_cluster_list: desc.input_clusters,
                    out_cluster_list: desc.output_clusters,
                    clusters: Map::new(),
                    binds: vec![],
                    configured_reportings: vec![],
                    meta: Map::new(),
                    extra: Map::new(),
                },
            );
        }

        let mut basic = Map::new();
        let basic_ep = endpoints
            .values()
            .find(|e| e.in_cluster_list.contains(&BASIC))
            .map(|e| e.ep_id);
        if let Some(ep) = basic_ep {
            let read = |attributes: &[u16]| {
                let request = Request::Read {
                    cluster: BASIC,
                    attributes: attributes.to_vec(),
                };
                async move { self.zcl.execute(nwk_addr, ep, &request).await }
            };
            let identity = self
                .retry("model and manufacturer", || read(&IDENTITY))
                .await?;
            // Details are optional: a device that refuses them is still usable.
            let details = read(&DETAILS).await.unwrap_or_else(|err| {
                tracing::debug!(%ieee, "Basic details not read: {err:#}");
                vec![]
            });
            for (attribute, value) in identity.iter().chain(&details) {
                if let (Some(name), Some(value)) = (basic_name(*attribute), to_json(value)) {
                    basic.insert(name.into(), value);
                }
            }
            if let Some(e) = endpoints.get_mut(&ep) {
                e.clusters
                    .insert("genBasic".into(), json!({ "attributes": basic.clone() }));
            }
        }

        let text = |name: &str| basic.get(name).and_then(Json::as_str).map(str::to_string);
        let number = |name: &str| {
            basic
                .get(name)
                .and_then(Json::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        };
        let device_type = match node.logical_type {
            LogicalType::Coordinator => DeviceType::Coordinator,
            LogicalType::Router => DeviceType::Router,
            LogicalType::EndDevice => DeviceType::EndDevice,
            LogicalType::Unknown(_) => DeviceType::Unknown,
        };
        let device = Device {
            id: 0,
            device_type,
            ieee_addr: ieee,
            nwk_addr,
            manuf_id: Some(node.manufacturer_code),
            manuf_name: text("manufacturerName"),
            power_source: basic
                .get("powerSource")
                .and_then(Json::as_i64)
                .and_then(power_source)
                .map(str::to_string),
            model_id: text("modelId"),
            ep_list,
            endpoints,
            app_version: number("appVersion"),
            stack_version: number("stackVersion"),
            hw_version: number("hwVersion"),
            date_code: text("dateCode"),
            sw_build_id: text("swBuildId"),
            zcl_version: number("zclVersion"),
            interview_completed: true,
            interview_state: Some("SUCCESSFUL".into()),
            meta: Map::new(),
            last_seen: Some(now_ms()),
            extra: Map::new(),
        };
        tracing::info!(
            %ieee,
            nwk_addr = format!("0x{nwk_addr:04x}"),
            kind = ?device.device_type,
            model = ?device.model_id,
            manufacturer = ?device.manuf_name,
            endpoints = ?device.ep_list,
            "interview done"
        );
        Ok(device)
    }

    /// Runs the definition's configure steps and records binds and reporting
    /// in the device record; `meta.configured` is set once all succeeded.
    pub async fn configure(&self, device: &mut Device, def: &Definition) -> anyhow::Result<()> {
        let addr = device.nwk_addr;
        let first = device.ep_list.first().copied().unwrap_or(1);
        for step in def.configure {
            match *step {
                Configure::TuyaMagicPacket => {
                    let request = Request::Read {
                        cluster: BASIC,
                        attributes: devices::TUYA_MAGIC_PACKET.to_vec(),
                    };
                    self.zcl
                        .execute(addr, first, &request)
                        .await
                        .context("Tuya magic packet")?;
                }
                Configure::Bind { endpoint, clusters } => {
                    for &cluster in clusters {
                        let binding = Binding {
                            src_ieee: device.ieee_addr,
                            src_endpoint: endpoint,
                            cluster,
                            target: BindTarget::Endpoint {
                                ieee: self.coordinator,
                                endpoint: COORDINATOR_ENDPOINT,
                            },
                        };
                        self.zdo
                            .bind(addr, &binding)
                            .await
                            .with_context(|| format!("bind cluster 0x{cluster:04x}"))?;
                        let record = json!({
                            "cluster": cluster,
                            "type": "endpoint",
                            "deviceIeeeAddress": self.coordinator.to_string(),
                            "endpointID": COORDINATOR_ENDPOINT,
                        });
                        let binds = &mut endpoint_record(device, endpoint)?.binds;
                        if !binds.contains(&record) {
                            binds.push(record);
                        }
                    }
                }
                Configure::ReportOnOff { endpoint } => {
                    let config = ReportingConfig {
                        attribute: 0x0000,
                        data_type: DataType::Bool,
                        min_interval: 0,
                        max_interval: 3600,
                        reportable_change: None,
                    };
                    let request = Request::ConfigureReporting {
                        cluster: ON_OFF,
                        configs: vec![config],
                    };
                    self.zcl
                        .execute(addr, endpoint, &request)
                        .await
                        .context("On/Off reporting")?;
                    let reportings = &mut endpoint_record(device, endpoint)?.configured_reportings;
                    reportings.retain(|r| !(r["cluster"] == ON_OFF && r["attrId"] == 0));
                    reportings.push(json!({
                        "cluster": ON_OFF,
                        "attrId": 0,
                        "minRepIntval": 0,
                        "maxRepIntval": 3600,
                        "repChange": 0,
                    }));
                }
            }
        }
        device
            .meta
            .insert("configured".into(), json!(def.configure_key));
        tracing::info!(ieee = %device.ieee_addr, model = def.model, "configured");
        Ok(())
    }

    async fn retry<T, F, Fut, E>(&self, what: &str, mut f: F) -> anyhow::Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: Into<anyhow::Error>,
    {
        let mut attempt = 1;
        loop {
            match f().await {
                Ok(value) => return Ok(value),
                Err(err) if attempt < self.attempts => {
                    let err = err.into();
                    tracing::debug!(what, attempt, "failed, retrying: {err:#}");
                    tokio::time::sleep(self.retry_delay).await;
                    attempt += 1;
                }
                Err(err) => {
                    return Err(err.into()).with_context(|| format!("{what} ({attempt} attempts)"))
                }
            }
        }
    }
}

/// `--interview <addr>`: interviews a device from the database again, without
/// configuring it or saving anything, and logs what differs from its record.
pub async fn compare(
    client: &Client,
    db: &crate::database::Database,
    coordinator: Eui64,
    text: &str,
) -> anyhow::Result<()> {
    let stored = crate::control::resolve(db, text)?;
    let fresh = Interviewer::new(client, coordinator)
        .interview(stored.nwk_addr, stored.ieee_addr)
        .await?;
    let differences = differences(stored, &fresh)?;
    if differences.is_empty() {
        tracing::info!(ieee = %stored.ieee_addr, "interview matches the database");
    }
    for (field, stored, fresh) in differences {
        tracing::info!(field, %stored, %fresh, "differs from the database");
    }
    Ok(())
}

/// Fields the interview sets that differ between two records. Ids, timestamps,
/// configure results and the attribute cache are not compared.
fn differences(stored: &Device, fresh: &Device) -> anyhow::Result<Vec<(String, Json, Json)>> {
    const SKIP: [&str; 6] = [
        "id",
        "lastSeen",
        "meta",
        "clusters",
        "binds",
        "configuredReportings",
    ];
    fn walk(path: &str, a: &Json, b: &Json, out: &mut Vec<(String, Json, Json)>) {
        match (a, b) {
            (Json::Object(a), Json::Object(b)) => {
                let keys = a.keys().chain(b.keys().filter(|k| !a.contains_key(*k)));
                for key in keys.filter(|k| !SKIP.contains(&k.as_str())) {
                    let path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    let (x, y) = (
                        a.get(key).unwrap_or(&Json::Null),
                        b.get(key).unwrap_or(&Json::Null),
                    );
                    walk(&path, x, y, out);
                }
            }
            _ if a != b => out.push((path.to_string(), a.clone(), b.clone())),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(
        "",
        &serde_json::to_value(stored)?,
        &serde_json::to_value(fresh)?,
        &mut out,
    );
    Ok(out)
}

fn endpoint_record(device: &mut Device, endpoint: u8) -> anyhow::Result<&mut Endpoint> {
    device
        .endpoints
        .get_mut(&endpoint)
        .with_context(|| format!("device has no endpoint {endpoint}"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
