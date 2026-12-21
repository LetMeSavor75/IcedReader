mod book_compare;
mod book_meta;
mod book_signals;
mod error;
mod fonts;
mod library;
mod notes;
mod openers;
mod portable;
mod protocol;
mod recycle;
mod window_state;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::{Arc, Mutex};

use iced_reader_core::{
    book_extension, clean_person_list, clean_title, collect_publisher_fonts, progress_key,
    read_meta_file, resolved_title, temp_sibling_path, write_meta_file, AnnotationStore, Book,
    BookMeta, ChapterView, FontSettingsView, FontSlot, Highlight, Locator, Metadata, ProgressStore,
    SettingsStore, SpineItem, TocNode, COLOR_GREEN, COLOR_YELLOW, PDF_FORMAT,
};
use serde::Serialize;
use tauri::Manager;
use uuid::Uuid;

use crate::error::Error;

pub fn prepare_portable() {
    portable::prepare_webview_env();
}

/// 窗口标题：产品名 + 版本号 + 构建时 git 短 hash（无 git 环境时省略 hash）。
/// hash 由 build.rs 在编译期经 ICED_READER_GIT_HASH 注入，属「build 时」固化值。
fn window_title(base: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    match option_env!("ICED_READER_GIT_HASH") {
        Some(hash) if !hash.is_empty() => format!("{base} {version} ({hash})"),
        _ => format!("{base} {version}"),
    }
}

pub struct AppState {
    /// Books sit behind an `Arc` so a command can take one **out of the map and
    /// drop the lock** before doing slow work. That matters for PDF:
    /// rasterising a page is synchronous and a heavy page can take 0.7–1.7 s,
    /// and holding the map lock across it would stall every other book
    /// operation.
    pub books: Mutex<HashMap<String, Arc<dyn Book>>>,
    pub progress: Mutex<ProgressStore>,
    pub settings: Mutex<SettingsStore>,
    pub annotations: Mutex<AnnotationStore>,
    /// Per-file-revision shelf metadata (avoids re-opening big epubs on every shelf refresh).
    pub library_meta: Mutex<library::LibraryMetaCache>,
    /// Per-file-revision cover bytes (avoids re-opening the archive per cover
    /// request). Behind an `Arc` so a cover miss can warm it on a worker thread
    /// while the protocol request answers with a placeholder immediately.
    pub covers: Arc<Mutex<library::CoverCache>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenedBook {
    pub id: String,
    pub format: String,
    pub path: String,
    pub progress_key: String,
    pub progress: Option<Locator>,
    pub metadata: Metadata,
    pub toc: Vec<TocNode>,
    pub spine: Vec<SpineItem>,
    /// Per-chapter raw visible-text char counts (spine order) + implicit total.
    /// Whole-book position weights for the 全书% readout and 按位置跳转.
    /// PDFs weigh every page equally (`1` per page) — a page is the unit.
    #[serde(rename = "chapterChars")]
    pub chapter_chars: Vec<u64>,
    /// Format-specific notices for the reader. PDFs whose **visible** text uses
    /// fonts the renderer cannot supply land here (see
    /// `iced_reader_pdf::PdfDoc::visible_text_risk`); empty for EPUB.
    pub warnings: Vec<String>,
    /// Per-spine-unit size in the format's own units, for **fixed-layout**
    /// formats (PDF): the shell builds one continuous strip of page
    /// placeholders from it, so scroll length and page jumps are right before
    /// any image arrives. Empty for reflowable formats (EPUB).
    #[serde(rename = "pageSizes")]
    pub page_sizes: Vec<(f32, f32)>,
}

#[tauri::command]
async fn open_book(
    path: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<OpenedBook> {
    let source = std::path::Path::new(&path);
    let opener = openers::opener_for(source).ok_or_else(|| format!("不支持的文件：{path}"))?;
    let is_pdf = opener.format_id() == PDF_FORMAT;
    let imported = portable::import_book(source)?;
    let book = opener.open(&imported)?;
    let mut metadata = book.metadata();
    let library = portable::library_dir().ok();
    let key = progress_key(&imported, &metadata.identifiers, library.as_deref());
    let progress = state
        .progress
        .lock()
        .ok()
        .and_then(|store| store.get(&key).map(|r| r.locator.clone()));

    // First-import book signals (fingerprint + quality), cached by file rev.
    // Computed **in the background**: a whole-document analysis is not cheap
    // (a 952-page PDF spends ~1 s even with optimized dependencies, and the
    // reader would show a blank window for that long). The shelf picks the
    // grade up from `book-signals.json` on its next listing; this open's
    // `warnings` come from an already-cached analysis when there is one.
    let rev = library::file_rev(&imported);
    let file_name = imported
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // 落档（只写一次）：这本书首次进入书架时的库内文件名 + 那时文件的 MD5。
    // 幂等，之后每次打开只是一次 md 读取；失败不致命（下次打开/保存会再试）。
    if !file_name.is_empty() {
        match notes::lock_md_writes() {
            Ok(_md) => {
                if let Err(err) = notes::stamp_import_identity(&imported, &file_name) {
                    eprintln!("落档失败（{file_name}）：{err}");
                }
            }
            Err(err) => eprintln!("落档跳过（{file_name}）：{err}"),
        }
    }
    let cached_signals = book_signals::read_all_cached().get(&file_name).cloned();
    if !file_name.is_empty()
        && book_signals::needs_reanalysis(cached_signals.as_ref(), &rev, is_pdf)
    {
        book_signals::analyze_in_background(imported.clone(), file_name.clone(), rev.clone());
    }

    // Companion md overlays the title everywhere (shelf, reader chrome):
    // joined fields → dc:title/file name. Same resolution the shelf applies in
    // library.rs, so both surfaces always agree.
    if let Ok(dir) = portable::library_dir() {
        if let Ok(meta_path) = library::meta_path_for(&dir, &file_name) {
            if let Ok(Some(meta)) = read_meta_file(&meta_path) {
                metadata.title = resolved_title(Some(&meta), &metadata.title);
            }
        }
    }

    let spine = book.spine();
    // PDFs: one page is one spine unit, so every page weighs the same and the
    // whole-book % / 按位置跳转 work on page numbers without any text metrics.
    let chapter_chars = if is_pdf {
        vec![1u64; spine.len()]
    } else {
        // Reuse the signals read above instead of parsing book-signals.json a
        // second time (the background analysis cannot finish before this
        // returns). Trust rule = `weights_for_current_spine`: an entry of an
        // older generation describes a different chapter list, and empty makes
        // the front end poll `chapter_weights` until the re-analysis lands.
        book_signals::weights_for_current_spine(cached_signals.as_ref(), &rev)
    };
    let warnings = if is_pdf {
        pdf_warnings(&rev, cached_signals.as_ref())
    } else {
        Vec::new()
    };

    let opened = OpenedBook {
        id: Uuid::new_v4().to_string(),
        format: book.format_id().to_string(),
        path: imported.to_string_lossy().into_owned(),
        progress_key: key,
        progress,
        metadata,
        toc: book.toc(),
        spine,
        chapter_chars,
        warnings,
        page_sizes: book.page_sizes(),
    };
    state
        .books
        .lock()?
        .insert(opened.id.clone(), Arc::from(book));
    Ok(opened)
}

/// Notices for a PDF the renderer cannot draw completely: visible text whose
/// font is neither embedded nor one of the standard 14. Scanned books (with or
/// without an invisible OCR layer) are **not** affected, which is why the check
/// looks at text rendering modes instead of just at the font list.
///
/// Reads the **cached** analysis instead of opening the document again: the
/// census costs ~1 s on a big book, and opening a book must not wait for it
/// (the background analysis fills the cache; the next open shows the banner).
fn pdf_warnings(rev: &str, cached: Option<&book_signals::BookSignals>) -> Vec<String> {
    let fonts = cached
        .filter(|s| s.rev == rev)
        .and_then(|s| s.pdf.as_ref())
        .map(|pdf| pdf.unresolved_visible_fonts.clone())
        .unwrap_or_default();
    if fonts.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "此 PDF 的正文使用了未嵌入的字体（{}），这些页可能显示不全。",
        fonts.join("、")
    )]
}
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 划线 href → spine 下标（文件 + 可选 #fragment 双匹配；摊平目录里同一
/// 文件多锚点靠 fragment 精确，回退到仅文件）。
fn spine_index_for(spine: &[SpineItem], href: &str) -> Option<usize> {
    fn key(h: &str) -> (String, String) {
        let (file, frag) = h
            .split_once('#')
            .map(|(a, b)| (a, Some(b)))
            .unwrap_or((h, None));
        let file = file
            .split('?')
            .next()
            .unwrap_or(file)
            .trim()
            .trim_start_matches('/')
            .to_lowercase();
        (file, frag.map(|f| f.to_lowercase()).unwrap_or_default())
    }
    let (file, frag) = key(href);
    spine
        .iter()
        .position(|s| {
            let (sf, sfrag) = key(&s.href);
            sf == file && sfrag == frag
        })
        .or_else(|| spine.iter().position(|s| key(&s.href).0 == file))
}

