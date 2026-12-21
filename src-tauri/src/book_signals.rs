//! Book signals: a content fingerprint plus quality signals, computed once on
//! first import and cached in `data/book-signals.json` keyed by file revision.
//!
//! Purpose (product decided): detect duplicate editions already in the shelf
//! (hint only, never auto-merge) and grade each book 优/良/中 so the user can
//! pick the better *version* of the same work. Absolute badges also drive
//! unread sort. Everything is deterministic, local and explainable — no AI,
//! no per-list recomputation of fingerprints.
//!
//! Axes that distinguish editions: cleanliness (乱码 / □ / 换行), apparatus
//! (词注 / 上标注文), real plates (not 1KB dingbats or two covers), OPF
//! identifier (checksummed ISBN > ASIN > 内部编号). File-name ISBN is a
//! tooltip hint only — dump sites stamp paper ISBNs on Kindle/Calibre files.
//! 优 = no defects and at least three of those strengths (so an annotated
//! UUID 大型注译本 can outrank a bare dump). 良 = clean but thin. 中 = defects.
//!
//! Everything above is measured **per book**: the badge and its 依据 must not
//! move when an unrelated copy lands on the shelf. `book_compare` computes the
//! relative verdicts for copies of one work; it is deliberately not folded into
//! `quality_plus`/`quality_minus` and belongs to the 同书对照 panel
//! (`docs/ideas/book-compare.md`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use iced_reader_core::Book;
use iced_reader_epub::{expand_word_notes, href_file_key, ImageStats};
use serde::{Deserialize, Serialize};

use crate::portable;

/// [`BookSignals::chapter_chars`] counted per spine *slice* (TOC-as-chapters).
/// 2 = the slice list keeps the pages the OPF spine lists in front of the first
/// TOC entry (cover / 扉页 / 前言 — `EpubBook::with_front_matter`); kind 1
/// weights describe a list without those pages and must never be mixed with it.
/// 3 = a TOC unit includes the unreferenced OPF documents that follow it
/// (a chapter split into a title document plus a body document). Kind 2
/// weights describe only the TOC-called document, so they are far too small
/// for those books.
pub const CHAPTER_CHARS_PER_SPINE: u8 = 3;
/// Cache generation for the whole [`BookSignals`] blob
/// ([`BookSignals::analysis_kind`]). Bump whenever the numbers change meaning:
/// `open_book` recomputes entries from older generations, and the shelf refuses
/// to group on a fingerprint computed under a different rule.
/// History: 2 = `sup_count` is bracket notes (`[n]`), not every `<sup>`
/// (exponents like 10^-43 must not count); kind 1 caches skip the sup bonus
/// until the book is reopened.
/// 3 = `<?xml … ?>` no longer counted as body text, plus the
/// `img_referenced` / `img_css_only` / `img_orphan` breakdown; kind ≤ 2 caches
/// carry a `fingerprint` inflated by the XML declaration, so they must be
/// recomputed before 同书 grouping can be trusted.
/// 4 = the flattened spine keeps the front matter ([`SPINE_FRONT_MATTER_KIND`]):
/// kind ≤ 3 `fingerprint` / `headings` / `chapter_chars` describe the old,
/// shorter chapter list.
/// 5 = `chapter_body_shas`: notes are cut out of the hashed text, and
/// `headings` no longer contains note text. Kind ≤ 4 `headings` can differ
/// between two packings of one text purely because one kept its notes inline
/// (inside `<h2>`) and the other moved them to a chapter-end list.
/// 6 = standard EPUB3 `epub:type="noteref"` footnotes expand into the slice
/// (`expand_word_notes`), so `chapter_chars` for such books now includes the
/// note blocks that travel with their markers; kind ≤ 5 weights describe the
/// old, note-less slices.
pub const ANALYSIS_KIND: u8 = 6;
/// Kind at which [`BookSignals`] started describing the spine *with* the pages
/// before the first TOC entry (see `EpubBook::with_front_matter`).
///
/// Deliberately a generation of its own, not [`REFERENCED_IMAGE_KIND`]: that
/// one doubles as a *feature* watermark (`analysis_kind >=` in [`grade`] /
/// [`plate_counts`]), so a kind-3 cache must still grade by its reference
/// breakdown while it waits to be recomputed.
pub const SPINE_FRONT_MATTER_KIND: u8 = 4;
/// The body-fingerprint generation must be newer than the front-matter one;
/// this also keeps [`SPINE_FRONT_MATTER_KIND`] referenced (it documents a
/// historical cache layout rather than a current code path).
const _: () = assert!(ANALYSIS_KIND > SPINE_FRONT_MATTER_KIND);
/// `analysis_kind` at which plates switched from "every image in the package"
/// to "images the text references". Older caches keep the old reading (see
/// [`grade`]) so upgrading does not move a single shelf badge.
pub const REFERENCED_IMAGE_KIND: u8 = 3;
/// A "real" illustration, not a 1KB dingbat or footnote glyph.
const SUBSTANTIAL_IMAGE_KB: f64 = 20.0;
/// Need this many substantial images (or a truncated scan) to count as illustrated.
const SUBSTANTIAL_IMAGE_MIN: u64 = 8;
/// □ per thousand characters above this is a typesetting defect (sparse OCR
/// squares in a long classic are only mentioned, not a 中).
const MISSING_CHAR_PER_K: f64 = 2.0;
/// Traditional `[n]`-style notes (`<sup>[1]</sup>`), not bare exponents.
/// Below this, ignore (a handful of citations).
const SUP_NOTE_MIN: u64 = 10;
/// Two copies are "near-identical" when at least this share of their chapters
/// has byte-identical body text (notes removed). 99% of a 1000-chapter book
/// allows 10 real differences — enough for a moved note or a fixed typo, far
/// too strict for two different books.
pub const NEAR_SAME_PERCENT: usize = 99;

/// How trustworthy the epub's own identifier is (best first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IdQuality {
    /// Real ISBN-13 (978/979 + checksum) or checksummed ISBN-10.
    Isbn,
    /// Store-ish alphanumeric id (Amazon ASIN etc.).
    Asin,
    /// A stable non-random id of unknown shape.
    Other,
    /// Random UUID — regenerated by most repacking tools.
    RandomUuid,
    /// No identifier at all.
    None,
}

impl IdQuality {
    pub fn rank(self) -> u8 {
        match self {
            IdQuality::Isbn => 3,
            IdQuality::Asin => 2,
            IdQuality::Other => 1,
            IdQuality::RandomUuid | IdQuality::None => 0,
        }
    }
}

/// Classify one identifier string. ISBN wins, ASIN (10-char alnum incl. at
/// least one letter) next, bare uuids are treated as repack noise.
/// A bare 10-digit string is **not** an ISBN (Kindle/ebookbase ids look like
/// that); ISBN-13 must be 978/979 with checksum, ISBN-10 must checksum.
pub fn classify_identifier(id: &str) -> IdQuality {
    let t = id.trim();
    if t.is_empty() {
        return IdQuality::None;
    }
    if looks_like_isbn(t) {
        return IdQuality::Isbn;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("urn:uuid") || is_uuid(t) {
        return IdQuality::RandomUuid;
    }
    let alnum: String = t.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if alnum.len() == 10 && t.len() <= 16 && alnum.chars().any(|c| c.is_ascii_alphabetic()) {
        return IdQuality::Asin;
    }
    IdQuality::Other
}

/// Best identifier class among a book's OPF `dc:identifier` values.
pub fn best_id_quality(ids: &[String]) -> IdQuality {
    ids.iter()
        .map(|s| classify_identifier(s))
        .max_by_key(|q| q.rank())
        .unwrap_or(IdQuality::None)
}

/// Digit-window ISBN-13 (978/979 + checksum) anywhere in `s`. Used to notice
/// a real ISBN sitting in the file name when the OPF id is a UUID / Kindle
/// number — mention only, never a +2 优 bump (filename ISBNs are often added
/// by dump sites).
pub fn text_has_isbn13(s: &str) -> bool {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 13 {
        return false;
    }
    let b = digits.as_bytes();
    for i in 0..=b.len() - 13 {
        if (b[i..].starts_with(b"978") || b[i..].starts_with(b"979"))
            && is_isbn13(&digits[i..i + 13])
        {
            return true;
        }
    }
    false
}

fn looks_like_isbn(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    let rest = lower
        .trim_start_matches("urn:isbn:")
        .trim_start_matches("isbn:")
        .trim_start_matches("isbn-13:")
        .trim_start_matches("isbn-10:")
        .trim();
    let compact: String = rest
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == 'x' || *c == 'X')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    is_isbn13(&compact) || is_isbn10(&compact)
}

fn is_isbn13(d: &str) -> bool {
    if d.len() != 13 || !(d.starts_with("978") || d.starts_with("979")) {
        return false;
    }
    let mut sum = 0u32;
    for (i, c) in d.chars().enumerate() {
        let Some(n) = c.to_digit(10) else {
            return false;
        };
        sum += n * if i % 2 == 0 { 1 } else { 3 };
    }
    sum.is_multiple_of(10)
}

fn is_isbn10(d: &str) -> bool {
    if d.len() != 10 {
        return false;
    }
    let mut sum = 0u32;
    for (i, c) in d.chars().enumerate() {
        let n = if i == 9 && c == 'X' {
            10
        } else if let Some(n) = c.to_digit(10) {
            n
        } else {
            return false;
        };
        sum += n * (10 - i as u32);
    }
    sum.is_multiple_of(11)
}

