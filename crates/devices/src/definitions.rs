//! Definitions, ported from zigbee-herdsman-converters `src/devices/*.ts`.

use crate::{Definition, Fingerprint, Fz, Tz};

pub(crate) static ALL: &[&Definition] = &[&TS110E_2GANG_2];

/// `TS110E_2gang_2` in `src/devices/tuya.ts`: on/off on the standard On/Off
/// cluster, brightness through Tuya's Level Control extensions.
///
/// Not ported: `tz.light_brightness_move` (`brightness_move`, not exposed by
/// the device) and the white label entry. `configure` (bind On/Off and Level
/// Control of endpoint 1 to the coordinator, report On/Off) comes with the
/// interview.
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
    multi_endpoint: true,
    from_zigbee: &[
        Fz::Ts110e,
        Fz::Ts110eSwitchType,
        Fz::PowerOnBehavior1,
        Fz::OnOff,
    ],
    to_zigbee: &[
        Tz::Ts110eOnOffBrightness,
        Tz::Ts110eOptions,
        Tz::PowerOnBehavior1,
    ],
};