/// 划线 → md 章节标题行（`## 【书中位置 N/M】 标题`）。数字是阅读顺序里的
/// 位置，不冒充“第 N 章”：spine 里可能含扉页/目录/封面，目录条目数也未必
/// 等于阅读单元数。章/节由书名自己的标题文字表达。
fn highlight_section_title(book: &Arc<dyn Book>, href: &str) -> crate::error::Result<String> {
    let spine = book.spine();
    let idx = spine_index_for(&spine, href).ok_or_else(|| "无法定位划线章节".to_string())?;
    let total = spine.len();
    let title = spine[idx]
        .title
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    let title_show = if title.is_empty() {
        href.to_string()
    } else {
        title
    };
    Ok(format!(
        "## 【书中位置 {}/{}】 {}",
        idx + 1,
        total,
        title_show
    ))
}

/// 把一条划线写进它的伴生 md 条目。块的机器字段（坐标在内）与摘抄行都由
/// `notes` 层从记录生成，所以读写永远一致。
///
/// `note = None`（新建划线）：条目已在则只换保护区与摘抄行、用户区逐字保留；
/// 不在则用 `book_id` 的书与 `rec.href` 定章节标题（`## 【书中位置 N/M】 …`），新建空
/// 用户区条目。
/// `note = Some`（UI 保存备注）：整条原位替换，用户区覆盖为最新意图（空串 =
/// 清空备注但保留划线条目）。
fn write_highlight_entry(
    state: &tauri::State<'_, AppState>,
    file_name: &str,
    book_id: &str,
    rec: &Highlight,
    note: Option<&str>,
) -> crate::error::Result<()> {
    let text = read_notes_text(file_name)?;
    if note.is_none() {
        // 已在档案里：原位换块与摘抄行，用户区不动。
        let entry = notes::NoteEntry {
            highlight: rec.clone(),
            section_title: String::new(),
            note: String::new(),
        };
        if let Some(updated) = notes::update_pos(&text, &rec.id, &entry) {
            return write_notes_text(file_name, &updated);
        }
    }
    let already_exists = notes::stored_highlights(&text)
        .iter()
        .any(|s| s.highlight.id == rec.id);
    let section_title = if already_exists {
        // Existing block: upsert replaces it in place; no need to resolve the
        // old href against the current spine (a replaced edition may not have it).
        String::new()
    } else {
        let book = {
            let books = state.books.lock()?;
            books
                .get(book_id)
                .ok_or_else(|| "book not open".to_string())?
                .clone()
        };
        highlight_section_title(&book, &rec.href)?
    };
    let entry = notes::NoteEntry {
        highlight: rec.clone(),
        section_title,
        note: note.unwrap_or_default().to_string(),
    };
    write_notes_text(file_name, &notes::upsert(&text, &entry))
}