fn is_uuid(s: &str) -> bool {
    let s = s.trim();
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match b {
            b'-' => matches!(i, 8 | 13 | 18 | 23),
            _ => b.is_ascii_hexdigit(),
        })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookSignals {
    /// File revision this signal set was computed for (len+mtime).
    pub rev: String,
    /// Total visible characters (whitespace removed) of the spine documents.
    pub chars: u64,
    /// Per-document text sha256 (first 16 hex) in spine order. Equal sequences
    /// ⇒ the very same typesetting, even if repacked/renamed.
    pub chapter_shas: Vec<String>,
    /// Same order and meaning as `chapter_shas`, but with note containers
    /// (`duokan-note` spans, chapter-end `duokan-footnote-content` lists,
    /// EPUB3 footnote asides) cut out first. Two packings of one text that only
    /// differ in *where* the notes live are byte-identical here, while
    /// `chapter_shas` is not. Empty for caches from before [`ANALYSIS_KIND`] 5;
    /// read it through [`body_shas`].
    #[serde(default)]
    pub chapter_body_shas: Vec<String>,
    /// Per-document raw visible-text char counts in spine order (entities
    /// decoded, whitespace kept — the same char regime as the front-end text
    /// nodes). Whole-book position weights for the 全书% readout and 按位置跳转.
    #[serde(default)]
    pub chapter_chars: Vec<u64>,
    /// Current slice-list generation — [`CHAPTER_CHARS_PER_SPINE`]. Each spine
    /// unit is a reading slice (TOC fragment), not a reused whole-file length;
    /// missing or older weights must be recomputed (see
    /// [`weights_for_current_spine`]).
    #[serde(default)]
    pub chapter_chars_kind: u8,
    /// sha of the joined `chapter_shas` — cheap group key.
    pub fingerprint: String,
    /// Replacement character count (mojibake) across the spine text.
    pub mojibake: u64,
    /// `<br` occurrences (hard line breaks) across spine documents.
    pub br_count: u64,
    /// Empty paragraphs. Collected, not scored — spacer p tags are common.
    pub empty_p: u64,
    /// `<img` occurrences inside spine documents.
    pub img_count: u64,
    /// First heading text of each spine document (empty when none).
    pub headings: Vec<String>,
    pub id_quality: IdQuality,
    pub has_creator: bool,
    /// Whole-archive image files / decoded bytes (bounded scan; truncated flag
    /// means the scan stopped early because the book is image-heavy).
    pub img_files: u64,
    pub img_bytes: u64,
    pub img_truncated: bool,
    /// Image files ≥ 20KB (covers and plates, not 1KB glyphs).
    #[serde(default)]
    pub img_substantial: u64,
    /// Images a content document (HTML/XHTML/NCX) points at. Measured
    /// separately from `img_files` (the whole manifest) so a repack that
    /// leaves stale covers or promo art in the package is visible as such
    /// rather than reading as extra plates. See `docs/ideas/book-compare.md`.
    #[serde(default)]
    pub img_referenced: u64,
    /// Of `img_referenced`, those ≥ 20KB — the candidate "plates" definition;
    /// grading still uses `img_substantial` for now.
    #[serde(default)]
    pub img_referenced_substantial: u64,
    /// Bytes of the images the text references. Together with
    /// `img_orphan_bytes` it splits `img_bytes` three ways, so the 同书对照
    /// panel can say *why* one copy is bigger (cover bytes are the remainder).
    #[serde(default)]
    pub img_referenced_bytes: u64,
    /// Images only a stylesheet points at (a swapped cover background lands
    /// here while the old one becomes an orphan).
    #[serde(default)]
    pub img_css_only: u64,
    /// Images nothing in the package points at — leftover covers, promo art.
    #[serde(default)]
    pub img_orphan: u64,
    #[serde(default)]
    pub img_orphan_bytes: u64,
    /// The image reference scan was cut short; the four fields above are then
    /// not trustworthy.
    #[serde(default)]
    pub img_refs_truncated: bool,
    /// `data-wr-footernote` attributes across unique spine files.
    #[serde(default)]
    pub word_notes: u64,
    /// U+25A1 white square in visible text (OCR / missing-glyph placeholders).
    #[serde(default)]
    pub missing_chars: u64,
    /// Superscript tags across unique spine files (traditional [n] notes).
    #[serde(default)]
    pub sup_count: u64,
    /// Cache generation the entry was written under — [`ANALYSIS_KIND`].
    /// Missing/0 or older recomputes on the next open.
    #[serde(default)]
    pub analysis_kind: u8,
    /// PDF-only quality signals, stored as measured by
    /// `crates/formats-pdf/src/quality.rs`. EPUB entries leave this empty and
    /// PDF entries leave the EPUB-only fields at their defaults: the two
    /// formats are graded by different questions.
    #[serde(default)]
    pub pdf: Option<iced_reader_pdf::PdfQuality>,
}

/// Collection-time raw stats of one spine document.
struct Scan {
    text: String,
    mojibake: u64,
    br: u64,
    empty_p: u64,
    imgs: u64,
    headings: Vec<String>,
    word_notes: u64,
    missing_chars: u64,
    sup: u64,
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let tail = &s[i..];
        let mut replaced = false;
        for (ent, rep) in [
            ("&amp;", "&"),
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&quot;", "\""),
            ("&apos;", "'"),
            ("&#39;", "'"),
            ("&nbsp;", " "),
        ] {
            if tail.starts_with(ent) {
                out.push_str(rep);
                i += ent.len();
                replaced = true;
                break;
            }
        }
        if replaced {
            continue;
        }
        // numeric: &#123; / &#x1f;
        if let Some(semi) = tail.find(';') {
            let cand = &tail[..semi];
            if let Some(rest) = cand.strip_prefix("&#") {
                let parsed = match rest.strip_prefix(['x', 'X']) {
                    Some(hexpart) => u32::from_str_radix(hexpart, 16),
                    None => rest.parse::<u32>(),
                };
                if let Ok(cp) = parsed {
                    if let Some(c) = char::from_u32(cp) {
                        if c != '\0' {
                            out.push(c);
                            i += semi + 1;
                            continue;
                        }
                    }
                }
            }
        }
        out.push('&');
        i += 1;
    }
    out
}

