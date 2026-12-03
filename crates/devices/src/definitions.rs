//! Definitions. Fingerprints and configure steps follow
//! zigbee-herdsman-converters `src/devices/*.ts`.

use crate::{Configure, Definition, Feature, Fingerprint, ALL_ENDPOINTS};

pub(crate) static ALL: &[&Definition] = &[&TS110E_2GANG_2];

/// Tuya two-channel dimmer, `TS110E_2gang_2` upstream: on/off on the standard
/// On/Off cluster, brightness through Tuya's Level Control extensions.
pub(crate) static TS110E_2GANG_2: Definition = Definition {
    model: "TS110E_2gang_2",
    vendor: "Tuya",
    description: "2 channel dimmer",
    fingerprints: &[Fingerprint {
        model_id: "TS110E",
        manufacturers: &[
            "_TZ3210_pagajpog",
            "_TZ3210_4ubylghk",
            "_TZ3210_vfwhhldz",
            "_TZ3210_3mpwqzuu",
            "_TZ3210_mt5xjoy6",
        ],
    }],
    endpoints: &[("l1", 1), ("l2", 2)],
    // Checked on a `_TZ3210_pagajpog`: power-on behaviour exists on endpoint 1
    // only and applies to the whole device; the switch type attribute 0xFC02
    // upstream lists is not supported on either endpoint.
    features: &[
        (Feature::TuyaDimmer, ALL_ENDPOINTS),
        (Feature::TuyaBrightnessLimits, ALL_ENDPOINTS),
        (Feature::TuyaPowerOnBehavior, &[1]),
    ],
    configure: &[
        Configure::TuyaMagicPacket,
        Configure::Bind {
            endpoint: 1,
            clusters: &[0x0006, 0x0008],
        },
        Configure::ReportOnOff { endpoint: 1 },
    ],
    configure_key: 1,
};
