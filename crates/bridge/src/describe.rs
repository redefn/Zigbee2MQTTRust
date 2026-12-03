//! `--describe <addr>`: asks a device for its node descriptor, active
//! endpoints and each endpoint's simple descriptor, the ZDO part of an interview.

use anyhow::Context;
use znp::zdo::Zdo;
use znp::Client;

pub async fn describe(client: &Client, addr: u16) -> anyhow::Result<()> {
    let zdo = Zdo::new(client.clone());
    let addr_hex = format!("0x{addr:04x}");
    let node = zdo
        .node_descriptor(addr)
        .await
        .with_context(|| format!("node descriptor of {addr_hex}"))?;
    tracing::info!(
        addr = addr_hex,
        logical_type = ?node.logical_type,
        manufacturer_code = format!("0x{:04x}", node.manufacturer_code),
        mains_powered = node.mac_capabilities.mains_powered(),
        rx_on_when_idle = node.mac_capabilities.rx_on_when_idle(),
        "node descriptor"
    );
    let endpoints = zdo
        .active_endpoints(addr)
        .await
        .with_context(|| format!("active endpoints of {addr_hex}"))?;
    tracing::info!(addr = addr_hex, ?endpoints, "active endpoints");
    for endpoint in endpoints {
        let desc = zdo
            .simple_descriptor(addr, endpoint)
            .await
            .with_context(|| format!("simple descriptor of {addr_hex} endpoint {endpoint}"))?;
        tracing::info!(
            addr = addr_hex,
            endpoint,
            profile = format!("0x{:04x}", desc.profile),
            device_id = format!("0x{:04x}", desc.device_id),
            input_clusters = clusters(&desc.input_clusters),
            output_clusters = clusters(&desc.output_clusters),
            "simple descriptor"
        );
    }
    Ok(())
}

fn clusters(ids: &[u16]) -> String {
    let ids: Vec<_> = ids.iter().map(|id| format!("0x{id:04x}")).collect();
    ids.join(",")
}

/// Parses a network address written as `0x1a2b`, `1a2b` or decimal `6699`.
pub fn parse_addr(text: &str) -> Result<u16, String> {
    let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u16::from_str_radix(hex, 16),
        None if text.chars().any(|c| c.is_ascii_alphabetic()) => u16::from_str_radix(text, 16),
        None => text.parse(),
    };
    parsed.map_err(|err| format!("{text:?} is not a 16-bit network address: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_network_addresses() {
        assert_eq!(parse_addr("0x1a2b"), Ok(0x1a2b));
        assert_eq!(parse_addr("1a2b"), Ok(0x1a2b));
        assert_eq!(parse_addr("6699"), Ok(0x1a2b));
        assert!(parse_addr("0x11a2b").is_err());
        assert!(parse_addr("xyz").is_err());
    }
}
