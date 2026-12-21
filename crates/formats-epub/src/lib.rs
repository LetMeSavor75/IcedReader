//! EPUB adapter. rbook types stay inside this crate.

mod footnotes;
mod html;

pub use footnotes::expand_word_notes;
pub use html::{
    collect_refs, href_file_key, normalize_ref_key, resolve_ref_key, slice_chapter, split_href,
};

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

use iced_reader_core::{
    extension_is, Book, BookOpener, CoreError, Metadata, Resource, SpineItem, TocNode, EPUB_FORMAT,
};
use rbook::ebook::manifest::ManifestEntry;
use rbook::epub::rewrite::{EpubRewriteOptions, PathRewrite};
use rbook::epub::toc::EpubTocEntry;
use rbook::epub::Epub;

use html::{append_document_html, rewrite_html_paths};

pub struct EpubOpener;

impl BookOpener for EpubOpener {
    fn format_id(&self) -> &'static str {
        EPUB_FORMAT
    }

    fn can_open(&self, path: &Path) -> bool {
        extension_is(path, "epub")
    }

    fn open(&self, path: &Path) -> Result<Box<dyn Book>, CoreError> {
        let epub = Epub::open(path).map_err(|e| CoreError::msg(format!("无法读取 EPUB：{e}")))?;
        Ok(Box::new(EpubBook {
            inner: epub,
            opf_cache: OnceLock::new(),
            spine_cache: OnceLock::new(),
        }))
    }
}

pub struct EpubBook {
    inner: Epub,
    /// `chapter_html` asks for the spine on every call; rebuilding it from
    /// rbook each time is quadratic for big omnibuses (525 units × 1254
    /// manifest entries = tens of seconds).
    opf_cache: OnceLock<Vec<SpineItem>>,
    spine_cache: OnceLock<Vec<SpineItem>>,
}

/// Image inventory of one epub, used by the shelf quality grade.
/// Scanning stops once the archive is clearly image-heavy.
///
/// Images are also classified by *who points at them*: the package's own
/// documents (HTML/XHTML/NCX), only its stylesheets, or nothing at all. A
/// repack that swaps the cover usually leaves the old one — and maybe a promo
/// image — declared in the manifest but referenced from nowhere, and counting
/// those as "plates" rewards packing junk (`docs/ideas/book-compare.md` F3).
#[derive(Debug, Clone, Copy, Default)]
pub struct ImageStats {
    pub files: usize,
    pub bytes: u64,
    pub truncated: bool,
    /// Files at least 20KB — covers and real plates, not 1KB dingbats.
    pub substantial: usize,
    /// Images referenced by a content document (HTML/XHTML/NCX).
    pub referenced: usize,
    pub referenced_bytes: u64,
    /// Of `referenced`, those at least 20KB.
    pub referenced_substantial: usize,
    /// Images referenced only by a stylesheet — a swapped cover background
    /// lands here while the old one becomes an orphan.
    pub css_only: usize,
    pub css_only_bytes: u64,
    /// Images no document or stylesheet in the package points at.
    pub orphan: usize,
    pub orphan_bytes: u64,
    /// The reference scan hit `MAX_REF_DOC_BYTES`; the four fields above are
    /// then not trustworthy.
    pub refs_truncated: bool,
}

/// Cap on how much document text the reference scan reads. Real books are a
/// few MB; this only stops a pathological archive from stalling an import.
const MAX_REF_DOC_BYTES: u64 = 64 * 1024 * 1024;

