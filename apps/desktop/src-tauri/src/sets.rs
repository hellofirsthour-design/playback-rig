//! Saved sets, like Playback setlists or Ableton sets: each has its own songs in order,
//! the song it's on, its Live tonight parts, and its own copy of every song's settings
//! (key, arrangement, mix, transitions, notes, click) in `songs/`. The app works on one
//! open set at a time; everything you change is saved to it as you go.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SetFile {
    pub name: String,
    pub setlist: Vec<PathBuf>,
    pub current: Option<usize>,
    pub band: Vec<String>,
    /// Seconds since 1970, when it was last changed.
    pub modified: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SetInfo {
    pub id: String,
    pub name: String,
    pub songs: usize,
    pub modified: u64,
}

pub fn root(config: &Path) -> PathBuf {
    config.join("sets")
}
pub fn dir(config: &Path, id: &str) -> PathBuf {
    root(config).join(id)
}
pub fn songs_dir(config: &Path, id: &str) -> PathBuf {
    dir(config, id).join("songs")
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub fn read(config: &Path, id: &str) -> Option<SetFile> {
    let p = dir(config, id).join("set.json");
    let t = crate::songfile::read_with_backup(&p, |t| serde_json::from_str::<SetFile>(t).is_ok())?;
    serde_json::from_str(&t).ok()
}

pub fn write(config: &Path, id: &str, set: &SetFile) -> Result<(), String> {
    let d = dir(config, id);
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let mut s = set.clone();
    s.modified = now();
    let text = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
    crate::songfile::safe_write(&d.join("set.json"), &text).map_err(|e| format!("Couldn't save the set: {e}"))
}

/// Every saved set, most recently changed first.
pub fn list(config: &Path) -> Vec<SetInfo> {
    let mut v: Vec<SetInfo> = std::fs::read_dir(root(config))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| {
                    let id = e.file_name().to_str()?.to_string();
                    let s = read(config, &id)?;
                    Some(SetInfo { id, name: s.name, songs: s.setlist.len(), modified: s.modified })
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.modified.cmp(&a.modified).then(a.name.cmp(&b.name)));
    v
}

/// A new set's id: its name made safe for a folder, plus a number so two sets can share a name.
pub fn new_id(config: &Path, name: &str) -> String {
    let base: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect::<String>().split('-').filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-");
    let base = if base.is_empty() { "set".to_string() } else { base.chars().take(40).collect() };
    let mut id = base.clone();
    let mut n = 2;
    while dir(config, &id).exists() {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

/// Copies a set's song settings to another set (for "Save as").
pub fn copy_songs(config: &Path, from: &str, to: &str) -> Result<(), String> {
    let (a, b) = (songs_dir(config, from), songs_dir(config, to));
    std::fs::create_dir_all(&b).map_err(|e| e.to_string())?;
    if let Ok(rd) = std::fs::read_dir(&a) {
        for e in rd.filter_map(|e| e.ok()) {
            if e.path().extension().and_then(|x| x.to_str()) == Some("json") {
                std::fs::copy(e.path(), b.join(e.file_name())).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

pub fn delete(config: &Path, id: &str) -> Result<(), String> {
    let d = dir(config, id);
    // Only a set's own id (letters, digits, - and _): never ".", "" or a path, which would
    // point at the folder of every set.
    let ok = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok || !d.starts_with(root(config)) || d == root(config) {
        return Err("That isn't a saved set.".into());
    }
    std::fs::remove_dir_all(d).map_err(|e| format!("Couldn't delete the set: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_set_never_touches_the_folder_of_all_sets() {
        let cfg = std::env::temp_dir().join(format!("rig-setdel-{}", std::process::id()));
        std::fs::create_dir_all(root(&cfg).join("keep")).unwrap();
        for bad in [".", "", "..", "a/b", "./", " "] {
            assert!(delete(&cfg, bad).is_err(), "{bad:?} refused");
        }
        assert!(root(&cfg).join("keep").exists());
        std::fs::remove_dir_all(&cfg).ok();
    }

    #[test]
    fn sets_save_list_copy_and_delete() {
        let c = std::env::temp_dir().join(format!("rig-sets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&c);
        let id = new_id(&c, "Christmas Eve!");
        assert_eq!(id, "christmas-eve");
        write(&c, &id, &SetFile { name: "Christmas Eve!".into(), setlist: vec!["/s/a".into(), "/s/b".into()], current: Some(1), band: vec!["drums".into()], modified: 0 }).unwrap();
        assert_eq!(new_id(&c, "Christmas Eve"), "christmas-eve-2", "a second set with the same name");
        let s = read(&c, &id).unwrap();
        assert_eq!((s.setlist.len(), s.current, s.band.len()), (2, Some(1), 1));
        std::fs::create_dir_all(songs_dir(&c, &id)).unwrap();
        std::fs::write(songs_dir(&c, &id).join("a 1.json"), "{}").unwrap();
        let id2 = new_id(&c, "Sunday");
        write(&c, &id2, &SetFile { name: "Sunday".into(), ..Default::default() }).unwrap();
        copy_songs(&c, &id, &id2).unwrap();
        assert!(songs_dir(&c, &id2).join("a 1.json").exists());
        assert_eq!(list(&c).len(), 2);
        delete(&c, &id).unwrap();
        assert_eq!(list(&c).len(), 1);
        assert!(delete(&c, "../x").is_err());
        let _ = std::fs::remove_dir_all(&c);
    }
}
