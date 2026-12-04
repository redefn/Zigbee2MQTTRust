//! Forming a new Zigbee network on a Z-Stack 3.x.0 coordinator.
//!
//! Follows zigbee-herdsman's `beginCommissioning` in `adapter/zstack/adapter/manager.ts`:
//! wipe the adapter, write the commissioning NV items, let BDB form the
//! network, wait for the NIB to settle, check the PAN ID and mark the adapter
//! as configured. Everything the adapter knew about the previous network,
//! including its devices, is lost.

use std::time::Duration;

use crate::backup::{Nib, PRODUCT_ZSTACK_3X0};
use crate::mt::{self, Eui64};
use crate::nv::{self, item};
use crate::{client, Client, Error, Subsystem};

pub mod cmd {
    /// APP_CNF.
    pub const BDB_START_COMMISSIONING: u8 = 0x05;
    pub const BDB_SET_CHANNEL: u8 = 0x08;
}

/// `bdbStartCommissioning` mode: network formation.
const MODE_FORMATION: u8 = 0x04;
/// `STARTUP_OPTION` bits: clear the network state and configuration on the next reset.
const STARTUP_CLEAR: u8 = 0x03;
const LOGICAL_TYPE_COORDINATOR: u8 = 0x00;

/// Parameters of the network to form.
#[derive(Clone, PartialEq, Eq)]
pub struct NetworkOptions {
    pub pan_id: u16,
    pub extended_pan_id: Eui64,
    /// Channels 11 to 26 the coordinator may pick from.
    pub channels: Vec<u8>,
    pub network_key: [u8; 16],
    /// Send the network key to joining devices in the clear (insecure, off in Zigbee2MQTT).
    pub network_key_distribute: bool,
}

impl std::fmt::Debug for NetworkOptions {
    /// Leaves the network key out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkOptions")
            .field("pan_id", &format_args!("0x{:04x}", self.pan_id))
            .field("extended_pan_id", &self.extended_pan_id)
            .field("channels", &self.channels)
            .field("network_key_distribute", &self.network_key_distribute)
            .finish_non_exhaustive()
    }
}

impl NetworkOptions {
    pub fn validate(&self) -> Result<(), Error> {
        if self.pan_id == 0 || self.pan_id == 0xFFFF {
            return Err(Error::Invalid("PAN ID must be between 0x0001 and 0xfffe"));
        }
        if self.extended_pan_id.0 == [0; 8] || self.extended_pan_id.0 == [0xFF; 8] {
            return Err(Error::Invalid(
                "extended PAN ID must not be all zeros or all ones",
            ));
        }
        if self.channels.is_empty() || self.channels.iter().any(|c| !(11..=26).contains(c)) {
            return Err(Error::Invalid("channels must be between 11 and 26"));
        }
        Ok(())
    }
}

/// How long each step may take. The defaults are zigbee-herdsman's.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub reset: Duration,
    pub formation: Duration,
    /// Starting a restored network (`ZDO_STARTUP_FROM_APP`).
    pub startup: Duration,
    /// Pause between NIB reads while the adapter writes it.
    pub nib_poll: Duration,
    pub nib_reads: u32,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            reset: nv::RESET_TIMEOUT,
            formation: Duration::from_secs(100),
            startup: Duration::from_secs(60),
            nib_poll: Duration::from_secs(3),
            nib_reads: 10,
        }
    }
}

/// Channel list as the bitmask Z-Stack stores: bit `n` for channel `n`.
pub fn channel_mask(channels: &[u8]) -> u32 {
    channels
        .iter()
        .filter(|c| **c < 32)
        .fold(0, |mask, c| mask | 1 << c)
}

/// Erases the adapter's network and forms a new one. Returns the running network.
pub async fn form(
    client: &Client,
    options: &NetworkOptions,
    timing: Timing,
) -> Result<mt::NetworkInfo, Error> {
    options.validate()?;
    require_zstack_3x0(client, "network formation").await?;
    let info = commission(client, options, timing).await?;
    if info.pan_id != options.pan_id {
        return Err(Error::Unsupported(format!(
            "PAN ID collision: asked for 0x{:04x}, the adapter took 0x{:04x}",
            options.pan_id, info.pan_id
        )));
    }
    write_configured_flag(client).await?;
    Ok(info)
}

pub(crate) async fn require_zstack_3x0(client: &Client, what: &str) -> Result<(), Error> {
    let version = mt::version(client).await?;
    if version.product != PRODUCT_ZSTACK_3X0 {
        return Err(Error::Unsupported(format!(
            "{what} supports Z-Stack 3.x.0 adapters only, this one reports product {}",
            version.product
        )));
    }
    Ok(())
}

/// Marks the adapter as configured, which Zigbee2MQTT and z2m-rs check at startup.
pub(crate) async fn write_configured_flag(client: &Client) -> Result<(), Error> {
    nv::write_item(
        client,
        item::HAS_CONFIGURED_ZSTACK3,
        &[mt::nv::CONFIGURED_MARKER],
    )
    .await
}

