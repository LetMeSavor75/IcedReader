//! Reading progress: `Locator` (`href` + fraction 0..=1, `cfi` unused) keyed
//! so a moved portable folder still finds the same book.
//!
//! Key order in [`progress_key`]: non-empty identifier (EPUB `dc:identifier`;
//! PDFs carry none today) → `id:{id}`; else a path relative to the portable
//! library → `lib:{rel}`; else `path:` as last-resort fallback (absolute,
//! breaks if the folder moves). Never use `path:` as the primary key when a
//! library dir exists.
//!
//! `lib:书名-N.epub` and `lib:书名.epub` are the same book ([`same_book`] /
//! [`lib_book_stem`]): a trailing `-` + digits is a numbered copy, not part
//! of the title (`示例书3` stays distinct from `示例书`; `2345-2` still matches
//! `2345`). Import reuses an existing same-name file instead of writing
//! `书名-2.epub`. The **extension stays part of the identity**, so an EPUB and
//! a PDF of the same title are two different books (a rename or a delete of
//! one must not touch the other's records).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{CoreError, Locator};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressRecord {
    pub locator: Locator,
    pub updated_at: i64,
}

fn corrupt_backup_path(path: &Path) -> PathBuf {
    let base = path.with_extension("json.corrupt");
    if !base.exists() {
        return base;
    }
    let name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "progress.json.corrupt".into());
    for n in 2u32..10_000 {
        let candidate = base.with_file_name(format!("{name}.{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

#[derive(Debug, Default)]
pub struct ProgressStore {
    path: Option<PathBuf>,
    entries: HashMap<String, ProgressRecord>,
    /// Set when the backing file exists but could not be read. Reads see an
    /// empty map, while writes fail loudly instead of pretending progress was
    /// saved (and never overwrite the unreadable file).
    read_error: Option<String>,
}

impl ProgressStore {
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// A store whose backing file could not be read at startup. Writes return
    /// an error until the file is repaired/removed and the app restarted.
    pub fn unavailable(path: PathBuf, err: impl Into<String>) -> Self {
        Self {
            path: Some(path),
            entries: HashMap::new(),
            read_error: Some(err.into()),
        }
    }

    /// Clone records without the file path (callers drop the store lock, then
    /// open epubs). Writes on the snapshot are not persisted.
    pub fn snapshot(&self) -> Self {
        Self {
            path: None,
            entries: self.entries.clone(),
            read_error: None,
        }
    }

    pub fn open(path: PathBuf) -> Result<Self, CoreError> {
        let mut entries = HashMap::new();
        if path.exists() {
            let bytes = fs::read(&path).map_err(|e| {
                CoreError::msg(format!("读取进度文件 {} 失败：{e}", path.display()))
            })?;
            match serde_json::from_slice::<HashMap<String, ProgressRecord>>(&bytes) {
                Ok(parsed) => entries = parsed,
                Err(err) => {
                    // Corrupt JSON: keep a copy of the exact bytes before the
                    // first later save replaces the file with a valid one.
                    // Never overwrite an earlier corrupt backup.
                    let backup = corrupt_backup_path(&path);
                    fs::copy(&path, &backup).map_err(|e| {
                        CoreError::msg(format!(
                            "进度文件损坏（{err}），且备份到 {} 失败：{e}",
                            backup.display()
                        ))
                    })?;
                }
            }
        }
        Ok(Self {
            path: Some(path),
            entries,
            read_error: None,
        })
    }

    fn ensure_writable(&self) -> Result<(), CoreError> {
        if let Some(err) = &self.read_error {
            return Err(CoreError::msg(format!("阅读进度存储不可用：{err}")));
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<&ProgressRecord> {
        if !key.starts_with("lib:") {
            return self.entries.get(key);
        }
        // One book may be reached through several `lib:` keys (numbered copy
        // and plain name are the same book). Return the newest record among
        // the aliases instead of a possibly stale exact-key twin.
        let Some(stem) = lib_book_stem(key) else {
            return self.entries.get(key);
        };
        self.entries
            .iter()
            .filter(|(k, _)| lib_book_stem(k).as_deref() == Some(stem.as_str()))
            .max_by_key(|(_, rec)| rec.updated_at)
            .map(|(_, rec)| rec)
    }

    pub fn set(&mut self, key: String, locator: Locator) -> Result<(), CoreError> {
        self.ensure_writable()?;
        let fraction = locator.fraction.clamp(0.0, 1.0);
        // Writing through one alias writes the book: drop any other alias
        // records so `get` never returns a stale twin and the JSON does not
        // accumulate drifting copies of the same book.
        if key.starts_with("lib:") {
            if let Some(stem) = lib_book_stem(&key) {
                self.entries.retain(|k, _| {
                    !(k.starts_with("lib:")
                        && *k != key
                        && lib_book_stem(k).as_deref() == Some(stem.as_str()))
                });
            }
        }
        self.entries.insert(
            key,
            ProgressRecord {
                locator: Locator {
                    fraction,
                    ..locator
                },
                updated_at: unix_now(),
            },
        );
        self.persist()
    }

    /// Remove one book's record: the exact key plus any `lib:` stem aliases
    /// that [`same_book`] treats as the same book. Returns whether anything was
    /// removed.
    pub fn remove(&mut self, key: &str) -> Result<bool, CoreError> {
        self.ensure_writable()?;
        if !self.entries.keys().any(|k| same_book(k, key)) {
            return Ok(false);
        }
        self.entries.retain(|k, _| !same_book(k, key));
        self.persist()?;
        Ok(true)
    }

    /// Re-key a book after its file was renamed in the library. Only `lib:`
    /// keys need this (they embed the file name); `id:`/`path:` keys survive a
    /// rename untouched, so callers skip them. All records aliasing `old`
    /// (numbered copies share a stem) are merged into `new` keeping the newest
    /// position, mirroring what [`Self::set`] does for alias writes.
    pub fn rename_key(&mut self, old: &str, new: &str) -> Result<(), CoreError> {
        self.ensure_writable()?;
        if old == new {
            return Ok(());
        }
        let Some(old_stem) = lib_book_stem(old) else {
            return Ok(());
        };
        let Some(_new_stem) = lib_book_stem(new) else {
            return Ok(());
        };
        let mut best: Option<(String, ProgressRecord)> = None;
        for (k, rec) in &self.entries {
            let Some(stem) = lib_book_stem(k) else {
                continue;
            };
            if stem == old_stem {
                match &best {
                    Some((_, cur)) if cur.updated_at >= rec.updated_at => {}
                    _ => best = Some((k.clone(), rec.clone())),
                }
            }
        }
        let Some((_, best_rec)) = best else {
            return Ok(());
        };
        self.entries.retain(|k, _| {
            !(k.starts_with("lib:") && lib_book_stem(k).as_deref() == Some(old_stem.as_str()))
        });
        self.entries.insert(new.to_string(), best_rec);
        self.persist()
    }

    fn persist(&self) -> Result<(), CoreError> {
        self.ensure_writable()?;
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| CoreError::msg(e.to_string()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let data =
            serde_json::to_vec_pretty(&self.entries).map_err(|e| CoreError::msg(e.to_string()))?;
        fs::write(&tmp, data).map_err(|e| CoreError::msg(e.to_string()))?;
        fs::rename(&tmp, path).map_err(|e| CoreError::msg(e.to_string()))?;
        Ok(())
    }
}

/// Stable key so a moved portable folder still finds progress.
/// Prefer EPUB identifier; else a path relative to the portable library.
pub fn progress_key(path: &Path, identifiers: &[String], library_dir: Option<&Path>) -> String {
    if let Some(id) = identifiers.iter().map(|s| s.trim()).find(|s| !s.is_empty()) {
        return format!("id:{id}");
    }
    if let Some(lib) = library_dir {
        if let Some(rel) = relative_to(path, lib) {
            return format!("lib:{rel}");
        }
    }
    let canon = normalize_path(path);
    format!(
        "path:{}",
        canon.to_string_lossy().replace('\\', "/").to_lowercase()
    )
}

fn normalize_path(path: &Path) -> PathBuf {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = canon.to_string_lossy();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

fn relative_to(path: &Path, root: &Path) -> Option<String> {
    let path = normalize_path(path);
    let root = normalize_path(root);
    path.strip_prefix(&root)
        .ok()
        .map(|rel| rel.to_string_lossy().replace('\\', "/").to_lowercase())
}

/// Equal keys, or two `lib:` keys sharing a stem (numbered copies and the
/// plain name are one book), address the same book.
pub(crate) fn same_book(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if !(a.starts_with("lib:") && b.starts_with("lib:")) {
        return false;
    }
    match (lib_book_stem(a), lib_book_stem(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// `lib:书名-17.epub` and `lib:书名.epub` share a stem; the copy suffix is a
/// trailing `-` followed by digits. A plain trailing digit is part of the
/// title (`lib:示例书3.epub` ≠ `lib:示例书.epub`) and a fully numeric title
/// (`lib:2345.epub`) must survive so its `2345-2` copy still matches.
/// The extension is kept, so `.epub` and `.pdf` of one title stay distinct.
fn lib_book_stem(key: &str) -> Option<String> {
    let rest = key.strip_prefix("lib:")?;
    let stem_end = crate::book_stem(rest).len();
    let (stem, extension) = rest.split_at(stem_end);
    let mut stem = stem;
    while let Some(hyph) = stem.rfind('-') {
        let (head, tail) = stem.split_at(hyph);
        if tail.len() > 1 && tail[1..].chars().all(|c| c.is_ascii_digit()) {
            stem = head;
        } else {
            break;
        }
    }
    let normalized = format!("{stem}{extension}")
        .replace('\\', "/")
        .to_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_file_store() {
        let dir = std::env::temp_dir().join("icedreader-progress-test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("progress.json");
        let _ = fs::remove_file(&path);

        let mut store = ProgressStore::open(path.clone()).unwrap();
        store
            .set(
                "id:urn:uuid:test".into(),
                Locator {
                    href: "/EPUB/ch2.xhtml".into(),
                    fraction: 0.37,
                    cfi: None,
                },
            )
            .unwrap();

        let reloaded = ProgressStore::open(path).unwrap();
        let rec = reloaded.get("id:urn:uuid:test").unwrap();
        assert_eq!(rec.locator.href, "/EPUB/ch2.xhtml");
        assert!((rec.locator.fraction - 0.37).abs() < 1e-9);
    }

    #[test]
    fn corrupt_progress_file_is_backed_up_not_silently_lost() {
        let dir = std::env::temp_dir().join("icedreader-progress-corrupt-test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("progress.json");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(dir.join("progress.json.corrupt"));
        let _ = fs::remove_file(dir.join("progress.json.corrupt.2"));
        fs::write(&path, b"{ not json").unwrap();

        let mut store = ProgressStore::open(path.clone()).unwrap();
        assert_eq!(
            fs::read(dir.join("progress.json.corrupt")).unwrap(),
            b"{ not json"
        );
        store
            .set(
                "id:x".into(),
                Locator {
                    href: "/a".into(),
                    fraction: 0.5,
                    cfi: None,
                },
            )
            .unwrap();
        let reloaded = ProgressStore::open(path.clone()).unwrap();
        assert!(reloaded.get("id:x").is_some());

        // A second corruption keeps the first backup and writes .corrupt.2.
        fs::write(&path, b"broken again").unwrap();
        let _ = ProgressStore::open(path).unwrap();
        assert_eq!(
            fs::read(dir.join("progress.json.corrupt")).unwrap(),
            b"{ not json"
        );
        assert_eq!(
            fs::read(dir.join("progress.json.corrupt.2")).unwrap(),
            b"broken again"
        );
    }

    #[test]
    fn unavailable_store_refuses_writes_instead_of_pretending() {
        let path = std::env::temp_dir().join("icedreader-progress-unavailable.json");
        let mut store = ProgressStore::unavailable(path, "permission denied");
        let err = store
            .set(
                "id:x".into(),
                Locator {
                    href: "/a".into(),
                    fraction: 0.5,
                    cfi: None,
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("不可用"), "{err}");
    }

    #[test]
    fn prefers_identifier() {
        let key = progress_key(Path::new("C:/books/a.epub"), &["urn:isbn:1".into()], None);
        assert_eq!(key, "id:urn:isbn:1");
    }

    #[test]
    fn library_relative_key() {
        let dir = std::env::temp_dir().join("icedreader-lib-key");
        let lib = dir.join("library");
        fs::create_dir_all(&lib).unwrap();
        let book = lib.join("Foo.epub");
        fs::write(&book, b"x").unwrap();
        let key = progress_key(&book, &[], Some(&lib));
        assert_eq!(key, "lib:foo.epub");
    }

    #[test]
    fn rename_lib_key_merges_alias_records_and_keeps_other_books() {
        let loc = |f: f64, at: i64| ProgressRecord {
            locator: Locator {
                href: "/OPS/chapter1.html".into(),
                fraction: f,
                cfi: None,
            },
            updated_at: at,
        };
        let mut store = ProgressStore::in_memory();
        store.entries.insert("lib:foo.epub".into(), loc(0.1, 100));
        store.entries.insert("lib:foo-2.epub".into(), loc(0.9, 300));
        store.entries.insert("lib:bar.epub".into(), loc(0.3, 200));
        store.entries.insert("id:fixed".into(), loc(0.5, 400));

        // Renaming the file foo.epub → 新书名.epub carries the newest alias
        // record over and drops the stale twin (like an alias write does).
        store.rename_key("lib:foo.epub", "lib:新书名.epub").unwrap();
        assert_eq!(store.get("lib:新书名.epub").unwrap().locator.fraction, 0.9);
        assert!(store.get("lib:foo.epub").is_none());
        assert_eq!(store.get("lib:bar.epub").unwrap().locator.fraction, 0.3);
        assert_eq!(store.get("id:fixed").unwrap().locator.fraction, 0.5);

        // No record for a lib key → no-op, no error.
        store
            .rename_key("lib:missing.epub", "lib:new.epub")
            .unwrap();

        // Non-lib keys are ignored entirely.
        store.rename_key("id:fixed", "id:other").unwrap();
        assert!(store.get("id:fixed").is_some());
    }

    #[test]
    fn remove_clears_exact_key_and_lib_aliases() {
        let loc = |f: f64| Locator {
            href: "/OPS/chapter1.html".into(),
            fraction: f,
            cfi: None,
        };
        let mut store = ProgressStore::in_memory();
        store.set("lib:foo.epub".into(), loc(0.1)).unwrap();
        store.set("lib:foo-2.epub".into(), loc(0.2)).unwrap();
        store.set("lib:bar.epub".into(), loc(0.3)).unwrap();
        store.set("id:urn:uuid:other".into(), loc(0.4)).unwrap();

        assert!(store.remove("lib:foo.epub").unwrap());
        assert!(store.get("lib:foo.epub").is_none());
        assert!(store.get("lib:foo-2.epub").is_none());
        assert_eq!(store.get("lib:bar.epub").unwrap().locator.fraction, 0.3);
        assert_eq!(
            store.get("id:urn:uuid:other").unwrap().locator.fraction,
            0.4
        );
        assert!(!store.remove("lib:foo.epub").unwrap());
    }

    #[test]
    fn remove_id_key_only_touches_that_id() {
        let loc = Locator {
            href: "/OPS/chapter1.html".into(),
            fraction: 0.5,
            cfi: None,
        };
        let mut store = ProgressStore::in_memory();
        store.set("id:a".into(), loc.clone()).unwrap();
        store.set("id:b".into(), loc).unwrap();
        assert!(store.remove("id:a").unwrap());
        assert!(store.get("id:a").is_none());
        assert!(store.get("id:b").is_some());
    }

    #[test]
    fn lib_numbered_copies_share_progress() {
        let dir = std::env::temp_dir().join("icedreader-progress-alias");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("progress.json");
        let _ = fs::remove_file(&path);

        let mut store = ProgressStore::open(path).unwrap();
        store
            .set(
                "lib:示例合集++共两册-14.epub".into(),
                Locator {
                    href: "/OPS/chapter3.html".into(),
                    fraction: 0.4,
                    cfi: None,
                },
            )
            .unwrap();

        let rec = store
            .get("lib:示例合集++共两册.epub")
            .expect("alias to numbered copy");
        assert_eq!(rec.locator.href, "/OPS/chapter3.html");
        assert!((rec.locator.fraction - 0.4).abs() < 1e-9);
    }

    #[test]
    fn trailing_digit_is_part_of_title_not_a_copy_suffix() {
        let loc = |f: f64| Locator {
            href: "/OPS/chapter1.html".into(),
            fraction: f,
            cfi: None,
        };
        let mut store = ProgressStore::in_memory();
        store.set("lib:示例书.epub".into(), loc(0.1)).unwrap();
        store.set("lib:示例书3.epub".into(), loc(0.2)).unwrap();
        // Plain trailing digits belong to the title: two different books.
        assert_eq!(store.get("lib:示例书.epub").unwrap().locator.fraction, 0.1);
        assert_eq!(store.get("lib:示例书3.epub").unwrap().locator.fraction, 0.2);
        store.remove("lib:示例书.epub").unwrap();
        assert!(store.get("lib:示例书3.epub").is_some(), "other title kept");
    }

    #[test]
    fn numeric_title_copy_still_aliases() {
        let loc = Locator {
            href: "/OPS/chapter1.html".into(),
            fraction: 0.6,
            cfi: None,
        };
        let mut store = ProgressStore::in_memory();
        store.set("lib:2345.epub".into(), loc).unwrap();
        let rec = store
            .get("lib:2345-2.epub")
            .expect("numeric title copy aliases the book");
        assert!((rec.locator.fraction - 0.6).abs() < 1e-9);
    }

    #[test]
    fn writing_an_alias_drops_stale_twin_records() {
        let loc = |f: f64| Locator {
            href: "/OPS/chapter1.html".into(),
            fraction: f,
            cfi: None,
        };
        let mut store = ProgressStore::in_memory();
        store.set("lib:书名.epub".into(), loc(0.1)).unwrap();
        store.set("lib:书名-2.epub".into(), loc(0.9)).unwrap();
        // Only one alias record survives; both reads see the newest value.
        assert_eq!(store.get("lib:书名.epub").unwrap().locator.fraction, 0.9);
        assert_eq!(store.get("lib:书名-2.epub").unwrap().locator.fraction, 0.9);
        assert_eq!(store.entries.len(), 1, "alias records merged");
    }

    #[test]
    fn pdf_keys_alias_like_epub_keys_but_stay_a_separate_format() {
        let loc = |f: f64| Locator {
            href: "page/0007".into(),
            fraction: f,
            cfi: None,
        };
        // Numbered copies of a PDF are one book…
        assert!(same_book("lib:书名.pdf", "lib:书名-2.pdf"));
        assert!(same_book("lib:书名.PDF", "lib:书名.pdf"));
        // …while the same title in the other format is a different book, so
        // renaming or deleting one must not move the other's records.
        assert!(!same_book("lib:书名.epub", "lib:书名.pdf"));
        assert!(!same_book("lib:示例书3.pdf", "lib:示例书.pdf"));

        let mut store = ProgressStore::in_memory();
        store.set("lib:书名.epub".into(), loc(0.2)).unwrap();
        store.set("lib:书名.pdf".into(), loc(0.8)).unwrap();
        assert!(store.get("lib:书名.epub").is_some());
        assert!(store.get("lib:书名.pdf").is_some());
        store.remove("lib:书名.epub").unwrap();
        assert!(
            store.get("lib:书名.pdf").is_some(),
            "the PDF record must survive deleting the EPUB record"
        );
        assert_eq!(store.entries.len(), 1);
    }

    #[test]
    fn lib_book_stem_keeps_extension_and_strips_copy_suffix() {
        assert_eq!(lib_book_stem("lib:书名.pdf").as_deref(), Some("书名.pdf"));
        assert_eq!(
            lib_book_stem("lib:书名-12.pdf").as_deref(),
            Some("书名.pdf")
        );
        assert_eq!(lib_book_stem("lib:书名.EPUB").as_deref(), Some("书名.epub"));
        // Unknown extension: the whole name is the stem (no stripping).
        assert_eq!(
            lib_book_stem("lib:readme.txt").as_deref(),
            Some("readme.txt")
        );
        assert_eq!(lib_book_stem("id:urn:isbn:1"), None);
    }
}
