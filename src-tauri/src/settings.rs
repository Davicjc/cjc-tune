//! User settings, remembered between launches.
//!
//! Every launch used to start over on the Music preset with power on and the
//! system's output device, whatever the user had set up before. The backend
//! now keeps the EQ, effects, power state and chosen output device in
//! `settings.json` under the app's config directory and applies them before
//! any audio flows.

use crate::graphics::RenderMode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Writes are coalesced: a slider drag produces dozens of changes a second,
/// but the file is rewritten at most this often.
const SAVE_DELAY: Duration = Duration::from_millis(400);

/// EQ and effects together: what a preset holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sound {
    pub eq: [f32; 10],
    pub effects: Effects,
}

/// A preset the user saved under a name of their own.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserPreset {
    pub name: String,
    #[serde(flatten)]
    pub sound: Sound,
}

/// Most user presets kept; more is a list nobody can scan.
pub const MAX_USER_PRESETS: usize = 40;
/// Longest user preset name, in characters.
pub const MAX_PRESET_NAME: usize = 40;
/// Names reserved by the built-in presets (and "Custom").
pub const BUILT_IN_PRESETS: [&str; 11] = [
    "Custom",
    "Flat",
    "Music",
    "Movies",
    "Gaming",
    "Podcast",
    "Bass Boost",
    "Vocal Boost",
    "Deep Bass",
    "Treble Boost",
    "Night Mode",
];
pub const ERR_PRESET_NAME: &str = "error.preset-name";
pub const ERR_PRESET_RESERVED: &str = "error.preset-reserved";
pub const ERR_PRESET_FULL: &str = "error.preset-full";

/// A user preset name, trimmed, or why it cannot be used.
pub fn preset_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_PRESET_NAME
        || name.chars().any(char::is_control)
    {
        return Err(ERR_PRESET_NAME);
    }
    if BUILT_IN_PRESETS
        .iter()
        .any(|b| b.eq_ignore_ascii_case(name))
    {
        return Err(ERR_PRESET_RESERVED);
    }
    Ok(name.to_string())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub fidelity: f32,
    pub ambiance: f32,
    pub dynamic: f32,
    pub surround: f32,
    pub bass: f32,
}

impl Sound {
    fn sanitized(mut self) -> Self {
        for gain in self.eq.iter_mut() {
            *gain = if gain.is_finite() {
                gain.clamp(-12.0, 12.0)
            } else {
                0.0
            };
        }
        for (name, value) in self.effects.iter() {
            let value = if value.is_finite() {
                value.clamp(0.0, 100.0)
            } else {
                0.0
            };
            self.effects.set(name, value);
        }
        self
    }
}

impl Effects {
    pub fn set(&mut self, name: &str, value: f32) {
        match name {
            "fidelity" => self.fidelity = value,
            "ambiance" => self.ambiance = value,
            "dynamic" => self.dynamic = value,
            "surround" => self.surround = value,
            "bass" => self.bass = value,
            _ => {}
        }
    }

