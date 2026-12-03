//! `--device <addr> --set <json>` and `--get <json>`: change or read device
//! state fields, e.g. `{"state_l1":"ON","brightness_l1":128}`.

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

pub fn parse_message(text: &str) -> anyhow::Result<State> {
    match serde_json::from_str(text).context("message must be JSON")? {
        Json::Object(map) => Ok(map),
        other => bail!("message must be a JSON object, got {other}"),
    }
}

/// Sends the requests of each step. A failed step is skipped; the state of
/// successful steps is applied (the device sends no report after a command)
/// and attributes that were read go through `from_zigbee`. Returns the
/// changed fields and one message per failed step.
pub async fn run_steps(
    zcl: &ZclClient,
    addr: u16,
    def: &Definition,
    steps: Vec<Step>,
) -> (State, Vec<String>) {
    let mut state = State::new();
    let mut errors = Vec::new();
    for step in steps {
        let keys = step.keys.join(", ");
        let plan = match step.result {
            Ok(plan) => plan,
            Err(err) => {
                tracing::warn!(keys, %err, "not sent");
                errors.push(err);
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
                    tracing::warn!(keys, "{err:#}");
                    errors.push(format!("{keys}: {err:#}"));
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
    (state, errors)
}

/// Sets fields of a device whose current state is `current`.
pub async fn apply_set(
    zcl: &ZclClient,
    device: &Device,
    def: &Definition,
    message: &State,
    current: &State,
) -> (State, Vec<String>) {
    let steps = def.plan_set(message, current, default_endpoint(device));
    run_steps(zcl, device.nwk_addr, def, steps).await
}

/// Reads the fields named in `message` (values are ignored).
pub async fn apply_get(
    zcl: &ZclClient,
    device: &Device,
    def: &Definition,
    message: &State,
) -> (State, Vec<String>) {
    let steps = def.plan_get(message, default_endpoint(device));
    run_steps(zcl, device.nwk_addr, def, steps).await
}

/// Reads every field of every channel of a device. Fields the device does
/// not answer are left out.
pub async fn read_all(zcl: &ZclClient, device: &Device, def: &Definition) -> State {
    let message: State = def
        .fields()
        .into_iter()
        .map(|(field, _)| (field, Json::Null))
        .collect();
    apply_get(zcl, device, def, &message).await.0
}

/// `--set`: the CLI keeps no state between runs, so the on/off state of every
/// channel the message touches is read first (a brightness on a channel that
/// is off needs On first).
pub async fn set(
    zcl: &ZclClient,
    db: &Database,
    device: &str,
    message: &str,
) -> anyhow::Result<()> {
    let (device, def) = supported(db, device)?;
    let message = parse_message(message)?;
    let endpoint = default_endpoint(device);
    let mut refresh = State::new();
    for key in message.keys() {
        let channel = key
            .rsplit_once('_')
            .map(|(_, n)| n)
            .filter(|n| def.endpoint_id(n).is_some())
            .or_else(|| def.endpoint_name(endpoint));
        let field = channel.map_or("state".to_string(), |n| format!("state_{n}"));
        refresh.insert(field, Json::Null);
    }
    let (current, _) = apply_get(zcl, device, def, &refresh).await;
    tracing::info!(state = %Json::Object(current.clone()), "current state");
    let (changed, errors) = apply_set(zcl, device, def, &message, &current).await;
    tracing::info!(ieee = %device.ieee_addr, model = def.model, changed = %Json::Object(changed), "set");
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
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
    let (state, errors) = apply_get(zcl, device, def, &message).await;
    tracing::info!(ieee = %device.ieee_addr, model = def.model, state = %Json::Object(state), "state");
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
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
