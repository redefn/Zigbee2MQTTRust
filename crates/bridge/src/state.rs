//! Device state kept across restarts: `{"0xa4c1380123456789":{"state_l1":"ON",...}}`.
//!
//! Wall buttons send a report every ~400 ms while held, so the file is written
//! at most every [`SAVE_INTERVAL`] and on shutdown, not on every change: the
//! Pi Zero's SD card should not see a write per report.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use devices::State;
use serde_json::Value as Json;
use znp::mt::Eui64;

pub const SAVE_INTERVAL: Duration = Duration::from_secs(60);

/// Fields that describe the last frame, not the device; not kept.
const TRANSIENT: [&str; 1] = ["linkquality"];

#[derive(Debug, Default)]
pub struct StateStore {
    path: Option<PathBuf>,
    states: BTreeMap<String, State>,
    dirty: bool,
}

impl StateStore {
    /// Reads `path`; a missing file is no state. Without a path nothing is kept.
    pub fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let states = match &path {
            None => BTreeMap::new(),
            Some(path) => match fs::read_to_string(path) {
                Ok(text) => serde_json::from_str(&text)
                    .with_context(|| format!("parsing {}", path.display()))?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
            },
        };
        Ok(Self {
            path,
            states,
            dirty: false,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn get(&self, ieee: Eui64) -> Option<&State> {
        self.states.get(&ieee.to_string())
    }

    /// Merges `fields` into the device's state; returns the whole state.
    pub fn update(&mut self, ieee: Eui64, fields: &State) -> &State {
        let state = self.states.entry(ieee.to_string()).or_default();
        for (key, value) in fields {
            if state.get(key) != Some(value) {
                state.insert(key.clone(), value.clone());
                if !TRANSIENT.contains(&key.as_str()) {
                    self.dirty = true;
                }
            }
        }
        state
    }

    /// Writes the file if anything worth keeping changed, the same way the
    /// database is written: to `<path>.tmp`, then renamed over it.
    pub fn save_if_changed(&mut self) -> anyhow::Result<bool> {
        let Some(path) = &self.path else {
            return Ok(false);
        };
        if !self.dirty {
            return Ok(false);
        }
        let kept: BTreeMap<&String, State> = self
            .states
            .iter()
            .map(|(ieee, state)| {
                let state = state
                    .iter()
                    .filter(|(k, _)| !TRANSIENT.contains(&k.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                (ieee, state)
            })
            .collect();
        let text = serde_json::to_string_pretty(&kept)?;
        let mut tmp = path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let mut file =
            fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        self.dirty = false;
        Ok(true)
    }
}

/// `{"state_l1":"ON"}` as a log-friendly string.
pub fn show(state: &State) -> String {
    Json::Object(state.clone()).to_string()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields(value: Json) -> State {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn keeps_state_across_restarts_without_link_quality() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let ieee: Eui64 = "0xa4c1380123456789".parse().unwrap();

        let mut store = StateStore::load(Some(path.clone())).unwrap();
        assert!(store.get(ieee).is_none());
        store.update(ieee, &fields(json!({"state_l1": "ON", "linkquality": 80})));
        let state = store.update(ieee, &fields(json!({"brightness_l1": 128})));
        assert_eq!(
            state,
            &fields(json!({"state_l1": "ON", "linkquality": 80, "brightness_l1": 128}))
        );
        assert!(store.save_if_changed().unwrap());
        assert!(!store.save_if_changed().unwrap());

        // A new link quality alone is not worth a write.
        store.update(ieee, &fields(json!({"linkquality": 72})));
        assert!(!store.save_if_changed().unwrap());
        // Neither is a repeated value.
        store.update(ieee, &fields(json!({"brightness_l1": 128})));
        assert!(!store.save_if_changed().unwrap());

        let reloaded = StateStore::load(Some(path)).unwrap();
        assert_eq!(
            reloaded.get(ieee),
            Some(&fields(json!({"state_l1": "ON", "brightness_l1": 128})))
        );
        assert!(!dir.path().join("state.json.tmp").exists());
    }

    #[test]
    fn without_a_path_nothing_is_written() {
        let mut store = StateStore::load(None).unwrap();
        store.update(
            "0xa4c1380123456789".parse().unwrap(),
            &fields(json!({"state_l1": "ON"})),
        );
        assert!(!store.save_if_changed().unwrap());
    }

    #[test]
    fn refuses_a_broken_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, "[1,2]").unwrap();
        assert!(StateStore::load(Some(path)).is_err());
    }
}