struct CappedWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl io::Write for CappedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            self.exceeded = true;
            return Err(io::Error::other("resource exceeds read budget"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum CappedRead {
    Data(Vec<u8>),
    Exceeded,
    Failed,
}

/// Stream one archive resource into memory only up to `limit` bytes, so a
/// single huge (or compression-bomb) entry cannot outrun the caller's budget.
fn read_capped_resource(epub: &Epub, key: &str, limit: u64) -> CappedRead {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut writer = CappedWriter {
        buf: Vec::new(),
        limit,
        exceeded: false,
    };
    match epub.copy_resource(key, &mut writer) {
        Ok(_) if !writer.exceeded => CappedRead::Data(writer.buf),
        _ if writer.exceeded => CappedRead::Exceeded,
        _ => CappedRead::Failed,
    }
}

/// Image inventory of one epub (entry count + decoded byte total), used by the
/// shelf quality grade. Reading stops early once the archive is clearly a big
/// image book, so first-import stays bounded.
pub fn image_stats(path: &std::path::Path) -> Result<ImageStats, CoreError> {
    let epub = Epub::open(path).map_err(|e| CoreError::msg(e.to_string()))?;
    let mut stats = ImageStats::default();
    const MAX_IMAGES: usize = 300;
    const MAX_BYTES: u64 = 48 * 1024 * 1024;
    const SUBSTANTIAL: u64 = 20 * 1024;

    // Pass 1: what do the package's own documents point at? The manifest is
    // deliberately *not* scanned — it declares every image, so counting it
    // would make "orphan" impossible.
    let mut from_docs: HashSet<String> = HashSet::new();
    let mut from_css: HashSet<String> = HashSet::new();
    let mut doc_bytes = 0u64;
    for entry in epub.manifest().iter() {
        let kind = entry.kind();
        let media_type = kind.as_str();
        let is_css = media_type.starts_with("text/css");
        if !is_css && !media_type.starts_with("text/") && !media_type.contains("html") {
            continue;
        }
        if doc_bytes >= MAX_REF_DOC_BYTES {
            stats.refs_truncated = true;
            break;
        }
        let key = entry
            .resource()
            .key()
            .value()
            .unwrap_or_default()
            .to_string();
        let remaining = MAX_REF_DOC_BYTES.saturating_sub(doc_bytes);
        let data = match read_capped_resource(&epub, &key, remaining) {
            CappedRead::Data(data) => data,
            CappedRead::Exceeded => {
                stats.refs_truncated = true;
                break;
            }
            CappedRead::Failed => continue,
        };
        doc_bytes += data.len() as u64;
        let text = String::from_utf8_lossy(&data);
        let bucket = if is_css {
            &mut from_css
        } else {
            &mut from_docs
        };
        html::collect_refs(&text, &key, bucket);
    }

    // Pass 2: inventory the images and classify them against those references.
    for entry in epub.manifest().iter() {
        if !entry.kind().as_str().starts_with("image/") {
            continue;
        }
        if stats.files >= MAX_IMAGES || stats.bytes >= MAX_BYTES {
            stats.truncated = true;
            break;
        }
        let key = entry
            .resource()
            .key()
            .value()
            .unwrap_or_default()
            .to_string();
        let remaining = MAX_BYTES.saturating_sub(stats.bytes);
        let (len, exhausted) = match read_capped_resource(&epub, &key, remaining) {
            CappedRead::Data(data) => (data.len() as u64, false),
            CappedRead::Exceeded => (remaining, true),
            CappedRead::Failed => continue,
        };
        stats.files += 1;
        stats.bytes += len;
        let substantial = len >= SUBSTANTIAL;
        if substantial {
            stats.substantial += 1;
        }
        let norm = html::normalize_ref_key(&key);
        if from_docs.contains(&norm) {
            stats.referenced += 1;
            stats.referenced_bytes += len;
            if substantial {
                stats.referenced_substantial += 1;
            }
        } else if from_css.contains(&norm) {
            stats.css_only += 1;
            stats.css_only_bytes += len;
        } else {
            stats.orphan += 1;
            stats.orphan_bytes += len;
        }
        if exhausted {
            stats.truncated = true;
            break;
        }
    }
    Ok(stats)
}

impl EpubBook {
    fn href_of_resource(resource: &rbook::ebook::resource::Resource<'_>) -> String {
        resource.key().value().unwrap_or_default().to_string()
    }

    fn href_of_entry<'a>(entry: &impl ManifestEntry<'a>) -> String {
        Self::href_of_resource(&entry.resource())
    }

    fn map_toc(entry: EpubTocEntry<'_>) -> TocNode {
        TocNode {
            label: entry.label().to_string(),
            href: entry.href().map(|h| h.as_str().to_string()),
            children: entry.iter().map(Self::map_toc).collect(),
        }
    }

    fn opf_spine(&self) -> Vec<SpineItem> {
        self.opf_cache
            .get_or_init(|| self.build_opf_spine())
            .clone()
    }

    fn build_opf_spine(&self) -> Vec<SpineItem> {
        self.inner
            .spine()
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                let manifest = entry.manifest_entry()?;
                Some(SpineItem {
                    id: format!("spine-{i}"),
                    href: Self::href_of_entry(&manifest),
                    media_type: manifest.kind().as_str().to_string(),
                    title: None,
                })
            })
            .collect()
    }

    fn build_spine(&self) -> Vec<SpineItem> {
        let opf = self.opf_spine();
        let toc = self.toc_spine();
        // TOC-as-chapters: flatten when there are ≥2 entries and either a
        // fragment href or the tree is longer than the OPF spine. Fewer than
        // two entries stay on the OPF spine (typical one-file-per-chapter).
        //
        // This list is not only navigation: `src-tauri/src/book_signals.rs`
        // measures a book per spine *unit* (chapter weights, fingerprint,
        // headings). Changing which units it yields changes those numbers, so
        // bump `ANALYSIS_KIND` / `CHAPTER_CHARS_PER_SPINE` there in the same
        // commit — otherwise the shelf keeps grouping and weighting books by
        // the old chapter list until each cache entry is rewritten.
        if toc.len() >= 2 && (toc.iter().any(|s| s.href.contains('#')) || toc.len() > opf.len()) {
            Self::with_front_matter(opf, toc)
        } else {
            Self::with_toc_titles(opf, &toc)
        }
    }

    fn toc_spine(&self) -> Vec<SpineItem> {
        let Some(root) = self.inner.toc().contents() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        self.collect_toc_spine(root, &mut out, &mut seen);
        out
    }

    fn collect_toc_spine(
        &self,
        entry: EpubTocEntry<'_>,
        out: &mut Vec<SpineItem>,
        seen: &mut HashSet<String>,
    ) {
        if let Some(href) = entry.href() {
            let href_s = href.as_str();
            if !href_s.is_empty() && href_s != "/" && seen.insert(href_s.to_string()) {
                let label = entry.label().trim();
                out.push(SpineItem {
                    id: format!("toc-{}", out.len()),
                    href: href_s.to_string(),
                    media_type: self.lookup_media_type(href.path().as_str()),
                    title: if label.is_empty() {
                        None
                    } else {
                        Some(label.to_string())
                    },
                });
            }
        }
        for child in entry.iter() {
            self.collect_toc_spine(child, out, seen);
        }
    }

    fn with_toc_titles(mut spine: Vec<SpineItem>, toc: &[SpineItem]) -> Vec<SpineItem> {
        for item in &mut spine {
            if item.title.is_some() {
                continue;
            }
            let file = href_file_key(&item.href);
            if let Some(title) = toc
                .iter()
                .find(|t| href_file_key(&t.href) == file)
                .and_then(|t| t.title.clone())
            {
                item.title = Some(title);
            }
        }
        spine
    }

    /// The flat TOC spine must not drop the pages that sit before its first
    /// entry: books whose TOC starts at the first essay lose the cover, title
    /// page and preface that the OPF spine lists in front of it. Prepend the
    /// OPF pages up to the first file the TOC references (by construction none
    /// of them are in the TOC). Pages *after* that first file are still the
    /// TOC's business — a TOC that also omits a trailing page keeps it omitted.
    fn with_front_matter(opf: Vec<SpineItem>, toc: Vec<SpineItem>) -> Vec<SpineItem> {
        let toc_files: HashSet<String> = toc.iter().map(|s| href_file_key(&s.href)).collect();
        let Some(first) = opf
            .iter()
            .position(|s| toc_files.contains(&href_file_key(&s.href)))
        else {
            return toc;
        };
        let mut out: Vec<SpineItem> = opf.into_iter().take(first).collect();
        out.extend(toc);
        out
    }

    /// The next spine unit after `href` in reading order.
    fn spine_after(&self, href: &str) -> Option<SpineItem> {
        let mut seen = false;
        for item in self.spine() {
            if seen {
                return Some(item);
            }
            if hrefs_match(&item.href, href) {
                seen = true;
            }
        }
        None
    }

    /// Documents that belong to the chapter at `href` but are not their own
    /// spine unit because the TOC does not reference them.
    ///
    /// Some publishers split one chapter into a title/illustration document
    /// plus body documents (`D9061-6.xhtml` + `D9061-6-b.xhtml`) and list only
    /// the first in the TOC. Slicing just the TOC file would end the chapter
    /// after its opening page. Walk the OPF spine forward and collect the
    /// consecutive documents that are *not* spine units — those are the rest of
    /// this chapter. Stop at the next spine unit, even when the TOC reuses an
    /// earlier file (some editions link the same preface from every volume), so
    /// a repeated link can never swallow the volumes in between.
    fn continuation_documents(&self, href: &str) -> Vec<String> {
        let file = href_file_key(href);
        let opf = self.opf_spine();
        let Some(start) = opf.iter().position(|s| href_file_key(&s.href) == file) else {
            return Vec::new();
        };
        let spine_files: HashSet<String> = self
            .spine()
            .iter()
            .map(|s| href_file_key(&s.href))
            .collect();
        opf.iter()
            .skip(start + 1)
            .take_while(|s| !spine_files.contains(&href_file_key(&s.href)))
            .filter(|s| is_document(&s.media_type, &s.href))
            .map(|s| s.href.clone())
            .collect()
    }

    fn read_chapter_document(&self, file: &str, resource_base: &str) -> Result<String, CoreError> {
        let rewrite =
            EpubRewriteOptions::new().rewrite_paths(PathRewrite::prefix(resource_base.to_string()));
        match self.inner.read_resource_str_with(file, &rewrite) {
            Ok(html) => Ok(html),
            Err(rewrite_err) => {
                let raw = self.inner.read_resource_str(file).map_err(|e| {
                    CoreError::ChapterNotFound(format!("{file}: {rewrite_err}; {e}"))
                })?;
                Ok(rewrite_html_paths(&raw, resource_base, file))
            }
        }
    }

    fn lookup_media_type(&self, href: &str) -> String {
        let needle = normalize_href(href);
        for entry in self.inner.manifest().iter() {
            if normalize_href(&Self::href_of_entry(&entry)) == needle {
                return entry.kind().as_str().to_string();
            }
        }
        guess_media_type(href)
    }
}

