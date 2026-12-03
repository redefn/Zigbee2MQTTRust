use serde_json::json;
use zcl::types::Value;

use super::*;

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

const LEVEL: u16 = 0x0008;
const ON_OFF: u16 = 0x0006;

#[test]
fn finds_definition_by_fingerprint() {
    assert_eq!(ts110e().model, "TS110E_2gang_2");
    assert!(find("TS110E", "_TZ3210_other").is_none());
    assert!(find("TS0601", "_TZ3210_pagajpog").is_none());
}

#[test]
fn level_reports_use_tuya_scaling() {
    let def = ts110e();
    // 500/1000 → 127.5, rounded up as Math.round does.
    let state = def.from_zigbee(1, LEVEL, &[(0xF000, Value::Uint16(500))]);
    assert_eq!(state, obj(json!({"brightness_l1": 128})));
    // Minimum and maximum carry no endpoint name upstream.
    let state = def.from_zigbee(
        2,
        LEVEL,
        &[
            (0xFC03, Value::Uint16(350)),
            (0xFC04, Value::Uint16(1000)),
            (0xF000, Value::Uint16(343)),
        ],
    );
    assert_eq!(
        state,
        obj(json!({"min_brightness": 90, "max_brightness": 255, "brightness_l2": 87}))
    );
    let state = def.from_zigbee(1, LEVEL, &[(0xFC03, Value::Uint16(311))]);
    assert_eq!(state, obj(json!({"min_brightness": 80})));
}

#[test]
fn on_off_power_on_and_switch_type_reports() {
    let def = ts110e();
    assert_eq!(
        def.from_zigbee(2, ON_OFF, &[(0x0000, Value::Bool(true))]),
        obj(json!({"state_l2": "ON"}))
    );
    assert_eq!(
        def.from_zigbee(
            1,
            ON_OFF,
            &[(0x0000, Value::Bool(false)), (0x8002, Value::Enum8(2))]
        ),
        obj(json!({"power_on_behavior_l1": "previous", "state_l1": "OFF"}))
    );
    assert_eq!(
        def.from_zigbee(1, LEVEL, &[(0xFC02, Value::Uint8(1))]),
        obj(json!({"switch_type_l1": "toggle"}))
    );
    // An endpoint without a name keeps the plain property, as upstream does.
    assert_eq!(
        def.from_zigbee(242, ON_OFF, &[(0x0000, Value::Bool(true))]),
        obj(json!({"state": "ON"}))
    );
    assert!(def
        .from_zigbee(1, 0x0300, &[(0x0000, Value::Uint8(1))])
        .is_empty());
}

#[test]
fn state_on_with_brightness_sends_only_the_level() {
    let def = ts110e();
    let message = obj(json!({"state_l1": "ON", "brightness_l1": 128}));
    // 128/254 of 1000 = 503.9 → 504 = 0x01F8, transition 100.
    let level = Request::Command {
        cluster: LEVEL,
        command: 0xF0,
        payload: vec![0xF8, 0x01, 0x64, 0x00],
    };
    let on = obj(json!({"state_l1": "ON", "brightness_l1": 50}));
    let (endpoint, plan) = only_plan(def.plan_set(&message, &on, 1));
    assert_eq!(endpoint, 1);
    assert_eq!(plan.requests, std::slice::from_ref(&level));
    assert_eq!(
        plan.state,
        obj(json!({"state_l1": "ON", "brightness_l1": 128}))
    );

    // An off channel gets On first (not upstream, see converters.rs).
    let off = obj(json!({"state_l1": "OFF", "brightness_l1": 50}));
    let (_, plan) = only_plan(def.plan_set(&message, &off, 1));
    let turn_on = Request::Command {
        cluster: ON_OFF,
        command: 0x01,
        payload: vec![],
    };
    assert_eq!(plan.requests, [turn_on, level]);
}

#[test]
fn unchanged_brightness_on_an_off_channel_turns_it_on() {
    let def = ts110e();
    let state = obj(json!({"state_l2": "OFF", "brightness_l2": 128}));
    let (endpoint, plan) = only_plan(def.plan_set(&obj(json!({"brightness_l2": 129})), &state, 1));
    assert_eq!(endpoint, 2);
    assert_eq!(
        plan.requests,
        [Request::Command {
            cluster: ON_OFF,
            command: 0x01,
            payload: vec![],
        }]
    );
    assert_eq!(
        plan.state,
        obj(json!({"state_l2": "ON", "brightness_l2": 129}))
    );
}

#[test]
fn brightness_without_known_state_fails_like_upstream() {
    let def = ts110e();
    let steps = def.plan_set(&obj(json!({"brightness_l1": 128})), &State::new(), 1);
    assert_eq!(steps.len(), 1);
    let err = steps[0].result.as_ref().unwrap_err();
    assert!(err.contains("'brightness' is not a number"), "{err}");
}

#[test]
fn state_commands_per_endpoint() {
    let def = ts110e();
    let state = obj(json!({"state_l1": "ON", "state_l2": "ON"}));
    let steps = def.plan_set(
        &obj(json!({"state_l1": "TOGGLE", "state_l2": "off"})),
        &state,
        1,
    );
    let plans: Vec<_> = steps
        .into_iter()
        .map(|s| (s.endpoint, s.result.unwrap()))
        .collect();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].0, 1);
    assert_eq!(
        plans[0].1.requests,
        [Request::Command {
            cluster: ON_OFF,
            command: 0x02,
            payload: vec![],
        }]
    );
    assert_eq!(plans[0].1.state, obj(json!({"state_l1": "OFF"})));
    assert_eq!(plans[1].0, 2);
    assert_eq!(
        plans[1].1.requests,
        [Request::Command {
            cluster: ON_OFF,
            command: 0x00,
            payload: vec![],
        }]
    );
    assert_eq!(plans[1].1.state, obj(json!({"state_l2": "OFF"})));
}

