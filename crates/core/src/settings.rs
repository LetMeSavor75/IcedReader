//! Reader settings (`data/settings.json`) and the four font-slot registry.
//!
//! Custom fonts are active only when `useOriginalFonts` is false **and**
//! every slot (serif/sans/mono/cjk) is registered and the file is present.
//! Missing any slot → no override. Files on disk that are not in this
//! registry are ignored.
//!
//! Fonts are a plain key-value map: slot → file name in `data/fonts/`.
//! Uploaded files keep their original name; nothing is renamed to `serif.ttf`.
//! Older settings stored `{ file, originalName, familyName }` objects and are
//! migrated on open (preferring the original file name).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fonts::{font_family_name_from_path, sniff_font};
use crate::CoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FontSlot {
    Serif,
    Sans,
    Mono,
    Cjk,
}

impl FontSlot {
    pub const ALL: [FontSlot; 4] = [Self::Serif, Self::Sans, Self::Mono, Self::Cjk];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serif => "serif",
            Self::Sans => "sans",
            Self::Mono => "mono",
            Self::Cjk => "cjk",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "serif" => Some(Self::Serif),
            "sans" => Some(Self::Sans),
            "mono" => Some(Self::Mono),
            "cjk" => Some(Self::Cjk),
            _ => None,
        }
    }
}

/// One slot as sent to the UI: the stored file name plus its derived actual
/// family name (read from the font's `name` table on demand, never persisted).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FontFile {
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FontSlotsView {
    pub serif: Option<FontFile>,
    pub sans: Option<FontFile>,
    pub mono: Option<FontFile>,
    pub cjk: Option<FontFile>,
}

impl FontSlotsView {
    pub fn set(&mut self, slot: FontSlot, file: Option<FontFile>) {
        match slot {
            FontSlot::Serif => self.serif = file,
            FontSlot::Sans => self.sans = file,
            FontSlot::Mono => self.mono = file,
            FontSlot::Cjk => self.cjk = file,
        }
    }
}

/// Persisted slot → actual file name in `data/fonts/`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FontSlots {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serif: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sans: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mono: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cjk: Option<String>,
}

impl FontSlots {
    pub fn get(&self, slot: FontSlot) -> Option<&str> {
        match slot {
            FontSlot::Serif => self.serif.as_deref(),
            FontSlot::Sans => self.sans.as_deref(),
            FontSlot::Mono => self.mono.as_deref(),
            FontSlot::Cjk => self.cjk.as_deref(),
        }
    }

    pub fn set(&mut self, slot: FontSlot, file: Option<String>) {
        match slot {
            FontSlot::Serif => self.serif = file,
            FontSlot::Sans => self.sans = file,
            FontSlot::Mono => self.mono = file,
            FontSlot::Cjk => self.cjk = file,
        }
    }
}

pub const FONT_SCALE_MIN: u32 = 80;
pub const FONT_SCALE_MAX: u32 = 160;
pub const FONT_SCALE_STEP: u32 = 10;
pub const FONT_SCALE_DEFAULT: u32 = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReaderSettings {
    #[serde(default = "default_use_original")]
    pub use_original_fonts: bool,
    #[serde(default)]
    pub fonts: FontSlots,
    #[serde(default = "default_font_scale")]
    pub font_scale: u32,
}

fn default_use_original() -> bool {
    true
}

fn default_font_scale() -> u32 {
    FONT_SCALE_DEFAULT
}

pub fn clamp_font_scale(value: u32) -> u32 {
    let v = value.clamp(FONT_SCALE_MIN, FONT_SCALE_MAX);
    let steps = (v - FONT_SCALE_MIN) / FONT_SCALE_STEP;
    FONT_SCALE_MIN + steps * FONT_SCALE_STEP
}

impl Default for ReaderSettings {
    fn default() -> Self {
        Self {
            use_original_fonts: true,
            fonts: FontSlots::default(),
            font_scale: FONT_SCALE_DEFAULT,
        }
    }
}