impl Book for EpubBook {
    fn format_id(&self) -> &'static str {
        EPUB_FORMAT
    }

    fn metadata(&self) -> Metadata {
        let meta = self.inner.metadata();
        let title = meta
            .title()
            .map(|t| t.value().to_string())
            .unwrap_or_else(|| "Untitled".into());
        let authors = meta.creators().map(|c| c.value().to_string()).collect();
        let language = meta.language().map(|l| l.value().to_string());
        let publisher = meta.publishers().next().map(|p| p.value().to_string());
        let identifiers = meta.identifiers().map(|i| i.value().to_string()).collect();
        let description = meta.description().map(|d| d.value().to_string());
        let cover_href = self
            .inner
            .manifest()
            .cover_image()
            .map(|c| Self::href_of_entry(&c));

        Metadata {
            title,
            authors,
            language,
            publisher,
            identifiers,
            description,
            cover_href,
        }
    }

    fn toc(&self) -> Vec<TocNode> {
        match self.inner.toc().contents() {
            Some(root) => root.iter().map(Self::map_toc).collect(),
            None => Vec::new(),
        }
    }

    fn spine(&self) -> Vec<SpineItem> {
        self.spine_cache.get_or_init(|| self.build_spine()).clone()
    }

    fn chapter_html(&self, href: &str, resource_base: &str) -> Result<String, CoreError> {
        let (file, fragment) = split_href(href);
        if file.is_empty() {
            return Err(CoreError::ChapterNotFound(href.into()));
        }
        let next = self.spine_after(href);
        let until = next
            .as_ref()
            .filter(|n| href_file_key(&n.href) == href_file_key(file))
            .and_then(|n| split_href(&n.href).1.map(str::to_string));
        // If the next spine unit is another anchor in this same file, the
        // documents after the file belong to the later unit, not to this one.
        let next_in_same_file = next
            .as_ref()
            .is_some_and(|n| href_file_key(&n.href) == href_file_key(file));
        let mut html = self.read_chapter_document(file, resource_base)?;
        if !next_in_same_file {
            // A cover page is a TOC entry too, but the unreferenced pages after
            // it (title, copyright, preface) are not that chapter's body —
            // appending them would break the full-page cover layout. Only
            // documents that actually contain body markup get their
            // continuation files merged.
            let probe = slice_chapter(&html, fragment, until.as_deref());
            if has_body_markup(&probe) {
                for extra in self.continuation_documents(file) {
                    let extra_html = self.read_chapter_document(&extra, resource_base)?;
                    html = append_document_html(&html, &extra_html);
                }
            }
        }
        // Expand word notes once over the merged chapter with the chapter's
        // own doc_base: counters and generated ids stay unique across
        // continuation documents, and links point back into the chapter file.
        let doc_base = chapter_doc_base(resource_base, file);
        let html = expand_word_notes(&html, &doc_base);
        Ok(slice_chapter(&html, fragment, until.as_deref()))
    }

    fn resource(&self, href: &str) -> Result<Resource, CoreError> {
        // Browser requests may carry a query/fragment (`cover.jpg?v=1#x`);
        // they are not part of the archive key.
        let path = href.split(['#', '?']).next().unwrap_or(href);
        let data = self
            .inner
            .read_resource_bytes(path)
            .map_err(|e| CoreError::ResourceNotFound(format!("{href}: {e}")))?;
        Ok(Resource {
            media_type: self.lookup_media_type(href),
            href: href.to_string(),
            data,
        })
    }
}

