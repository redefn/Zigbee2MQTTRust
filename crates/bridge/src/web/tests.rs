//! Views and handlers with a made-up two-channel dimmer.

use serde_json::json;

use super::*;

const DIMMER: &str = "0xa4c1380123456789";

fn dimmer(state: Json) -> DeviceView {
    DeviceView {
        ieee: DIMMER.parse().unwrap(),
        name: "Living room dimmer".into(),
        room: Some("Salon".into()),
        def: devices::find("TS110E", "_TZ3210_pagajpog"),
        model_id: Some("TS110E".into()),
        labels: BTreeMap::from([("l1".to_string(), "Lampa sufitowa".to_string())]),
        state: state.as_object().unwrap().clone(),
        available: None,
        last_seen: None,
    }
}

fn shared(devices: Vec<DeviceView>) -> (Arc<Shared>, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel(8);
    let shared = Shared::new(tx, Default::default());
    shared.set_devices(devices);
    (shared, rx)
}

async fn body(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[test]
fn tiles_show_each_channel() {
    let d = dimmer(json!({"state_l1": "ON", "brightness_l1": 127, "state_l2": "OFF"}));
    let tiles = tiles(&d);
    assert_eq!(tiles.len(), 2);
    assert_eq!(tiles[0].label, "Lampa sufitowa");
    assert_eq!(tiles[0].state_text, "Włączone · 50%");
    assert_eq!(tiles[0].big, "50%");
    assert_eq!(tiles[1].label, "Living room dimmer · l2");
    assert_eq!(tiles[1].state_text, "Wyłączone");
    let html = tiles[0].render().unwrap();
    assert!(
        html.contains(r#"id="tile-0xa4c1380123456789-l1""#),
        "{html}"
    );
    assert!(
        html.contains(r#"hx-vals='{"state_l1": "TOGGLE"}'"#),
        "{html}"
    );
    assert!(html.contains("is-on"));
}

#[test]
fn unsupported_devices_have_no_controls() {
    let mut d = dimmer(json!({}));
    d.def = None;
    d.model_id = Some("TS0601".into());
    let tiles = tiles(&d);
    assert_eq!(tiles.len(), 1);
    assert_eq!(tiles[0].state_text, "Nieobsługiwane · TS0601");
    assert!(!tiles[0].render().unwrap().contains("hx-post"));
}

#[test]
fn sheet_offers_the_channels_settings_only() {
    let d = dimmer(
        json!({"state_l2": "ON", "brightness_l2": 200, "min_brightness_l2": 89, "linkquality": 80}),
    );
    let chs = channels(&d);
    let l2 = sheet_body(&d, &chs[1]);
    assert_eq!(l2.pct, 79);
    let fields: Vec<_> = l2.settings.iter().map(|s| s.field.as_str()).collect();
    // Power-on behaviour exists on l1 only.
    assert_eq!(fields, ["min_brightness_l2", "max_brightness_l2"]);
    let html = l2.render().unwrap();
    assert!(
        html.contains(r#"value="200" name="brightness_l2""#),
        "{html}"
    );
    assert!(html.contains("Jakość łącza: 80"));
    let l1 = sheet_body(&d, &chs[0]);
    assert_eq!(l1.settings.last().unwrap().field, "power_on_behavior_l1");
    assert_eq!(l1.on, None);
}

#[test]
fn summary_uses_polish_plurals() {
    let text = |n: usize| {
        let devices: Vec<_> = (0..n.max(1))
            .map(|i| {
                let mut d = dimmer(json!({"state_l1": if i < n { "ON" } else { "OFF" }}));
                d.ieee = Eui64([i as u8; 8]);
                d
            })
            .collect();
        summary(&devices).text
    };
    assert_eq!(text(0), "Wszystkie światła wyłączone");
    assert_eq!(text(1), "1 światło włączone");
    assert_eq!(text(3), "3 światła włączone");
    assert_eq!(text(5), "5 świateł włączonych");
    assert_eq!(text(12), "12 świateł włączonych");
    assert_eq!(text(22), "22 światła włączone");
}

#[test]
fn form_values_become_json() {
    let form = HashMap::from([
        ("brightness_l1".to_string(), "128".to_string()),
        ("state_l1".to_string(), "ON".to_string()),
    ]);
    assert_eq!(
        message(form),
        json!({"brightness_l1": 128, "state_l1": "ON"})
    );
}

#[tokio::test]
async fn home_groups_by_room() {
    let mut other = dimmer(json!({}));
    other.ieee = "0xa4c1380000000001".parse().unwrap();
    other.room = None;
    let (shared, _rx) = shared(vec![other, dimmer(json!({"state_l1": "ON"}))]);
    let html = body(home(Ax(shared)).await).await;
    let salon = html.find(">Salon<").unwrap();
    let none = html.find(">Bez pomieszczenia<").unwrap();
    assert!(salon < none);
    assert!(html.contains("1 światło włączone"));
    // Only the room with a light on offers turning it off.
    assert_eq!(html.matches(">Zgaś<").count(), 1);
}

#[tokio::test]
async fn controls_send_requests() {
    let (shared, mut rx) = shared(vec![dimmer(json!({"state_l1": "ON", "state_l2": "OFF"}))]);
    let form = HashMap::from([("brightness_l2".to_string(), "100".to_string())]);
    let status = set(Ax(shared.clone()), Path(DIMMER.into()), Form(form)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        rx.recv().await.unwrap(),
        Request::Set {
            device: DIMMER.into(),
            payload: br#"{"brightness_l2":100}"#.to_vec()
        }
    );

    let form = HashMap::from([("room".to_string(), "Salon".to_string())]);
    room_off(Ax(shared.clone()), Form(form)).await;
    assert_eq!(
        rx.recv().await.unwrap(),
        Request::Set {
            device: DIMMER.into(),
            payload: br#"{"state_l1":"OFF"}"#.to_vec()
        }
    );

    let html = body(permit_join(Ax(shared)).await).await;
    assert!(html.contains("Parowanie otwarte (2 min)"));
    assert!(
        matches!(rx.recv().await.unwrap(), Request::Bridge { name, .. } if name == "permit_join")
    );
}

#[tokio::test]
async fn sheet_and_live_fragments() {
    let (shared, _rx) = shared(vec![dimmer(json!({"state_l1": "OFF"}))]);
    let html = body(sheet(Ax(shared.clone()), Path((DIMMER.into(), "l1".into()))).await).await;
    assert!(html.contains("Tuya 2 channel dimmer (TS110E_2gang_2)"));
    assert!(html.contains(r#"id="sheet-0xa4c1380123456789-l1""#));
    let missing = sheet(Ax(shared.clone()), Path((DIMMER.into(), "l9".into()))).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let mut changes = shared.changes.subscribe();
    shared.set_state(
        DIMMER.parse().unwrap(),
        json!({"state_l1": "ON"}).as_object().unwrap(),
    );
    assert!(matches!(changes.recv().await.unwrap(), Change::Device(_)));
    let html = device_fragments(&shared, DIMMER.parse().unwrap()).unwrap();
    for id in [
        "summary",
        "tile-0xa4c1380123456789-l1",
        "tile-0xa4c1380123456789-l2",
        "sheet-0xa4c1380123456789-l2",
    ] {
        assert!(html.contains(&format!(r#"id="{id}""#)), "{id}");
    }
}

#[tokio::test]
async fn serves_assets() {
    assert_eq!(asset(Path("app.css".into())).await.status(), StatusCode::OK);
    assert_eq!(
        asset(Path("../Cargo.toml".into())).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[test]
fn offline_devices_say_so() {
    let mut d = dimmer(json!({"state_l1": "ON", "brightness_l1": 254}));
    d.available = Some(false);
    d.last_seen = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(720));
    let tile = &tiles(&d)[0];
    assert_eq!(tile.state_text, "Niedostępne");
    let html = tile.render().unwrap();
    assert!(
        html.contains("is-offline") && !html.contains("is-on"),
        "{html}"
    );
    assert_eq!(availability_text(&d), "Niedostępne · 12 min temu");
    d.available = None;
    d.last_seen = None;
    assert_eq!(availability_text(&d), "Nieznana");
}

fn network_map() -> crate::network_map::NetworkMap {
    use crate::network_map::{Kind, Link, NetworkMap, Node};
    use znp::zdo::Relationship;
    let coordinator: Eui64 = "0x00124b0012345678".parse().unwrap();
    let dimmer: Eui64 = DIMMER.parse().unwrap();
    let sensor: Eui64 = "0x0303030303030303".parse().unwrap();
    let gone: Eui64 = "0x0404040404040404".parse().unwrap();
    let node = |ieee, nwk_addr, kind, name: &str, parent| Node {
        ieee,
        nwk_addr,
        kind,
        name: name.into(),
        model: None,
        known: true,
        failed: None,
        parent,
    };
    let link = |source, target, lqi| Link {
        source,
        target,
        lqi,
        depth: 1,
        relationship: Relationship::Child,
    };
    NetworkMap {
        nodes: vec![
            node(coordinator, 0, Kind::Coordinator, "Coordinator", None),
            Node {
                failed: Some("timeout".into()),
                ..node(
                    dimmer,
                    0x1a2b,
                    Kind::Router,
                    "Living room dimmer",
                    Some(coordinator),
                )
            },
            node(sensor, 0x5e6f, Kind::EndDevice, "Sensor", Some(coordinator)),
            node(gone, 0x7a8b, Kind::Unknown, "Gone", None),
        ],
        links: vec![
            link(dimmer, coordinator, 180),
            link(coordinator, dimmer, 170),
            link(sensor, coordinator, 40),
        ],
        took: std::time::Duration::from_secs(3),
    }
}

#[tokio::test]
async fn network_page_before_and_after_a_scan() {
    let (shared, mut rx) = shared(vec![]);
    let html = body(network_page(Ax(shared.clone())).await).await;
    assert!(html.contains("Mapa jeszcze nie była skanowana"), "{html}");
    assert!(!html.contains("<svg class=\"network-svg\""));

    assert_eq!(
        network_scan(Ax(shared.clone())).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        matches!(rx.recv().await.unwrap(), Request::Bridge { name, .. } if name == "networkmap")
    );
    let mut changes = shared.changes.subscribe();
    shared.set_scanning();
    assert!(matches!(changes.recv().await.unwrap(), Change::Network));
    let html = network::body(&shared.network.read().unwrap())
        .render()
        .unwrap();
    assert!(html.contains("Skanowanie…") && html.contains(r#"id="network-map""#));

    shared.set_network_map(network_map());
    let html = body(network_page(Ax(shared.clone())).await).await;
    assert!(html.contains("Zeskanowano teraz · 3 s"), "{html}");
    assert!(html.contains("Skanuj sieć"));
    // One line per pair, both sides' measures; colour by the weaker.
    assert_eq!(html.matches("<line").count(), 2, "{html}");
    assert!(
        html.contains(">170/180<") || html.contains(">180/170<"),
        "{html}"
    );
    assert!(html.contains(r#"class="link-good""#) && html.contains(r#"class="link-weak""#));
    assert!(html.contains("node-failed"));
    assert!(html.contains("Sąsiedzi: Koordynator 170/180"), "{html}");
    assert!(html.contains("Tablica sąsiadów nieodczytana: timeout"));
    assert!(html.contains("Nie ma w żadnej tablicy sąsiadów"));
    // The device in no table is listed but not drawn.
    let map = network::body(&shared.network.read().unwrap())
        .render()
        .unwrap();
    assert_eq!(map.matches("<circle").count(), 3);
}

#[test]
fn layout_spreads_devices_around_the_coordinator() {
    let map = network_map();
    let body = network::body(&network::Network {
        map: Some((map, tokio::time::Instant::now())),
        scanning: false,
    });
    let svg = body.svg.unwrap();
    let points: Vec<(&str, &str)> = svg
        .nodes
        .iter()
        .map(|n| (n.x.as_str(), n.y.as_str()))
        .collect();
    // Coordinator in the middle; two devices on the first ring, opposite each other.
    assert_eq!(points[0], ("0", "0"));
    assert_eq!(points[1..], [("130", "0"), ("-130", "0")]);
}

#[tokio::test]
async fn scenes_are_added_edited_run_and_removed() {
    let (shared, mut rx) = shared(vec![dimmer(json!({}))]);
    let html = body(scenes_page(Ax(shared.clone())).await).await;
    assert!(html.contains("Brak scen"), "{html}");
    assert!(
        html.contains(r#"href="/scenes" aria-current="page""#),
        "{html}"
    );

    let mut changes = shared.changes.subscribe();
    let added = scene_new(Ax(shared.clone())).await;
    assert_eq!(added.headers()["hx-redirect"], "/scenes/1");
    assert!(matches!(changes.recv().await.unwrap(), Change::Scenes));
    assert_eq!(rx.recv().await.unwrap(), Request::ScenesChanged);

    // l1 on at 152, l2 off; the l2 brightness is not sent for a channel turned off.
    let form: HashMap<String, String> = [
        ("name", "Wieczór"),
        ("inc:0xa4c1380123456789:l1", "1"),
        ("on:0xa4c1380123456789:l1", "1"),
        ("bri:0xa4c1380123456789:l1", "152"),
        ("inc:0xa4c1380123456789:l2", "1"),
        ("bri:0xa4c1380123456789:l2", "90"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    assert_eq!(
        scene_save(Ax(shared.clone()), Path(1), Form(form)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(rx.recv().await.unwrap(), Request::ScenesChanged);
    let scene = shared.scenes.lock().unwrap().get(1).cloned().unwrap();
    assert_eq!(scene.name, "Wieczór");
    assert_eq!(
        Json::Object(scene.devices[DIMMER].clone()),
        json!({"state_l1": "ON", "brightness_l1": 152, "state_l2": "OFF"})
    );

    let html = body(scene_page(Ax(shared.clone()), Path(1)).await).await;
    assert!(html.contains(r#"value="Wieczór""#), "{html}");
    assert!(
        html.contains(r#"name="bri:0xa4c1380123456789:l1" min="1" max="254" value="152""#),
        "{html}"
    );
    assert!(html.contains("W scenie: 1 urządzenie"));
    assert!(html.contains("Living room dimmer/set"));
    let fragments = scene_fragments(&shared, Some(1)).unwrap();
    for id in ["scene-list", "scene-chips", "scene-summary-1"] {
        assert!(fragments.contains(&format!(r#"id="{id}""#)), "{id}");
    }
    assert!(fragments.contains(r#"href="/scenes/1" aria-current="page""#));
    assert!(body(home(Ax(shared.clone())).await)
        .await
        .contains(r#"hx-post="/scenes/1/run""#));

    // A second scene may not take the same name.
    scene_new(Ax(shared.clone())).await;
    let form = HashMap::from([("name".to_string(), "wieczór".to_string())]);
    assert_eq!(
        scene_save(Ax(shared.clone()), Path(2), Form(form)).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let ran = body(scene_run(Ax(shared.clone()), Path(1)).await).await;
    assert_eq!(ran, "Wysłano do: 1 urządzenie.");
    while let Ok(request) = rx.try_recv() {
        if let Request::Bridge { name, payload } = request {
            assert_eq!(
                (name.as_str(), payload.as_slice()),
                ("scene_run", br#"{"scene":1}"#.as_slice())
            );
        }
    }
    assert_eq!(
        scene_run(Ax(shared.clone()), Path(9)).await.status(),
        StatusCode::NOT_FOUND
    );

    let removed = scene_delete(Ax(shared.clone()), Path(1)).await;
    assert_eq!(removed.headers()["hx-redirect"], "/scenes");
    assert!(shared.scenes.lock().unwrap().get(1).is_none());
    assert_eq!(
        scene_page(Ax(shared.clone()), Path(1)).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[test]
fn scene_form_keeps_devices_the_page_does_not_show() {
    let d = dimmer(json!({}));
    let old = crate::scenes::Scene {
        id: 1,
        name: "Noc".into(),
        devices: [
            (
                "0x0101010101010101".to_string(),
                json!({"state": "OFF"}).as_object().unwrap().clone(),
            ),
            (
                DIMMER.to_string(),
                json!({"state_l1": "ON"}).as_object().unwrap().clone(),
            ),
        ]
        .into(),
    };
    // Every row unticked: the dimmer leaves the scene, the other device stays.
    let scene = scenes::from_form(&old, &HashMap::new(), &[d]);
    assert_eq!(scene.name, "Noc");
    assert_eq!(
        scene.devices.keys().collect::<Vec<_>>(),
        ["0x0101010101010101"]
    );
}