/// Clears the adapter and lets BDB form a network from `options`, without
/// checking the PAN ID it took or marking the adapter as configured.
pub(crate) async fn commission(
    client: &Client,
    options: &NetworkOptions,
    timing: Timing,
) -> Result<mt::NetworkInfo, Error> {
    tracing::info!("clearing the adapter");
    nv::delete_item(client, item::NIB).await?;
    nv::write_item(client, item::STARTUP_OPTION, &[STARTUP_CLEAR]).await?;
    nv::reset(client, timing.reset).await?;
    nv::write_item(client, item::STARTUP_OPTION, &[0]).await?;

    write_commissioning_items(client, options).await?;

    tracing::info!(channels = ?options.channels, "forming the network");
    let mask = channel_mask(&options.channels);
    set_channel(client, true, mask).await?;
    set_channel(client, false, 0).await?;
    let mut events = client.subscribe();
    app_cnf(client, cmd::BDB_START_COMMISSIONING, vec![MODE_FORMATION]).await?;
    client::wait_for_areq(
        &mut events,
        timing.formation,
        Subsystem::Zdo,
        mt::zdo::STATE_CHANGE_IND,
        |d| d.first() == Some(&mt::DEV_ZB_COORD),
    )
    .await
    .map_err(|err| match err {
        Error::Timeout { .. } => Error::Unsupported(
            "network formation timed out; a network with the same PAN ID or extended PAN ID \
             may already exist nearby"
                .into(),
        ),
        other => other,
    })?;

    wait_for_nib(client, timing).await?;
    mt::network_info(client).await
}

/// The NV items Z-Stack reads when it commissions or starts a network.
pub(crate) async fn write_commissioning_items(
    client: &Client,
    options: &NetworkOptions,
) -> Result<(), Error> {
    let ext_pan_id = options.extended_pan_id.0;
    nv::update_item(client, item::STARTUP_OPTION, &[0]).await?;
    nv::update_item(client, item::LOGICAL_TYPE, &[LOGICAL_TYPE_COORDINATOR]).await?;
    nv::update_item(client, item::ZDO_DIRECT_CB, &[1]).await?;
    nv::update_item(
        client,
        item::CHANLIST,
        &channel_mask(&options.channels).to_le_bytes(),
    )
    .await?;
    nv::update_item(client, item::PANID, &options.pan_id.to_le_bytes()).await?;
    nv::update_item(client, item::EXTENDED_PAN_ID, &ext_pan_id).await?;
    nv::update_item(client, item::APS_USE_EXT_PANID, &ext_pan_id).await?;
    nv::update_item(
        client,
        item::PRECFGKEYS_ENABLE,
        &[u8::from(options.network_key_distribute)],
    )
    .await?;
    nv::update_item(client, item::PRECFGKEY, &options.network_key).await?;
    Ok(())
}

async fn set_channel(client: &Client, primary: bool, mask: u32) -> Result<(), Error> {
    let mut data = vec![u8::from(primary)];
    data.extend_from_slice(&mask.to_le_bytes());
    app_cnf(client, cmd::BDB_SET_CHANNEL, data).await
}

async fn app_cnf(client: &Client, command: u8, data: Vec<u8>) -> Result<(), Error> {
    let reply = client.request(Subsystem::AppCnf, command, data).await?;
    match reply.data.first() {
        Some(0) => Ok(()),
        Some(&status) => Err(Error::Status {
            subsystem: Subsystem::AppCnf,
            command,
            status,
        }),
        None => Err(Error::Malformed {
            what: "APP_CNF status",
            len: 0,
        }),
    }
}

/// The adapter writes the new NIB a little after it reports the running state.
async fn wait_for_nib(client: &Client, timing: Timing) -> Result<(), Error> {
    for read in 0..timing.nib_reads {
        if read > 0 {
            tokio::time::sleep(timing.nib_poll).await;
        }
        if let Some(raw) = nv::read_item(client, item::NIB).await? {
            let nib = Nib::parse(&raw)?;
            if nib.pan_id != 0xFFFF && nib.logical_channel != 0 {
                return Ok(());
            }
        }
    }
    Err(Error::Unsupported(
        "network formation failed: the adapter did not write its network information".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> NetworkOptions {
        NetworkOptions {
            pan_id: 0x1a62,
            extended_pan_id: Eui64([1, 2, 3, 4, 5, 6, 7, 8]),
            channels: vec![11],
            network_key: [0; 16],
            network_key_distribute: false,
        }
    }

    #[test]
    fn packs_channels_like_zigbee_herdsman() {
        assert_eq!(channel_mask(&[11]), 0x0000_0800);
        assert_eq!(channel_mask(&[11, 15, 20, 25]), 0x0210_8800);
    }

    #[test]
    fn rejects_unusable_options() {
        assert!(options().validate().is_ok());
        for bad in [
            NetworkOptions {
                pan_id: 0xFFFF,
                ..options()
            },
            NetworkOptions {
                pan_id: 0,
                ..options()
            },
            NetworkOptions {
                channels: vec![],
                ..options()
            },
            NetworkOptions {
                channels: vec![27],
                ..options()
            },
            NetworkOptions {
                extended_pan_id: Eui64([0xFF; 8]),
                ..options()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn debug_output_hides_the_key() {
        let text = format!(
            "{:?}",
            NetworkOptions {
                network_key: [0xAB; 16],
                ..options()
            }
        );
        assert!(!text.to_lowercase().contains("ab, "), "{text}");
        assert!(!text.contains("171"), "{text}");
    }
}