/// Absolute URL of one chapter document (`resource_base` + `file`).
/// Generated word-note links (marker → note block and back) point into this
/// same document so the reader routes them as same-file anchors.
fn chapter_doc_base(resource_base: &str, file: &str) -> String {
    let file = file.trim_start_matches('/');
    if resource_base.ends_with('/') {
        format!("{resource_base}{file}")
    } else {
        format!("{resource_base}/{file}")
    }
}

/// True when a chapter slice contains text blocks. Covers are images/SVG only;
/// they must not swallow the unlisted front matter that follows them.
fn has_body_markup(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for tag in ["p", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote"] {
        let needle = format!("<{tag}");
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(&needle) {
            let after = from + rel + needle.len();
            let next = bytes.get(after).copied();
            if matches!(
                next,
                None | Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
            ) {
                return true;
            }
            from += rel + 1;
        }
    }
    false
}

fn hrefs_match(a: &str, b: &str) -> bool {
    let (file_a, frag_a) = split_href(a);
    let (file_b, frag_b) = split_href(b);
    file_a
        .trim_start_matches('/')
        .eq_ignore_ascii_case(file_b.trim_start_matches('/'))
        && frag_a == frag_b
}

fn normalize_href(href: &str) -> String {
    let stripped = href.split(['#', '?']).next().unwrap_or(href);
    stripped.trim_start_matches('/').to_string()
}

fn guess_media_type(href: &str) -> String {
    let ext = Path::new(href)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "xhtml" | "html" | "htm" => "application/xhtml+xml".into(),
        "css" => "text/css".into(),
        "js" => "text/javascript".into(),
        "png" => "image/png".into(),
        "jpg" | "jpeg" => "image/jpeg".into(),
        "gif" => "image/gif".into(),
        "svg" => "image/svg+xml".into(),
        "webp" => "image/webp".into(),
        "woff" => "font/woff".into(),
        "woff2" => "font/woff2".into(),
        "ttf" | "otf" => "font/ttf".into(),
        "ncx" => "application/x-dtbncx+xml".into(),
        _ => "application/octet-stream".into(),
    }
}