    pub fn iter(&self) -> [(&'static str, f32); 5] {
        [
            ("fidelity", self.fidelity),
            ("ambiance", self.ambiance),
            ("dynamic", self.dynamic),
            ("surround", self.surround),
            ("bass", self.bass),
        ]
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub powered: bool,
    /// Preset name shown in the UI, or "Custom".
    pub preset: String,
    pub eq: [f32; 10],
    pub effects: Effects,
    /// Output device chosen by the user; `None` lets CJC Tune decide.
    pub output_device: Option<String>,
    /// Output device chosen per physical machine (keyed by [`machine_key`]),
    /// so portable installs (e.g. Linux To Go) keep one preference per PC.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub output_devices: BTreeMap<String, String>,
    /// Window and rendering behaviour (not audio).
    pub ui: UiSettings,
    /// The last "Custom" sound, so picking Custom again after trying a preset
    /// brings it back instead of losing it.
    pub custom: Option<Sound>,
    /// Presets saved by the user, in the order they were made.
    pub user_presets: Vec<UserPreset>,
}

impl Settings {
    /// The current EQ and effects.
    pub fn sound(&self) -> Sound {
        Sound {
            eq: self.eq,
            effects: self.effects.clone(),
        }
    }

    /// Preferred output device for `machine`, falling back to the legacy
    /// single-machine `output_device` field when this PC has no entry yet.
    pub fn output_for_machine(&self, machine: &str) -> Option<String> {
        if !machine.is_empty() {
            if let Some(dev) = self.output_devices.get(machine) {
                if !dev.is_empty() {
                    return Some(dev.clone());
                }
            }
        }
        self.output_device.clone().filter(|d| !d.is_empty())
    }

    /// Remember (or clear) the preferred output device for `machine`.
    /// Also mirrors into `output_device` for backwards compatibility with older
    /// versions reading the same `settings.json`.
    pub fn set_output_for_machine(&mut self, machine: &str, sink: Option<String>) {
        let sink = sink.filter(|s| !s.is_empty());
        if !machine.is_empty() {
            match &sink {
                Some(s) => {
                    self.output_devices.insert(machine.to_string(), s.clone());
                }
                None => {
                    self.output_devices.remove(machine);
                }
            }
        }
        self.output_device = sink;
    }

    /// Save the current sound under `name` (replacing one with that name) and
    /// make it the selected preset.
    pub fn save_user_preset(&mut self, name: &str) -> Result<(), &'static str> {
        let name = preset_name(name)?;
        let sound = self.sound();
        if let Some(existing) = self.user_presets.iter_mut().find(|p| p.name == name) {
            existing.sound = sound;
        } else {
            if self.user_presets.len() >= MAX_USER_PRESETS {
                return Err(ERR_PRESET_FULL);
            }
            self.user_presets.push(UserPreset {
                name: name.clone(),
                sound,
            });
        }
        self.preset = name;
        Ok(())
    }

    /// Remove a user preset. If it was selected, the sound stays as it is and
    /// becomes "Custom".
    pub fn delete_user_preset(&mut self, name: &str) {
        self.user_presets.retain(|p| p.name != name);
        if self.preset == name {
            self.preset = "Custom".into();
            self.custom = Some(self.sound());
        }
    }
}

/// How the app window behaves. Files saved before these existed load with
/// the defaults below.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    /// Draw the spectrum. Off stops all visualizer work, not only the drawing.
    pub visualizer: bool,
    /// Closing the window keeps CJC Tune running in the tray.
    pub close_to_tray: bool,
    /// When started with the session, stay in the tray instead of opening.
    pub start_hidden: bool,
    /// GPU or software rendering; applied at the next launch.
    pub render_mode: RenderMode,
    /// Interface language: "auto" (follow the system) or a code from
    /// `i18n::SUPPORTED`.
    pub language: String,
    /// "auto" (follow the desktop), "light" or "dark".
    pub theme: String,
    /// Accent color name, one of `ACCENTS`.
    pub accent: String,
    /// Look for a new release on GitHub when the app starts.
    pub check_updates: bool,
}

/// Themes the window can use.
pub const THEMES: [&str; 3] = ["auto", "light", "dark"];
/// Accent colors offered in Settings, the same set macOS offers.
pub const ACCENTS: [&str; 8] = [
    "blue", "purple", "pink", "red", "orange", "yellow", "green", "graphite",
];

impl UiSettings {
    /// Replace anything unknown (hand-edited or from an older file) with the
    /// default, so the window never gets a value it cannot show.
    pub(crate) fn cleaned(mut self) -> Self {
        if self.language != "auto" && !crate::i18n::SUPPORTED.contains(&self.language.as_str()) {
            self.language = "auto".into();
        }
        if !THEMES.contains(&self.theme.as_str()) {
            self.theme = "auto".into();
        }
        if !ACCENTS.contains(&self.accent.as_str()) {
            self.accent = "blue".into();
        }
        self
    }
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            visualizer: true,
            close_to_tray: true,
            start_hidden: true,
            render_mode: RenderMode::Auto,
            language: "auto".into(),
            theme: "auto".into(),
            accent: "blue".into(),
            check_updates: true,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            powered: true,
            preset: "Custom".into(),
            eq: [0.0; 10],
            effects: Effects::default(),
            output_device: None,
            output_devices: BTreeMap::new(),
            ui: UiSettings::default(),
            custom: None,
            user_presets: Vec::new(),
        }
    }
}