/// 读某本书的伴生 md（不存在返回空串；存在但读不出来则报错——绝不把
/// 读失败当成空文件，调用方会拿这个空串覆盖整份档案）。
fn read_notes_text(file_name: &str) -> crate::error::Result<String> {
    let dir = portable::library_dir()?;
    let path = notes::notes_path_for(&dir, file_name)?;
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(crate::error::Error::msg(format!(
            "读取 {} 失败：{err}",
            path.display()
        ))),
    }
}

/// 写某本书的伴生 md。**不再删文件**：那个文件同时存着元数据块，删掉会
/// 连元数据一起丢。正文写空只会留下元数据块（或一个空文件）。
fn write_notes_text(file_name: &str, text: &str) -> crate::error::Result<()> {
    let dir = portable::library_dir()?;
    let path = notes::notes_path_for(&dir, file_name)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = temp_sibling_path(&path);
    fs::write(&tmp, text)?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

/// 伴生 md 里一条划线的用户笔记（读回供悬停/列表）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct NoteView {
    id: String,
    note: String,
}

#[tauri::command]
fn list_annotations(
    file_name: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<Vec<Highlight>> {
    let _md = notes::lock_md_writes()?;
    let store = state
        .annotations
        .lock()
        .map_err(|e| Error::msg(e.to_string()))?;
    Ok(store.list(&file_name)?)
}

// Flat IPC payload: the field names are the frontend contract, so they stay
// individual arguments rather than being wrapped in a struct.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
fn add_annotation(
    file_name: String,
    book_id: String,
    href: String,
    start_text: usize,
    start_offset: usize,
    end_text: usize,
    end_offset: usize,
    text: String,
    color: String,
    // Whole-book position 0–1; `null` when the book's chapter weights are not
    // known yet (first open of a fresh import). Never fake a `0.0` — the
    // position is backfilled by `set_annotation_pos` once the weights arrive.
    pos: Option<f64>,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<Highlight> {
    let _md = notes::lock_md_writes()?;
    // 颜色规范化：只认 yellow/green，其余归默认黄（存储 key 即 ::highlight 名）。
    let color = if color == COLOR_GREEN {
        COLOR_GREEN.to_string()
    } else {
        COLOR_YELLOW.to_string()
    };
    // 前端把选区**按段落**交过来（段间是换行）：折成一行的全文进块的 `text:`
    // 字段（可搜索的指纹 + 划线列表展示），段落切点进 `paras:` —— 人读的摘抄行
    // 据此折成一条一段的 `> ` 引用，之后任何一次重写都能照原样摊回来。
    let (text, paras) = notes::split_excerpt(&text);
    let highlight = Highlight {
        id: Uuid::new_v4().to_string(),
        href,
        start_text,
        start_offset,
        end_text,
        end_offset,
        text,
        paras,
        color,
        pos: pos.map(|p| p.clamp(0.0, 1.0)),
        created_at: unix_now(),
    };
    // 划线的唯一存储就是书的伴生 md：块里带渲染高亮所需的坐标，条目归到当前
    // 章节的 `## 【书中位置 N/M】 …` 之下。这一次写入因此必须成功——写失败就没有可读回
    // 的记录，不能给前端返回一条正文有、档案无的幽灵划线。
    write_highlight_entry(&state, &file_name, &book_id, &highlight, None)?;
    Ok(highlight)
}

/// Backfill one highlight's whole-book position once the chapter weights have
/// arrived (a stroke made while the first-import analysis was still running
/// was stored with `pos: null`). `set_pos` rewrites the block and the excerpt
/// line (全书 N%) in the companion md in place; the user's note stays put.
/// Idempotent.
#[tauri::command]
fn set_annotation_pos(
    file_name: String,
    id: String,
    pos: f64,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<()> {
    let _md = notes::lock_md_writes()?;
    state.annotations.lock()?.set_pos(&file_name, &id, pos)?;
    Ok(())
}

/// 删除划线：**真删** —— 正文记录移除，伴生 md 里该条的注释块、摘抄行与用户
/// 备注一起删掉，不留删除时间、不留删除线。判断与写回在
/// `AnnotationStore::remove` 里（它读同一份 md）。
#[tauri::command]
fn delete_annotation(
    file_name: String,
    id: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<()> {
    let _md = notes::lock_md_writes()?;
    state.annotations.lock()?.remove(&file_name, &id)?;
    Ok(())
}

/// 删除备注：**真删** —— 只清该条的用户区，注释块与摘抄行逐字保留（划线还在）。
#[tauri::command]
fn delete_note(
    file_name: String,
    id: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<()> {
    let _md = notes::lock_md_writes()?;
    state.annotations.lock()?.clear_note(&file_name, &id)?;
    Ok(())
}

/// 写/改一条划线的备注（伴生 md 的用户区）。空串 = 清空备注：划线条目（保护区
/// + 摘录行）留下，只把用户区清掉（划线还在，档案不该消失）。UI 的「删除备注」
/// 走 [`delete_note`]（只清用户区，不动块）；这里保持整条原位替换的语义。
#[tauri::command]
fn save_note(
    file_name: String,
    book_id: String,
    id: String,
    note: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<()> {
    let _md = notes::lock_md_writes()?;
    // 划线必须在当前书里；章归属需要打开的书（spine 标题）。Numbered copies
    // (`书名-2.epub`) share a book: write the note back into the md that
    // actually contains the record instead of creating a duplicate in the
    // primary md.
    let (rec, target_file) = {
        let store = state.annotations.lock()?;
        let rec = store
            .list(&file_name)?
            .into_iter()
            .find(|h| h.id == id)
            .ok_or_else(|| "划线不存在".to_string())?;
        let target = store
            .locate_book(&file_name, &id)?
            .unwrap_or_else(|| file_name.clone());
        (rec, target)
    };
    write_highlight_entry(&state, &target_file, &book_id, &rec, Some(note.trim()))
}

/// 读出整本伴生 md 的用户笔记（id → 笔记），供悬停浮层与划线列表。
#[tauri::command]
fn read_notes(file_name: String) -> crate::error::Result<Vec<NoteView>> {
    let _md = notes::lock_md_writes()?;
    let text = read_notes_text(&file_name)?;
    Ok(notes::notes_of(&text)
        .into_iter()
        .map(|(id, note)| NoteView { id, note })
        .collect())
}

#[tauri::command]
async fn get_chapter(
    id: String,
    href: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<ChapterView> {
    // Take the book out of the map and drop the lock before laying out: for a
    // PDF this call rasterises a page (up to ~1.7 s on a heavy first page).
    let book = {
        let books = state.books.lock()?;
        books
            .get(&id)
            .ok_or_else(|| "book not open".to_string())?
            .clone()
    };
    let is_pdf = book.format_id() == PDF_FORMAT;
    let base = protocol::resource_base(&id);
    let html = book.chapter_html(&href, &base)?;
    // A PDF page document is our own and carries no CSS, so the publisher
    // font report comes back empty either way.
    let publisher_fonts = collect_publisher_fonts(&html, &base, &href, |res_href| {
        load_book_text(book.as_ref(), res_href)
    });
    // Custom reader fonts never touch a PDF page: the glyphs are already
    // rasterised into the image.
    if is_pdf {
        return Ok(ChapterView {
            html,
            publisher_fonts,
        });
    }
    let settings = state.settings.lock()?;
    Ok(ChapterView {
        html: fonts::apply_html_if_active(html, &settings),
        publisher_fonts,
    })
}

fn load_book_text(book: &dyn Book, href: &str) -> Option<String> {
    let trimmed = href
        .split(['#', '?'])
        .next()
        .unwrap_or(href)
        .trim()
        .trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    for candidate in [trimmed.to_string(), format!("/{trimmed}")] {
        if let Ok(res) = book.resource(&candidate) {
            if let Ok(text) = String::from_utf8(res.data) {
                return Some(text);
            }
        }
    }
    None
}

/// Progress keys are produced by `iced_reader_core::progress_key`: one of
/// `id:<identifier>`, `lib:<relative file name>` or `path:<absolute path>`.
/// Reject arbitrary IPC strings instead of letting them pollute/delete entries.
fn validate_progress_key(key: &str) -> crate::error::Result<()> {
    let Some((prefix, rest)) = key.split_once(':') else {
        return Err("无效的进度键".into());
    };
    if !matches!(prefix, "id" | "lib" | "path")
        || rest.trim().is_empty()
        || key.chars().any(|c| c.is_control())
    {
        return Err("无效的进度键".into());
    }
    Ok(())
}

#[tauri::command]
fn save_progress(
    key: String,
    href: String,
    fraction: f64,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<()> {
    validate_progress_key(&key)?;
    if href.trim().is_empty() || !fraction.is_finite() {
        return Err("无效的阅读位置".into());
    }
    state
        .progress
        .lock()?
        .set(
            key,
            Locator {
                href,
                fraction,
                cfi: None,
            },
        )
        .map_err(Error::from)
}

#[tauri::command]
fn resource_origin() -> String {
    protocol::origin().into()
}

#[tauri::command]
fn get_font_settings(state: tauri::State<'_, AppState>) -> crate::error::Result<FontSettingsView> {
    let settings = state.settings.lock()?;
    Ok(settings.view())
}

#[tauri::command]
fn set_use_original_fonts(
    use_original_fonts: bool,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<FontSettingsView> {
    let mut settings = state.settings.lock()?;
    settings.set_use_original_fonts(use_original_fonts)?;
    Ok(settings.view())
}

#[tauri::command]
fn set_font_scale(
    font_scale: u32,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<FontSettingsView> {
    let mut settings = state.settings.lock()?;
    settings.set_font_scale(font_scale)?;
    Ok(settings.view())
}

#[tauri::command(async)]
fn install_font(
    slot: String,
    path: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<FontSettingsView> {
    let slot = FontSlot::parse(&slot).ok_or_else(|| "未知字体槽位".to_string())?;
    let mut settings = state.settings.lock()?;
    let file = fonts::copy_into_slot(slot, std::path::Path::new(&path), &settings)?;
    settings.set_font(slot, file)?;
    Ok(settings.view())
}

#[tauri::command]
fn clear_font(
    slot: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<FontSettingsView> {
    let slot = FontSlot::parse(&slot).ok_or_else(|| "未知字体槽位".to_string())?;
    let (view, removed) = {
        let mut settings = state.settings.lock()?;
        let old = settings.font_name(slot).map(str::to_owned);
        settings.clear_font(slot)?;
        let removed = old.filter(|name| {
            !FontSlot::ALL
                .iter()
                .any(|s| *s != slot && settings.font_name(*s) == Some(name.as_str()))
        });
        (settings.view(), removed)
    };
    if let Some(name) = removed {
        fonts::remove_font_file(&name);
    }
    Ok(view)
}

/// List the shelf. File-bound metadata is served from the per-revision cache
/// (the expensive open + flattened TOC happens once per changed file); only
/// the progress fields come from the live store.
#[tauri::command]
async fn list_library(
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<Vec<library::LibraryEntry>> {
    let dir = portable::library_dir()?;
    let progress = {
        let store = state.progress.lock()?;
        store.snapshot()
    };
    let mut cache = state.library_meta.lock()?;
    // Read the signals cache once per listing. The listing itself never
    // re-computes anything; the stale entries picked below are refreshed in the
    // background.
    let signals = book_signals::read_all_cached();
    let entries = library::list_library_cached(&dir, &progress, &mut cache, &signals);
    drop(cache);
    // Self-heal the signals cache: a book that left `data/library/` outside the
    // app (moved aside, removed by another tool) or under a version that
    // predated in-app cache cleanup must not keep a fingerprint forever. No
    // write unless something is actually stale.
    let present: HashSet<String> = entries.iter().map(|e| e.file_name.clone()).collect();
    book_signals::prune_missing(&present);
    // Re-analyse entries written under an older analysis generation (or with no
    // weights for the current slice list) **off** the listing path: without
    // this they keep the shelf's 同书 hint and the reader's 全书% weights stale
    // until the user happens to open the book. Capped per listing like the
    // cover warm-up below — `analyze_in_background` dedups by `(file, rev)`, so
    // revisiting the shelf while a batch is still running only picks up the
    // next books.
    const REANALYZE_MAX: usize = 8;
    for (file_name, rev) in library::stale_analysis_batch(&entries, &signals, REANALYZE_MAX) {
        book_signals::analyze_in_background(dir.join(&file_name), file_name, rev);
    }
    // Warm covers for this shelf **off** the listing path: a PDF cover costs
    // real CPU, and a protocol request must never do it (see
    // `serve_library_cover`). With this the first cover request usually hits and
    // the shelf shows real covers instead of the placeholder.
    // Cap the count: a large library would otherwise start one render thread
    // per book (PDF covers are hundreds of ms each) for covers nobody has
    // scrolled to. The shelf's lazy `<img>` warms whatever is actually shown,
    // and `warm_cover_in_background` dedups the two paths.
    const COVER_WARM_MAX: usize = 24;
    for entry in entries
        .iter()
        .filter(|entry| entry.has_cover)
        .take(COVER_WARM_MAX)
    {
        library::warm_cover_in_background(
            dir.join(&entry.file_name),
            entry.file_name.clone(),
            std::sync::Arc::clone(&state.covers),
        );
    }
    Ok(entries)
}

/// 拖拽 / 批量导入的汇总。`imported` 是新拷进书库的，`existing` 是同名复用。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportOutcome {
    imported: usize,
    existing: usize,
    skipped: Vec<String>,
    failed: Vec<String>,
}

/// 把一批外部路径导入书库（不打开）。格式过滤、同名复用与计数都在这里做，
/// 前端只负责提示。`known` 用文件名（小写）跟踪本批已见过的名字：同一个名字
/// 第二次出现时算「已在书库」，与 `import_book_to` 的同名复用语义一致。
fn import_books_into(
    library: &std::path::Path,
    paths: &[String],
) -> crate::error::Result<ImportOutcome> {
    fs::create_dir_all(library)?;
    let mut known: HashSet<String> = fs::read_dir(library)?
        .filter_map(|item| item.ok())
        .filter_map(|item| item.file_name().to_str().map(str::to_lowercase))
        .collect();
    let mut outcome = ImportOutcome {
        imported: 0,
        existing: 0,
        skipped: Vec::new(),
        failed: Vec::new(),
    };
    for path in paths {
        let source = std::path::Path::new(path);
        if !openers::is_supported(source) {
            outcome.skipped.push(import_display_name(source));
            continue;
        }
        match portable::import_book_to(source, library) {
            Ok(dest) => {
                let name = dest
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_lowercase();
                if known.contains(&name) {
                    outcome.existing += 1;
                } else {
                    known.insert(name);
                    outcome.imported += 1;
                }
            }
            Err(err) => outcome
                .failed
                .push(format!("{}：{err}", import_display_name(source))),
        }
    }
    Ok(outcome)
}

fn import_display_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

#[tauri::command]
async fn import_books(paths: Vec<String>) -> crate::error::Result<ImportOutcome> {
    import_books_into(&portable::library_dir()?, &paths)
}

/// 同书对照: compare two or more shelf copies of one work and say which to
/// keep. On-demand only — never part of the shelf listing.
///
/// A copy whose signals were never computed (imported but never opened) is
/// analyzed right here rather than silently dropped: a comparison missing one
/// of the books would be worse than a couple of seconds of waiting.
#[tauri::command(async)]
fn compare_books(
    file_names: Vec<String>,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<book_compare::Comparison> {
    if file_names.len() < 2 {
        return Err("至少需要两本同书才能对照".into());
    }
    let dir = portable::library_dir()?;

    // Reuse the shelf listing so the panel shows exactly the titles and grades
    // the shelf shows (companion md included).
    let progress = {
        let store = state.progress.lock()?;
        store.snapshot()
    };
    let mut cache = state.library_meta.lock()?;
    let signals_all = book_signals::read_all_cached();
    let entries = library::list_library_cached(&dir, &progress, &mut cache, &signals_all);
    drop(cache);

    let mut inputs = Vec::with_capacity(file_names.len());
    for file_name in &file_names {
        // Same guard as `meta_path_for` / `library_cover_path`: a plain file
        // name inside the library, never a path.
        if file_name.is_empty()
            || std::path::Path::new(file_name)
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err("无效的书名".into());
        }
        if file_name.to_ascii_lowercase().ends_with(".pdf") {
            return Err("PDF 暂不参与同书对照".into());
        }
        let Some(entry) = entries.iter().find(|e| &e.file_name == file_name) else {
            return Err(format!("不在书库中：{file_name}").into());
        };
        let path = dir.join(file_name);
        if !path.is_file() {
            return Err(format!("不在书库中：{file_name}").into());
        }
        if entry.open_error.is_some() {
            return Err(format!("打不开：{file_name}").into());
        }

        // Cached signals only count for the file revision they were computed
        // from — the same rule the shelf grades by.
        let rev = library::file_rev(&path);
        let mut signals = signals_all
            .get(file_name)
            .filter(|s| s.rev == rev && s.analysis_kind == book_signals::ANALYSIS_KIND)
            .cloned()
            .or_else(|| book_signals::analyze_path_now(&path, file_name, &rev))
            .ok_or_else(|| format!("无法分析：{file_name}"))?;
        // Use the shelf's live identifier class, not the cache's: the shelf
        // re-classifies from the current OPF (`library.rs`), so an old cache
        // must not make the 标识符 axis disagree with the badge next to it.
        signals.id_quality = entry.id_quality;

        inputs.push(book_compare::CompareInput {
            file_name: file_name.clone(),
            title: entry.title.clone(),
            quality: entry.quality.clone(),
            size_bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            signals,
        });
    }

    book_compare::compare(&inputs)
}

/// Open one book's editable metadata (the companion md) for the 编辑元数据
/// panel. Reads the md per call — never part of the list hot path.
#[tauri::command(async)]
fn get_book_meta(
    file_name: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<book_meta::BookMetaView> {
    let dir = portable::library_dir()?;
    let md_path = library::meta_path_for(&dir, &file_name)?;
    let path = dir.join(&file_name);
    if !path.is_file() {
        return Err("书不在书库中".into());
    }
    let overlay = read_meta_file(&md_path)?;
    let profile = {
        let mut cache = state.library_meta.lock()?;
        cache.profile(&path, &dir)
    };
    Ok(book_meta::view_for(&profile, overlay.as_ref()))
}

/// Re-read the book's own metadata and rebuild the 编辑元数据 form from it
/// (清空手填、填充原书字段)。The panel only fills the form with the result —
/// saving stays an explicit separate action by the user.
#[tauri::command]
async fn reread_book_meta(
    file_name: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<book_meta::BookMetaView> {
    let dir = portable::library_dir()?;
    // Reuse the companion-path guard so IPC cannot point us outside the library.
    let _ = library::meta_path_for(&dir, &file_name)?;
    let path = dir.join(&file_name);
    if !path.is_file() {
        return Err("书不在书库中".into());
    }
    let profile = {
        let mut cache = state.library_meta.lock()?;
        cache.profile(&path, &dir)
    };
    let book = openers::open_any(&path)?;
    let metadata = book.metadata();
    Ok(book_meta::reread_view_for(&profile, &metadata))
}

/// Save one book's metadata to its companion md, overwriting its metadata block
/// (the highlight archive and the user's own prose below stay untouched). The md
/// is program-maintained — the UI panel is the only editing surface. The two
/// provenance fields (`originalBookFile` / `md5`) are never written here: they
/// are stamped once, when the book first enters the shelf.
#[tauri::command]
async fn set_book_meta(
    file_name: String,
    fields: book_meta::BookMetaFields,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<()> {
    let dir = portable::library_dir()?;
    let md_path = library::meta_path_for(&dir, &file_name)?;
    let path = dir.join(&file_name);
    if !path.is_file() {
        return Err("书不在书库中".into());
    }
    // Serialise against highlight/note writes for the whole multi-step rename.
    let _md = notes::lock_md_writes()?;

    let existing = read_meta_file(&md_path)?;
    // File-bound profile (dc:title base + progress key). Opening an epub only
    // happens on a cache miss; saving metadata is low-frequency, so fine.
    let profile = state.library_meta.lock()?.profile(&path, &dir);
    // 落档要趁改名之前：`originalBookFile` 记的是「它进来时叫什么」。已经在书架
    // 里但还没落过档（旧版本导入、或用户直接丢进 data/library）的书在这里补上。
    if existing
        .as_ref()
        .is_none_or(|m| m.original_book_file.is_none() || m.md5.is_none())
    {
        if let Err(err) = notes::stamp_import_identity(&path, &file_name) {
            eprintln!("落档失败（{file_name}）：{err}");
        }
    }
    let existing = read_meta_file(&md_path)?;

    // The name this book will have after the save: always the join of the
    // fields (there is no hand-written override). The library file is renamed
    // to its cleaned form so the on-disk name matches what the shelf shows.
    let staged = BookMeta {
        title: clean_title(&fields.title),
        subtitle: clean_title(&fields.subtitle),
        volume: clean_title(&fields.volume),
        author: clean_person_list(&fields.author),
        translator: clean_person_list(&fields.translator),
        year: clean_title(&fields.year),
        publisher: clean_title(&fields.publisher),
        isbn: clean_title(&fields.isbn),
        ..Default::default()
    };
    let display_title = resolved_title(Some(&staged), &profile.title);
    let old_stem = library::epub_stem(&file_name);
    let desired_stem = library::clean_file_stem(&display_title);
    let md_name = format!("{file_name}.md");
    let extension = book_extension(&file_name).unwrap_or("epub");
    let target_stem = library::unique_stem_ignoring(
        &dir,
        &desired_stem,
        extension,
        &[file_name.as_str(), md_name.as_str()],
    );
    let needs_rename = !old_stem.eq_ignore_ascii_case(&target_stem);

    let meta = BookMeta {
        // 落档字段纯透传：`set_book_meta` 不写它们（写入时机是「首次进书架」）。
        original_book_file: existing.as_ref().and_then(|m| m.original_book_file.clone()),
        md5: existing.as_ref().and_then(|m| m.md5.clone()),
        title: clean_title(&fields.title),
        subtitle: clean_title(&fields.subtitle),
        volume: clean_title(&fields.volume),
        author: clean_person_list(&fields.author),
        translator: clean_person_list(&fields.translator),
        year: clean_title(&fields.year),
        publisher: clean_title(&fields.publisher),
        isbn: clean_title(&fields.isbn),
    };
    let final_name = if needs_rename {
        let new_name = library::rename_book_files(&dir, &file_name, &target_stem)?;
        let final_md = library::meta_path_for(&dir, &new_name)?;
        // `id:` / `path:` progress keys survive a rename untouched; only the
        // `lib:` key (which embeds the file name) must be carried over, along
        // with the cached quality signals under the old name. Highlights need
        // no migration: the book's md travels with the book file.
        let new_lib_key = format!("lib:{}.{}", target_stem.to_lowercase(), extension);
        let migrate = (|| -> crate::error::Result<()> {
            if profile.progress_key.starts_with("lib:") {
                // The key embeds the file name *and its format*: renaming a PDF
                // must not carry the EPUB of the same title along.
                state
                    .progress
                    .lock()?
                    .rename_key(&profile.progress_key, &new_lib_key)?;
            }
            book_signals::rename_key(&file_name, &new_name);
            // Drop cached shelf metadata/cover bytes for the old path/name so
            // the next listing/profile call rebuilds them under the new identity.
            if let Ok(mut cache) = state.library_meta.lock() {
                cache.remove(&path);
            }
            if let Ok(mut cache) = state.covers.lock() {
                cache.remove(&file_name);
            }
            write_meta_file(&final_md, &meta)?;
            Ok(())
        })();
        if let Err(err) = migrate {
            // Roll the rename and the migrated keys back so a failed save never
            // leaves the book renamed with stale progress/md state.
            if profile.progress_key.starts_with("lib:") {
                if let Ok(mut store) = state.progress.lock() {
                    let _ = store.rename_key(&new_lib_key, &profile.progress_key);
                }
            }
            book_signals::rename_key(&new_name, &file_name);
            let back = library::rename_book_files(&dir, &new_name, old_stem);
            if let Ok(mut cache) = state.library_meta.lock() {
                cache.remove(&dir.join(&new_name));
                cache.remove(&path);
            }
            if let Ok(mut cache) = state.covers.lock() {
                cache.remove(&new_name);
                cache.remove(&file_name);
            }
            let hint = if back.is_ok() {
                "已回滚书文件改名"
            } else {
                "回滚书文件改名失败，请检查书库目录"
            };
            return Err(format!("{err}（{hint}）").into());
        }
        new_name
    } else {
        write_meta_file(&md_path, &meta)?;
        file_name.clone()
    };
    // The md changed under the shelf's cache: drop the old and (after a rename)
    // the new key. The book profile itself is file-bound and stays valid.
    if let Ok(mut cache) = state.library_meta.lock() {
        cache.forget_meta(&file_name);
        cache.forget_meta(&final_name);
    }
    Ok(())
}

/// Remove a library book: its file (with the companion md: metadata +
/// highlights + user notes) goes to the Recycle Bin first, then the progress
/// and cached quality signals keyed to it are dropped. Callers must confirm
/// with the user first.
#[tauri::command]
fn delete_book(
    file_name: String,
    progress_key: String,
    state: tauri::State<'_, AppState>,
) -> crate::error::Result<()> {
    validate_progress_key(&progress_key)?;
    let dir = portable::library_dir()?;
    library::delete_book_from(&dir, &file_name)?;
    state.progress.lock()?.remove(&progress_key)?;
    // Drop any cached metadata / cover bytes for the removed file.
    let deleted = dir.join(&file_name);
    if let Ok(mut cache) = state.library_meta.lock() {
        cache.remove(&deleted);
    }
    if let Ok(mut cache) = state.covers.lock() {
        cache.remove(&file_name);
    }
    book_signals::remove(&file_name);
    Ok(())
}

#[tauri::command]
fn pending_book() -> Option<String> {
    std::env::var("ICED_READER_OPEN")
        .ok()
        .filter(|p| !p.is_empty())
}

/// Whole-book chapter weights for an EPUB whose first-import analysis was still
/// running when it was opened. `open_book` reads them from the signals cache, so
/// a freshly imported book comes back with none (its analysis runs in the
/// background). The shelf's analysis fills `book-signals.json` a moment later;
/// this returns the per-spine char counts then, and empty while it is still in
/// flight. PDFs never need it (one page = one unit, weights set in `open_book`).
#[tauri::command]
fn chapter_weights(file_name: String) -> crate::error::Result<Vec<u64>> {
    let as_path = std::path::Path::new(&file_name);
    if file_name.is_empty()
        || as_path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err("无效的书名".into());
    }
    let dir = portable::library_dir()?;
    let path = dir.join(as_path);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    // Only the current file revision counts, exactly like the shelf's grading
    // (and only weights matching the current spine — see
    // `book_signals::weights_for_current_spine`).
    let rev = library::file_rev(&path);
    let all = book_signals::read_all_cached();
    Ok(book_signals::weights_for_current_spine(
        all.get(&file_name),
        &rev,
    ))
}

#[tauri::command]
fn close_book(id: String, state: tauri::State<'_, AppState>) -> crate::error::Result<()> {
    state.books.lock()?.remove(&id);
    Ok(())
}

fn disable_browser_accelerators(window: &tauri::WebviewWindow) {
    let _ = window.with_webview(|webview| {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings3;
        use windows::core::Interface;
        let controller = webview.controller();
        if let Ok(core) = unsafe { controller.CoreWebView2() } {
            if let Ok(settings) = unsafe { core.Settings() } {
                if let Ok(settings3) = settings.cast::<ICoreWebView2Settings3>() {
                    let _ = unsafe { settings3.SetAreBrowserAcceleratorKeysEnabled(false) };
                }
            }
        }
    });
}

/// Show a native error box when startup fails before the main window exists
/// (for example a read-only data directory next to the portable exe).
#[cfg(windows)]
fn show_startup_error(message: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let text: Vec<u16> = format!("{message}\0").encode_utf16().collect();
    let title: Vec<u16> = "IcedReader\0".encode_utf16().collect();
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn show_startup_error(message: &str) {
    eprintln!("{message}");
}

pub fn run() {
    portable::prepare_webview_env();
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            books: Mutex::new(HashMap::new()),
            progress: Mutex::new(ProgressStore::in_memory()),
            settings: Mutex::new(SettingsStore::in_memory(std::path::PathBuf::from("fonts"))),
            annotations: Mutex::new(AnnotationStore::in_memory()),
            library_meta: Mutex::new(library::LibraryMetaCache::default()),
            covers: Arc::new(Mutex::new(library::CoverCache::default())),
        })
        .setup(|app| {
            portable::ensure_layout()?;
            if let Ok(file) = portable::progress_file() {
                match ProgressStore::open(file.clone()) {
                    Ok(store) => {
                        if let Ok(mut slot) = app.state::<AppState>().progress.lock() {
                            *slot = store;
                        }
                    }
                    Err(err) => {
                        eprintln!("读取进度文件失败：{err}");
                        // Never fall back to a silent in-memory store that
                        // pretends every save succeeded: keep the path and make
                        // save_progress return the error to the UI.
                        if let Ok(mut slot) = app.state::<AppState>().progress.lock() {
                            *slot = ProgressStore::unavailable(file, err.to_string());
                        }
                    }
                }
            }
            if let (Ok(file), Ok(fonts_dir)) = (portable::settings_file(), portable::fonts_dir()) {
                if let Ok(store) = SettingsStore::open(file, fonts_dir) {
                    if let Ok(mut slot) = app.state::<AppState>().settings.lock() {
                        *slot = store;
                    }
                }
            }
            if let Ok(dir) = portable::library_dir() {
                if let Ok(mut slot) = app.state::<AppState>().annotations.lock() {
                    *slot = AnnotationStore::with_library_dir(dir);
                }
            }
            let webview_dir = portable::webview_dir()?;
            let conf = app
                .config()
                .app
                .windows
                .first()
                .cloned()
                .ok_or("missing window config")?;
            let window = tauri::WebviewWindowBuilder::from_config(app, &conf)?
                .data_directory(webview_dir)
                .build()?;
            let _ = window.set_title(&window_title(&conf.title));
            window_state::attach(&window);
            disable_browser_accelerators(&window);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            open_book,
            close_book,
            list_library,
            import_books,
            compare_books,
            get_book_meta,
            reread_book_meta,
            set_book_meta,
            delete_book,
            resource_origin,
            pending_book,
            chapter_weights,
            get_chapter,
            save_progress,
            list_annotations,
            add_annotation,
            set_annotation_pos,
            delete_annotation,
            save_note,
            delete_note,
            read_notes,
            get_font_settings,
            set_use_original_fonts,
            set_font_scale,
            install_font,
            clear_font
        ])
        .register_asynchronous_uri_scheme_protocol("icedreader", protocol::handle_async)
        .run(tauri::generate_context!());
    if let Err(err) = result {
        let message = format!(
            "IcedReader 启动失败：{err}\n\n请确认程序所在目录可写（不要放在 Program Files 等只读目录）。"
        );
        eprintln!("{message}");
        show_startup_error(&message);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{import_books_into, validate_progress_key, window_title};

    #[test]
    fn progress_key_validation_rejects_garbage() {
        assert!(validate_progress_key("id:urn:isbn:9787111111115").is_ok());
        assert!(validate_progress_key("lib:示例书.epub").is_ok());
        assert!(validate_progress_key("path:c:/books/a.epub").is_ok());
        for bad in ["", "lib", "lib:", "foo:bar", "id:   ", "lib:a\nb"] {
            assert!(validate_progress_key(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn title_always_contains_version() {
        let title = window_title("IcedReader");
        assert!(title.starts_with(&format!("IcedReader {}", env!("CARGO_PKG_VERSION"))));
    }

    #[test]
    fn import_books_counts_new_existing_and_unsupported() {
        use std::fs;
        let root = std::env::temp_dir().join("icedreader-import-books");
        let _ = fs::remove_dir_all(&root);
        let src = root.join("src");
        let library = root.join("library");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&library).unwrap();
        fs::write(src.join("新书.epub"), b"new").unwrap();
        fs::write(src.join("已有.pdf"), b"new-pdf").unwrap();
        fs::write(src.join("说明.txt"), b"no").unwrap();
        fs::write(library.join("已有.pdf"), b"old").unwrap();

        let paths = vec![
            src.join("新书.epub").to_string_lossy().into_owned(),
            src.join("已有.pdf").to_string_lossy().into_owned(),
            src.join("说明.txt").to_string_lossy().into_owned(),
        ];
        let outcome = import_books_into(&library, &paths).unwrap();

        assert_eq!(outcome.imported, 1);
        assert_eq!(outcome.existing, 1);
        assert_eq!(outcome.skipped, vec!["说明.txt".to_string()]);
        assert!(outcome.failed.is_empty());
        assert_eq!(fs::read(library.join("新书.epub")).unwrap(), b"new");
        // Same-name import reuses the existing file instead of overwriting it.
        assert_eq!(fs::read(library.join("已有.pdf")).unwrap(), b"old");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn title_has_hash_when_env_injected() {
        let title = window_title("IcedReader");
        match option_env!("ICED_READER_GIT_HASH") {
            Some(hash) if !hash.is_empty() => {
                assert_eq!(
                    title,
                    format!("IcedReader {} ({hash})", env!("CARGO_PKG_VERSION"))
                );
            }
            _ => assert_eq!(title, format!("IcedReader {}", env!("CARGO_PKG_VERSION"))),
        }
    }
}