pub fn is_document(media_type: &str, href: &str) -> bool {
    let mt = media_type.to_ascii_lowercase();
    mt.contains("html")
        || mt.contains("xml")
            && href.rsplit('.').next().is_some_and(|e| {
                matches!(e.to_ascii_lowercase().as_str(), "xhtml" | "html" | "htm")
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_reader_core::BookOpener;
    use std::fs::File;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;

    fn write_min_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();

        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="EPUB/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
                .as_bytes(),
        )
        .unwrap();

        zip.start_file("EPUB/content.opf", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="bookid" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="bookid">urn:uuid:icedreader-test</dc:identifier>
    <dc:title>测试书</dc:title>
    <dc:language>zh</dc:language>
    <dc:creator>IcedReader</dc:creator>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="css" href="style.css" media-type="text/css"/>
  </manifest>
  <spine>
    <itemref idref="c1"/>
    <itemref idref="c2"/>
  </spine>
</package>"#
                .as_bytes(),
        )
        .unwrap();

        zip.start_file("EPUB/nav.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<head><title>nav</title></head>
<body>
<nav epub:type="toc">
  <ol>
    <li><a href="ch1.xhtml">第一章</a></li>
    <li><a href="ch2.xhtml">第二章</a></li>
  </ol>
</nav>
</body>
</html>"#
                .as_bytes(),
        )
        .unwrap();

        zip.start_file("EPUB/ch1.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>一</title><link rel="stylesheet" href="style.css"/></head>
<body><h1>第一章</h1><p>你好，世界。</p></body>
</html>"#
                .as_bytes(),
        )
        .unwrap();

        zip.start_file("EPUB/ch2.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>二</title><link rel="stylesheet" href="style.css"/></head>
<body><h1>第二章</h1><p>下一章也能打开。</p></body>
</html>"#
                .as_bytes(),
        )
        .unwrap();

        zip.start_file("EPUB/style.css", deflated).unwrap();
        zip.write_all(
            b"h1 { color: #8a3b1d; font-family: sans-serif; }\nbody { font-family: serif; }",
        )
        .unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn opens_minimal_epub() {
        let dir = std::env::temp_dir().join("icedreader-epub-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("min.epub");
        write_min_epub(&path);

        let opener = EpubOpener;
        assert!(opener.can_open(&path));
        let book = opener.open(&path).expect("open epub");
        let meta = book.metadata();
        assert_eq!(meta.title, "测试书");
        assert_eq!(meta.authors, vec!["IcedReader"]);
        assert_eq!(meta.language.as_deref(), Some("zh"));

        let spine = book.spine();
        assert_eq!(spine.len(), 2);

        let html = book
            .chapter_html(&spine[0].href, "http://icedreader.localhost/book/test/")
            .expect("chapter");
        assert!(html.contains("你好，世界"), "{html}");
        assert!(
            html.contains("http://icedreader.localhost/book/test/"),
            "resource URLs should be rewritten: {html}"
        );
        assert!(
            !html.contains("data-icedreader-fonts"),
            "format layer must not inject reader font CSS: {html}"
        );

        let fonts = iced_reader_core::collect_publisher_fonts(
            &html,
            "http://icedreader.localhost/book/test/",
            &spine[0].href,
            |href| {
                book.resource(href)
                    .ok()
                    .and_then(|r| String::from_utf8(r.data).ok())
            },
        );
        assert!(
            fonts
                .declarations
                .iter()
                .any(|d| d.selector == "body" && d.value == "serif"),
            "{:?}",
            fonts.declarations
        );
        assert!(
            fonts
                .declarations
                .iter()
                .any(|d| d.selector == "h1" && d.value == "sans-serif"),
            "{:?}",
            fonts.declarations
        );

        let toc = book.toc();
        assert!(!toc.is_empty(), "expected toc entries, got {toc:?}");
        assert_eq!(
            toc[0].href.as_deref().map(href_file_key),
            Some("epub/ch1.xhtml".into())
        );
        assert_eq!(spine[0].title.as_deref(), Some("第一章"));
    }

    fn write_fragment_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="EPUB/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/content.opf", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="bookid" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="bookid">urn:uuid:icedreader-frag</dc:identifier>
    <dc:title>碎片书</dc:title>
    <dc:language>zh</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="body" href="body.xhtml" media-type="application/xhtml+xml"/>
    <item id="body-b" href="body-b.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="body"/>
    <itemref idref="body-b"/>
  </spine>
</package>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/nav.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<head><title>nav</title></head>
<body>
<nav epub:type="toc">
  <ol>
    <li><a href="body.xhtml#a">英租界</a></li>
    <li><a href="body.xhtml#b">法租界</a></li>
  </ol>
</nav>
</body>
</html>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/body.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>body</title></head>
<body>
<div class="wrap">
<h1 id="a">英租界</h1><p>维多利亚公园</p>
<h1 id="b">法租界</h1><p>克雷孟梭广场</p>
</div>
</body>
</html>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/body-b.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>body-b</title></head>
<body><div class="wrap"><p>法租界的续页</p></div></body>
</html>"#
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }

    fn write_broken_html_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OPS/fb.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("OPS/fb.opf", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="bookid" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="bookid">urn:uuid:icedreader-html</dc:identifier>
    <dc:title>破书</dc:title>
    <dc:language>zh</dc:language>
    <dc:creator>海诚</dc:creator>
  </metadata>
  <manifest>
    <item id="ncx" href="fb.ncx" media-type="application/x-dtbncx+xml"/>
    <item id="c1" href="chapter3.html" media-type="application/xhtml+xml"/>
    <item id="css" href="css/main.css" media-type="text/css"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="c1"/>
  </spine>
</package>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("OPS/fb.ncx", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <head>
    <meta name="dtb:uid" content="urn:uuid:icedreader-html"/>
    <meta name="dtb:depth" content="1"/>
    <meta name="dtb:totalPageCount" content="0"/>
    <meta name="dtb:maxPageNumber" content="0"/>
  </head>
  <docTitle><text>破书</text></docTitle>
  <navMap>
    <navPoint id="c1" playOrder="1">
      <navLabel><text>第一回</text></navLabel>
      <content src="chapter3.html"/>
    </navPoint>
  </navMap>
</ncx>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("OPS/chapter3.html", deflated).unwrap();
        zip.write_all(
            r#"<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>第一回</title><link rel="stylesheet" href="css/main.css"/></head>
<body>
<h3>第一回 金蝉破戒</h3>
<p><img src="pic.png" width="63"></p>
</body>
</html>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("OPS/css/main.css", deflated).unwrap();
        zip.write_all(b"body { font-family: serif; }").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn toc_fragments_become_chapters() {
        let dir = std::env::temp_dir().join("icedreader-epub-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("frag.epub");
        write_fragment_epub(&path);

        let book = EpubOpener.open(&path).expect("open");
        let spine = book.spine();
        assert_eq!(spine.len(), 2, "{spine:?}");
        assert!(spine[0].href.contains("#a"), "{:?}", spine[0].href);
        assert!(spine[1].href.contains("#b"), "{:?}", spine[1].href);
        assert_eq!(spine[0].title.as_deref(), Some("英租界"));
        assert_eq!(spine[1].title.as_deref(), Some("法租界"));

        let a = book
            .chapter_html(&spine[0].href, "http://icedreader.localhost/book/t/")
            .expect("a");
        assert!(a.contains("维多利亚公园"), "{a}");
        assert!(!a.contains("克雷孟梭广场"), "{a}");
        assert!(!a.contains("法租界"), "{a}");
        assert!(
            !a.contains("法租界的续页"),
            "continuation belongs to the last anchor in the file: {a}"
        );

        let b = book
            .chapter_html(&spine[1].href, "http://icedreader.localhost/book/t/")
            .expect("b");
        assert!(b.contains("克雷孟梭广场"), "{b}");
        assert!(b.contains("法租界的续页"), "trailing body dropped: {b}");
        assert!(!b.contains("维多利亚公园"), "{b}");
        assert!(!b.contains("英租界"), "{b}");

        let toc = book.toc();
        assert!(
            toc.iter()
                .any(|n| n.href.as_deref().is_some_and(|h| h.contains("#a"))),
            "{toc:?}"
        );
    }

    /// One chapter spread over two files: a title/illustration opener that the
    /// TOC references, plus a body file the TOC does not reference. The body
    /// must stay inside the same chapter instead of being dropped (the reader
    /// used to show only the opener, then jump to the next chapter).
    fn write_split_chapter_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="EPUB/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/content.opf", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="bookid" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="bookid">urn:uuid:icedreader-split</dc:identifier>
    <dc:title>拆章书</dc:title>
    <dc:language>zh</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="cover" href="cover.xhtml" media-type="application/xhtml+xml"/>
    <item id="front" href="front.xhtml" media-type="application/xhtml+xml"/>
    <item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c1b" href="c1-b.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2b" href="c2-b.xhtml" media-type="application/xhtml+xml"/>
    <item id="css" href="style.css" media-type="text/css"/>
  </manifest>
  <spine>
    <itemref idref="cover"/>
    <itemref idref="front"/>
    <itemref idref="c1"/>
    <itemref idref="c1b"/>
    <itemref idref="c2"/>
    <itemref idref="c2b"/>
  </spine>
</package>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/nav.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<head><title>nav</title></head>
<body>
<nav epub:type="toc">
  <ol>
    <li><a href="cover.xhtml">封面</a></li>
    <li><a href="c1.xhtml#start">第一章</a></li>
    <li><a href="c2.xhtml#start">第二章</a></li>
  </ol>
</nav>
</body>
</html>"#
                .as_bytes(),
        )
        .unwrap();
        for (name, body) in [
            (
                "cover.xhtml",
                r#"<div style="text-align:center;"><img src="image/cover.jpg" alt=""/></div>"#,
            ),
            ("front.xhtml", r#"<p>不跟封面合并的前页</p>"#),
            (
                "c1.xhtml",
                r#"<h1 id="start">第一章</h1><p>开头一<span data-wr-footernote="注一"></span></p>"#,
            ),
            (
                "c1-b.xhtml",
                r#"<div class="chapter-body"><p>正文一<span data-wr-footernote="注二"></span></p><img src="image/one.jpg" alt=""/></div>"#,
            ),
            ("c2.xhtml", r#"<h1 id="start">第二章</h1><p>开头二</p>"#),
            (
                "c2-b.xhtml",
                r#"<div class="chapter-body"><p>正文二</p></div>"#,
            ),
        ] {
            zip.start_file(format!("EPUB/{name}"), deflated).unwrap();
            zip.write_all(
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>{name}</title><link rel="stylesheet" href="style.css"/>
<style>.body-only {{ color: #333; }}</style></head>
<body>{body}</body>
</html>"#
                )
                .as_bytes(),
            )
            .unwrap();
        }
        zip.start_file("EPUB/style.css", deflated).unwrap();
        zip.write_all(b"body { font-family: serif; }").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn unreferenced_body_document_stays_in_its_chapter() {
        let dir = std::env::temp_dir().join("icedreader-epub-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("split.epub");
        write_split_chapter_epub(&path);

        let book = EpubOpener.open(&path).expect("open");
        let spine = book.spine();
        assert_eq!(spine.len(), 3, "{spine:?}");
        assert_eq!(spine[0].title.as_deref(), Some("封面"));
        assert_eq!(spine[1].title.as_deref(), Some("第一章"));
        assert_eq!(spine[2].title.as_deref(), Some("第二章"));

        // The cover TOC entry must not swallow the unlisted page after it:
        // covers are laid out as a full-page single column.
        let cover = book
            .chapter_html(&spine[0].href, "http://icedreader.localhost/book/t/")
            .expect("cover");
        assert!(!cover.contains("不跟封面合并的前页"), "{cover}");

        let first = book
            .chapter_html(&spine[1].href, "http://icedreader.localhost/book/t/")
            .expect("first chapter");
        assert!(first.contains("开头一"), "{first}");
        assert!(first.contains("正文一"), "body document dropped: {first}");
        assert!(!first.contains("开头二"), "next chapter leaked: {first}");
        assert!(!first.contains("正文二"), "next chapter leaked: {first}");
        assert_eq!(first.matches("<body").count(), 1, "{first}");
        assert!(
            first.contains("http://icedreader.localhost/book/t/EPUB/image/one.jpg"),
            "body resource URL should resolve against its own document: {first}"
        );
        assert!(
            first.contains(".body-only"),
            "styles from the body document should be merged: {first}"
        );
        // Word notes from both the chapter and its continuation document share
        // one unique id sequence and back-link to the merged chapter file.
        assert_eq!(first.matches("id=\"wr-note-1\"").count(), 1, "{first}");
        assert_eq!(first.matches("id=\"wr-note-2\"").count(), 1, "{first}");
        assert!(
            first.contains("EPUB/c1.xhtml#wr-note-1") && first.contains("EPUB/c1.xhtml#wr-note-2"),
            "generated note links must target the merged chapter file: {first}"
        );
        assert!(
            !first.contains("c1-b.xhtml"),
            "generated links must not point at the continuation document: {first}"
        );

        let second = book
            .chapter_html(&spine[2].href, "http://icedreader.localhost/book/t/")
            .expect("second chapter");
        assert!(second.contains("开头二"), "{second}");
        assert!(second.contains("正文二"), "trailing body dropped: {second}");
        assert!(!second.contains("正文一"), "{second}");
    }

    /// Cover + title page + preface sit before the first TOC entry, and the TOC
    /// starts mid-book with a fragment. The flat TOC spine must keep those
    /// three pages in front (`iced-reader` used to open at the first entry,
    /// losing the cover page entirely).
    fn write_front_matter_epub(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="EPUB/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/content.opf", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="bookid" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="bookid">urn:uuid:icedreader-front</dc:identifier>
    <dc:title>前置页书</dc:title>
    <dc:language>zh</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="cover" href="cover.xhtml" media-type="application/xhtml+xml"/>
    <item id="title" href="title.xhtml" media-type="application/xhtml+xml"/>
    <item id="preface" href="preface.xhtml" media-type="application/xhtml+xml"/>
    <item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="cover"/>
    <itemref idref="title"/>
    <itemref idref="preface"/>
    <itemref idref="c1"/>
    <itemref idref="c2"/>
  </spine>
</package>"#
                .as_bytes(),
        )
        .unwrap();
        zip.start_file("EPUB/nav.xhtml", deflated).unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<head><title>nav</title></head>
<body>
<nav epub:type="toc">
  <ol>
    <li><a href="c1.xhtml">第一章</a><ol><li><a href="c1.xhtml#s1">第一节</a></li></ol></li>
    <li><a href="c2.xhtml">第二章</a></li>
  </ol>
</nav>
</body>
</html>"#
                .as_bytes(),
        )
        .unwrap();
        for (name, title, body) in [
            ("cover.xhtml", "封面", "<div id=\"cover\"></div>"),
            ("title.xhtml", "扉页", "<p>扉页</p>"),
            ("preface.xhtml", "前言", "<p>前言</p>"),
            (
                "c1.xhtml",
                "第一章",
                "<h1 id=\"s1\">第一章</h1><p>正文一</p>",
            ),
            ("c2.xhtml", "第二章", "<h1>第二章</h1><p>正文二</p>"),
        ] {
            zip.start_file(format!("EPUB/{name}"), deflated).unwrap();
            zip.write_all(
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>{title}</title></head>
<body>{body}</body>
</html>"#
                )
                .as_bytes(),
            )
            .unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn toc_spine_keeps_front_matter_before_first_entry() {
        let dir = std::env::temp_dir().join("icedreader-epub-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("front.epub");
        write_front_matter_epub(&path);

        let book = EpubOpener.open(&path).expect("open");
        let spine = book.spine();
        let files: Vec<String> = spine.iter().map(|s| href_file_key(&s.href)).collect();
        assert_eq!(files.len(), 6, "{spine:?}");
        assert_eq!(files[0], "epub/cover.xhtml", "{spine:?}");
        assert_eq!(files[1], "epub/title.xhtml", "{spine:?}");
        assert_eq!(files[2], "epub/preface.xhtml", "{spine:?}");
        assert_eq!(files[3], "epub/c1.xhtml", "{spine:?}");
        assert!(spine[4].href.contains("#s1"), "{spine:?}");
        assert_eq!(files[5], "epub/c2.xhtml", "{spine:?}");
        // The front-matter pages are real chapters the reader can show.
        let html = book
            .chapter_html(&spine[0].href, "http://icedreader.localhost/book/t/")
            .expect("cover page");
        assert!(html.contains("id=\"cover\""), "{html}");
    }

    #[test]
    fn capped_writer_stops_before_allocating_past_the_budget() {
        let mut writer = CappedWriter {
            buf: Vec::new(),
            limit: 4,
            exceeded: false,
        };
        use std::io::Write;
        writer.write_all(b"abcd").unwrap();
        assert!(writer.write_all(b"e").is_err());
        assert!(writer.exceeded);
        assert_eq!(writer.buf, b"abcd");
    }

    #[test]
    fn has_body_markup_ignores_svg_path_and_lookalike_tags() {
        let cover = r#"<svg><path d="M0 0 L10 10"/><picture><source/></picture></svg>"#;
        assert!(!has_body_markup(cover));
        assert!(has_body_markup("<p>正文</p>"));
        assert!(has_body_markup("<h1 id=\"start\">标题</h1>"));
        assert!(has_body_markup("<blockquote>x</blockquote>"));
    }

    #[test]
    fn ill_formed_html_still_rewrites() {
        let dir = std::env::temp_dir().join("icedreader-epub-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broken.epub");
        write_broken_html_epub(&path);

        let book = EpubOpener.open(&path).expect("open");
        let spine = book.spine();
        assert_eq!(spine.len(), 1);
        let html = book
            .chapter_html(&spine[0].href, "http://icedreader.localhost/book/t/")
            .expect("chapter");
        assert!(html.contains("第一回 金蝉破戒"), "{html}");
        assert!(
            html.contains("http://icedreader.localhost/book/t/OPS/pic.png"),
            "{html}"
        );
        assert!(
            html.contains("http://icedreader.localhost/book/t/OPS/css/main.css"),
            "{html}"
        );
        assert_eq!(spine[0].title.as_deref(), Some("第一回"));
    }

    #[test]
    #[ignore = "heavy: walks every XHTML document of the multi-MB 大型注译本 through expand_word_notes"]
    fn word_notes_expand_all_large_notes_documents() {
        use std::time::Instant;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let large_notes = root.join("大型注译本.epub");
        if !large_notes.exists() {
            return;
        }
        let book = EpubBook {
            inner: rbook::epub::Epub::open(&large_notes).expect("大型注译本"),
            opf_cache: OnceLock::new(),
            spine_cache: OnceLock::new(),
        };
        let started = Instant::now();
        let mut docs = 0usize;
        let mut noted = 0usize;
        let mut markers = 0usize;
        for entry in book.inner.manifest().iter() {
            let key = EpubBook::href_of_entry(&entry);
            if !is_document(entry.kind().as_str(), &key) {
                continue;
            }
            docs += 1;
            let raw = book
                .inner
                .read_resource_str(&key)
                .unwrap_or_else(|e| panic!("read {key}: {e}"));
            let out = expand_word_notes(
                &raw,
                &chapter_doc_base("http://icedreader.localhost/book/t/", &key),
            );
            if out.contains("wr-note-item") {
                noted += 1;
                if out.contains("data-wr-footernote") {
                    let at = out.find("data-wr-footernote").unwrap();
                    let tail: String = out[at..].chars().take(260).collect();
                    panic!("leftover attribute in {key}: {tail}");
                }
                markers += out.matches("class=\"wr-note\"").count();
            }
            assert!(!out.contains("�"), "mojibake in {key}");
        }
        eprintln!(
            "large_notes docs={docs} noted={noted} markers={markers} in {:?}",
            started.elapsed()
        );
        assert!(noted > 100, "expected word-note documents, got {noted}");
    }

    #[test]
    #[ignore = "heavy: opens the multi-MB 大型注译本 from the repo root when present"]
    fn word_notes_expand_in_large_notes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let large_notes = root.join("大型注译本.epub");
        if !large_notes.exists() {
            return;
        }
        let book = EpubOpener.open(&large_notes).expect("大型注译本");
        let spine = book.spine();
        let target = spine
            .iter()
            .find(|s| s.href.ends_with("02-Section03.xhtml"))
            .expect("02-Section03 in spine");
        let html = book
            .chapter_html(&target.href, "http://icedreader.localhost/book/t/")
            .expect("chapter");
        assert!(html.contains("wr-note"), "markers expected");
        assert!(
            !html.contains("data-wr-footernote"),
            "raw note attributes must be gone"
        );
        assert!(html.contains("wr-note-item"), "note blocks expected");
        // The original annotated sentence survives.
        assert!(html.contains("知莫大于弃疑"), "{html}");
        // Markers carry a same-document id (back target) and an absolute
        // note-block href; note items end with a back link to the marker.
        let doc_base = "http://icedreader.localhost/book/t/OEBPS/Text/02-Section03.xhtml";
        assert!(
            html.contains("id=\"wr-note-back-"),
            "marker back-target ids expected"
        );
        assert!(
            html.contains(&format!("{doc_base}#wr-note-")),
            "marker href must be an absolute same-document URL"
        );
        assert!(
            html.contains(&format!(
                r##"<a class="wr-note-back" href="{doc_base}#wr-note-back-"##
            )),
            "note blocks must link back to their markers"
        );
    }

    #[test]
    fn user_epubs_if_present() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tj = root.join("天津往事.epub");
        if tj.exists() {
            let book = EpubOpener.open(&tj).expect("天津往事");
            let spine = book.spine();
            assert!(
                spine.len() > 20,
                "expected TOC chapters, got {} {:?}",
                spine.len(),
                spine
                    .iter()
                    .map(|s| (s.title.clone(), s.href.clone()))
                    .collect::<Vec<_>>()
            );
            assert!(
                spine.iter().any(|s| s.href.contains('#')),
                "expected fragment hrefs: {:?}",
                spine.iter().map(|s| &s.href).take(5).collect::<Vec<_>>()
            );
            let idx = spine
                .iter()
                .position(|s| s.title.as_deref() == Some("英租界：回到维多利亚时代"))
                .expect("英租界 chapter");
            let html = book
                .chapter_html(&spine[idx].href, "http://icedreader.localhost/book/t/")
                .expect("英租界 html");
            assert!(html.contains("维多利亚"), "{html}");
            assert!(
                !html.contains("英租界推广界"),
                "should not include the next TOC section: {}",
                &html[html.len().saturating_sub(200)..]
            );
            assert!(
                html.len() < 80_000,
                "chapter still too large: {}",
                html.len()
            );
        }

        let xy = root.join("示例合集++共两册.epub");
        if xy.exists() {
            let book = EpubOpener.open(&xy).expect("示例合集");
            let spine = book.spine();
            assert!(spine.len() >= 70, "spine {}", spine.len());
            book.chapter_html(&spine[1].href, "http://icedreader.localhost/book/t/")
                .expect("作者简介");
            let html = book
                .chapter_html(&spine[2].href, "http://icedreader.localhost/book/t/")
                .expect("第一回");
            assert!(html.contains("第一回"), "{html}");
            assert!(
                html.contains("http://icedreader.localhost/book/t/OPS/"),
                "paths rewritten: {html}"
            );
        }

        // 读客 / calibre EPUBs carry their notes as `zy-footnote` icons plus
        // `<aside epub:type="footnote">` blocks (see `footnotes.rs`). Those
        // notes used to stay invisible: the icon is an 11px image and the aside
        // sits at the end of the file.
        let mgy = root.join("示例读客书 - 示例作者 - 2025 - 示例出版社 - ISBN 9787111111115.epub");
        if mgy.exists() {
            let book = EpubOpener.open(&mgy).expect("示例读客书");
            let spine = book.spine();
            let chapter = spine
                .iter()
                .find(|s| s.href.ends_with("Chapter1"))
                .expect("Chapter1 in spine");
            let html = book
                .chapter_html(&chapter.href, "http://icedreader.localhost/book/t/")
                .expect("Chapter1 html");
            assert!(
                !html.contains("zy-footnote"),
                "note icons must be expanded: {html}"
            );
            assert!(
                !html.contains("<aside"),
                "footnote asides must be replaced by note blocks: {html}"
            );
            assert!(
                html.contains(
                    r#"class="wr-note" data-label="1" data-note="伦敦时尚艺术区。——笔者注""#
                ),
                "expected a word-note marker with the note text"
            );
            assert!(
                html.contains(r#"<p class="wr-note-item" id="wr-note-1">"#),
                "expected the note block"
            );
            // …and the chapter keeps its own text around them.
            assert!(html.contains("在梅利莎位于切尔西"), "chapter text lost");
        }
    }
}
