use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

use iced_reader_core::{
    apply_custom_fonts, rewrite_css_font_families, sniff_font, FontSlot, FontUrls, SettingsStore,
};

use crate::portable;
use crate::protocol;

const MAX_FONT_BYTES: u64 = 64 * 1024 * 1024;

pub fn urls(store: &SettingsStore) -> FontUrls {
    FontUrls {
        serif: slot_url(store, FontSlot::Serif),
        sans: slot_url(store, FontSlot::Sans),
        mono: slot_url(store, FontSlot::Mono),
        cjk: slot_url(store, FontSlot::Cjk),
    }
}

fn slot_url(store: &SettingsStore, slot: FontSlot) -> String {
    let mut url = protocol::font_url(slot.as_str());
    let Some(path) = store.font_path(slot) else {
        return url;
    };
    if let Ok(meta) = fs::metadata(&path) {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        url.push_str(&format!("?r={}-{}", meta.len(), mtime));
    }
    url
}

pub fn apply_html_if_active(html: String, settings: &SettingsStore) -> String {
    if settings.custom_fonts_active() {
        apply_custom_fonts(&html, &urls(settings))
    } else {
        html
    }
}

pub fn apply_css_if_active(css: Vec<u8>, settings: &SettingsStore) -> Vec<u8> {
    if !settings.custom_fonts_active() {
        return css;
    }
    match std::str::from_utf8(&css) {
        Ok(s) => rewrite_css_font_families(s).into_bytes(),
        Err(_) => css,
    }
}

pub fn copy_into_slot(
    slot: FontSlot,
    src: &Path,
    store: &SettingsStore,
) -> crate::error::Result<String> {
    portable::ensure_layout()?;
    let fonts_dir = portable::fonts_dir()?;

    let meta = fs::metadata(src)?;
    if !meta.is_file() {
        return Err("不是字体文件".into());
    }
    if meta.len() > MAX_FONT_BYTES {
        return Err("字体文件过大（超过 64MB）".into());
    }

    let mut header = [0u8; 4];
    fs::File::open(src).and_then(|mut f| f.read_exact(&mut header))?;
    let kind = sniff_font(&header).ok_or_else(|| "无法识别的字体文件".to_string())?;

    let old = store.font_name(slot).map(str::to_owned);
    let base = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("{}.{}", slot.as_str(), kind.extension()));
    let mut dest_name = base.clone();
    let mut n = 2u32;
    while !slot_can_use_name(slot, &dest_name, old.as_deref(), store, &fonts_dir) {
        dest_name = unique_name(&base, n);
        n += 1;
    }

    let dest = fonts_dir.join(&dest_name);
    let tmp = fonts_dir.join(format!(".{}.upload", slot.as_str()));
    fs::copy(src, &tmp)?;
    if dest.exists() {
        if let Err(err) = fs::remove_file(&dest) {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
    }
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Some(old_name) = old {
        if old_name != dest_name {
            let used_elsewhere = FontSlot::ALL
                .iter()
                .any(|s| *s != slot && store.font_name(*s) == Some(old_name.as_str()));
            if !used_elsewhere {
                remove_font_file(&old_name);
            }
        }
    }
    Ok(dest_name)
}

fn slot_can_use_name(
    slot: FontSlot,
    name: &str,
    old: Option<&str>,
    store: &SettingsStore,
    fonts_dir: &Path,
) -> bool {
    let used_by_other = FontSlot::ALL
        .iter()
        .any(|s| *s != slot && store.font_name(*s) == Some(name));
    if used_by_other {
        return false;
    }
    !fonts_dir.join(name).exists() || old == Some(name)
}

fn unique_name(base: &str, n: u32) -> String {
    let path = Path::new(base);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(base);
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem}-{n}.{ext}"),
        None => format!("{stem}-{n}"),
    }
}

pub fn remove_font_file(name: &str) {
    if name.trim().is_empty() || Path::new(name).components().count() != 1 {
        return;
    }
    if let Ok(dir) = portable::fonts_dir() {
        let _ = fs::remove_file(dir.join(name));
    }
}

pub fn read_slot_font(store: &SettingsStore, slot: FontSlot) -> Option<(Vec<u8>, &'static str)> {
    let path = store.font_path(slot)?;
    let data = fs::read(&path).ok()?;
    let mime = sniff_font(&data)?.mime();
    Some((data, mime))
}