/// Lightweight HTML→visible-text scan. UTF-8 safe; handles comments,
/// script/style skipping, tags, headings (h1–h6), `<p>` emptiness, `<br>`,
/// `<img>` counting and mojibake counting. This is fingerprint text, not a
/// render — entity decoding is best-effort.
fn scan_html(raw: &str) -> Scan {
    let mut text = String::new();
    let mut mojibake = 0u64;
    let mut br = 0u64;
    let mut empty_p = 0u64;
    let mut imgs = 0u64;
    let mut missing_chars = 0u64;
    let mut sup = 0u64;
    let mut headings: Vec<String> = Vec::new();

    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut in_comment = false;
    let mut skip_until = None::<String>; // e.g. "/script" while inside script/style
    let mut p_depth = 0usize;
    let mut p_text_flags: Vec<bool> = Vec::new(); // per open <p>
    let mut heading: Option<String> = None; // current heading element name (lowercase)
    let mut heading_buf = String::new();
    let mut saw_visible = false;

    while i < n {
        let c = chars[i];
        if in_comment {
            if c == '-' && i + 2 < n && chars[i + 1] == '-' && chars[i + 2] == '>' {
                in_comment = false;
                i += 3;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(name) = skip_until.as_deref() {
            // inside <script>/<style>: find the closing tag (match on the char
            // array — byte slices do not line up once CJK text is present)
            if c == '<' && i + 1 < n && chars[i + 1] == '/' {
                let mut k = i + 2;
                let mut matches = true;
                for nc in name.chars() {
                    if k < n && chars[k].to_ascii_lowercase() == nc {
                        k += 1;
                    } else {
                        matches = false;
                        break;
                    }
                }
                if matches && k < n && chars[k].is_ascii_alphanumeric() {
                    // `</styles>` does not close `<style>`.
                    matches = false;
                }
                if matches {
                    // consume the whole closing tag
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    skip_until = None;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        if c == '<' {
            // find tag name
            let mut j = i + 1;
            if j < n && chars[j] == '!' {
                if j + 1 < n && chars[j + 1] == '-' && j + 2 < n && chars[j + 2] == '-' {
                    in_comment = true;
                    i = j + 3;
                    continue;
                }
                // other declarations (<!doctype …>): skip to '>'
                while i < n && chars[i] != '>' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
                continue;
            }
            // XML processing instruction (`<?xml … ?>`) — never visible text.
            // It used to fall through to the "stray <" branch, so the whole
            // declaration was counted as body: `chars` ran high by the
            // declaration's length and two editions with byte-identical text
            // fingerprinted differently purely over `standalone="no"`.
            if j < n && chars[j] == '?' {
                let mut k = j + 1;
                while k + 1 < n && !(chars[k] == '?' && chars[k + 1] == '>') {
                    k += 1;
                }
                if k + 1 < n {
                    i = k + 2;
                    continue;
                }
            }
            let mut name = String::new();
            if j < n && chars[j] == '/' {
                name.push('/');
                j += 1;
            }
            while j < n && (chars[j].is_ascii_alphanumeric()) {
                name.push(chars[j].to_ascii_lowercase());
                j += 1;
            }

            match name.as_str() {
                "" => {
                    // stray '<'
                    text.push('<');
                    i += 1;
                    continue;
                }
                "script" | "style" | "title" | "noscript" => {
                    skip_until = Some(name.clone());
                    i = j; // tag body will be skipped by the '>' walk below
                           // consume tag until '>'
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                "br" => {
                    br += 1;
                    // consume rest of tag
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                "sup" => {
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    // Peek inner text until </sup>; only `[1]` / `〔1〕` count
                    // as 注文. Bare `2` / `-43` are exponents (140亿年).
                    let mut inner = String::new();
                    let mut k = i;
                    while k < n {
                        if chars[k] == '<' && closing_tag_at(&chars, k, "sup") {
                            break;
                        }
                        if chars[k] == '<' {
                            while k < n && chars[k] != '>' {
                                k += 1;
                            }
                            if k < n {
                                k += 1;
                            }
                            continue;
                        }
                        inner.push(chars[k]);
                        k += 1;
                    }
                    if is_bracket_note_label(&inner) {
                        sup += 1;
                    }
                    continue;
                }
                "img" => {
                    imgs += 1;
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                "p" => {
                    p_depth += 1;
                    p_text_flags.push(false);
                    heading = None;
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                "/p" => {
                    if p_depth > 0 {
                        p_depth -= 1;
                        if let Some(flag) = p_text_flags.pop() {
                            if !flag {
                                empty_p += 1;
                            }
                        }
                    }
                    heading = None;
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                h if h.len() == 2
                    && h.starts_with('h')
                    && matches!(h.as_bytes()[1], b'1'..=b'6') =>
                {
                    heading = Some(h.to_string());
                    heading_buf.clear();
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                h if h.starts_with("/h")
                    && h.len() == 3
                    && matches!(h.as_bytes()[2], b'1'..=b'6') =>
                {
                    if heading.is_some() {
                        let t = heading_buf.trim().to_string();
                        headings.push(t);
                    }
                    heading = None;
                    heading_buf.clear();
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    // any other tag: skip to '>'
                    while i < n && chars[i] != '>' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
            }
        }
        // visible text
        if heading.is_some() {
            heading_buf.push(c);
        }
        text.push(c);
        if c == '\u{FFFD}' {
            mojibake += 1;
        }
        if c == '□' {
            missing_chars += 1;
        }
        if !c.is_whitespace() {
            saw_visible = true;
            if p_depth > 0 {
                if let Some(f) = p_text_flags.last_mut() {
                    *f = true;
                }
            }
        }
        i += 1;
    }
    let _ = saw_visible;
    Scan {
        text: text.trim().to_string(),
        mojibake,
        br,
        empty_p,
        imgs,
        headings,
        word_notes: count_ci(raw, "data-wr-footernote"),
        missing_chars,
        sup,
    }
}

fn closing_tag_at(chars: &[char], i: usize, name: &str) -> bool {
    if i + 1 >= chars.len() || chars[i] != '<' || chars[i + 1] != '/' {
        return false;
    }
    let mut k = i + 2;
    for nc in name.chars() {
        if k >= chars.len() || chars[k].to_ascii_lowercase() != nc {
            return false;
        }
        k += 1;
    }
    k < chars.len() && (chars[k] == '>' || chars[k].is_ascii_whitespace())
}

fn is_bracket_note_label(s: &str) -> bool {
    let t: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let inner = if let Some(mid) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        mid
    } else if let Some(mid) = t.strip_prefix('〔').and_then(|s| s.strip_suffix('〕')) {
        mid
    } else {
        return false;
    };
    !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit())
}

fn count_ci(hay: &str, needle: &str) -> u64 {
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return 0;
    }
    let mut c = 0u64;
    let mut i = 0;
    while i + n.len() <= h.len() {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            c += 1;
            i += n.len();
        } else {
            i += 1;
        }
    }
    c
}

fn norm_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Per-chapter body text hashes: note containers removed, whitespace removed.
/// Falls back to `chapter_shas` for caches written before [`ANALYSIS_KIND`] 5.
pub fn body_shas(s: &BookSignals) -> &[String] {
    if s.chapter_body_shas.is_empty() {
        &s.chapter_shas
    } else {
        &s.chapter_body_shas
    }
}

/// Parse the tag starting at `at` (which must be `<`). Returns
/// `(is_closing, lowercase_name, index_after_gt, self_closing)`.
fn tag_at(raw: &str, at: usize) -> Option<(bool, String, usize, bool)> {
    let b = raw.as_bytes();
    if b.get(at) != Some(&b'<') {
        return None;
    }
    let mut i = at + 1;
    let closing = b.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let start = i;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b':') {
        i += 1;
    }
    if i == start {
        return None; // `<!doctype`, `<!--`, `<?xml`
    }
    let name = raw[start..i].to_ascii_lowercase();
    let mut quote = 0u8;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'>' {
            let self_closing = i > at && b[i - 1] == b'/';
            return Some((closing, name, i + 1, self_closing));
        }
        i += 1;
    }
    None
}

/// True for an element whose text is apparatus, not body: Duokan inline notes
/// (`class="… duokan-note"`), its chapter-end note list
/// (`ol.duokan-footnote-content`, `li.duokan-footnote-item`), and EPUB3
/// footnote asides (`epub:type="footnote"` / `role="doc-footnote"`).
fn is_note_container(name: &str, tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    if lower.contains("duokan-note")
        || lower.contains("duokan-footnote-content")
        || lower.contains("duokan-footnote-item")
    {
        return true;
    }
    if !matches!(name, "aside" | "div" | "section") {
        return false;
    }
    lower.contains("epub:type=\"footnote\"")
        || lower.contains("epub:type='footnote'")
        || lower.contains("role=\"doc-footnote\"")
        || lower.contains("role='doc-footnote'")
}

/// Index just past the `</name>` that closes the element opened before `from`.
fn find_matching_close(raw: &str, mut pos: usize, name: &str) -> Option<usize> {
    let mut depth = 1usize;
    while pos < raw.len() {
        let rel = raw[pos..].find('<')?;
        let at = pos + rel;
        if raw[at..].starts_with("<!--") {
            let end = raw[at + 4..].find("-->")?;
            pos = at + 4 + end + 3;
            continue;
        }
        if let Some((closing, tag, end, self_closing)) = tag_at(raw, at) {
            if tag == name {
                if closing {
                    depth -= 1;
                    if depth == 0 {
                        return Some(end);
                    }
                } else if !self_closing {
                    depth += 1;
                }
            }
            pos = end;
        } else {
            pos = at + 1;
        }
    }
    None
}

/// Copy `raw` with note containers removed. Used only for the body fingerprint
/// and headings; the display path keeps the notes exactly where they were.
fn strip_note_blocks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw.as_bytes()[i] == b'<' {
            if let Some((closing, name, end, self_closing)) = tag_at(raw, i) {
                if !closing && is_note_container(&name, &raw[i..end]) {
                    if self_closing {
                        i = end;
                        continue;
                    }
                    if let Some(stop) = find_matching_close(raw, end, &name) {
                        i = stop;
                        continue;
                    }
                }
                out.push_str(&raw[i..end]);
                i = end;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn sha16(s: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new();
    d.update(s.as_bytes());
    let out = d.finalize();
    out[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Full-file MD5 (32 hex, lowercase) — the book file's own identity, stored in
/// the companion md's `md5` field the first time the app files the book.
///
/// A *file* identity, deliberately not the content fingerprint above: this
/// reader never rewrites a book file (it only renames it or sends it to the
/// Recycle Bin), so the bytes it imported are the bytes it will always see, and
/// a mismatch means the file was swapped behind the md's back. Read in a
/// streaming pass, so a 100 MB PDF costs one sequential read and no extra
/// memory.
pub fn file_md5(path: &std::path::Path) -> std::io::Result<String> {
    use md5::{Digest, Md5};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn file_of_href(href: &str) -> String {
    href.split(['#', '?']).next().unwrap_or(href).to_string()
}

/// Compute signals for an opened book. `rev` is the file revision used as the
/// cache key. Quality stats (fingerprint, mojibake, …) are per unique XHTML
/// file. `chapter_chars` is per spine *unit* (TOC slice + word-note expansion)
/// so 全书% / 划线 pos match the reading list.
pub fn analyze_book(
    book: &dyn Book,
    identifiers: &[String],
    has_creator: bool,
    rev: &str,
    images: ImageStats,
) -> crate::error::Result<BookSignals> {
    let spine = book.spine();
    let id_quality = best_id_quality(identifiers);

    let mut files: HashMap<String, String> = HashMap::new();
    let mut shas: Vec<String> = Vec::new();
    let mut body_shas: Vec<String> = Vec::new();
    let mut chars: u64 = 0;
    let mut mojibake = 0u64;
    let mut br_count = 0u64;
    let mut empty_p = 0u64;
    let mut img_count = 0u64;
    let mut word_notes = 0u64;
    let mut missing_chars = 0u64;
    let mut sup_count = 0u64;
    let mut headings: Vec<String> = Vec::new();

    for item in &spine {
        let file = file_of_href(&item.href);
        let key = href_file_key(&file);
        if files.contains_key(&key) {
            continue;
        }
        let raw = match read_spine_html(book, &file) {
            Ok(raw) => raw,
            Err(err) => {
                // One missing/corrupt spine document must not leave the whole
                // book forever ungraded and re-analysed on every shelf visit.
                eprintln!("分析跳过无法读取的章节（{file}）：{err}");
                String::new()
            }
        };
        let scan = scan_html(&raw);
        mojibake += scan.mojibake;
        br_count += scan.br;
        empty_p += scan.empty_p;
        img_count += scan.imgs;
        word_notes += scan.word_notes;
        missing_chars += scan.missing_chars;
        sup_count += scan.sup;
        let decoded = decode_entities(&scan.text);
        let normed = norm_ws(&decoded);
        chars += normed.chars().count() as u64;
        shas.push(sha16(&normed));
        // The same file with note containers removed: what the reader sees as
        // 正文. Headings come from this scan too, so an inline note inside an
        // `<h2>` cannot split one work into two shelf groups.
        let body_scan = scan_html(&strip_note_blocks(&raw));
        let body_normed = norm_ws(&decode_entities(&body_scan.text));
        body_shas.push(sha16(&body_normed));
        if let Some(first_heading) = body_scan.headings.first() {
            headings.push(norm_ws(first_heading));
        } else {
            headings.push(String::new());
        }
        let expanded = expand_word_notes(&raw, "http://icedreader.localhost/book/signals/");
        files.insert(key, expanded);
    }

    let mut chapter_chars: Vec<u64> = Vec::with_capacity(spine.len());
    for item in &spine {
        // Ask the format layer for the chapter exactly as the reader sees it:
        // a TOC unit may span several files (title page + body), and weights
        // must match the displayed slice or 全书% drifts.
        let html = book
            .chapter_html(&item.href, "http://icedreader.localhost/book/signals/")
            .unwrap_or_default();
        let slice_scan = scan_html(&html);
        let decoded = decode_entities(&slice_scan.text);
        chapter_chars.push(decoded.chars().count() as u64);
    }

    let fingerprint = sha16(&shas.join("|"));
    Ok(BookSignals {
        rev: rev.to_string(),
        chars,
        chapter_shas: shas,
        chapter_body_shas: body_shas,
        chapter_chars,
        chapter_chars_kind: CHAPTER_CHARS_PER_SPINE,
        fingerprint,
        mojibake,
        br_count,
        empty_p,
        img_count,
        headings,
        id_quality,
        has_creator,
        img_files: images.files as u64,
        img_bytes: images.bytes,
        img_truncated: images.truncated,
        img_substantial: images.substantial as u64,
        img_referenced: images.referenced as u64,
        img_referenced_substantial: images.referenced_substantial as u64,
        img_referenced_bytes: images.referenced_bytes,
        img_css_only: images.css_only as u64,
        img_orphan: images.orphan as u64,
        img_orphan_bytes: images.orphan_bytes,
        img_refs_truncated: images.refs_truncated,
        word_notes,
        missing_chars,
        sup_count,
        analysis_kind: ANALYSIS_KIND,
        pdf: None,
    })
}

/// Coarse 同书 fingerprint for PDFs: title, outline labels, producer and page
/// count. When all three text fields are empty there is no distinguishing
/// information, so return empty (the shelf never groups empty fingerprints).
pub(crate) fn pdf_fingerprint(
    pages: usize,
    title: &str,
    outline_key: &str,
    producer: &str,
) -> String {
    if title.is_empty() && outline_key.is_empty() && producer.is_empty() {
        String::new()
    } else {
        sha16(&format!(
            "pdf|{}|{}|{}|{}",
            pages, title, outline_key, producer
        ))
    }
}

/// First-import signals for a **PDF**: measured facts about what the reader can
/// do with it (text layer, font embedding, outline, metadata) plus a
/// fingerprint that groups identical files for the 同书 hint.
///
/// The EPUB-only fields stay at their defaults — [`grade`] must not be used on
/// these; the shelf calls [`grade_pdf`] instead.
/// Compute a book's signals **on a worker thread** and cache them.
///
/// Opening a book must not wait for a whole-document analysis: a 952-page PDF
/// spends ~1 s on it even with optimized dependencies, and an unoptimised
/// (dev-profile) build used to spend far longer — the reader showed a blank
/// window for that whole time. The analysis re-opens the file by path (a second
/// parse, but on a background thread) and writes into `book-signals.json`; the
/// shelf shows the grade from its next listing, and the reader's `warnings` are
/// read from that cache.
pub fn analyze_in_background(path: std::path::PathBuf, file_name: String, rev: String) {
    // One analysis per `(file, revision)`: reopening a book while its analysis
    // is still running must not queue a second pass (and a second write).
    let key = (file_name.clone(), rev.clone());
    {
        let Ok(mut pending) = in_flight().lock() else {
            return;
        };
        if !pending.insert(key.clone()) {
            return;
        }
    }
    std::thread::spawn(move || {
        // Drop-guard: even a panic clears the in-flight key, so the book is not
        // stuck as "already analysing" forever.
        let _in_flight = InFlight(key);
        analyze_path_now(&path, &file_name, &rev);
    });
}

/// Removes a `(file, revision)` key from [`in_flight`] when dropped.
struct InFlight((String, String));

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut pending) = in_flight().lock() {
            pending.remove(&self.0);
        }
    }
}

/// Analyze one book **by path**, store the result in the cache, and return it.
/// The single entry point for "produce this book's signals": the background
/// import path and the on-demand 同书对照 both go through it, so they can never
/// disagree about what a book's signals are. Metadata is read from the book
/// itself rather than passed in, for the same reason.
pub fn analyze_path_now(path: &std::path::Path, file_name: &str, rev: &str) -> Option<BookSignals> {
    let opener = crate::openers::opener_for(path)?;
    let signals = if opener.format_id() == iced_reader_core::PDF_FORMAT {
        analyze_pdf(path, rev).ok()?
    } else {
        let book = opener.open(path).ok()?;
        let meta = book.metadata();
        let images = iced_reader_epub::image_stats(path).unwrap_or_default();
        analyze_book(
            book.as_ref(),
            &meta.identifiers,
            !meta.authors.is_empty(),
            rev,
            images,
        )
        .ok()?
    };
    write_one(file_name, &signals);
    Some(signals)
}

pub fn analyze_pdf(path: &std::path::Path, rev: &str) -> crate::error::Result<BookSignals> {
    let doc = iced_reader_pdf::PdfDoc::open(path)?;
    let quality = iced_reader_pdf::analyze_quality(&doc);
    let info = doc.info();
    // Same file re-downloaded ⇒ same page count, title, outline labels and
    // producer. Deliberately coarse: the shelf only *hints* at duplicates.
    // Without any of title/outline/producer two unrelated page-count-equal
    // PDFs would collide on a non-empty hash, so leave the fingerprint empty
    // (the shelf never groups empty fingerprints).
    let outline_labels = flatten_toc_labels(&doc.outline());
    let fingerprint = pdf_fingerprint(
        quality.pages,
        info.title.as_deref().unwrap_or("").trim(),
        &outline_labels.join("/"),
        info.producer.as_deref().unwrap_or("").trim(),
    );
    Ok(BookSignals {
        rev: rev.to_string(),
        chars: 0,
        chapter_shas: Vec::new(),
        chapter_body_shas: Vec::new(),
        chapter_chars: Vec::new(),
        chapter_chars_kind: CHAPTER_CHARS_PER_SPINE,
        fingerprint,
        mojibake: 0,
        br_count: 0,
        empty_p: 0,
        img_count: 0,
        headings: Vec::new(),
        id_quality: IdQuality::None,
        has_creator: quality.has_author,
        img_files: 0,
        img_bytes: 0,
        img_truncated: false,
        img_substantial: 0,
        img_referenced: 0,
        img_referenced_substantial: 0,
        img_referenced_bytes: 0,
        img_css_only: 0,
        img_orphan: 0,
        img_orphan_bytes: 0,
        img_refs_truncated: false,
        word_notes: 0,
        missing_chars: 0,
        sup_count: 0,
        analysis_kind: ANALYSIS_KIND,
        pdf: Some(quality),
    })
}

fn flatten_toc_labels(nodes: &[iced_reader_pdf::OutlineNode]) -> Vec<String> {
    let mut out = Vec::new();
    for node in nodes {
        if !node.title.trim().is_empty() {
            out.push(node.title.clone());
        }
        out.extend(flatten_toc_labels(&node.children));
    }
    out
}

/// Grade a PDF by **what the reader can do with it** (decided 2026-09-15):
/// 优 = real text, fully embedded fonts and a usable outline; 良 = a text layer
/// (real or OCR) but something missing; 中 = a plain scan with no text at all.
pub fn grade_pdf(s: &BookSignals) -> Grade {
    use iced_reader_pdf::TextLayer;

    let Some(pdf) = &s.pdf else {
        return Grade {
            label: "中",
            plus: Vec::new(),
            minus: vec!["缺少 PDF 信号（请重新打开一次）".into()],
        };
    };
    let mut plus: Vec<String> = Vec::new();
    let mut minus: Vec<String> = Vec::new();
    // The three strengths the 优 rule is built on (用户 2026-09-15 口径).
    let mut core = 0u8;
    // Anything that should keep a book off 优 without being a defect.
    let mut caveats = 0u8;

    plus.push(format!("{} 页", pdf.pages));

    match pdf.text_layer {
        TextLayer::MachineReadable => {
            core += 1;
            plus.push("正文可提取文字（可搜索）".into());
        }
        TextLayer::OcrLayer => {
            minus.push("扫描版 + OCR 文字层：可搜索，但版面是扫描图".into());
        }
        TextLayer::ScanOnly => {
            minus.push("扫描版，无可提取文字（不能搜索/划线）".into());
        }
        TextLayer::Mixed => {
            core += 1;
            plus.push("部分页有文字层（图文混排或后附扫描）".into());
        }
    }

    // `fonts` and `embedded_fonts` come from the same per-font census (see
    // `PdfQuality`); `embedded_font_objects()` counts a different, document-wide
    // set and must not be compared here.
    if pdf.fonts > 0 {
        if pdf.embedded_fonts >= pdf.fonts {
            core += 1;
            plus.push(format!("{} 个字体全部嵌入", pdf.fonts));
        } else {
            caveats += 1;
            minus.push(format!(
                "{} 个字体中有 {} 个未嵌入",
                pdf.fonts,
                pdf.fonts - pdf.embedded_fonts
            ));
        }
    }
    if pdf.outline_entries > 0 {
        core += 1;
        plus.push(format!("含书签目录（{} 条）", pdf.outline_entries));
    } else {
        caveats += 1;
        minus.push("无书签目录".into());
    }
    if !pdf.has_title {
        caveats += 1;
        minus.push("原书无书名（用文件名兜底）".into());
    }
    if !pdf.has_author {
        caveats += 1;
        minus.push("原书无作者".into());
    }
    // The one real defect: visible text whose font the renderer cannot supply.
    let unrenderable = !pdf.unresolved_visible_fonts.is_empty();
    if unrenderable {
        minus.push(format!(
            "正文用未嵌入字体（{}），这些页可能显示不全",
            pdf.unresolved_visible_fonts.join("、")
        ));
    }

    let label = match pdf.text_layer {
        // A plain scan is 中 by definition: nothing about it can be searched.
        TextLayer::ScanOnly => "中",
        // Scanning with an OCR layer is 良: readable and searchable.
        TextLayer::OcrLayer => "良",
        TextLayer::MachineReadable | TextLayer::Mixed => {
            if core == 3 && caveats == 0 && !unrenderable {
                "优"
            } else if core >= 2 {
                "良"
            } else {
                "中"
            }
        }
    };
    Grade { label, plus, minus }
}

fn read_spine_html(book: &dyn Book, file: &str) -> crate::error::Result<String> {
    let trimmed = file.trim().trim_start_matches('/');
    for candidate in [file.to_string(), format!("/{trimmed}"), trimmed.to_string()] {
        if candidate.is_empty() {
            continue;
        }
        if let Ok(res) = book.resource(&candidate) {
            return Ok(String::from_utf8_lossy(&res.data).into_owned());
        }
    }
    Err(format!("read {file}").into())
}

/// Result of [`grade`]: the grade label plus what speaks for the book
/// (`plus`: measured facts and merits) and what held it back (`minus`:
/// defects and missing provenance), so a 良/中 shelf shows at a glance why
/// the book did not reach the next grade.
#[derive(Debug, Clone)]
pub struct Grade {
    pub label: &'static str,
    pub plus: Vec<String>,
    pub minus: Vec<String>,
}

impl Grade {
    /// File-name ISBN is a hint, not provenance: dump sites often stamp a
    /// real paper ISBN on a Kindle/Calibre UUID file. Never grants 优.
    pub fn with_filename_isbn(mut self, id: IdQuality, file_name: &str) -> Self {
        if id != IdQuality::Isbn && text_has_isbn13(file_name) {
            self.plus.push("文件名含 ISBN，书内标识符未采用".into());
        }
        self
    }
}

/// Grade 优/良/中 with plain-language reasons. Rules are conservative: only
/// facts we measured, no invented criteria.
///
/// `id_quality` is passed separately because the shelf re-classifies from the
/// live OPF, so a stale cached id cannot keep granting 优; taking it as an
/// argument also avoids cloning the whole signals to change one field.
pub fn grade_with_id(s: &BookSignals, id_quality: IdQuality) -> Grade {
    let mut plus: Vec<String> = Vec::new();
    let mut minus: Vec<String> = Vec::new();
    let mut bad = 0u8;
    let mut good = 0u8;

    if s.chars == 0 {
        minus.push("未读到正文（空书或纯图片书）".into());
        return Grade {
            label: "中",
            plus,
            minus,
        };
    }
    plus.push(format!("正文约 {} 字", s.chars));

    if s.mojibake > 0 {
        bad += 1;
        minus.push(format!("正文含 {} 处乱码替换符", s.mojibake));
    } else {
        good += 1;
        plus.push("未发现乱码".into());
    }
    let br_per_k = s.br_count as f64 * 1000.0 / s.chars as f64;
    if br_per_k > 12.0 {
        bad += 1;
        minus.push(format!("换行符偏多（约 {:.0}/千字），排版较粗糙", br_per_k));
    } else if s.br_count > 0 {
        plus.push(format!("换行符约 {:.1}/千字", br_per_k));
    }
    // Plates: the images the **text** actually points at. Counting every image
    // in the package credited covers and unreferenced leftovers as apparatus —
    // the sample repack claimed "较大插图 46 张" when only 39 were content
    // (`docs/ideas/book-compare.md` F5). Cache kind < 3 has no reference
    // breakdown, so those entries keep the old manifest-wide number until the
    // book is next opened and re-analyzed; no shelf badge moves on upgrade.
    let has_reference_data = s.analysis_kind >= REFERENCED_IMAGE_KIND && !s.img_refs_truncated;
    let (plate_files, plate_substantial) = plate_counts(s);
    if plate_files > 0 {
        if s.img_truncated {
            plus.push(format!("插图很多（已计 {} 张后截断）", s.img_files));
            good += 1;
        } else if plate_substantial >= SUBSTANTIAL_IMAGE_MIN {
            let scope = if has_reference_data {
                "正文引用，不含封面/包内未引用的图"
            } else {
                "不含小装饰图"
            };
            plus.push(format!(
                "较大插图 {plate_substantial} 张（≥{SUBSTANTIAL_IMAGE_KB:.0}KB，{scope}）"
            ));
            good += 1;
        } else {
            plus.push(format!("含封面/插图 {} 张", s.img_files));
        }
    } else if s.img_files > 0 {
        // Everything in the package is a cover or a leftover.
        plus.push(format!(
            "包内有 {} 张图，正文未引用（封面/残留）",
            s.img_files
        ));
    }
    if s.word_notes > 0 {
        plus.push(format!("含词注约 {} 条", approx_zh(s.word_notes)));
        good += 1;
    } else if s.analysis_kind >= 2 && s.sup_count >= SUP_NOTE_MIN {
        plus.push(format!("含上标注文约 {} 处", approx_zh(s.sup_count)));
        good += 1;
    }
    if s.missing_chars > 0 {
        let per_k = s.missing_chars as f64 * 1000.0 / s.chars as f64;
        if per_k > MISSING_CHAR_PER_K {
            bad += 1;
            minus.push(format!("缺字占位（□）偏多，约 {per_k:.1}/千字"));
        } else {
            minus.push(format!("正文含 {} 处缺字占位（□）", s.missing_chars));
        }
    }
    match id_quality {
        IdQuality::Isbn => {
            good += 2;
            plus.push("标识符为 ISBN，可溯源纸书版本".into());
        }
        IdQuality::Asin => {
            good += 1;
            plus.push("标识符为商店编号，可溯源到商店条目".into());
        }
        IdQuality::Other => {
            plus.push("标识符为内部编号，不能当作 ISBN".into());
        }
        IdQuality::RandomUuid => {
            minus.push("标识符是随机 UUID，难以据此溯源".into());
        }
        IdQuality::None => {
            minus.push("无标识符".into());
        }
    }
    if s.has_creator {
        good += 1;
        plus.push("含作者/整理者信息".into());
    } else {
        minus.push("缺少作者/整理者信息".into());
    }
    if s.headings.iter().filter(|h| !h.is_empty()).count() == 0 {
        minus.push("未识别到章节标题结构".into());
    }

    // Three strengths (clean + author + notes/plates/ISBN…) is enough for 优
    // so two editions of the same work can land on different badges. Filename
    // ISBN never increments `good`.
    let label = if bad == 0 && good >= 3 {
        "优"
    } else if bad == 0 && good >= 2 {
        "良"
    } else {
        "中"
    };
    Grade { label, plus, minus }
}

/// How many images count as apparatus for one book: `(all referenced, of those
/// ≥20KB)`. Cache generations before [`REFERENCED_IMAGE_KIND`] have no reference
/// breakdown and report the manifest-wide numbers they were graded on. Both
/// [`grade`] and the 同书对照 panel read this, so the two can never disagree.
pub fn plate_counts(s: &BookSignals) -> (u64, u64) {
    if s.analysis_kind >= REFERENCED_IMAGE_KIND && !s.img_refs_truncated {
        (s.img_referenced, s.img_referenced_substantial)
    } else {
        (s.img_files, s.img_substantial)
    }
}

/// Per-chapter weights from a cached entry — [`BookSignals::chapter_chars`] —
/// but **only when they describe the current spine**: the same file revision
/// and the current slice-list generation ([`CHAPTER_CHARS_PER_SPINE`]).
/// Both the reader (`open_book`) and its retry path (`chapter_weights`) read
/// weights through this, so an entry an older generation wrote — a different
/// chapter list — can never be mixed into the 全书% / 划线 pos of the current
/// one; empty makes the front end poll instead.
pub fn weights_for_current_spine(s: Option<&BookSignals>, rev: &str) -> Vec<u64> {
    s.filter(|s| {
        s.rev == rev
            && s.analysis_kind == ANALYSIS_KIND
            && s.chapter_chars_kind == CHAPTER_CHARS_PER_SPINE
    })
    .map(|s| s.chapter_chars.clone())
    .unwrap_or_default()
}

/// Whether this cached entry must be analysed again: nothing cached yet, a
/// different file revision, an older [`ANALYSIS_KIND`], a PDF entry without its
/// [`BookSignals::pdf`] block, or (EPUB) missing weights for the current slice
/// list. One rule for both refresh triggers — `open_book` and the shelf's
/// background self-heal — so the two can never disagree about which entries are
/// stale.
pub fn needs_reanalysis(cached: Option<&BookSignals>, rev: &str, is_pdf: bool) -> bool {
    match cached {
        None => true,
        Some(s) => {
            s.rev != rev
                || s.analysis_kind != ANALYSIS_KIND
                || (is_pdf && s.pdf.is_none())
                || (!is_pdf
                    && (s.chapter_chars.is_empty()
                        || s.chapter_chars_kind != CHAPTER_CHARS_PER_SPINE))
        }
    }
}

// ---- persistence: data/book-signals.json (fileName → signals) ----

/// Serialises read-modify-write of `book-signals.json` so two background
/// analyses (of different books) cannot drop each other's entry. Readers need
/// no lock: [`persist`] swaps the file in with an atomic rename.
fn signals_write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// `(file_name, rev)` analyses currently running (see [`analyze_in_background`]).
fn in_flight() -> &'static Mutex<HashSet<(String, String)>> {
    static PENDING: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Parsed `book-signals.json`, kept for the whole process.
///
/// The shelf reads this map on every listing; at 1000 books the file is tens of
/// MB and a full `serde_json` parse per visit is pure waste. The cache is
/// validated against the file's `(len, mtime)` before use, so an external edit
/// or a write from another process still wins. App-owned writers refresh it
/// after a successful `persist`.
struct SignalsReadCache {
    stamp: String,
    all: Arc<HashMap<String, BookSignals>>,
}

fn read_cache() -> &'static Mutex<HashMap<PathBuf, SignalsReadCache>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, SignalsReadCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// File identity for cache validation. Nanoseconds (not seconds) so a rewrite
/// within the same second is still noticed; `len` catches equal-time rewrites.
fn file_stamp(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return String::new();
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", meta.len(), modified)
}

/// Cached read of the signals file. Returns a cheap `Arc` clone; callers only
/// look entries up. The raw file is the source of truth — a changed stamp
/// re-reads and replaces the cache.
pub fn read_all_cached() -> Arc<HashMap<String, BookSignals>> {
    let Ok(path) = portable::signals_file() else {
        return Arc::new(HashMap::new());
    };
    read_from_cached(&path)
}

fn read_from_cached(path: &Path) -> Arc<HashMap<String, BookSignals>> {
    let stamp = file_stamp(path);
    if let Ok(cache) = read_cache().lock() {
        if let Some(entry) = cache.get(path) {
            if entry.stamp == stamp {
                return Arc::clone(&entry.all);
            }
        }
    }
    let all = Arc::new(read_from(path));
    // Only cache if the file did not change while it was read: the map must
    // always correspond to the stamp it is stored under.
    if file_stamp(path) == stamp {
        remember(path, all.clone());
    }
    all
}

/// Replace the cache after a successful write. `persist` swaps the file in with
/// an atomic rename, so the parsed map and the stamp describe the same bytes.
fn remember(path: &Path, all: Arc<HashMap<String, BookSignals>>) {
    let stamp = file_stamp(path);
    if stamp.is_empty() {
        return;
    }
    if let Ok(mut cache) = read_cache().lock() {
        cache.insert(path.to_path_buf(), SignalsReadCache { stamp, all });
    }
}

pub fn read_from(path: &Path) -> HashMap<String, BookSignals> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Read the map for a read-modify-write. A missing file is a fresh map; a
/// corrupt file is copied to `<name>.corrupt` before being replaced; an
/// unreadable file (locked / permission) skips the write entirely instead of
/// being overwritten with a near-empty map that drops every other book's
/// signals.
fn load_for_update(path: &Path) -> Option<HashMap<String, BookSignals>> {
    match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<HashMap<String, BookSignals>>(&bytes) {
            Ok(all) => Some(all),
            Err(err) => {
                let backup = path.with_extension("json.corrupt");
                match fs::copy(path, &backup) {
                    Ok(_) => {
                        eprintln!("信号缓存损坏（{err}），已备份到 {}", backup.display());
                        Some(HashMap::new())
                    }
                    Err(copy_err) => {
                        eprintln!(
                            "信号缓存损坏（{err}），且备份到 {} 失败（{copy_err}），跳过本次写入",
                            backup.display()
                        );
                        None
                    }
                }
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(HashMap::new()),
        Err(err) => {
            eprintln!(
                "读取信号缓存 {} 失败（{err}），跳过本次写入",
                path.display()
            );
            None
        }
    }
}

pub fn write_one(file_name: &str, signals: &BookSignals) {
    let Ok(path) = portable::signals_file() else {
        return;
    };
    let library = portable::library_dir().ok();
    write_one_at(&path, library.as_deref(), file_name, signals);
}

/// [`write_one`] against explicit paths.
///
/// A book's first-import analysis runs on a background thread, so a book that
/// was deleted (moved to the Recycle Bin) while its analysis was still running
/// must not reappear in `book-signals.json`. The library check runs **under the
/// write lock**, so it cannot race a concurrent delete's [`remove`]: by the time
/// the guard re-reads the directory the file is already gone and the write is
/// dropped. The same guard stops a rename from leaving a stale entry under the
/// old name.
fn write_one_at(
    signals_path: &std::path::Path,
    library_dir: Option<&std::path::Path>,
    file_name: &str,
    signals: &BookSignals,
) {
    let _guard = signals_write_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !book_in_library(library_dir, file_name) {
        return;
    }
    let Some(mut all) = load_for_update(signals_path) else {
        return;
    };
    all.insert(file_name.to_string(), signals.clone());
    if persist(signals_path, &all) {
        remember(signals_path, Arc::new(all));
    }
}

/// True when `file_name` is a plain name of a file that still sits in the shelf
/// directory.
fn book_in_library(library_dir: Option<&std::path::Path>, file_name: &str) -> bool {
    let Some(dir) = library_dir else {
        return false;
    };
    let as_path = std::path::Path::new(file_name);
    if file_name.is_empty()
        || as_path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return false;
    }
    dir.join(as_path).is_file()
}

/// Drop cached signals for files that are no longer in the shelf. A book can
/// leave `data/library/` without going through [`crate::library::delete_book_from`]
/// — moved aside in Explorer, removed by an external tool, or left over by a
/// version that predates in-app cache cleanup — and the shelf must not keep
/// paying for a fingerprint nobody can see. Called from the shelf listing (which
/// already read the cache); a no-op with **no write** when nothing is stale.
pub fn prune_missing(present: &HashSet<String>) {
    let Ok(path) = portable::signals_file() else {
        return;
    };
    prune_missing_from(&path, present);
}

/// [`prune_missing`] against an explicit path; shared by the app and the tests.
pub fn prune_missing_from(path: &std::path::Path, present: &HashSet<String>) {
    let _guard = signals_write_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Use the parsed cache here too: this runs on **every** shelf listing, and
    // a second full `serde_json` parse of a big file would undo the read cache.
    // Only a real stale entry pays for the clone + write.
    let cached = read_from_cached(path);
    if !cached.keys().any(|name| !present.contains(name)) {
        return;
    }
    let mut all = (*cached).clone();
    all.retain(|name, _| present.contains(name));
    if persist(path, &all) {
        remember(path, Arc::new(all));
    }
}

pub fn remove(file_name: &str) {
    let Ok(path) = portable::signals_file() else {
        return;
    };
    remove_from(&path, file_name);
}

/// [`remove`] against an explicit path; shared by the app and the tests.
pub fn remove_from(path: &std::path::Path, file_name: &str) {
    let _guard = signals_write_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(mut all) = load_for_update(path) else {
        return;
    };
    if all.remove(file_name).is_some() && persist(path, &all) {
        remember(path, Arc::new(all));
    }
}

/// Carry one book's cached signals over to a new file name after a shelf
/// rename (the content did not change, so the analysis stays valid). No-op
/// when there is nothing under `old_file_name`.
pub fn rename_key(old_file_name: &str, new_file_name: &str) {
    if old_file_name == new_file_name {
        return;
    }
    let _guard = signals_write_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Ok(path) = portable::signals_file() else {
        return;
    };
    let Some(mut all) = load_for_update(&path) else {
        return;
    };
    let Some(signals) = all.remove(old_file_name) else {
        return;
    };
    all.insert(new_file_name.to_string(), signals);
    if persist(&path, &all) {
        remember(&path, Arc::new(all));
    }
}

fn approx_zh(n: u64) -> String {
    if n < 10_000 {
        n.to_string()
    } else {
        format!("{:.1} 万", n as f64 / 10_000.0)
    }
}

fn persist(path: &Path, all: &HashMap<String, BookSignals>) -> bool {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(data) = serde_json::to_vec_pretty(all) {
        if fs::write(&tmp, data).is_ok() {
            return fs::rename(&tmp, path).is_ok();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_reader_core::BookOpener;
    use iced_reader_epub::EpubOpener;

    /// Grading without an id override, as these tests read it.
    fn grade(s: &BookSignals) -> Grade {
        grade_with_id(s, s.id_quality)
    }

    #[test]
    fn classify_identifiers() {
        assert_eq!(
            classify_identifier("urn:isbn:9787111111115"),
            IdQuality::Isbn
        );
        assert_eq!(classify_identifier("9787111111115"), IdQuality::Isbn);
        assert_eq!(classify_identifier("B00PXVU09M"), IdQuality::Asin);
        assert_eq!(
            classify_identifier("urn:uuid:fc167612-40a5-4d22-a912-dae048e3e9d1"),
            IdQuality::RandomUuid
        );
        assert_eq!(
            classify_identifier("fc167612-40a5-4d22-a912-dae048e3e9d1"),
            IdQuality::RandomUuid
        );
        assert_eq!(classify_identifier("mybook-v1"), IdQuality::Other);
        assert_eq!(classify_identifier(""), IdQuality::None);
        assert_eq!(
            classify_identifier("4239771336"),
            IdQuality::Other,
            "bare 10-digit Kindle/ebookbase ids are not ISBN"
        );
        assert_eq!(classify_identifier("978-7-02-005871-6"), IdQuality::Isbn);
        assert_eq!(classify_identifier("0-306-40615-2"), IdQuality::Isbn);
        assert_eq!(classify_identifier("1234567890"), IdQuality::Other);
        assert_eq!(
            classify_identifier("9781234567890"),
            IdQuality::Other,
            "978 prefix without checksum is not ISBN"
        );
        assert_eq!(
            best_id_quality(&[
                "4239771336".into(),
                "urn:uuid:fc167612-40a5-4d22-a912-dae048e3e9d1".into()
            ]),
            IdQuality::Other,
        );
        assert_eq!(
            best_id_quality(&["urn:isbn:978-7-02-005871-6".into(), "4239771336".into()]),
            IdQuality::Isbn,
        );
    }

    #[test]
    fn filename_isbn13_is_detected_without_granting_you() {
        assert!(text_has_isbn13(
            "140亿年宇宙演化全史 - ISBN 9787559632487.epub"
        ));
        assert!(text_has_isbn13(
            "示例古籍 - 1955 - 9787111111115 - a465110d9221bb5a1010053dec923572 .epub"
        ));
        assert!(!text_has_isbn13("示例合集 (Author A, 作者甲) .epub"));
        assert!(!text_has_isbn13("大型注译本.epub"));
        let g = grade(&sig(IdQuality::RandomUuid, true, 2, 2, false)).with_filename_isbn(
            IdQuality::RandomUuid,
            "140亿年宇宙演化全史 - ISBN 9787559632487.epub",
        );
        assert_eq!(g.label, "良", "filename ISBN must not promote to 优");
        assert!(g.plus.iter().any(|r| r.contains("文件名含 ISBN")));
    }

    #[test]
    fn scan_extracts_text_and_signal_counts() {
        let raw = r#"<html><body><h1>第一回 周宣王</h1><p>正文文本。</p><p>  </p><script>var x=1;</script><style>p{}</style><img src="a.png"/>行<br/>尾</body></html>"#;
        let s = scan_html(raw);
        assert_eq!(s.headings, vec!["第一回 周宣王".to_string()]);
        assert!(s.text.contains("正文文本。"));
        assert!(!s.text.contains("var x"));
        assert_eq!(s.br, 1);
        assert_eq!(s.empty_p, 1);
        assert_eq!(s.imgs, 1);
        assert_eq!(s.mojibake, 0);
        assert_eq!(s.word_notes, 0);
    }

    #[test]
    fn scan_ignores_head_title_and_uppercase_style_close() {
        let raw = concat!(
            "<html><head><title>第一章 标题不该算正文</title>",
            "<style>p{color:red}</STYLE></head>",
            "<body><p>可见正文。</p>",
            "<STYLE>div{}</Style><p>后面的正文。</p>",
            "<noscript>无脚本提示</noscript></body></html>"
        );
        let s = scan_html(raw);
        assert!(!s.text.contains("标题不该算正文"), "{}", s.text);
        assert!(!s.text.contains("p{color:red}"), "{}", s.text);
        assert!(!s.text.contains("div{}"), "{}", s.text);
        assert!(!s.text.contains("无脚本提示"), "{}", s.text);
        assert!(s.text.contains("可见正文"), "{}", s.text);
        assert!(s.text.contains("后面的正文"), "{}", s.text);
    }

    #[test]
    fn scan_counts_we_read_word_notes() {
        let raw = r#"<p>魏邑<span class="reader" data-wr-footernote="观津：魏邑。"></span>。<span DATA-WR-FOOTERNOTE="又一条"></span></p>"#;
        let s = scan_html(raw);
        assert_eq!(s.word_notes, 2);
    }

    #[test]
    fn scan_counts_placeholder_squares_and_sup_notes() {
        let raw = "<h1>却桓□</h1><p>正文<a href=\"#m1\"><sup>[1]</sup></a>。□尾</p>";
        let s = scan_html(raw);
        assert_eq!(s.missing_chars, 2);
        assert_eq!(s.sup, 1);
        assert_eq!(s.mojibake, 0);
    }

    #[test]
    fn scan_exponents_are_not_notes() {
        let raw = r#"<p>这时候它刚刚诞生了10<sup class="calibre5">-43</sup>秒，温度约10<sup>2</sup>摄氏度。<sup>[12]</sup></p>"#;
        let s = scan_html(raw);
        assert_eq!(s.sup, 1, "only [12] is a note; -43 and 2 are exponents");
    }

    #[test]
    fn mojibake_and_entity_decoding() {
        let raw = "<p>好\u{FFFD}文 &amp; &#65; &#x42; &lt;x&gt;</p>";
        let scan = scan_html(raw);
        assert_eq!(scan.mojibake, 1);
        let out = decode_entities(&scan.text);
        assert!(out.contains("好\u{FFFD}文 & A B <x>"), "{out}");
    }

    #[test]
    fn analyze_and_grade_sample_epub() {
        let path =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures/sample.epub");
        let book = EpubOpener.open(&path).expect("open sample");
        let meta = book.metadata();
        let signals = analyze_book(
            book.as_ref(),
            &meta.identifiers,
            !meta.authors.is_empty(),
            "r1",
            ImageStats::default(),
        )
        .expect("analyze");
        assert!(signals.chars > 0, "sample has readable text");
        assert!(!signals.chapter_shas.is_empty());
        assert_eq!(signals.chapter_chars.len(), book.spine().len());
        assert_eq!(signals.chapter_chars_kind, CHAPTER_CHARS_PER_SPINE);
        let g = grade(&signals);
        assert!(["优", "良", "中"].contains(&g.label), "{}", g.label);
        assert!(!g.plus.is_empty() || !g.minus.is_empty());
    }

    #[test]
    fn note_containers_are_not_body_text() {
        let html = concat!(
            r#"<h2>威烈王<span class="ytxt duokan-note">【注：标题注】</span></h2>"#,
            r#"<p>正文<span class="ytxt duokan-note">【注：<span class="ytxt">嵌套</span>】</span>继续</p>"#,
            r#"<ol class="duokan-footnote-content"><li class="duokan-footnote-item">章末注</li></ol>"#,
            r#"<p>甲<aside epub:type="footnote">旁注</aside>乙</p>"#,
        );
        let body = strip_note_blocks(html);
        assert!(!body.contains("标题注"), "{body}");
        assert!(!body.contains("嵌套"), "{body}");
        assert!(!body.contains("章末注"), "{body}");
        assert!(!body.contains("旁注"), "{body}");
        assert!(body.contains("威烈王"));
        assert!(body.contains("继续"));
        assert_eq!(scan_html(&body).headings, vec!["威烈王".to_string()]);
    }

    #[test]
    fn grade_splits_plus_and_minus() {
        let sig = BookSignals {
            rev: "r1".into(),
            chars: 500,
            chapter_shas: vec!["ab".into()],
            chapter_body_shas: vec!["ab".into()],
            chapter_chars: vec![120],
            chapter_chars_kind: CHAPTER_CHARS_PER_SPINE,
            fingerprint: "f".into(),
            mojibake: 0,
            br_count: 0,
            empty_p: 0,
            img_count: 0,
            headings: vec!["第一章".into()],
            id_quality: IdQuality::None,
            has_creator: false,
            img_files: 0,
            img_bytes: 0,
            img_truncated: false,
            img_substantial: 0,
            img_referenced: 0,
            img_referenced_substantial: 0,
            img_referenced_bytes: 0,
            img_css_only: 0,
            img_orphan: 0,
            img_orphan_bytes: 0,
            img_refs_truncated: false,
            word_notes: 0,
            missing_chars: 0,
            sup_count: 0,
            analysis_kind: ANALYSIS_KIND,
            pdf: None,
        };
        let g = grade(&sig);
        // Clean but anonymous text lands on 中, and the reasons spell out
        // exactly what kept it down (missing provenance goes to `minus`).
        assert_eq!(g.label, "中");
        assert!(g.plus.iter().any(|r| r.contains("正文约 500 字")));
        assert!(g.plus.iter().any(|r| r.contains("未发现乱码")));
        assert!(g.minus.iter().any(|r| r.contains("无标识符")));
        assert!(g.minus.iter().any(|r| r.contains("缺少作者")));
        assert!(!g.minus.iter().any(|r| r.contains("乱码")));
    }

    #[test]
    fn signals_cache_roundtrip() {
        let dir = std::env::temp_dir().join("icedreader-signals-test");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("signals.json");
        let sig = BookSignals {
            rev: "r1".into(),
            chars: 12,
            chapter_shas: vec!["ab".into()],
            chapter_body_shas: vec!["ab".into()],
            chapter_chars: vec![30],
            chapter_chars_kind: CHAPTER_CHARS_PER_SPINE,
            fingerprint: "f".into(),
            mojibake: 0,
            br_count: 1,
            empty_p: 0,
            img_count: 2,
            headings: vec!["第一回".into()],
            id_quality: IdQuality::Isbn,
            has_creator: true,
            img_files: 3,
            img_bytes: 12_000,
            img_truncated: false,
            img_substantial: 0,
            img_referenced: 0,
            img_referenced_substantial: 0,
            img_referenced_bytes: 0,
            img_css_only: 0,
            img_orphan: 0,
            img_orphan_bytes: 0,
            img_refs_truncated: false,
            word_notes: 0,
            missing_chars: 0,
            sup_count: 0,
            analysis_kind: ANALYSIS_KIND,
            pdf: None,
        };
        let mut all = std::collections::HashMap::new();
        all.insert("a.epub".to_string(), sig.clone());
        persist(&file, &all);
        let back = read_from(&file);
        assert_eq!(back.get("a.epub").unwrap().fingerprint, "f");
    }

    #[test]
    fn corrupt_signals_file_is_backed_up_before_being_replaced() {
        let dir = std::env::temp_dir().join("icedreader-signals-corrupt");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book-signals.json");
        std::fs::write(&path, b"{ broken json").unwrap();
        std::fs::write(dir.join("a.epub"), b"a").unwrap();

        let sig = sig(IdQuality::None, false, 0, 0, false);
        write_one_at(&path, Some(&dir), "a.epub", &sig);
        assert!(read_from(&path).contains_key("a.epub"));
        assert_eq!(
            std::fs::read(dir.join("book-signals.json.corrupt")).unwrap(),
            b"{ broken json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_read_reuses_the_map_until_the_file_changes() {
        let dir = std::env::temp_dir().join("icedreader-signals-read-cache");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("book-signals.json");

        let mut all = HashMap::new();
        let mut first_sig = sig(IdQuality::None, false, 0, 0, false);
        first_sig.fingerprint = "first".into();
        all.insert("a.epub".to_string(), first_sig);
        assert!(persist(&file, &all));

        let first = read_from_cached(&file);
        assert_eq!(first.get("a.epub").unwrap().fingerprint, "first");
        let again = read_from_cached(&file);
        assert!(
            Arc::ptr_eq(&first, &again),
            "unchanged file must reuse the Arc"
        );

        let mut changed = (*first).clone();
        changed.get_mut("a.epub").unwrap().fingerprint = "second".into();
        assert!(persist(&file, &changed));
        let third = read_from_cached(&file);
        assert_eq!(third.get("a.epub").unwrap().fingerprint, "second");
        assert!(!Arc::ptr_eq(&first, &third), "changed file must re-read");
    }

    /// Deleting a book drops its cached signals, and a first-import analysis
    /// that finishes after the book left the library must not resurrect it.
    #[test]
    fn signals_are_removed_on_delete_and_not_resurrected() {
        let dir = std::env::temp_dir().join("icedreader-signals-delete");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let signals_path = dir.join("book-signals.json");
        // Two real files stand in for the shelf library.
        std::fs::write(dir.join("a.epub"), b"a").unwrap();
        std::fs::write(dir.join("b.epub"), b"b").unwrap();

        let mut a = sig(IdQuality::None, false, 0, 0, false);
        a.rev = "ra".into();
        let mut b = sig(IdQuality::None, false, 0, 0, false);
        b.rev = "rb".into();
        write_one_at(&signals_path, Some(&dir), "a.epub", &a);
        write_one_at(&signals_path, Some(&dir), "b.epub", &b);
        assert_eq!(read_from(&signals_path).len(), 2);

        // Delete a: its entry goes, b stays.
        remove_from(&signals_path, "a.epub");
        let all = read_from(&signals_path);
        assert!(!all.contains_key("a.epub"));
        assert_eq!(all.get("b.epub").unwrap().rev, "rb");

        // A late analysis of the deleted a must not bring it back.
        std::fs::remove_file(dir.join("a.epub")).unwrap();
        let mut late = sig(IdQuality::None, false, 0, 0, false);
        late.rev = "late".into();
        write_one_at(&signals_path, Some(&dir), "a.epub", &late);
        assert!(!read_from(&signals_path).contains_key("a.epub"));

        // A name that never sat in the library is ignored entirely, and with no
        // library dir at all nothing is written.
        write_one_at(&signals_path, Some(&dir), "never.epub", &late);
        write_one_at(&signals_path, None, "b.epub", &late);
        let all = read_from(&signals_path);
        assert!(!all.contains_key("never.epub"));
        assert_eq!(all.get("b.epub").unwrap().rev, "rb");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The shelf listing self-heals leftovers: a cache entry whose file is no
    /// longer on the shelf is dropped, and one whose file is still there stays.
    #[test]
    fn prune_missing_drops_stale_entries() {
        let dir = std::env::temp_dir().join("icedreader-signals-prune");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book-signals.json");
        let sig = sig(IdQuality::None, false, 0, 0, false);

        std::fs::write(dir.join("keep.epub"), b"k").unwrap();
        std::fs::write(dir.join("stale.epub"), b"s").unwrap();
        write_one_at(&path, Some(&dir), "keep.epub", &sig);
        write_one_at(&path, Some(&dir), "stale.epub", &sig);
        // The stale file is removed outside the app, as Explorer would.
        std::fs::remove_file(dir.join("stale.epub")).unwrap();

        let present: HashSet<String> = ["keep.epub".to_string()].into_iter().collect();
        prune_missing_from(&path, &present);
        let all = read_from(&path);
        assert_eq!(all.len(), 1);
        assert!(all.contains_key("keep.epub"));
        assert!(!all.contains_key("stale.epub"));

        // Idempotent: nothing left to prune, contents unchanged.
        prune_missing_from(&path, &present);
        assert_eq!(read_from(&path).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PDF grades answer "what can the reader do with this file?" (用户口径
    /// 2026-09-15): real text + embedded fonts + outline = 优; a scan with an
    /// OCR layer = 良; a plain scan = 中.
    #[test]
    fn pdf_fingerprint_requires_distinguishing_metadata() {
        assert!(pdf_fingerprint(100, "", "", "").is_empty());
        assert!(!pdf_fingerprint(100, "书名", "", "").is_empty());
        assert!(!pdf_fingerprint(100, "", "第一章", "").is_empty());
        assert!(!pdf_fingerprint(100, "", "", "Producer").is_empty());
        assert_ne!(
            pdf_fingerprint(100, "书名", "", ""),
            pdf_fingerprint(101, "书名", "", "")
        );
    }

    #[test]
    fn pdf_grades_follow_the_text_layer() {
        use iced_reader_pdf::{PdfQuality, TextLayer};

        let pdf = |text_layer, fonts, embedded, outline, title, author, unresolved: Vec<String>| {
            BookSignals {
                rev: "r".into(),
                chars: 0,
                chapter_shas: Vec::new(),
                chapter_body_shas: Vec::new(),
                chapter_chars: Vec::new(),
                chapter_chars_kind: CHAPTER_CHARS_PER_SPINE,
                fingerprint: "pdf-fp".into(),
                mojibake: 0,
                br_count: 0,
                empty_p: 0,
                img_count: 0,
                headings: Vec::new(),
                id_quality: IdQuality::None,
                has_creator: author,
                img_files: 0,
                img_bytes: 0,
                img_truncated: false,
                img_substantial: 0,
                img_referenced: 0,
                img_referenced_substantial: 0,
                img_referenced_bytes: 0,
                img_css_only: 0,
                img_orphan: 0,
                img_orphan_bytes: 0,
                img_refs_truncated: false,
                word_notes: 0,
                missing_chars: 0,
                sup_count: 0,
                analysis_kind: ANALYSIS_KIND,
                pdf: Some(PdfQuality {
                    pages: 400,
                    outline_entries: outline,
                    text_layer,
                    sampled_pages: 24,
                    text_pages: 24,
                    fonts,
                    embedded_fonts: embedded,
                    unresolved_visible_fonts: unresolved,
                    has_title: title,
                    has_author: author,
                    encrypted: false,
                }),
            }
        };

        let best = pdf(TextLayer::MachineReadable, 6, 6, 148, true, true, vec![]);
        assert_eq!(grade_pdf(&best).label, "优");
        assert!(grade_pdf(&best)
            .plus
            .iter()
            .any(|r| r.contains("正文可提取文字")));

        // Missing the outline keeps it off 优 but it is still good to read.
        let no_outline = pdf(TextLayer::MachineReadable, 6, 6, 0, true, true, vec![]);
        assert_eq!(grade_pdf(&no_outline).label, "良");

        // Fonts not embedded is only a caveat, unless they are needed for
        // visible text (then the page itself is broken).
        let unembedded = pdf(TextLayer::MachineReadable, 6, 0, 148, true, true, vec![]);
        assert_eq!(grade_pdf(&unembedded).label, "良");
        let broken = pdf(
            TextLayer::MachineReadable,
            6,
            0,
            148,
            true,
            true,
            vec!["SimSun".into()],
        );
        let broken_grade = grade_pdf(&broken);
        assert_ne!(broken_grade.label, "优");
        assert!(broken_grade.minus.iter().any(|r| r.contains("SimSun")));

        // Scan with OCR = 良; plain scan = 中 regardless of metadata.
        let ocr = pdf(TextLayer::OcrLayer, 17, 0, 0, true, false, vec![]);
        assert_eq!(grade_pdf(&ocr).label, "良");
        assert!(grade_pdf(&ocr).minus.iter().any(|r| r.contains("OCR")));
        let scan = pdf(TextLayer::ScanOnly, 0, 0, 71, true, true, vec![]);
        assert_eq!(grade_pdf(&scan).label, "中");
        assert!(grade_pdf(&scan)
            .minus
            .iter()
            .any(|r| r.contains("无可提取文字")));
    }

    /// Prints the grades of the real sample PDFs when they are present.
    /// `cargo test -p iced-reader --lib -- --ignored --nocapture pdf_sample_grades`
    #[test]
    #[ignore = "reads the real sample PDFs next to the repo"]
    fn pdf_sample_grades() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        // Whatever PDFs sit next to the repository (they are gitignored, and
        // their names are the user's business — do not hard-code them).
        let Ok(read) = std::fs::read_dir(&repo_root) else {
            return;
        };
        let mut paths: Vec<std::path::PathBuf> = read
            .filter_map(|item| item.ok())
            .map(|item| item.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match analyze_pdf(&path, "rev") {
                Ok(signals) => {
                    let grade = grade_pdf(&signals);
                    println!(
                        "{name}\n  {}  +{:?}\n      -{:?}",
                        grade.label, grade.plus, grade.minus
                    );
                }
                Err(err) => println!("{name}\n  打不开: {err}"),
            }
        }
    }

    fn sig(
        id: IdQuality,
        creator: bool,
        files: u64,
        substantial: u64,
        truncated: bool,
    ) -> BookSignals {
        BookSignals {
            rev: "r".into(),
            chars: 50_000,
            chapter_shas: vec!["a".into()],
            chapter_body_shas: vec!["a".into()],
            chapter_chars: vec![50_000],
            chapter_chars_kind: CHAPTER_CHARS_PER_SPINE,
            fingerprint: "f".into(),
            mojibake: 0,
            br_count: 0,
            empty_p: 0,
            img_count: files,
            headings: vec!["第一章".into()],
            id_quality: id,
            has_creator: creator,
            img_files: files,
            img_bytes: substantial * 40 * 1024,
            img_truncated: truncated,
            img_substantial: substantial,
            img_referenced: files,
            img_referenced_substantial: substantial,
            img_referenced_bytes: substantial * 40 * 1024,
            img_css_only: 0,
            img_orphan: 0,
            img_orphan_bytes: 0,
            img_refs_truncated: false,
            word_notes: 0,
            missing_chars: 0,
            sup_count: 0,
            analysis_kind: ANALYSIS_KIND,
            pdf: None,
        }
    }

    /// Weights are served only for the current file revision *and* the current
    /// slice list. An entry of an older generation describes a different
    /// chapter list — mixing it in would misalign the reader's 全书% / 划线 pos,
    /// and an empty answer is what makes the front end poll `chapter_weights`
    /// until the re-analysis lands.
    #[test]
    fn weights_only_for_the_current_revision_and_generation() {
        let mut s = sig(IdQuality::None, false, 0, 0, false);
        assert_eq!(weights_for_current_spine(Some(&s), "r"), vec![50_000]);

        // The file was replaced since the analysis: these widths belong to the
        // old spine, not this revision's.
        assert!(weights_for_current_spine(Some(&s), "other-rev").is_empty());

        // Written before the slice list changed (older chapter list).
        s.chapter_chars_kind = CHAPTER_CHARS_PER_SPINE - 1;
        assert!(weights_for_current_spine(Some(&s), "r").is_empty());

        // Written by an older analysis generation, even if the slice-list kind
        // happens to match: the chapter list may differ, wait for re-analysis.
        let mut old_analysis = sig(IdQuality::None, false, 0, 0, false);
        old_analysis.analysis_kind = ANALYSIS_KIND - 1;
        assert!(weights_for_current_spine(Some(&old_analysis), "r").is_empty());

        // A new import whose analysis is still running has no entry at all.
        assert!(weights_for_current_spine(None, "r").is_empty());
    }

    /// Every way a cached entry can be out of date, so `open_book` and the
    /// shelf's background self-heal agree on what has to be analysed again.
    #[test]
    fn needs_reanalysis_covers_every_stale_case() {
        let s = sig(IdQuality::None, false, 0, 0, false);
        assert!(!needs_reanalysis(Some(&s), "r", false));

        assert!(needs_reanalysis(None, "r", false), "never analysed");
        assert!(
            needs_reanalysis(Some(&s), "other-rev", false),
            "file replaced since the analysis"
        );

        let mut old_kind = s.clone();
        old_kind.analysis_kind = ANALYSIS_KIND - 1;
        assert!(needs_reanalysis(Some(&old_kind), "r", false));

        let mut no_weights = s.clone();
        no_weights.chapter_chars.clear();
        assert!(needs_reanalysis(Some(&no_weights), "r", false));

        let mut old_weights = s.clone();
        old_weights.chapter_chars_kind = CHAPTER_CHARS_PER_SPINE - 1;
        assert!(needs_reanalysis(Some(&old_weights), "r", false));

        // A PDF entry: chapter weights are nobody's business, the PDF block is.
        let mut pdf = s.clone();
        pdf.chapter_chars.clear();
        assert!(needs_reanalysis(Some(&pdf), "r", true), "missing PDF block");
    }

    #[test]
    fn grade_two_covers_are_not_illustrated() {
        let g = grade(&sig(IdQuality::RandomUuid, true, 2, 2, false));
        assert_eq!(g.label, "良");
        assert!(g.plus.iter().any(|r| r.contains("封面/插图")));
        assert!(!g
            .plus
            .iter()
            .any(|r| r.contains("较大插图") || r.contains("码率")));
    }

    #[test]
    fn grade_truncated_scan_counts_as_illustrated() {
        let g = grade(&sig(IdQuality::RandomUuid, true, 300, 80, true));
        assert_eq!(
            g.label, "优",
            "illustrated complete dump vs a bare text of the same work"
        );
        assert!(g.plus.iter().any(|r| r.contains("截断")), "{:?}", g.plus);
    }

    #[test]
    fn grade_fake_numeric_id_is_not_you() {
        let g = grade(&sig(IdQuality::Other, true, 215, 60, false));
        assert_eq!(g.label, "优", "plates + clean text, not the fake Kindle id");
        assert!(g.plus.iter().any(|r| r.contains("内部编号")));
        assert!(g.plus.iter().any(|r| r.contains("较大插图")));
        assert!(!g.plus.iter().any(|r| r.contains("可溯源纸书")));
    }

    #[test]
    fn grade_real_isbn_with_author_is_you() {
        let g = grade(&sig(IdQuality::Isbn, true, 0, 0, false));
        assert_eq!(g.label, "优");
        assert!(g.plus.iter().any(|r| r.contains("ISBN")));
    }

    #[test]
    fn grade_substantial_plates_count_as_illustrated() {
        let g = grade(&sig(IdQuality::RandomUuid, true, 215, 60, false));
        assert_eq!(g.label, "优");
        assert!(g.plus.iter().any(|r| r.contains("较大插图 60")));
    }

    #[test]
    fn grade_word_notes_mark_annotated_edition() {
        let mut s = sig(IdQuality::RandomUuid, true, 0, 0, false);
        s.word_notes = 179_509;
        let g = grade(&s);
        assert_eq!(
            g.label, "优",
            "annotated edition vs a bare dump of the same work"
        );
        assert!(g
            .plus
            .iter()
            .any(|r| r.contains("词注") && r.contains("万")));
    }

    #[test]
    fn grade_plain_calibre_conversion_stays_liang() {
        let g = grade(&sig(IdQuality::RandomUuid, true, 2, 2, false));
        assert_eq!(g.label, "良");
    }

    #[test]
    fn grade_sparse_placeholder_squares_stay_liang() {
        let mut s = sig(IdQuality::RandomUuid, true, 0, 0, false);
        s.chars = 8_000_000;
        s.missing_chars = 9;
        let g = grade(&s);
        assert_eq!(g.label, "良");
        assert!(g.minus.iter().any(|r| r.contains("□")));
        assert!(!g.minus.iter().any(|r| r.contains("偏多")));
    }

    #[test]
    fn grade_dense_placeholder_squares_are_zhong() {
        let mut s = sig(IdQuality::Isbn, true, 0, 0, false);
        s.chars = 10_000;
        s.missing_chars = 50;
        let g = grade(&s);
        assert_eq!(g.label, "中");
        assert!(g.minus.iter().any(|r| r.contains("偏多")));
    }

    /// The XML declaration is not body text. Counting it used to inflate
    /// `chars` by the declaration's length and made two byte-identical bodies
    /// (one with `standalone="no"`, one without) fingerprint differently —
    /// see `docs/ideas/book-compare.md` F2.
    #[test]
    fn scan_ignores_xml_declaration() {
        let with_standalone = scan_html(
            r#"<?xml version="1.0" encoding="utf-8" standalone="no"?><html><body><p>正文</p></body></html>"#,
        );
        let without = scan_html(
            r#"<?xml version="1.0" encoding="utf-8"?><html><body><p>正文</p></body></html>"#,
        );
        assert_eq!(with_standalone.text, without.text);
        assert!(with_standalone.text.contains("正文"));
        assert!(!with_standalone.text.contains("standalone"));
        assert!(!with_standalone.text.contains("version"));
        // `scan_html` yields visible text only, so the declaration contributes
        // nothing at all — not even a bare `<`.
        assert_eq!(with_standalone.text, "正文");
    }

    /// A malformed `<?` with no closing `?>` must not swallow the document.
    #[test]
    fn scan_survives_unterminated_processing_instruction() {
        let scan = scan_html("<html><body><p>甲</p><?xml version=\"1.0\"");
        assert!(scan.text.contains("甲"));
    }

    /// References are resolved in the manifest's own key space, so a document
    /// key with a directory prefix and a `../` in the reference still meet.
    #[test]
    fn collect_refs_resolves_relative_to_the_referencing_document() {
        let mut refs = std::collections::HashSet::new();
        iced_reader_epub::collect_refs(
            r#"<img src="../Images/plate.jpg"/><img src="local.png"/>
               <body style="background-image:url('../Images/cover.jpg')">"#,
            "OEBPS/Text/ch1.xhtml",
            &mut refs,
        );
        assert!(refs.contains("oebps/images/plate.jpg"), "{refs:?}");
        assert!(refs.contains("oebps/text/local.png"), "{refs:?}");
        assert!(refs.contains("oebps/images/cover.jpg"), "{refs:?}");
    }

    /// Absolute URLs, anchors and `data:` payloads are not package references.
    #[test]
    fn collect_refs_skips_absolute_and_anchors() {
        let mut refs = std::collections::HashSet::new();
        iced_reader_epub::collect_refs(
            r##"<a href="#note1">n</a><a href="https://example.com/x.png">e</a>
               <img src="data:image/png;base64,AAAA"/> <link href="Styles/main.css"/> "##,
            "OEBPS/Text/ch1.xhtml",
            &mut refs,
        );
        assert!(!refs.iter().any(|r| r.starts_with("http")), "{refs:?}");
        assert!(!refs.iter().any(|r| r.contains("data:")), "{refs:?}");
        assert!(!refs.contains("#note1"), "{refs:?}");
        // Resolved against the *referencing document*, so a bare relative path
        // stays under `OEBPS/Text/`.
        assert!(refs.contains("oebps/text/styles/main.css"), "{refs:?}");
    }

    /// Plates count the images the text points at, not every image the package
    /// carries. A book whose only images are a cover and leftovers must not get
    /// the apparatus merit (`docs/ideas/book-compare.md` F5).
    #[test]
    fn plates_ignore_covers_and_unreferenced_images() {
        // clean + author + 39 real plates = 优
        let mut real = sig(IdQuality::Other, true, 46, 46, false);
        real.img_referenced = 39;
        real.img_referenced_substantial = 39;
        real.img_css_only = 1;
        real.img_orphan = 6;
        assert_eq!(grade(&real).label, "优");
        assert!(grade(&real)
            .plus
            .iter()
            .any(|r| r.contains("较大插图 39 张")));

        // Same manifest, but nothing in the text points at any of it: clean +
        // author only = 良, and the reason says why no plates were credited.
        let mut junk = real.clone();
        junk.img_referenced = 0;
        junk.img_referenced_substantial = 0;
        junk.img_css_only = 1;
        junk.img_orphan = 45;
        let g = grade(&junk);
        assert_eq!(g.label, "良");
        assert!(
            g.plus.iter().any(|r| r.contains("正文未引用")),
            "{:?}",
            g.plus
        );
        assert!(!g.plus.iter().any(|r| r.contains("较大插图")));
    }

    /// Cache entries written before [`REFERENCED_IMAGE_KIND`] have no reference
    /// breakdown; they must keep grading exactly as they did, so upgrading the
    /// app never moves a shelf badge before the book is reopened.
    #[test]
    fn old_cache_kind_still_grades_on_the_manifest_count() {
        let mut old = sig(IdQuality::Other, true, 46, 46, false);
        old.analysis_kind = REFERENCED_IMAGE_KIND - 1;
        // No reference data at all, but the old axis only looked at the manifest.
        old.img_referenced = 0;
        old.img_referenced_substantial = 0;
        assert_eq!(grade(&old).label, "优");
        assert!(
            grade(&old)
                .plus
                .iter()
                .any(|r| r.contains("较大插图 46 张")),
            "{:?}",
            grade(&old).plus
        );
    }

    /// Real-library diagnostic: image inventory per epub, split by who points
    /// at each file. Prints so a repack pair can be compared by eye.
    /// `cargo test -p iced-reader --lib -- --ignored --nocapture epub_image_breakdown`
    #[test]
    #[ignore = "reads the real library epubs next to the repo / in target/"]
    fn epub_image_breakdown() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let dirs = [
            root.clone(),
            root.join("target/debug/data/library"),
            root.join("target/release/data/library"),
        ];
        let mut paths: Vec<std::path::PathBuf> = Vec::new();
        for dir in &dirs {
            let Ok(read) = std::fs::read_dir(dir) else {
                continue;
            };
            paths.extend(read.filter_map(|i| i.ok()).map(|i| i.path()).filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("epub"))
            }));
        }
        paths.sort();
        for path in paths {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Ok(book) = EpubOpener.open(&path) else {
                println!("{name}\n  打不开");
                continue;
            };
            let meta = book.metadata();
            let images = iced_reader_epub::image_stats(&path).unwrap_or_default();
            let Ok(signals) = analyze_book(
                book.as_ref(),
                &meta.identifiers,
                !meta.authors.is_empty(),
                "diagnostic",
                images,
            ) else {
                println!("{name}\n  分析失败");
                continue;
            };
            println!("{name}");
            let g = grade(&signals);
            println!(
                "  chars={} fp={} 角标 {}",
                signals.chars, signals.fingerprint, g.label
            );
            println!("  + {:?}", g.plus);
            println!(
                "  manifest: files={} bytes={} sub={}",
                signals.img_files, signals.img_bytes, signals.img_substantial
            );
            println!(
                "  by reference: doc={} (sub {}) css_only={} orphan={} ({} bytes)",
                signals.img_referenced,
                signals.img_referenced_substantial,
                signals.img_css_only,
                signals.img_orphan,
                signals.img_orphan_bytes,
            );
        }
    }
}
