use serde_json::json;
use zcl::types::Value;

use super::*;

const ON_OFF: u16 = 0x0006;
const LEVEL: u16 = 0x0008;

fn ts110e() -> &'static Definition {
    find("TS110E", "_TZ3210_pagajpog").unwrap()
}

fn obj(value: Json) -> State {
    match value {
        Json::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn only_plan(steps: Vec<Step>) -> (u8, Plan) {
    assert_eq!(steps.len(), 1, "{steps:?}");
    let step = steps.into_iter().next().unwrap();
    (step.endpoint, step.result.unwrap())
}

fn on() -> Request {
    Request::Command {
        cluster: ON_OFF,
        command: 0x01,
        payload: vec![],
    }
}

fn off() -> Request {
    Request::Command {
        cluster: ON_OFF,
        command: 0x00,
        payload: vec![],
    }
}

/// Tuya move-to-level with the transition upstream sends (100).
fn level(level: u16) -> Request {
    let mut payload = level.to_le_bytes().to_vec();
    payload.extend_from_slice(&[100, 0]);
    Request::Command {
        cluster: LEVEL,
        command: 0xF0,
        payload,
    }
}

#[test]
fn finds_definition_by_fingerprint() {
    assert_eq!(ts110e().model, "TS110E_2gang_2");
    assert!(find("TS110E", "_TZ3210_other").is_none());
    assert!(find("TS0601", "_TZ3210_pagajpog").is_none());
}

#[test]
fn brightness_scale_round_trips() {
    for b in 0..=254u8 {
        assert_eq!(level_to_brightness(brightness_to_level(b)), b);
    }
    assert_eq!(brightness_to_level(254), 1000);
    assert_eq!(level_to_brightness(1000), 254);
    assert_eq!(level_to_brightness(500), 127);
    assert_eq!(level_to_brightness(5000), 254);
}

#[test]
fn reports_become_channel_fields() {
    let def = ts110e();
    assert_eq!(
        def.from_zigbee(1, LEVEL, &[(0xF000, Value::Uint16(504))]),
        obj(json!({"brightness_l1": 128}))
    );
    assert_eq!(
        def.from_zigbee(
            2,
            LEVEL,
            &[(0xFC03, Value::Uint16(350)), (0xFC04, Value::Uint16(1000))]
        ),
        obj(json!({"min_brightness_l2": 89, "max_brightness_l2": 254}))
    );
    assert_eq!(
        def.from_zigbee(
            1,
            ON_OFF,
            &[(0x0000, Value::Bool(true)), (0x8002, Value::Enum8(2))]
        ),
        obj(json!({"state_l1": "ON", "power_on_behavior_l1": "previous"}))
    );
    // Power-on behaviour exists on endpoint 1 only.
    assert!(def
        .from_zigbee(2, ON_OFF, &[(0x8002, Value::Enum8(2))])
        .is_empty());
    // Green Power endpoint 242 is not a channel.
    assert!(def
        .from_zigbee(242, ON_OFF, &[(0x0000, Value::Bool(true))])
        .is_empty());
    assert!(def
        .from_zigbee(1, 0x0300, &[(0x0000, Value::Uint8(1))])
        .is_empty());
}

#[test]
fn brightness_on_an_off_channel_turns_it_on_first() {
    let def = ts110e();
    let message = obj(json!({"state_l1": "ON", "brightness_l1": 128}));
    let off_state = obj(json!({"state_l1": "OFF", "brightness_l1": 50}));
    let (endpoint, plan) = only_plan(def.plan_set(&message, &off_state, 1));
    assert_eq!(endpoint, 1);
    assert_eq!(plan.requests, [on(), level(504)]);
    assert_eq!(
        plan.state,
        obj(json!({"state_l1": "ON", "brightness_l1": 128}))
    );

    // Unknown state counts as off: On is harmless on a channel that is on.
    let (_, plan) = only_plan(def.plan_set(&obj(json!({"brightness_l1": 128})), &State::new(), 1));
    assert_eq!(plan.requests, [on(), level(504)]);
}

#[test]
fn brightness_on_an_on_channel_sends_the_level_alone() {
    let def = ts110e();
    let state = obj(json!({"state_l2": "ON", "brightness_l2": 50}));
    let (endpoint, plan) = only_plan(def.plan_set(&obj(json!({"brightness_l2": 254})), &state, 1));
    assert_eq!(endpoint, 2);
    assert_eq!(plan.requests, [level(1000)]);
    assert_eq!(
        plan.state,
        obj(json!({"state_l2": "ON", "brightness_l2": 254}))
    );
}

#[test]
fn off_and_zero_brightness_turn_off() {
    let def = ts110e();
    for message in [
        json!({"state_l1": "OFF", "brightness_l1": 200}),
        json!({"brightness_l1": 0}),
        json!({"state_l1": "off"}),
    ] {
        let (_, plan) = only_plan(def.plan_set(&obj(message), &State::new(), 1));
        assert_eq!(plan.requests, [off()]);
        assert_eq!(plan.state, obj(json!({"state_l1": "OFF"})));
    }
}

#[test]
fn toggle_flips_known_state() {
    let def = ts110e();
    let state = obj(json!({"state_l1": "ON"}));
    let (_, plan) = only_plan(def.plan_set(&obj(json!({"state_l1": "toggle"})), &state, 1));
    assert_eq!(
        plan.requests,
        [Request::Command {
            cluster: ON_OFF,
            command: 0x02,
            payload: vec![],
        }]
    );
    assert_eq!(plan.state, obj(json!({"state_l1": "OFF"})));
    let (_, plan) = only_plan(def.plan_set(&obj(json!({"state_l1": "toggle"})), &State::new(), 1));
    assert!(plan.state.is_empty());
    let steps = def.plan_set(
        &obj(json!({"state_l1": "TOGGLE", "brightness_l1": 9})),
        &state,
        1,
    );
    assert!(steps[0].result.is_err());
}

#[test]
fn keys_without_channel_use_the_first_endpoint_and_get_its_suffix() {
    let def = ts110e();
    let (endpoint, plan) = only_plan(def.plan_set(&obj(json!({"state": "ON"})), &State::new(), 1));
    assert_eq!(endpoint, 1);
    assert_eq!(plan.requests, [on()]);
    assert_eq!(plan.state, obj(json!({"state_l1": "ON"})));
}

#[test]
fn channels_are_planned_separately_in_message_order() {
    let def = ts110e();
    let message = obj(json!({"state_l2": "OFF", "brightness_l1": 10, "state_l1": "ON"}));
    let state = obj(json!({"state_l1": "ON"}));
    let steps = def.plan_set(&message, &state, 1);
    assert_eq!(steps.len(), 2);
    assert_eq!(
        (steps[0].endpoint, steps[0].keys.clone()),
        (2, vec!["state_l2".to_string()])
    );
    assert_eq!(steps[0].result.as_ref().unwrap().requests, [off()]);
    assert_eq!(steps[1].endpoint, 1);
    assert_eq!(steps[1].keys, ["brightness_l1", "state_l1"]);
    assert_eq!(steps[1].result.as_ref().unwrap().requests, [level(39)]);
}

#[test]
fn invalid_values_are_refused() {
    let def = ts110e();
    for message in [
        json!({"state_l1": "maybe"}),
        json!({"state_l1": 1}),
        json!({"brightness_l1": 255}),
        json!({"brightness_l1": "128"}),
        json!({"brightness_l1": 12.5}),
        json!({"power_on_behavior_l1": true}),
    ] {
        let steps = def.plan_set(&obj(message.clone()), &State::new(), 1);
        assert!(steps[0].result.is_err(), "{message}");
    }
    let steps = def.plan_set(&obj(json!({"color_l1": "red"})), &State::new(), 1);
    assert_eq!(
        steps[0].result.as_ref().unwrap_err(),
        "TS110E_2gang_2 has no field 'color' on l1"
    );
}

#[test]
fn settings_write_tuya_attributes() {
    let def = ts110e();
    let (endpoint, plan) = only_plan(def.plan_set(
        &obj(json!({"min_brightness_l2": 80, "max_brightness_l2": 254})),
        &State::new(),
        1,
    ));
    assert_eq!(endpoint, 2);
    assert_eq!(
        plan.requests,
        [
            Request::Write {
                cluster: LEVEL,
                attributes: vec![(0xFC03, Value::Uint16(315))],
            },
            Request::Write {
                cluster: LEVEL,
                attributes: vec![(0xFC04, Value::Uint16(1000))],
            },
        ]
    );
    assert_eq!(
        plan.state,
        obj(json!({"min_brightness_l2": 80, "max_brightness_l2": 254}))
    );

    let (_, plan) = only_plan(def.plan_set(
        &obj(json!({"power_on_behavior_l1": "Previous"})),
        &State::new(),
        1,
    ));
    assert_eq!(
        plan.requests,
        [Request::Write {
            cluster: ON_OFF,
            attributes: vec![(0x8002, Value::Enum8(2))],
        }]
    );
    assert_eq!(plan.state, obj(json!({"power_on_behavior_l1": "previous"})));

    let steps = def.plan_set(
        &obj(json!({"power_on_behavior_l2": "on"})),
        &State::new(),
        1,
    );
    assert_eq!(
        steps[0].result.as_ref().unwrap_err(),
        "TS110E_2gang_2 has no field 'power_on_behavior' on l2"
    );
}

#[test]
fn lists_fields_per_channel() {
    let fields: Vec<_> = ts110e().fields().into_iter().map(|(f, _)| f).collect();
    assert_eq!(
        fields,
        [
            "state_l1",
            "brightness_l1",
            "min_brightness_l1",
            "max_brightness_l1",
            "power_on_behavior_l1",
            "state_l2",
            "brightness_l2",
            "min_brightness_l2",
            "max_brightness_l2",
        ]
    );
}

#[test]
fn get_reads_each_field() {
    let def = ts110e();
    let steps = def.plan_get(
        &obj(json!({"state_l2": "", "brightness_l2": "", "min_brightness_l1": ""})),
        1,
    );
    let requests: Vec<_> = steps
        .into_iter()
        .map(|s| (s.endpoint, s.result.unwrap().requests))
        .collect();
    assert_eq!(
        requests,
        [
            (
                2,
                vec![
                    Request::Read {
                        cluster: ON_OFF,
                        attributes: vec![0x0000],
                    },
                    Request::Read {
                        cluster: LEVEL,
                        attributes: vec![0xF000],
                    },
                ]
            ),
            (
                1,
                vec![Request::Read {
                    cluster: LEVEL,
                    attributes: vec![0xFC03],
                }]
            ),
        ]
    );
}