impl Settings {
    /// Clamp values that may have been edited by hand to what the engine
    /// accepts, and drop anything that is not a number.
    pub(crate) fn sanitized(mut self) -> Self {
        for gain in self.eq.iter_mut() {
            *gain = if gain.is_finite() {
                gain.clamp(-12.0, 12.0)
            } else {
                0.0
            };
        }
        for (name, value) in self.effects.iter() {
            let value = if value.is_finite() {
                value.clamp(0.0, 100.0)
            } else {
                0.0
            };
            self.effects.set(name, value);
        }
        self.output_device = self.output_device.filter(|d| !d.is_empty());
        self.output_devices = std::mem::take(&mut self.output_devices)
            .into_iter()
            .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
            .take(32)
            .collect();
        self.custom = self.custom.map(Sound::sanitized);
        let mut seen = std::collections::HashSet::new();
        self.user_presets = std::mem::take(&mut self.user_presets)
            .into_iter()
            .filter_map(|p| {
                let name = preset_name(&p.name).ok()?;
                seen.insert(name.clone()).then(|| UserPreset {
                    name,
                    sound: p.sound.sanitized(),
                })
            })
            .take(MAX_USER_PRESETS)
            .collect();
        self.preset = clean_preset(Some(self.preset));
        self.ui = self.ui.cleaned();
        self
    }
}

/// Marks an exported file so an unrelated JSON file is rejected on import.
const EXPORT_FORMAT: &str = "cjc-tune-config";
const EXPORT_VERSION: u32 = 1;
/// A preset name is display text only: keep it short and printable, or fall
/// back to "Custom".
pub fn clean_preset(preset: Option<String>) -> String {
    preset
        .filter(|p| !p.is_empty() && p.len() <= 64 && !p.chars().any(char::is_control))
        .unwrap_or_else(|| "Custom".into())
}

