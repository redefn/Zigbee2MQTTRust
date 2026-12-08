//! MQTT connection: publishes what the bridge hands it under the base topic
//! and turns subscribed messages into [`Request`]s, which the web interface
//! sends too.
//!
//! Topics, below `<base>/`:
//!
//! | Topic | Direction | Payload |
//! | --- | --- | --- |
//! | `bridge/state` | out, retained | `{"state":"online"}`, `offline` as Last Will and on stop |
//! | `bridge/devices` | out, retained | the device list |
//! | `bridge/event` | out | joins, interviews, leaves |
//! | `bridge/scenes` | out, retained | the scenes, with what each sends to which device |
//! | `bridge/request/<name>` | in | `permit_join` with `{"time":60}`, `devices`, `networkmap`, `scene_run` with `{"scene":"Wieczór"}` |
//! | `bridge/response/<name>` | out | `{"status":"ok","data":...}` or `{"status":"error","error":"..."}` |
//! | `<device>` | out, retained | the device's state |
//! | `<device>/set`, `<device>/get` | in | fields to set, fields to read |
//! | `<device>/error` | out | why a set or get failed |
//! | `<device>/availability` | out, retained | `{"state":"online"}` or `offline` |
//!
//! `<device>` is the configured name, or the IEEE address.

use std::time::Duration;

use anyhow::Context;
use rumqttc::{AsyncClient, Event, LastWill, MqttOptions, Packet, QoS};
use serde_json::{json, Value as Json};
use tokio::sync::mpsc;

use crate::config;

const ONLINE: &str = r#"{"state":"online"}"#;
const OFFLINE: &str = r#"{"state":"offline"}"#;
/// Between reconnection attempts; the broker may be restarting.
const RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// (Re)connected: retained topics may be gone if the broker restarted
    /// without persistence, so publish them again.
    Connected,
    /// The web interface changed a scene: publish the list again.
    ScenesChanged,
    Set {
        device: String,
        payload: Vec<u8>,
    },
    Get {
        device: String,
        payload: Vec<u8>,
    },
    Bridge {
        name: String,
        payload: Vec<u8>,
    },
}

#[derive(Clone)]
pub struct Publisher {
    client: AsyncClient,
    base: String,
}

impl Publisher {
    /// Publishes `payload` on `<base>/<topic>` (QoS 1). Waits only while the
    /// outgoing queue is full; a lost connection does not block.
    pub async fn publish(&self, topic: &str, payload: impl Into<Vec<u8>>, retain: bool) {
        let topic = format!("{}/{topic}", self.base);
        if let Err(err) = self
            .client
            .publish(&topic, QoS::AtLeastOnce, retain, payload)
            .await
        {
            tracing::warn!(topic, %err, "not published");
        }
    }

    pub async fn publish_json(&self, topic: &str, payload: &Json, retain: bool) {
        self.publish(topic, payload.to_string(), retain).await;
    }

    pub async fn response(&self, name: &str, result: Result<Json, String>) {
        let payload = match result {
            Ok(data) => json!({"status": "ok", "data": data}),
            Err(error) => json!({"status": "error", "error": error}),
        };
        self.publish_json(&format!("bridge/response/{name}"), &payload, false)
            .await;
    }

    /// Marks the bridge offline and disconnects.
    pub async fn stop(&self) {
        self.publish("bridge/state", OFFLINE, true).await;
        // Give the event loop a moment to send it before disconnecting.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = self.client.disconnect().await;
    }
}

/// Connects in the background and keeps reconnecting; subscribed messages go
/// to `requests`.
pub fn start(config: &config::Mqtt, requests: mpsc::Sender<Request>) -> anyhow::Result<Publisher> {
    let (host, port) = config::mqtt_address(&config.server)?;
    let base = config.base_topic.trim_end_matches('/').to_string();
    let mut options = MqttOptions::new(&config.client_id, host, port);
    options.set_keep_alive(Duration::from_secs(30));
    options.set_last_will(LastWill::new(
        format!("{base}/bridge/state"),
        OFFLINE,
        QoS::AtLeastOnce,
        true,
    ));
    if let Some(user) = &config.user {
        options.set_credentials(user, config.password.clone().unwrap_or_default());
    }
    let (client, mut eventloop) = AsyncClient::new(options, 64);
    let publisher = Publisher {
        client: client.clone(),
        base: base.clone(),
    };
    let server = config.server.clone();
    tokio::spawn(async move {
        let mut connected = false;
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    connected = true;
                    tracing::info!(server, base, "MQTT connected");
                    if let Err(err) = subscribe(&client, &base).await {
                        tracing::warn!(%err, "MQTT subscribe failed");
                    }
                    let topic = format!("{base}/bridge/state");
                    let _ = client.publish(topic, QoS::AtLeastOnce, true, ONLINE).await;
                    if requests.send(Request::Connected).await.is_err() {
                        return;
                    }
                }
                Ok(Event::Incoming(Packet::Publish(publish))) => {
                    match parse_topic(&base, &publish.topic, publish.payload.to_vec()) {
                        Some(request) => {
                            if requests.send(request).await.is_err() {
                                return;
                            }
                        }
                        None => tracing::debug!(topic = publish.topic, "ignored"),
                    }
                }
                Ok(Event::Outgoing(rumqttc::Outgoing::Disconnect)) => return,
                Ok(_) => {}
                Err(err) => {
                    if connected {
                        tracing::warn!(server, %err, "MQTT connection lost, reconnecting");
                    } else {
                        tracing::warn!(server, %err, "MQTT connection failed, retrying");
                    }
                    connected = false;
                    if requests.is_closed() {
                        return;
                    }
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    });
    Ok(publisher)
}

async fn subscribe(client: &AsyncClient, base: &str) -> anyhow::Result<()> {
    for topic in ["+/set", "+/get", "bridge/request/+"] {
        client
            .subscribe(format!("{base}/{topic}"), QoS::AtLeastOnce)
            .await
            .with_context(|| format!("subscribing to {base}/{topic}"))?;
    }
    Ok(())
}

fn parse_topic(base: &str, topic: &str, payload: Vec<u8>) -> Option<Request> {
    let rest = topic.strip_prefix(base)?.strip_prefix('/')?;
    if let Some(name) = rest.strip_prefix("bridge/request/") {
        return Some(Request::Bridge {
            name: name.to_string(),
            payload,
        });
    }
    let (device, action) = rest.split_once('/')?;
    match action {
        "set" => Some(Request::Set {
            device: device.to_string(),
            payload,
        }),
        "get" => Some(Request::Get {
            device: device.to_string(),
            payload,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_subscribed_topics() {
        let p = || b"{}".to_vec();
        assert_eq!(
            parse_topic("z2m-rs", "z2m-rs/Living room dimmer/set", p()),
            Some(Request::Set {
                device: "Living room dimmer".into(),
                payload: p()
            })
        );
        assert_eq!(
            parse_topic("z2m-rs", "z2m-rs/0xa4c1380123456789/get", p()),
            Some(Request::Get {
                device: "0xa4c1380123456789".into(),
                payload: p()
            })
        );
        assert_eq!(
            parse_topic("z2m-rs", "z2m-rs/bridge/request/permit_join", p()),
            Some(Request::Bridge {
                name: "permit_join".into(),
                payload: p()
            })
        );
        assert_eq!(
            parse_topic("z2m-rs", "z2m-rs/dimmer/availability", p()),
            None
        );
        assert_eq!(parse_topic("z2m-rs", "z2m-rsx/dimmer/set", p()), None);
        assert_eq!(parse_topic("z2m-rs", "other/dimmer/set", p()), None);
    }
}
