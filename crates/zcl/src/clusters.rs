//! Cluster IDs, attribute IDs and cluster-specific commands of the MVP
//! clusters. Tuya extensions follow zigbee-herdsman's `zcl/definition/cluster.ts`.

pub mod basic {
    pub const ID: u16 = 0x0000;

    pub mod attr {
        pub const ZCL_VERSION: u16 = 0x0000;
        pub const APP_VERSION: u16 = 0x0001;
        pub const STACK_VERSION: u16 = 0x0002;
        pub const HW_VERSION: u16 = 0x0003;
        pub const MANUFACTURER_NAME: u16 = 0x0004;
        pub const MODEL_ID: u16 = 0x0005;
        pub const DATE_CODE: u16 = 0x0006;
        pub const POWER_SOURCE: u16 = 0x0007;
    }

    /// The attributes Tuya devices must be asked for (the "magic packet")
    /// before they start reporting.
    pub const TUYA_MAGIC_READ: [u16; 6] = [
        attr::MANUFACTURER_NAME,
        attr::ZCL_VERSION,
        attr::APP_VERSION,
        attr::MODEL_ID,
        attr::POWER_SOURCE,
        0xFFFE,
    ];
}

pub mod on_off {
    pub const ID: u16 = 0x0006;

    pub mod attr {
        pub const ON_OFF: u16 = 0x0000;
        /// Tuya: power-on behaviour (enum8: off, on, previous).
        pub const TUYA_POWER_ON_STATE: u16 = 0x8002;
    }

    pub mod cmd {
        pub const OFF: u8 = 0x00;
        pub const ON: u8 = 0x01;
        pub const TOGGLE: u8 = 0x02;
    }
}

pub mod level_control {
    pub const ID: u16 = 0x0008;

    pub mod attr {
        pub const CURRENT_LEVEL: u16 = 0x0000;
        /// Tuya: brightness 0–1000 (uint16), reported by TS110E dimmers.
        pub const TUYA_LEVEL: u16 = 0xF000;
        /// Tuya: lowest and highest brightness the dimmer allows (uint16, 0–1000).
        pub const TUYA_MIN_LEVEL: u16 = 0xFC03;
        pub const TUYA_MAX_LEVEL: u16 = 0xFC04;
    }

    pub mod cmd {
        pub const MOVE_TO_LEVEL: u8 = 0x00;
        pub const MOVE_TO_LEVEL_WITH_ON_OFF: u8 = 0x04;
        /// Tuya: move to a 0–1000 level.
        pub const MOVE_TO_LEVEL_TUYA: u8 = 0xF0;
    }

    /// `level` 0–254, `transition` in tenths of a second.
    pub fn move_to_level(level: u8, transition: u16) -> Vec<u8> {
        let mut out = vec![level];
        out.extend_from_slice(&transition.to_le_bytes());
        out
    }

    /// Tuya's command 0xF0: `level` 0–1000, `transition` in tenths of a second.
    pub fn move_to_level_tuya(level: u16, transition: u16) -> Vec<u8> {
        let mut out = level.to_le_bytes().to_vec();
        out.extend_from_slice(&transition.to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_level_commands() {
        assert_eq!(level_control::move_to_level(254, 10), [0xFE, 0x0A, 0x00]);
        assert_eq!(
            level_control::move_to_level_tuya(996, 0),
            [0xE4, 0x03, 0x00, 0x00]
        );
    }
}