/// Write an exported file without ever leaving a half-written one behind:
/// the text goes to a new sibling file first and replaces the target only
/// once it is completely on disk.
pub fn write_export(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?
        .to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Error codes the page translates (see `src/i18n.js`).
pub const ERR_NOT_CONFIG: &str = "error.not-config";
pub const ERR_NEWER: &str = "error.newer";
/// A settings file is well under 2 KB; anything far bigger is not one.
pub const MAX_IMPORT_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
struct ExportFile {
    format: String,
    version: u32,
    settings: Settings,
}

/// The settings as a shareable file. The output device is left out: device
/// names belong to one machine and would not match on another.
pub fn export_json(settings: &Settings) -> String {
    let file = ExportFile {
        format: EXPORT_FORMAT.into(),
        version: EXPORT_VERSION,
        settings: Settings {
            output_device: None,
            output_devices: BTreeMap::new(),
            ..settings.clone()
        },
    };
    serde_json::to_string_pretty(&file).expect("settings always serialize")
}

/// Read a file written by [`export_json`]. Values are clamped like a hand-edited
/// settings file; the output device is never taken from the file.
pub fn import_json(text: &str) -> Result<Settings, String> {
    let file: ExportFile = serde_json::from_str(text).map_err(|_| ERR_NOT_CONFIG.to_string())?;
    // Files exported by FXSound for Linux share the layout and import as-is.
    if file.format != EXPORT_FORMAT && file.format != "fxsound-linux-config" {
        return Err(ERR_NOT_CONFIG.into());
    }
    if file.version > EXPORT_VERSION {
        return Err(ERR_NEWER.into());
    }
    Ok(Settings {
        output_device: None,
        output_devices: BTreeMap::new(),
        ..file.settings.sanitized()
    })
}

pub struct SettingsStore {
    path: Option<PathBuf>,
    /// `None` until the first launch has saved anything.
    current: Arc<Mutex<Option<Settings>>>,
    save: Mutex<Option<Sender<()>>>,
    /// The background writer, joined by `flush` so the two never write at once.
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl SettingsStore {
    /// Load settings from `path` (if any) and start the background writer.
    pub fn open(path: Option<PathBuf>) -> Self {
        let loaded = path
            .as_deref()
            .and_then(|p| match std::fs::read_to_string(p) {
                Ok(text) => match serde_json::from_str::<Settings>(&text) {
                    Ok(settings) => Some(settings.sanitized()),
                    Err(e) => {
                        log::warn!("Ignoring unreadable settings file {}: {e}", p.display());
                        None
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    log::warn!("Could not read settings file {}: {e}", p.display());
                    None
                }
            });

        let current = Arc::new(Mutex::new(loaded));
        let mut writer = None;
        let save = path.clone().map(|path| {
            let (tx, rx) = mpsc::channel::<()>();
            let current = Arc::clone(&current);
            let handle = std::thread::Builder::new()
                .name("cjctune-settings".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        // Let a burst of changes settle, then write once.
                        loop {
                            match rx.recv_timeout(SAVE_DELAY) {
                                Ok(()) => continue,
                                Err(RecvTimeoutError::Timeout) => break,
                                Err(RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        write(&path, &current);
                    }
                })
                .expect("failed to spawn the settings writer");
            writer = Some(handle);
            tx
        });

        Self {
            path,
            current,
            save: Mutex::new(save),
            writer: Mutex::new(writer),
        }
    }

    pub fn get(&self) -> Option<Settings> {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Change the settings and schedule a save.
    pub fn update(&self, change: impl FnOnce(&mut Settings)) {
        {
            let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
            let mut next = current.clone().unwrap_or_default();
            change(&mut next);
            if current.as_ref() == Some(&next) {
                return;
            }
            *current = Some(next);
        }
        if let Some(save) = self.save.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = save.send(());
        }
    }

    /// Stop the background writer, wait for it, then write once more. Call on
    /// exit.
    ///
    /// Waiting matters: dropping the sender wakes the writer, which saves on
    /// its way out. Writing here at the same moment raced it on the same
    /// temporary file, and the rename could publish a half-written file — a
    /// settings file that came back empty after closing the app.
    pub fn flush(&self) {
        self.save.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(writer) = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = writer.join();
        }
        if let Some(path) = &self.path {
            write(path, &self.current);
        }
    }
}

/// Atomically replace the settings file, so a crash mid-write can never
/// leave it truncated.
fn write(path: &PathBuf, current: &Mutex<Option<Settings>>) {
    let Some(settings) = current.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(&settings).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        log::warn!("Could not save settings to {}: {e}", path.display());
    }
}

/// Settings file of the app CJC Tune grew out of (FXSound for Linux). On the
/// first launch its EQ, effects and output carry over, so switching apps does
/// not mean tuning the sound again.
pub const LEGACY_IDENTIFIER: &str = "com.fxsound.linux";

/// Copy `legacy` to `target` when `target` does not exist yet. Never
/// overwrites, never touches the old file, and only takes a file that parses.
pub fn adopt_legacy(target: &Path, legacy: &Path) -> bool {
    if target.exists() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(legacy) else {
        return false;
    };
    if serde_json::from_str::<Settings>(&text).is_err() {
        log::warn!(
            "Ignoring unreadable legacy settings at {}",
            legacy.display()
        );
        return false;
    }
    let copied = target
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(target, text));
    match copied {
        Ok(()) => {
            log::info!("Carried settings over from {}", legacy.display());
            true
        }
        Err(e) => {
            log::warn!("Could not carry the legacy settings over: {e}");
            false
        }
    }
}

/// Stable per-machine key so portable OS installs (e.g. Linux To Go booting
/// the same disk on different PCs) remember one preferred output device per PC.
///
/// Built from hardware identifiers readable without root (built-in PCI network
/// MACs + CPU model + non-placeholder DMI strings), falling back to
/// `/etc/machine-id` or hostname when none of those exist.
pub fn machine_key() -> String {
    let nics = pci_nic_macs();
    let cpu = cpu_model_name();
    let dmi = dmi_hardware_tokens();
    let dmi_refs: Vec<&str> = dmi.iter().map(String::as_str).collect();
    let fallback = read_trimmed("/etc/machine-id").or_else(|| read_trimmed("/etc/hostname"));
    machine_key_from(&nics, cpu.as_deref(), &dmi_refs, fallback.as_deref())
}

fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn pci_nic_macs() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut macs = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(device) = std::fs::canonicalize(dir.join("device")) else {
            continue;
        };
        let dev_str = device.to_string_lossy();
        // Only built-in PCI network controllers — ignore USB dongles and virtual links.
        if !dev_str.contains("/pci") || dev_str.contains("/usb") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(dir.join("address")) else {
            continue;
        };
        let hex: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if hex.len() == 12 && hex != "000000000000" {
            macs.push(hex);
        }
    }
    macs.sort();
    macs.dedup();
    macs
}

