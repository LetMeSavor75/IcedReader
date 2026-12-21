//! Portable layout next to the exe: `{exe}/data/`. Never `%APPDATA%` or the
//! registry as primary storage. Debug and release each have their own `data/`.
//!
//! ```text
//! data/
//!   library/          *.epub / *.pdf, <文件名>.md（元数据 + 划线同文件）
//!   fonts/            serif/sans/mono/cjk + sniffed extension
//!   settings.json     阅读设置（含四槽登记）
//!   window.json       位置 / 大小 / 最大化（不含全屏）
//!   progress.json
//!   book-signals.json 指纹与质量（键=文件名，文件变才重算）
//!   webview/          WebView2 用户数据
//! ```
//!
//! 划线不再有单独的 `annotations.json`：每条划线的坐标就写在书的伴生 md 里
//! （见 `crates/core/src/annotations.rs` 与 `notes.rs`）。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Fallback extension when a source file name cannot be used verbatim. The
/// real extension always survives `safe_filename`; this is only for the
/// degenerate "no name at all" case.
const DEFAULT_BOOK_EXTENSION: &str = "epub";

pub fn exe_dir() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "executable has no parent"))
}

pub fn data_dir() -> io::Result<PathBuf> {
    Ok(exe_dir()?.join("data"))
}

pub fn library_dir() -> io::Result<PathBuf> {
    Ok(data_dir()?.join("library"))
}

pub fn progress_file() -> io::Result<PathBuf> {
    Ok(data_dir()?.join("progress.json"))
}

pub fn settings_file() -> io::Result<PathBuf> {
    Ok(data_dir()?.join("settings.json"))
}

/// Book signals cache (fingerprint + quality), keyed by file name.
pub fn signals_file() -> io::Result<PathBuf> {
    Ok(data_dir()?.join("book-signals.json"))
}

pub fn window_file() -> io::Result<PathBuf> {
    Ok(data_dir()?.join("window.json"))
}

pub fn fonts_dir() -> io::Result<PathBuf> {
    Ok(data_dir()?.join("fonts"))
}

pub fn webview_dir() -> io::Result<PathBuf> {
    Ok(data_dir()?.join("webview"))
}

pub fn ensure_layout() -> io::Result<PathBuf> {
    fs::create_dir_all(library_dir()?)?;
    fs::create_dir_all(webview_dir()?)?;
    fs::create_dir_all(fonts_dir()?)?;
    data_dir()
}

/// WebView2 reads this before the first webview is created (Windows).
pub fn prepare_webview_env() {
    if ensure_layout().is_ok() {
        if let Ok(dir) = webview_dir() {
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", dir);
        }
    }
}

pub fn import_book(src: &Path) -> io::Result<PathBuf> {
    ensure_layout()?;
    import_book_to(src, &library_dir()?)
}

pub fn import_book_to(src: &Path, library: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(library)?;
    let src_n = normalize_path(src);
    let lib_n = normalize_path(library);
    if src_n.starts_with(&lib_n) {
        return Ok(src_n);
    }
    if !src_n.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("不是文件：{}", src.display()),
        ));
    }
    let name = src
        .file_name()
        .map(|n| safe_filename(&n.to_string_lossy()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("book.{DEFAULT_BOOK_EXTENSION}"));
    let dest = lib_n.join(&name);
    if dest.exists() {
        if dest.is_file() {
            // On case-insensitive NTFS the existing entry may differ only in
            // case (`DEMO.EPUB` imported over `demo.epub`). Return the real
            // on-disk name so signal-cache keys match the shelf listing.
            if let Ok(read) = fs::read_dir(&lib_n) {
                if let Some(actual) = read.filter_map(|e| e.ok()).find_map(|e| {
                    let entry_name = e.file_name();
                    entry_name
                        .to_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&name))
                        .then(|| e.path())
                }) {
                    return Ok(actual);
                }
            }
            return Ok(dest);
        }
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("书库中已有同名目录：{}", dest.display()),
        ));
    }
    // Copy to a unique sibling first: an interrupted copy must never leave a
    // truncated file under the destination name that a later import reuses.
    let tmp = iced_reader_core::temp_sibling_path(&dest);
    if let Err(err) = fs::copy(&src_n, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(dest)
}

fn safe_filename(name: &str) -> String {
    let trimmed = name.trim().trim_start_matches('.');
    let mapped: String = trimmed
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if mapped.is_empty() {
        format!("book.{DEFAULT_BOOK_EXTENSION}")
    } else if crate::library::is_reserved_windows_name(&mapped) {
        format!("_{mapped}")
    } else {
        mapped
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = canon.to_string_lossy();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_into_library_and_skips_when_already_there() {
        let root = std::env::temp_dir().join("icedreader-import-test");
        let lib = root.join("library");
        let src_dir = root.join("src");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("demo.epub");
        fs::write(&src, b"epub-bytes").unwrap();

        let copied = import_book_to(&src, &lib).unwrap();
        assert_eq!(copied.file_name().unwrap(), "demo.epub");
        assert_eq!(fs::read(&copied).unwrap(), b"epub-bytes");
        assert!(copied.starts_with(normalize_path(&lib)));

        let again = import_book_to(&copied, &lib).unwrap();
        assert_eq!(again, copied);

        let second_src = src_dir.join("demo.epub");
        fs::write(&second_src, b"other").unwrap();
        let again_named = import_book_to(&second_src, &lib).unwrap();
        assert_eq!(again_named, copied);
        assert_eq!(fs::read(&copied).unwrap(), b"epub-bytes");

        // A same-named directory is an error, not a reusable "book"; no temp
        // file is left behind.
        let occupied = lib.join("occupied.epub");
        fs::create_dir_all(&occupied).unwrap();
        let occupied_src = src_dir.join("occupied.epub");
        fs::write(&occupied_src, b"bytes").unwrap();
        assert!(import_book_to(&occupied_src, &lib).is_err());
        assert!(occupied.is_dir());
        let leftovers: Vec<_> = fs::read_dir(&lib)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp leftovers: {leftovers:?}");
        assert_eq!(safe_filename("CON.epub"), "_CON.epub");
    }

    #[cfg(windows)]
    #[test]
    fn case_only_existing_name_returns_the_real_disk_casing() {
        let root = std::env::temp_dir().join("icedreader-import-case-test");
        let lib = root.join("library");
        let src_dir = root.join("src");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("demo.epub"), b"existing").unwrap();
        let src = src_dir.join("DEMO.EPUB");
        fs::write(&src, b"new").unwrap();
        let copied = import_book_to(&src, &lib).unwrap();
        assert_eq!(
            copied.file_name().unwrap().to_str().unwrap(),
            "demo.epub",
            "return the existing entry's real casing"
        );
        assert_eq!(fs::read(&copied).unwrap(), b"existing");
        let _ = fs::remove_dir_all(&root);
    }
}