/// On-disk shape for migration: a slot value may be a plain file name (new)
/// or the legacy `{ file, originalName, familyName }` object.
#[derive(Deserialize)]
#[serde(untagged)]
enum SlotOnDisk {
    Name(String),
    Legacy(LegacyFontFile),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyFontFile {
    #[serde(default)]
    file: String,
    #[serde(default)]
    original_name: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct FontSlotsOnDisk {
    #[serde(default)]
    serif: Option<SlotOnDisk>,
    #[serde(default)]
    sans: Option<SlotOnDisk>,
    #[serde(default)]
    mono: Option<SlotOnDisk>,
    #[serde(default)]
    cjk: Option<SlotOnDisk>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReaderSettingsOnDisk {
    #[serde(default = "default_use_original")]
    use_original_fonts: bool,
    #[serde(default)]
    fonts: FontSlotsOnDisk,
    #[serde(default = "default_font_scale")]
    font_scale: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FontSettingsView {
    pub use_original_fonts: bool,
    pub fonts: FontSlotsView,
    pub missing_slots: Vec<FontSlot>,
    pub custom_fonts_active: bool,
    pub font_scale: u32,
}

#[derive(Debug, Default)]
pub struct SettingsStore {
    path: Option<PathBuf>,
    fonts_dir: PathBuf,
    data: ReaderSettings,
}

impl SettingsStore {
    pub fn in_memory(fonts_dir: PathBuf) -> Self {
        Self {
            path: None,
            fonts_dir,
            data: ReaderSettings::default(),
        }
    }

    pub fn open(path: PathBuf, fonts_dir: PathBuf) -> Result<Self, CoreError> {
        let mut migrated = false;
        let data = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ReaderSettingsOnDisk>(&bytes).ok())
            .map(|disk| {
                let (fonts, changed) = migrate_fonts(disk.fonts, &fonts_dir);
                migrated = changed;
                ReaderSettings {
                    use_original_fonts: disk.use_original_fonts,
                    fonts,
                    font_scale: disk.font_scale,
                }
            })
            .unwrap_or_default();
        let store = Self {
            path: Some(path),
            fonts_dir,
            data,
        };
        if migrated {
            let _ = store.persist();
        }
        Ok(store)
    }

    pub fn fonts_dir(&self) -> &Path {
        &self.fonts_dir
    }

    pub fn font_name(&self, slot: FontSlot) -> Option<&str> {
        self.data.fonts.get(slot)
    }

    pub fn font_path(&self, slot: FontSlot) -> Option<PathBuf> {
        let name = self.font_name(slot)?;
        if !is_plain_file_name(name) {
            return None;
        }
        let path = self.fonts_dir.join(name);
        path.is_file().then_some(path)
    }

    pub fn view(&self) -> FontSettingsView {
        let missing = self.missing_slots();
        FontSettingsView {
            use_original_fonts: self.data.use_original_fonts,
            fonts: self.fonts_view(),
            custom_fonts_active: !self.data.use_original_fonts && missing.is_empty(),
            missing_slots: missing,
            font_scale: clamp_font_scale(self.data.font_scale),
        }
    }

    fn fonts_view(&self) -> FontSlotsView {
        let mut out = FontSlotsView::default();
        for slot in FontSlot::ALL {
            let file = self.data.fonts.get(slot).map(|name| FontFile {
                file: name.to_string(),
                family_name: self
                    .font_path(slot)
                    .and_then(|path| font_family_name_from_path(&path)),
            });
            out.set(slot, file);
        }
        out
    }

    pub fn custom_fonts_active(&self) -> bool {
        !self.data.use_original_fonts && self.missing_slots().is_empty()
    }

    pub fn missing_slots(&self) -> Vec<FontSlot> {
        FontSlot::ALL
            .iter()
            .copied()
            .filter(|slot| !self.slot_ready(*slot))
            .collect()
    }

    pub fn slot_ready(&self, slot: FontSlot) -> bool {
        let Some(path) = self.font_path(slot) else {
            return false;
        };
        let mut header = [0u8; 4];
        let Ok(mut f) = fs::File::open(&path) else {
            return false;
        };
        f.read_exact(&mut header).is_ok() && sniff_font(&header).is_some()
    }

    pub fn set_use_original_fonts(&mut self, value: bool) -> Result<(), CoreError> {
        self.data.use_original_fonts = value;
        self.persist()
    }

    pub fn set_font_scale(&mut self, value: u32) -> Result<(), CoreError> {
        self.data.font_scale = clamp_font_scale(value);
        self.persist()
    }

    pub fn set_font(&mut self, slot: FontSlot, file: String) -> Result<(), CoreError> {
        self.data.fonts.set(slot, Some(file));
        self.persist()
    }

    pub fn clear_font(&mut self, slot: FontSlot) -> Result<(), CoreError> {
        self.data.fonts.set(slot, None);
        self.persist()
    }

    fn persist(&self) -> Result<(), CoreError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| CoreError::msg(e.to_string()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let data =
            serde_json::to_vec_pretty(&self.data).map_err(|e| CoreError::msg(e.to_string()))?;
        fs::write(&tmp, data).map_err(|e| CoreError::msg(e.to_string()))?;
        fs::rename(&tmp, path).map_err(|e| CoreError::msg(e.to_string()))?;
        Ok(())
    }
}

fn is_plain_file_name(name: &str) -> bool {
    !name.trim().is_empty() && Path::new(name).components().count() == 1
}

/// Convert legacy font entries into the key-value map. Keeps the original
/// file name when that file exists; otherwise renames the legacy slot-named
/// copy (`serif.ttf` → actual name) so nothing has to be re-uploaded.
fn migrate_fonts(slots: FontSlotsOnDisk, fonts_dir: &Path) -> (FontSlots, bool) {
    let entries = [
        (FontSlot::Serif, slots.serif),
        (FontSlot::Sans, slots.sans),
        (FontSlot::Mono, slots.mono),
        (FontSlot::Cjk, slots.cjk),
    ];
    let mut out = FontSlots::default();
    let mut changed = false;
    let mut legacy_old = Vec::new();
    for (slot, entry) in entries {
        match entry {
            None => {}
            Some(SlotOnDisk::Name(name)) => {
                if !name.is_empty() {
                    out.set(slot, Some(name));
                }
            }
            Some(SlotOnDisk::Legacy(legacy)) => {
                changed = true;
                let old = legacy.file;
                let orig = if legacy.original_name.trim().is_empty() {
                    old.clone()
                } else {
                    legacy.original_name
                };
                let final_name = if !orig.is_empty() && fonts_dir.join(&orig).is_file() {
                    orig
                } else if !old.is_empty() && fonts_dir.join(&old).is_file() {
                    if !orig.is_empty() && orig != old && !fonts_dir.join(&orig).exists() {
                        if fs::rename(fonts_dir.join(&old), fonts_dir.join(&orig)).is_ok() {
                            orig
                        } else {
                            old.clone()
                        }
                    } else {
                        old.clone()
                    }
                } else if !orig.is_empty() {
                    orig
                } else {
                    old.clone()
                };
                if !final_name.is_empty() {
                    out.set(slot, Some(final_name));
                }
                if !old.is_empty() {
                    legacy_old.push(old);
                }
            }
        }
    }
    for old in legacy_old {
        if !is_plain_file_name(&old) {
            continue;
        }
        let still_used = FontSlot::ALL
            .iter()
            .any(|slot| out.get(*slot) == Some(old.as_str()));
        if !still_used {
            let _ = fs::remove_file(fonts_dir.join(old));
        }
    }
    (out, changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ttf_bytes() -> Vec<u8> {
        let mut b = b"\0\x01\0\0".to_vec();
        b.extend_from_slice(&[0u8; 16]);
        b
    }

    fn write_slot(dir: &Path, slot: FontSlot) {
        fs::write(dir.join(format!("{}.ttf", slot.as_str())), ttf_bytes()).unwrap();
    }

    #[test]
    fn default_uses_original_fonts() {
        let dir = std::env::temp_dir().join("icedreader-settings-default");
        let _ = fs::create_dir_all(&dir);
        let store = SettingsStore::in_memory(dir);
        assert!(store.view().use_original_fonts);
        assert!(!store.custom_fonts_active());
        assert_eq!(store.missing_slots().len(), 4);
    }

    #[test]
    fn custom_active_only_when_toggle_off_and_all_slots_valid() {
        let root = std::env::temp_dir().join("icedreader-settings-complete");
        let _ = fs::remove_dir_all(&root);
        let fonts = root.join("fonts");
        fs::create_dir_all(&fonts).unwrap();
        let path = root.join("settings.json");
        let mut store = SettingsStore::open(path, fonts.clone()).unwrap();
        store.set_use_original_fonts(false).unwrap();
        assert!(!store.custom_fonts_active());

        for slot in FontSlot::ALL {
            write_slot(&fonts, slot);
            store
                .set_font(slot, format!("{}.ttf", slot.as_str()))
                .unwrap();
        }
        assert!(store.custom_fonts_active());
        assert!(store.missing_slots().is_empty());

        fs::remove_file(fonts.join("cjk.ttf")).unwrap();
        assert!(!store.custom_fonts_active());
        assert_eq!(store.missing_slots(), vec![FontSlot::Cjk]);
    }

    #[test]
    fn roundtrip_persists_intent_with_incomplete_fonts() {
        let root = std::env::temp_dir().join("icedreader-settings-roundtrip");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        let fonts = root.join("fonts");
        fs::create_dir_all(&fonts).unwrap();
        let mut store = SettingsStore::open(path.clone(), fonts.clone()).unwrap();
        store.set_use_original_fonts(false).unwrap();
        store
            .set_font(FontSlot::Serif, "MySerif.ttf".into())
            .unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"serif\": \"MySerif.ttf\""), "{raw}");

        let reloaded = SettingsStore::open(path, fonts).unwrap();
        let view = reloaded.view();
        assert!(!view.use_original_fonts);
        assert!(!view.custom_fonts_active);
        assert_eq!(
            view.fonts.serif.as_ref().map(|f| f.file.as_str()),
            Some("MySerif.ttf")
        );
        assert_eq!(view.font_scale, FONT_SCALE_DEFAULT);
    }

    #[test]
    fn legacy_settings_migrate_to_key_value_and_keep_original_files() {
        let root = std::env::temp_dir().join("icedreader-settings-legacy");
        let _ = fs::remove_dir_all(&root);
        let fonts = root.join("fonts");
        fs::create_dir_all(&fonts).unwrap();
        fs::write(fonts.join("Real Name.ttf"), ttf_bytes()).unwrap();
        fs::write(
            root.join("settings.json"),
            r#"{
  "useOriginalFonts": false,
  "fonts": {
    "serif": {
      "file": "serif.ttf",
      "originalName": "Real Name.ttf",
      "familyName": "Real"
    }
  }
}"#,
        )
        .unwrap();
        let store = SettingsStore::open(root.join("settings.json"), fonts.clone()).unwrap();
        assert!(store.slot_ready(FontSlot::Serif));
        assert_eq!(
            store.missing_slots(),
            vec![FontSlot::Sans, FontSlot::Mono, FontSlot::Cjk]
        );
        assert_eq!(store.font_name(FontSlot::Serif), Some("Real Name.ttf"));
        assert_eq!(
            store.font_path(FontSlot::Serif),
            Some(fonts.join("Real Name.ttf"))
        );
        let raw = fs::read_to_string(root.join("settings.json")).unwrap();
        assert!(raw.contains("\"serif\": \"Real Name.ttf\""), "{raw}");
    }

    #[test]
    fn legacy_slot_named_file_is_renamed_to_original_name() {
        let root = std::env::temp_dir().join("icedreader-settings-legacy-slot");
        let _ = fs::remove_dir_all(&root);
        let fonts = root.join("fonts");
        fs::create_dir_all(&fonts).unwrap();
        fs::write(fonts.join("serif.ttf"), ttf_bytes()).unwrap();
        fs::write(
            root.join("settings.json"),
            r#"{
  "fonts": {
    "serif": { "file": "serif.ttf", "originalName": "My Serif.ttf" }
  }
}"#,
        )
        .unwrap();
        let store = SettingsStore::open(root.join("settings.json"), fonts.clone()).unwrap();
        assert_eq!(store.font_name(FontSlot::Serif), Some("My Serif.ttf"));
        assert!(fonts.join("My Serif.ttf").is_file());
        assert!(!fonts.join("serif.ttf").exists());
    }

    #[test]
    fn font_scale_clamps_and_persists() {
        assert_eq!(clamp_font_scale(50), 80);
        assert_eq!(clamp_font_scale(999), 160);
        assert_eq!(clamp_font_scale(115), 110);

        let root = std::env::temp_dir().join("icedreader-settings-scale");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        let fonts = root.join("fonts");
        fs::create_dir_all(&fonts).unwrap();
        fs::write(&path, r#"{"useOriginalFonts":true}"#).unwrap();
        let mut store = SettingsStore::open(path.clone(), fonts.clone()).unwrap();
        assert_eq!(store.view().font_scale, 100);
        store.set_font_scale(130).unwrap();
        let reloaded = SettingsStore::open(path, fonts).unwrap();
        assert_eq!(reloaded.view().font_scale, 130);
    }
}