fn cpu_model_name() -> Option<String> {
    let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    text.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.trim().eq_ignore_ascii_case("model name") {
            let v = v.trim();
            (!v.is_empty()).then(|| v.to_string())
        } else {
            None
        }
    })
}

fn dmi_hardware_tokens() -> Vec<String> {
    let mut out = Vec::new();
    for file in [
        "/sys/class/dmi/id/board_vendor",
        "/sys/class/dmi/id/board_name",
        "/sys/class/dmi/id/product_name",
    ] {
        if let Some(val) = read_trimmed(file) {
            if !is_dmi_placeholder(&val) {
                out.push(val);
            }
        }
    }
    out
}

fn is_dmi_placeholder(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    low.is_empty()
        || low.contains("default string")
        || low.contains("to be filled")
        || low.contains("not specified")
        || low.contains("system product name")
        || low == "none"
        || low == "o.e.m."
        || low == "oem"
}

fn slugify(s: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn machine_key_from(
    nics: &[String],
    cpu: Option<&str>,
    dmi: &[&str],
    fallback: Option<&str>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(c) = cpu {
        let cleaned = c
            .replace("(R)", "")
            .replace("(TM)", "")
            .replace("(tm)", "")
            .replace("with Radeon Graphics", "");
        let slug = slugify(&cleaned, 32);
        if !slug.is_empty() {
            parts.push(slug);
        }
    }
    if let Some(first_nic) = nics.first() {
        let slug = slugify(first_nic, 16);
        if !slug.is_empty() {
            parts.push(slug);
        }
    } else {
        for item in dmi {
            if !is_dmi_placeholder(item) {
                let slug = slugify(item, 20);
                if !slug.is_empty() && !parts.contains(&slug) {
                    parts.push(slug);
                }
            }
        }
    }
    if parts.is_empty() {
        if let Some(fb) = fallback {
            let slug = slugify(fb, 32);
            if !slug.is_empty() {
                parts.push(slug);
            }
        }
    }
    let joined = parts.join("-");
    let trimmed = slugify(&joined, 64);
    if trimmed.is_empty() {
        "default".into()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cjctune-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("settings.json")
    }

    #[test]
    fn round_trips_through_disk() {
        let path = temp_path("roundtrip");
        let store = SettingsStore::open(Some(path.clone()));
        assert_eq!(store.get(), None, "first launch has no settings");
        store.update(|s| {
            s.preset = "Bass Boost".into();
            s.eq[0] = 8.0;
            s.effects.set("bass", 90.0);
            s.powered = false;
            s.output_device = Some("alsa_output.usb".into());
        });
        store.flush();

        let reopened = SettingsStore::open(Some(path.clone())).get().unwrap();
        assert_eq!(reopened.preset, "Bass Boost");
        assert_eq!(reopened.eq[0], 8.0);
        assert_eq!(reopened.effects.bass, 90.0);
        assert!(!reopened.powered);
        assert_eq!(reopened.output_device.as_deref(), Some("alsa_output.usb"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn hand_edited_values_are_clamped_and_unknown_keys_ignored() {
        let path = temp_path("sanitize");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"eq":[99,-99,0,0,0,0,0,0,0,0],"effects":{"bass":250},"output_device":"","future_key":1}"#,
        )
        .unwrap();
        let s = SettingsStore::open(Some(path.clone())).get().unwrap();
        assert_eq!(s.eq[0], 12.0);
        assert_eq!(s.eq[1], -12.0);
        assert_eq!(s.effects.bass, 100.0);
        assert_eq!(s.output_device, None);
        assert!(s.powered, "missing keys take their defaults");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_file_is_ignored() {
        let path = temp_path("corrupt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(SettingsStore::open(Some(path.clone())).get(), None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

#[cfg(test)]
mod export_tests {
    use super::*;

    fn sample() -> Settings {
        let mut s = Settings {
            preset: "Bass Boost".into(),
            output_device: Some("alsa_output.usb-headset".into()),
            ..Settings::default()
        };
        s.eq[0] = 6.5;
        s.effects.bass = 80.0;
        s.ui.visualizer = false;
        s.ui.render_mode = RenderMode::Software;
        s.ui.language = "pt".into();
        s
    }

    #[test]
    fn export_then_import_keeps_everything_but_the_device() {
        let back = import_json(&export_json(&sample())).unwrap();
        assert_eq!(
            back,
            Settings {
                output_device: None,
                ..sample()
            }
        );
    }

    #[test]
    fn import_rejects_files_that_are_not_ours() {
        assert!(import_json("{\"eq\":[1,2,3]}").is_err());
        assert!(import_json("not json").is_err());
        let foreign = export_json(&sample()).replace(EXPORT_FORMAT, "something-else");
        assert!(import_json(&foreign).is_err());
    }

    #[test]
    fn import_refuses_a_newer_format() {
        let newer = export_json(&sample()).replace("\"version\": 1", "\"version\": 99");
        assert!(import_json(&newer).unwrap_err().contains("newer"));
    }

    #[test]
    fn import_clamps_out_of_range_values() {
        let wild = export_json(&sample()).replace("6.5", "400.0");
        assert_eq!(import_json(&wild).unwrap().eq[0], 12.0);
    }

    #[test]
    fn import_cleans_the_preset_name() {
        let long = "x".repeat(200);
        let file = export_json(&sample()).replace("Bass Boost", &long);
        assert_eq!(import_json(&file).unwrap().preset, "Custom");
        let file = export_json(&sample()).replace("Bass Boost", "bad\\u0007name");
        assert_eq!(import_json(&file).unwrap().preset, "Custom");
        assert_eq!(
            import_json(&export_json(&sample())).unwrap().preset,
            "Bass Boost"
        );
    }

    #[test]
    fn export_replaces_the_file_only_when_complete() {
        let dir = std::env::temp_dir().join(format!("cjctune-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("cjc-tune-config.json");
        std::fs::write(&target, "old").unwrap();
        write_export(&target, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        // Only the target remains: the temporary file was renamed away.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A failed write (missing directory) leaves nothing behind.
        assert!(write_export(&dir.join("missing").join("x.json"), "y").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_language_falls_back_to_automatic() {
        let file = export_json(&sample()).replace("\"pt\"", "\"klingon\"");
        assert_eq!(import_json(&file).unwrap().ui.language, "auto");
    }

    #[test]
    fn settings_saved_before_ui_options_load_with_defaults() {
        let old = r#"{"powered":true,"preset":"Music","eq":[0,0,0,0,0,0,0,0,0,0],
                      "effects":{"bass":10},"output_device":null}"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.ui, UiSettings::default());
        assert_eq!(s.effects.bass, 10.0);
    }

    #[test]
    fn legacy_settings_are_adopted_once_and_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("cjctune-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let legacy = dir.join("old/settings.json");
        let target = dir.join("new/settings.json");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();

        // Nothing to adopt.
        assert!(!adopt_legacy(&target, &legacy));

        // Garbage is left alone.
        std::fs::write(&legacy, "not json").unwrap();
        assert!(!adopt_legacy(&target, &legacy));
        assert!(!target.exists());

        let mut old = Settings::default();
        old.eq[0] = 6.0;
        std::fs::write(&legacy, serde_json::to_string(&old).unwrap()).unwrap();
        assert!(adopt_legacy(&target, &legacy));
        let got: Settings =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(got.eq[0], 6.0);

        // Once there is a file of its own, the old one is never copied again.
        old.eq[0] = -3.0;
        std::fs::write(&legacy, serde_json::to_string(&old).unwrap()).unwrap();
        assert!(!adopt_legacy(&target, &legacy));
        let got: Settings =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(got.eq[0], 6.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_theme_and_accent_fall_back_to_defaults() {
        let ui = UiSettings {
            theme: "neon".into(),
            accent: "rainbow".into(),
            ..UiSettings::default()
        }
        .cleaned();
        assert_eq!((ui.theme.as_str(), ui.accent.as_str()), ("auto", "blue"));
        let ui = UiSettings {
            theme: "dark".into(),
            accent: "green".into(),
            ..UiSettings::default()
        }
        .cleaned();
        assert_eq!((ui.theme.as_str(), ui.accent.as_str()), ("dark", "green"));
    }

    #[test]
    fn user_presets_save_replace_and_delete() {
        let mut s = Settings::default();
        s.eq[0] = 6.0;
        s.save_user_preset("  Meu grave  ").unwrap();
        assert_eq!(s.preset, "Meu grave");
        assert_eq!(s.user_presets.len(), 1);
        s.eq[0] = 9.0;
        s.save_user_preset("Meu grave").unwrap();
        assert_eq!(s.user_presets.len(), 1, "same name replaces");
        assert_eq!(s.user_presets[0].sound.eq[0], 9.0);
        assert_eq!(s.save_user_preset("music"), Err(ERR_PRESET_RESERVED));
        assert_eq!(s.save_user_preset("   "), Err(ERR_PRESET_NAME));
        assert_eq!(s.save_user_preset(&"x".repeat(41)), Err(ERR_PRESET_NAME));
        s.delete_user_preset("Meu grave");
        assert!(s.user_presets.is_empty());
        assert_eq!(s.preset, "Custom");
        assert_eq!(
            s.custom.as_ref().unwrap().eq[0],
            9.0,
            "the sound stays as Custom"
        );
    }

    #[test]
    fn user_presets_round_trip_and_bad_ones_are_dropped() {
        let mut s = Settings::default();
        s.eq[1] = 3.0;
        s.save_user_preset("A").unwrap();
        s.user_presets.push(UserPreset {
            name: "A".into(),
            ..Default::default()
        });
        s.user_presets.push(UserPreset {
            name: "Flat".into(),
            ..Default::default()
        });
        let mut bad = UserPreset {
            name: "Alto".into(),
            ..Default::default()
        };
        bad.sound.eq[2] = 99.0;
        s.user_presets.push(bad);
        let back = import_json(&export_json(&s)).unwrap();
        let names: Vec<_> = back.user_presets.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["A", "Alto"],
            "duplicates and reserved names are dropped"
        );
        assert_eq!(back.user_presets[0].sound.eq[1], 3.0);
        assert_eq!(back.user_presets[1].sound.eq[2], 12.0, "clamped");
    }

    #[test]
    fn output_devices_are_remembered_per_machine_and_migrate_legacy() {
        let mut s = Settings {
            output_device: Some("alsa_output.legacy".into()),
            ..Settings::default()
        };
        // First time on PC A: falls back to legacy output_device.
        assert_eq!(s.output_for_machine("pc-a").as_deref(), Some("alsa_output.legacy"));

        // Pick Jieli Composite on PC A and Jieli Audio Device on PC B.
        s.set_output_for_machine("pc-a", Some("alsa_output.jieli_composite".into()));
        s.set_output_for_machine("pc-b", Some("alsa_output.jieli_audio".into()));

        assert_eq!(
            s.output_for_machine("pc-a").as_deref(),
            Some("alsa_output.jieli_composite")
        );
        assert_eq!(
            s.output_for_machine("pc-b").as_deref(),
            Some("alsa_output.jieli_audio")
        );

        // Clearing PC B to Automatic leaves PC A untouched.
        s.set_output_for_machine("pc-b", None);
        assert_eq!(
            s.output_for_machine("pc-a").as_deref(),
            Some("alsa_output.jieli_composite")
        );
        assert_eq!(s.output_for_machine("pc-b"), None);

        // Export/import never leaks per-machine device names.
        let round = import_json(&export_json(&s)).unwrap();
        assert!(round.output_devices.is_empty());
        assert_eq!(round.output_device, None);
    }

    #[test]
    fn machine_key_distinguishes_linux_to_go_pcs_and_skips_placeholders() {
        let work_pc = machine_key_from(
            &["00e04cc3046d".into()],
            Some("AMD Ryzen 7 5700G with Radeon Graphics"),
            &["Default string", "Default string"],
            Some("same-machine-id"),
        );
        let home_pc = machine_key_from(
            &["aabbccddeeff".into()],
            Some("Intel(R) Core(TM) i5-9400F CPU @ 2.90GHz"),
            &["ASUSTeK", "PRIME H310M-E"],
            Some("same-machine-id"),
        );
        assert_ne!(work_pc, home_pc);
        assert!(work_pc.contains("ryzen-7-5700g"));
        assert!(work_pc.contains("00e04cc3046d"));
        assert!(home_pc.contains("i5-9400f"));
        assert!(home_pc.contains("aabbccddeeff"));
        assert!(!machine_key().is_empty());
    }
}
