//! `--device <addr> --set <json>` and `--get <json>`: the CLI form of
//! Zigbee2MQTT's `<device>/set` and `<device>/get` topics.

use anyhow::{bail, Context};
use devices::{Definition, Request, State, Step};
use serde_json::Value as Json;
use znp::mt::Eui64;

use crate::database::{Database, Device};
use crate::zcl_request::ZclClient;

/// A device from the database, by IEEE address (`0x` and 16 hex digits) or
/// network address.
pub fn resolve<'a>(db: &'a Database, text: &str) -> anyhow::Result<&'a Device> {
    let device = match text.parse::<Eui64>() {
        Ok(ieee) => db.device(ieee),
        Err(_) => {
            let addr = crate::describe::parse_addr(text).map_err(anyhow::Error::msg)?;
            db.device_by_nwk(addr)
        }
    };
    device.with_context(|| format!("device {text} is not in the database"))
}

/// The definition for a device in the database, from its interview data.
pub fn definition(device: &Device) -> Option<&'static Definition> {
    devices::find(device.model_id.as_deref()?, device.manuf_name.as_deref()?)
}

/// Endpoint used for keys without an endpoint name: the device's first one.
pub fn default_endpoint(device: &Device) -> u8 {
    device.ep_list.first().copied().unwrap_or(1)
}

fn parse_message(text: &str) -> anyhow::Result<State> {
    match serde_json::from_str(text).context("message must be JSON")? {
        Json::Object(map) => Ok(map),
        other => bail!("message must be a JSON object, got {other}"),
    }
}

/// Sends the requests of each step. A failed step is logged and skipped, as
/// Zigbee2MQTT does; the state of successful steps is applied optimistically
/// and attributes that were read go through `from_zigbee`.
pub async fn run_steps(
    zcl: &ZclClient,
    addr: u16,
    def: &Definition,
    steps: Vec<Step>,
    state: &mut State,
) {
    for step in steps {
        let plan = match step.result {
            Ok(plan) => plan,
            Err(err) => {
                tracing::error!(key = step.key, %err, "not sent");
                continue;
            }
        };
        let mut read = State::new();
        let mut failed = false;
        for request in &plan.requests {
            match zcl.execute(addr, step.endpoint, request).await {
                Ok(attributes) => {
                    if let Request::Read { cluster, .. } = request {
                        read.extend(def.from_zigbee(step.endpoint, *cluster, &attributes));
                    }
                }
                Err(err) => {
                    tracing::error!(key = step.key, "{err:#}");
                    failed = true;
                    break;
                }
            }
        }
        if !failed {
            state.extend(read);
            state.extend(plan.state);
        }
    }
}

pub async fn set(
    zcl: &ZclClient,
    db: &Database,
    device: &str,
    message: &str,
) -> anyhow::Result<()> {
    let (device, def) = supported(db, device)?;
    let message = parse_message(message)?;
    let addr = device.nwk_addr;
    let endpoint = default_endpoint(device);

    // Zigbee2MQTT converts against the device's current state, which it keeps
    // from reports. This process has none yet, so it reads the attributes behind
    // the keys being set, and each channel's on/off state, first.
    let mut refresh = message.clone();
    for key in message.keys() {
        if let Some((_, name)) = key
            .rsplit_once('_')
            .filter(|(_, n)| def.endpoint_id(n).is_some())
        {
            refresh.insert(format!("state_{name}"), Json::Null);
        }
    }
    let mut state = State::new();
    run_steps(
        zcl,
        addr,
        def,
        def.plan_get(&refresh, &state, endpoint),
        &mut state,
    )
    .await;
    tracing::info!(state = %Json::Object(state.clone()), "current state");

    run_steps(
        zcl,
        addr,
        def,
        def.plan_set(&message, &state, endpoint),
        &mut state,
    )
    .await;
    tracing::info!(ieee = %device.ieee_addr, model = def.model, state = %Json::Object(state), "state after set");
    Ok(())
}

pub async fn get(
    zcl: &ZclClient,
    db: &Database,
    device: &str,
    message: &str,
) -> anyhow::Result<()> {
    let (device, def) = supported(db, device)?;
    let message = parse_message(message)?;
    let mut state = State::new();
    let steps = def.plan_get(&message, &state, default_endpoint(device));
    run_steps(zcl, device.nwk_addr, def, steps, &mut state).await;
    tracing::info!(ieee = %device.ieee_addr, model = def.model, state = %Json::Object(state), "state");
    Ok(())
}

fn supported<'a>(
    db: &'a Database,
    text: &str,
) -> anyhow::Result<(&'a Device, &'static Definition)> {
    let device = resolve(db, text)?;
    let def = definition(device).with_context(|| {
        format!(
            "no definition for {} (model {:?}, manufacturer {:?})",
            device.ieee_addr, device.model_id, device.manuf_name
        )
    })?;
    Ok((device, def))
}