#[test]
fn key_without_endpoint_goes_to_the_first_endpoint_unsuffixed() {
    let def = ts110e();
    let (endpoint, plan) = only_plan(def.plan_set(&obj(json!({"state": "ON"})), &State::new(), 1));
    assert_eq!(endpoint, 1);
    assert_eq!(plan.state, obj(json!({"state": "ON"})));
}

#[test]
fn on_with_timed_off() {
    let def = ts110e();
    let message = obj(json!({"state_l1": "ON", "on_time": 2.5}));
    let steps = def.plan_set(&message, &State::new(), 1);
    // on_time has no converter of its own on this device.
    assert_eq!(steps.len(), 2);
    let plan = steps[0].result.as_ref().unwrap();
    assert_eq!(
        plan.requests,
        [Request::Command {
            cluster: ON_OFF,
            command: 0x42,
            payload: vec![0, 25, 0, 0, 0],
        }]
    );
    assert!(plan.state.is_empty());
    assert!(steps[1]
        .result
        .as_ref()
        .unwrap_err()
        .contains("No converter"));
}

#[test]
fn invalid_state_is_refused() {
    let def = ts110e();
    let steps = def.plan_set(&obj(json!({"state_l1": "maybe"})), &State::new(), 1);
    let err = steps[0].result.as_ref().unwrap_err();
    assert_eq!(err, "'maybe' not allowed, choose between: toggle,off,on");
}

#[test]
fn options_write_tuya_attributes() {
    let def = ts110e();
    let (endpoint, plan) =
        only_plan(def.plan_set(&obj(json!({"min_brightness_l2": 80})), &State::new(), 1));
    assert_eq!(endpoint, 2);
    // 79/254 of 1000 = 311.02 → 311.
    assert_eq!(
        plan.requests,
        [Request::Write {
            cluster: LEVEL,
            attributes: vec![(0xFC03, Value::Uint16(311))],
        }]
    );
    assert_eq!(plan.state, obj(json!({"min_brightness_l2": 80})));

    let (_, plan) =
        only_plan(def.plan_set(&obj(json!({"switch_type_l1": "state"})), &State::new(), 1));
    assert_eq!(
        plan.requests,
        [Request::Write {
            cluster: LEVEL,
            attributes: vec![(0xFC02, Value::Uint8(2))],
        }]
    );
    let steps = def.plan_set(&obj(json!({"switch_type_l1": "dial"})), &State::new(), 1);
    assert!(steps[0].result.is_err());
}

#[test]
fn power_on_behavior_lookup_ignores_case() {
    let def = ts110e();
    let (_, plan) = only_plan(def.plan_set(
        &obj(json!({"power_on_behavior": "Previous"})),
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
    assert_eq!(plan.state, obj(json!({"power_on_behavior": "Previous"})));
    let steps = def.plan_set(
        &obj(json!({"power_on_behavior": "sometimes"})),
        &State::new(),
        1,
    );
    assert_eq!(
        steps[0].result.as_ref().unwrap_err(),
        "Key 'sometimes' not found in: [off, on, previous]"
    );
}

#[test]
fn unknown_key_has_no_converter() {
    let steps = ts110e().plan_set(&obj(json!({"color_l1": "red"})), &State::new(), 1);
    assert_eq!(steps[0].endpoint, 1);
    assert!(steps[0]
        .result
        .as_ref()
        .unwrap_err()
        .starts_with("No converter available for 'color'"));
}

#[test]
fn get_reads_each_key() {
    let def = ts110e();
    let steps = def.plan_get(
        &obj(json!({"state_l2": "", "brightness_l2": ""})),
        &State::new(),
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
                vec![Request::Read {
                    cluster: ON_OFF,
                    attributes: vec![0x0000],
                }]
            ),
            (
                2,
                vec![Request::Read {
                    cluster: LEVEL,
                    attributes: vec![0xF000],
                }]
            ),
        ]
    );
}

#[test]
fn off_message_moves_light_keys_last() {
    let message = obj(json!({"state": "OFF", "power_on_behavior": "on"}));
    let keys: Vec<_> = order_entries(&message)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(keys, ["power_on_behavior", "state"]);
    let message = obj(json!({"power_on_behavior": "on", "brightness": 10}));
    let keys: Vec<_> = order_entries(&message)
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(keys, ["brightness", "power_on_behavior"]);
}

#[test]
fn numbers_parse_like_javascript() {
    assert_eq!(to_number(Some(&json!("128abc")), "b"), Ok(128.0));
    assert_eq!(to_number(Some(&json!(" 12.5")), "b"), Ok(12.5));
    assert!(to_number(Some(&json!("abc")), "b").is_err());
    assert!(to_number(Some(&json!(true)), "b").is_err());
    assert_eq!(map_number_range(127.5, 0.0, 255.0, 0.0, 255.0), 128.0);
    assert_eq!(js_number(128.0), json!(128));
    assert_eq!(js_number(12.5), json!(12.5));
}
