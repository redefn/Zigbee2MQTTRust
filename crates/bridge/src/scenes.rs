//! Scenes: named sets of device fields sent together, e.g. "Wieczór" turns
//! the ceiling lamp on at 60 % and the wall lamp off.
//!
//! A scene holds, per device, the same message `<device>/set` takes
//! (`{"state_l1":"ON","brightness_l1":152}`); running it sends each one, so
//! devices left out stay as they are. Kept in `scenes.json` next to the
//! device state, written after every change: scenes change by hand, rarely.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{bail, Context};
use devices::State;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub id: u32,
    pub name: String,
    /// Keyed by IEEE address.
    #[serde(default)]
    pub devices: BTreeMap<String, State>,
}

impl Scene {
    pub fn to_json(&self) -> Json {
        json!({"id": self.id, "name": self.name, "devices": self.devices})
    }
}

#[derive(Debug, Default)]
pub struct SceneStore {
    path: Option<PathBuf>,
    scenes: Vec<Scene>,
}

fn check_name(name: &str) -> anyhow::Result<()> {
    if name.trim().is_empty() {
        bail!("a scene needs a name");
    }
    Ok(())
}

impl SceneStore {
    /// Reads `path`; a missing file is no scenes. Without a path nothing is kept.
    pub fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let scenes: Vec<Scene> = match &path {
            None => vec![],
            Some(path) => match fs::read_to_string(path) {
                Ok(text) => serde_json::from_str(&text)
                    .with_context(|| format!("parsing {}", path.display()))?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => vec![],
                Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
            },
        };
        Ok(Self { path, scenes })
    }

    pub fn all(&self) -> &[Scene] {
        &self.scenes
    }

    pub fn get(&self, id: u32) -> Option<&Scene> {
        self.scenes.iter().find(|s| s.id == id)
    }

    /// By name, ignoring case, or by id given as text.
    pub fn find(&self, text: &str) -> Option<&Scene> {
        self.scenes
            .iter()
            .find(|s| s.name.to_lowercase() == text.trim().to_lowercase())
            .or_else(|| text.parse().ok().and_then(|id| self.get(id)))
    }

    fn name_taken(&self, name: &str, except: u32) -> bool {
        let name = name.trim().to_lowercase();
        self.scenes
            .iter()
            .any(|s| s.id != except && s.name.to_lowercase() == name)
    }

    /// Adds an empty scene named `base`, or `base 2`, `base 3`... if taken.
    pub fn add(&mut self, base: &str) -> anyhow::Result<u32> {
        let id = self.scenes.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        let name = (1..)
            .map(|n| {
                if n == 1 {
                    base.to_string()
                } else {
                    format!("{base} {n}")
                }
            })
            .find(|name| !self.name_taken(name, 0))
            .unwrap();
        self.scenes.push(Scene {
            id,
            name,
            devices: BTreeMap::new(),
        });
        self.save()?;
        Ok(id)
    }

    /// Replaces the scene with `scene.id`; names must be unique.
    pub fn update(&mut self, mut scene: Scene) -> anyhow::Result<()> {
        scene.name = scene.name.trim().to_string();
        check_name(&scene.name)?;
        if self.name_taken(&scene.name, scene.id) {
            bail!("a scene named '{}' already exists", scene.name);
        }
        let Some(slot) = self.scenes.iter_mut().find(|s| s.id == scene.id) else {
            bail!("no scene {}", scene.id);
        };
        if *slot != scene {
            *slot = scene;
            self.save()?;
        }
        Ok(())
    }

    pub fn remove(&mut self, id: u32) -> anyhow::Result<bool> {
        let before = self.scenes.len();
        self.scenes.retain(|s| s.id != id);
        if self.scenes.len() == before {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// Writes to `<path>.tmp`, then renames it over the file.
    fn save(&self) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&self.scenes)?;
        let mut file =
            fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(text.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIMMER: &str = "0xa4c1380123456789";

    #[test]
    fn adds_updates_removes_and_keeps_the_file() {
        let dir = std::env::temp_dir().join(format!("z2m-rs-scenes-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scenes.json");
        let _ = fs::remove_file(&path);

        let mut store = SceneStore::load(Some(path.clone())).unwrap();
        assert!(store.all().is_empty());
        let a = store.add("Nowa scena").unwrap();
        let b = store.add("Nowa scena").unwrap();
        assert_eq!(store.get(b).unwrap().name, "Nowa scena 2");

        let mut scene = store.get(a).unwrap().clone();
        scene.name = "  Wieczór ".into();
        scene.devices.insert(
            DIMMER.into(),
            json!({"state_l1": "ON", "brightness_l1": 152})
                .as_object()
                .unwrap()
                .clone(),
        );
        store.update(scene.clone()).unwrap();
        assert_eq!(store.find("wieczór").unwrap().id, a);
        assert_eq!(store.find(&b.to_string()).unwrap().id, b);

        let mut dup = store.get(b).unwrap().clone();
        dup.name = "WIECZÓR".into();
        assert!(store.update(dup.clone()).is_err());
        dup.name = " ".into();
        assert!(store.update(dup).is_err());

        let again = SceneStore::load(Some(path.clone())).unwrap();
        assert_eq!(again.get(a).unwrap().name, "Wieczór");
        assert_eq!(again.get(a).unwrap().devices[DIMMER]["brightness_l1"], 152);

        assert!(store.remove(b).unwrap());
        assert!(!store.remove(b).unwrap());
        // Ids follow the highest one left.
        assert_eq!(store.add("X").unwrap(), b);
        let _ = fs::remove_dir_all(&dir);
    }
}
