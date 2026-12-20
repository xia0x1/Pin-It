//! store — PinIt's state in %LOCALAPPDATA%\PinIt\pinned.json.
//!
//! The same file and schema the Tauri and Qt builds use, so an existing
//! install's pins and settings carry straight over. Keys this build doesn't
//! know are kept and written back untouched.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const DEFAULT_BORDER_COLOR: &str = "#c49464";
pub const DEFAULT_BORDER_WIDTH: i32 = 4;
pub const MIN_BORDER_WIDTH: i32 = 1;
pub const MAX_BORDER_WIDTH: i32 = 12;

fn yes() -> bool {
    true
}
fn opaque() -> i32 {
    255
}
fn default_border_color() -> String {
    DEFAULT_BORDER_COLOR.into()
}
fn default_border_width() -> i32 {
    DEFAULT_BORDER_WIDTH
}

/// Parse `#RRGGBB` or `RRGGBB` into `[r, g, b]`.
pub fn parse_hex_color(s: &str) -> Option<[u8; 3]> {
    let trimmed = s.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

pub fn format_hex_color(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

pub fn normalize_border_color(s: &str) -> String {
    parse_hex_color(s).map(format_hex_color).unwrap_or_else(default_border_color)
}

pub fn clamp_border_width(w: i32) -> i32 {
    w.clamp(MIN_BORDER_WIDTH, MAX_BORDER_WIDTH)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedPin {
    #[serde(default)]
    pub process_name: String,
    #[serde(default)]
    pub title: String,
    /// 8-bit alpha (0-255), as the first Rust build wrote it.
    #[serde(default = "opaque")]
    pub opacity: i32,
    #[serde(default)]
    pub click_through: bool,
    // What the window looked like before PinIt first touched it, so re-pinning
    // after a crash doesn't mistake PinIt's own changes for the app's.
    // Default true = "unknown, trust the window", right for older files.
    #[serde(default = "yes")]
    pub was_layered: bool,
    #[serde(default = "yes")]
    pub was_topmost: bool,
    #[serde(default = "yes")]
    pub was_click_through: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SavedPin {
    /// A saved pin belongs to a live window of the same app showing the same
    /// title. Matching on the app alone pinned whichever of its windows came
    /// first.
    pub fn matches(&self, process: &str, title: &str) -> bool {
        !self.title.is_empty() && self.title == title && self.process_name.eq_ignore_ascii_case(process)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shortcuts {
    pub toggle_pin: String,
    pub opacity_up: String,
    pub opacity_down: String,
    pub toggle_window: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Shortcuts {
            toggle_pin: "super+ctrl+KeyT".into(),
            opacity_up: "super+ctrl+Equal".into(),
            opacity_down: "super+ctrl+Minus".into(),
            toggle_window: "super+ctrl+KeyP".into(),
            extra: Map::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enable_sound: bool,
    pub show_notifications: bool,
    pub has_seen_tray_notice: bool,
    pub start_with_windows: bool,
    #[serde(default)]
    pub hide_tray_icon: bool,
    #[serde(default = "yes")]
    pub border_flash: bool,
    #[serde(default)]
    pub persistent_border: bool,
    #[serde(default = "default_border_color")]
    pub border_color: String,
    #[serde(default = "default_border_width")]
    pub border_width: i32,
    pub shortcuts: Shortcuts,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Settings {
    pub fn border_rgb(&self) -> [u8; 3] {
        parse_hex_color(&self.border_color).unwrap_or([0xc4, 0x94, 0x64])
    }

    pub fn clamped_border_width(&self) -> i32 {
        clamp_border_width(self.border_width)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enable_sound: true,
            show_notifications: false,
            has_seen_tray_notice: false,
            start_with_windows: false,
            hide_tray_icon: false,
            border_flash: true,
            persistent_border: false,
            border_color: default_border_color(),
            border_width: default_border_width(),
            shortcuts: Shortcuts::default(),
            extra: Map::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// An object keyed "<process>:<index>" — the schema the Tauri build chose.
    #[serde(with = "pin_map")]
    pub pins: Vec<SavedPin>,
    pub settings: Settings,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `pins` is a JSON object keyed "<process>:<index>"; the index after the last
/// colon keeps the pin order.
mod pin_map {
    use super::SavedPin;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::{Map, Value};

    pub fn serialize<S: Serializer>(pins: &[SavedPin], s: S) -> Result<S::Ok, S::Error> {
        let mut map = Map::new();
        for (i, pin) in pins.iter().enumerate() {
            let value = serde_json::to_value(pin).map_err(serde::ser::Error::custom)?;
            map.insert(format!("{}:{i}", pin.process_name), value);
        }
        map.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SavedPin>, D::Error> {
        let map = Map::<String, Value>::deserialize(d)?;
        let index = |key: &str| key.rsplit(':').next().and_then(|n| n.parse().ok()).unwrap_or(u64::MAX);
        let mut entries: Vec<(u64, SavedPin)> = map
            .into_iter()
            .filter_map(|(k, v)| Some((index(&k), serde_json::from_value::<SavedPin>(v).ok()?)))
            .filter(|(_, pin)| !pin.process_name.is_empty())
            .collect();
        entries.sort_by_key(|(k, _)| *k);
        Ok(entries.into_iter().map(|(_, p)| p).collect())
    }
}

/// %LOCALAPPDATA%\PinIt — pinned.json and pinit.log. (PinIt-dev for a
/// development build, so it never touches an installed copy's pins.)
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join(format!("PinIt{}", crate::instance_suffix()))
}

fn file() -> PathBuf {
    data_dir().join("pinned.json")
}

pub fn load() -> State {
    let path = file();
    let Ok(bytes) = std::fs::read(&path) else { return State::default() };
    match serde_json::from_slice(&bytes) {
        Ok(state) => state,
        Err(e) => {
            // Keep the broken file for a look later: the next save would
            // otherwise overwrite whatever could still be recovered from it.
            crate::logfile::warning!("pinned.json is corrupt ({e}); backing it up to pinned.json.corrupt");
            let _ = std::fs::rename(&path, data_dir().join("pinned.json.corrupt"));
            State::default()
        }
    }
}

/// Write via a temporary file and rename, so a crash or power cut mid-write
/// can't leave a half-written pinned.json.
pub fn save(state: &State) {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let Ok(json) = serde_json::to_vec_pretty(state) else { return };
    let tmp = dir.join("pinned.json.tmp");
    if let Err(e) = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, file())) {
        crate::logfile::warning!("Could not save {}: {e}", file().display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_qt_and_tauri_schema() {
        let json = r#"{
            "pins": {
                "b.exe:1": {"process_name": "b.exe", "title": "B", "opacity": 128},
                "a.exe:0": {"process_name": "a.exe", "title": "A", "opacity": 255,
                      "click_through": true, "was_layered": false, "future_key": 7}
            },
            "settings": {"enable_sound": false, "shortcuts": {"toggle_pin": "alt+KeyQ"}}
        }"#;
        let state: State = serde_json::from_str(json).unwrap();
        assert_eq!(state.pins.len(), 2);
        assert_eq!(state.pins[0].title, "A");
        assert!(state.pins[0].click_through);
        assert!(!state.pins[0].was_layered);
        assert!(state.pins[1].was_layered, "missing flags default to true");
        assert!(!state.settings.enable_sound);
        assert_eq!(state.settings.shortcuts.toggle_pin, "alt+KeyQ");
        assert_eq!(state.settings.shortcuts.toggle_window, "super+ctrl+KeyP");

        // Unknown keys survive a round trip.
        let again: State = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert_eq!(again, state);
        assert_eq!(again.pins[0].extra["future_key"], 7);
    }

    #[test]
    fn empty_or_broken_files_give_defaults() {
        let state: State = serde_json::from_str("{}").unwrap();
        assert!(state.pins.is_empty());
        assert!(state.settings.enable_sound);
        assert!(serde_json::from_str::<State>("not json").is_err());
    }

    #[test]
    fn matching_needs_app_and_title() {
        let pin: SavedPin = serde_json::from_str(r#"{"process_name":"Code.exe","title":"x"}"#).unwrap();
        assert!(pin.matches("code.exe", "x"));
        assert!(!pin.matches("code.exe", "y"));
        assert!(!pin.matches("other.exe", "x"));
    }

    #[test]
    fn border_settings_defaults_and_validation() {
        let state: State = serde_json::from_str(r#"{"settings":{"enable_sound":false}}"#).unwrap();
        assert!(!state.settings.hide_tray_icon);
        assert!(state.settings.border_flash);
        assert!(!state.settings.persistent_border);
        assert_eq!(state.settings.border_color, DEFAULT_BORDER_COLOR);
        assert_eq!(state.settings.border_width, DEFAULT_BORDER_WIDTH);

        assert_eq!(parse_hex_color("#0078D4"), Some([0x00, 0x78, 0xd4]));
        assert_eq!(parse_hex_color(" ff66aa "), Some([0xff, 0x66, 0xaa]));
        assert_eq!(parse_hex_color("#12345"), None);
        assert_eq!(parse_hex_color("#zzzzzz"), None);
        assert_eq!(normalize_border_color("0078D4"), "#0078d4");
        assert_eq!(normalize_border_color("bad"), DEFAULT_BORDER_COLOR);
        assert_eq!(clamp_border_width(0), MIN_BORDER_WIDTH);
        assert_eq!(clamp_border_width(99), MAX_BORDER_WIDTH);
        assert_eq!(clamp_border_width(6), 6);

        let custom: State = serde_json::from_str(
            r#"{"settings":{"border_flash":false,"persistent_border":true,"border_color":"invalid","border_width":99}}"#,
        )
        .unwrap();
        assert!(!custom.settings.border_flash);
        assert!(custom.settings.persistent_border);
        assert_eq!(custom.settings.border_rgb(), [0xc4, 0x94, 0x64]);
        assert_eq!(custom.settings.clamped_border_width(), MAX_BORDER_WIDTH);
    }
}
