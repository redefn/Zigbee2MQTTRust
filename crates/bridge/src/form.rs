//! `--form-network`: erase the adapter and form a new network with
//! Zigbee2MQTT's defaults (channel 11, extended PAN ID = coordinator IEEE
//! address, random PAN ID and network key). `--restore`: erase the adapter
//! and put a backed-up network on it.

use anyhow::Context;
use znp::backup::Backup;
use znp::commission::{self, NetworkOptions, Timing};
use znp::Client;

/// Zigbee2MQTT's default channel.
pub const DEFAULT_CHANNEL: u8 = 11;

/// `0x1a62` or `1a62`.
pub fn parse_pan_id(text: &str) -> Result<u16, String> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    match u16::from_str_radix(digits, 16) {
        Ok(id) if (1..0xFFFF).contains(&id) => Ok(id),
        _ => Err("expected a PAN ID from 0x0001 to 0xfffe".into()),
    }
}

pub fn options(
    coordinator_ieee: znp::mt::Eui64,
    channel: Option<u8>,
    pan_id: Option<u16>,
) -> anyhow::Result<NetworkOptions> {
    let mut random = [0u8; 18];
    getrandom::fill(&mut random).map_err(|err| anyhow::anyhow!("no randomness: {err}"))?;
    let network_key: [u8; 16] = random[..16].try_into().expect("16 bytes");
    let pan_id = pan_id.unwrap_or_else(|| random_pan_id([random[16], random[17]]));
    Ok(NetworkOptions {
        pan_id,
        extended_pan_id: coordinator_ieee,
        channels: vec![channel.unwrap_or(DEFAULT_CHANNEL)],
        network_key,
        network_key_distribute: false,
    })
}

/// A PAN ID from 0x0001 to 0xfffe.
fn random_pan_id(bytes: [u8; 2]) -> u16 {
    u16::from_le_bytes(bytes) % 0xFFFE + 1
}

pub async fn run(client: &Client, options: &NetworkOptions) -> anyhow::Result<()> {
    tracing::warn!(
        pan_id = format!("0x{:04x}", options.pan_id),
        ext_pan_id = %options.extended_pan_id,
        channels = ?options.channels,
        "erasing the adapter and forming a new network"
    );
    let info = commission::form(client, options, Timing::default())
        .await
        .context("forming the network")?;
    tracing::info!(
        pan_id = format!("0x{:04x}", info.pan_id),
        ext_pan_id = %info.ext_pan_id,
        channel = info.channel,
        "new network formed; devices of the old network must be paired again. \
         Run with --backup to save the new network key"
    );
    Ok(())
}

pub async fn restore(client: &Client, backup: &Backup) -> anyhow::Result<()> {
    tracing::warn!(
        pan_id = format!("0x{:04x}", backup.pan_id),
        channel = backup.channel,
        devices = backup.devices.len(),
        "erasing the adapter and restoring the backup"
    );
    // A throwaway network that makes Z-Stack allocate its tables; random so
    // it cannot clash with the network being restored.
    let mut provisional = options(znp::mt::Eui64([0; 8]), None, None)?;
    let mut random = [0u8; 9];
    getrandom::fill(&mut random).map_err(|err| anyhow::anyhow!("no randomness: {err}"))?;
    provisional.extended_pan_id = znp::mt::Eui64(random[..8].try_into().expect("8 bytes"));
    // Never all ones nor all zeros.
    provisional.extended_pan_id.0[7] &= 0x7F;
    provisional.extended_pan_id.0[0] |= 0x01;
    provisional.channels = vec![11 + random[8] % 16];
    let info = znp::restore::restore(client, backup, &provisional, Timing::default())
        .await
        .context("restoring the backup")?;
    tracing::info!(
        pan_id = format!("0x{:04x}", info.pan_id),
        ext_pan_id = %info.ext_pan_id,
        channel = info.channel,
        "backup restored and network started"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pan_ids() {
        assert_eq!(parse_pan_id("0x1a62"), Ok(0x1a62));
        assert_eq!(parse_pan_id("71C0"), Ok(0x71c0));
        assert!(parse_pan_id("0xffff").is_err());
        assert!(parse_pan_id("0").is_err());
        assert!(parse_pan_id("0x10000").is_err());
    }

    #[test]
    fn random_pan_ids_stay_in_range() {
        assert_eq!(random_pan_id([0, 0]), 1);
        assert_eq!(random_pan_id([0xFF, 0xFF]), 2);
        assert_eq!(random_pan_id([0xFD, 0xFF]), 0xFFFE);
    }

    #[test]
    fn defaults_follow_zigbee2mqtt() {
        let ieee = znp::mt::Eui64([1, 2, 3, 4, 5, 6, 7, 8]);
        let a = options(ieee, None, None).unwrap();
        let b = options(ieee, Some(25), Some(0x1a62)).unwrap();
        assert_eq!(a.channels, vec![11]);
        assert_eq!(a.extended_pan_id, ieee);
        assert!(a.validate().is_ok());
        assert_eq!((b.channels[0], b.pan_id), (25, 0x1a62));
        assert_ne!(a.network_key, b.network_key);
    }
}
