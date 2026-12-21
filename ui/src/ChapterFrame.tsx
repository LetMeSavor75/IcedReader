import {
  forwardRef,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from "react";
import {
  FLOW_STYLE_ID,
  contentWidth,
  flowCss,
  flowMetrics,
  fractionFromPageIndex,
  pageCountFromContent,
  pageIndexFromFraction,
  scrollLeftForPage,
  type FlowMetrics,
} from "./flowLayout";
import {
  HIGHLIGHT_COLORS,
  HIGHLIGHT_DEFAULT_COLOR,
  anchorFromRange,
  anchorOverlapInfo,
  charAtPoint,
  collectTexts,
  highlightSupported,
  paintHighlights,
  rangeForRecord,
  spanAtChar,
  textPrefix,
  charOfPoint,
  type AppliedSpan,
  type HighlightAnchor,
} from "./highlights";
import {
  collectUsedFonts,
  type CustomFontNames,
  type UsedFontReport,
} from "./usedFonts";
import { COVER_FIT_STYLE_ID, ensureCoverFit } from "./coverFit";
import { ensureWordNoteStyle } from "./wordNotes";
import type { HighlightRecord } from "./types";
import { decodeUriPart, normHref } from "./types";

/** Session-level memory of the last colour used for a new highlight. */
let lastChosenColor = HIGHLIGHT_DEFAULT_COLOR;

/** Escape user note text for safe `innerHTML` rendering (note bubbles). */
function escapeHtml(s: string): string {
  return s.replace(/[&<>"']/g, (c) => {
    switch (c) {
      case "&":
        return "&amp;";
      case "<":
        return "&lt;";
      case ">":
        return "&gt;";
      case '"':
        return "&quot;";
      default:
        return "&#39;";
    }
  });
}

export type PageInfo = {
  page: number;
  pages: number;
  columns: 1 | 2;
};

export type ChapterFrameHandle = {
  goPage: (delta: number) => "ok" | "before" | "after";
  goToPage: (page: number) => void;
  /** Scroll so the chapter-internal fraction (0–1) sits on the current page. */
  goToFraction: (fraction: number) => void;
  /** Scroll so `#fragment` sits on the current page (in-book links). */
  goToFragment: (frag: string) => void;
};

type Props = {
  html: string;
  restoreFraction: number;
  authorFamilies: string[];
  /** Real family names of uploaded custom font slots (null when override off). */
  customFontNames?: CustomFontNames | null;
  documentLang?: string | null;
  onProgress: (fraction: number) => void;
  onUsedFonts: (report: UsedFontReport) => void;
  onPageInfo: (info: PageInfo) => void;
  onNeedChapter: (delta: -1 | 1) => void;
  /** A book-internal link was clicked: navigate to another chapter file. */
  onFollowBookHref?: (href: string) => void;
  /** Highlights belonging to the currently displayed chapter. */
  highlights: HighlightRecord[];
  /** Spine href of the chapter this frame is showing (for paint sync). */
  chapterHref: string;
  /** Colour is chosen at stroke time (yellow 重点 / green 摘抄). `pos` (0–1)
   *  is the whole-book position the frame computes from `bookPos` + its own
   *  text char offset. */
  onCreateHighlight: (
    href: string,
    anchor: HighlightAnchor,
    color: string,
    pos: number | null,
  ) => Promise<boolean>;
  /** Backfill a highlight's `pos` once the chapter weights are known. */
  onUpdateHighlightPos: (id: string, pos: number) => void;
  onDeleteHighlight: (id: string) => Promise<void>;
  /** 备注正文 (伴生 md 用户区) id → 文本；供 hover 浮层与列表。 */
  notesById: Record<string, string>;
  /** 保存/清空一条划线的备注（空串 = 撤掉该备注）；返回是否写入成功。 */
  onSaveNote: (id: string, note: string) => Promise<boolean>;
  /** 删除一条划线的备注（只清用户区，划线本身保留）；返回是否真的删了。 */
  onDeleteNote: (id: string) => Promise<boolean>;
  /** This chapter's first char offset into the whole book + total chars
   *  (chapter-chars weights); lets the frame compute `pos` at stroke time. */
  bookPos?: { start: number; total: number };
  /** A highlight to scroll into view once its chapter is laid out. */
  pendingHighlight: HighlightRecord | null;
  /** Called once the pending highlight has been located (clears it upstream). */
  onHighlightLocated: () => void;
  /** In-book link fragment to jump to after this chapter lays out. */
  pendingFragment?: string | null;
  onFragmentLocated?: () => void;
  fontScale?: number;
};

/** Floating mini toolbar; x/y are parent-viewport CSS pixels. */
type ToolbarState =
  | {
      kind: "create";
      x: number;
      y: number;
      /** Chapter href captured together with the anchor (doc this frame shows). */
      href: string;
      anchor: HighlightAnchor;
      overlaps: boolean;
      /** Single existing highlight fully containing the selection (delete it). */
      containedId?: string | null;
    }
  | { kind: "delete"; x: number; y: number; id: string }
  | null;

/** Transient highlight over a jumped-to element; parent-viewport CSS pixels. */
type LandingFlash = {
  left: number;
  top: number;
  width: number;
  height: number;
  /** Bumped per jump so the element remounts and the fade restarts. */
  key: number;
};

function usableLang(value: string | null | undefined): string | null {
  if (!value) return null;
  const t = value.trim();
  if (!t || /^und$/i.test(t) || /^zxx$/i.test(t)) return null;
  if (!/^[\w-]+$/.test(t)) return null;
  return t;
}

/** HTML parsers ignore xml:lang; Blink uses `lang` for generic serif/sans CJK. */
export function ensureHtmlLang(html: string, bookLang?: string | null): string {
  // Anchor both the presence check and the xml:lang lookup on the root tag:
  // a `lang=` on a descendant (or the text `lang=`) must not stop the root
  // <html> from getting its own lang. `\slang=` (not `\blang=`) so that
  // `xml:lang` on the same tag does not count as a real `lang`.
  const rootOpen = html.match(/<html\b[^>]*>/i);
  if (!rootOpen) return html;
  if (/\slang\s*=/i.test(rootOpen[0])) return html;
  const xml = rootOpen[0].match(/\bxml:lang\s*=\s*["']([^"']+)["']/i);
  const lang = usableLang(xml?.[1]) ?? usableLang(bookLang);
  if (!lang) return html;
  // Insert the attribute inside the root tag, right before its closing `>`;
  // appending after the tag would leave ` lang="…"` as stray visible text.
  const tag = rootOpen[0];
  const beforeGt = tag.endsWith(">") ? rootOpen.index! + tag.length - 1 : rootOpen.index! + tag.length;
  return `${html.slice(0, beforeGt)} lang="${lang}"${html.slice(beforeGt)}`;
}

function paperBackground(doc: Document): string {
  const win = doc.defaultView;
  if (!win || !doc.body) return "";
  if (doc.getElementById(COVER_FIT_STYLE_ID)) return "";
  const body = win.getComputedStyle(doc.body);
  const color = body.backgroundColor;
  const transparent = color === "rgba(0, 0, 0, 0)" || color === "transparent";
  return transparent
    ? win.getComputedStyle(doc.documentElement).backgroundColor
    : color;
}

type LayoutState = {
  doc: Document | null;
  metrics: FlowMetrics | null;
  page: number;
  pages: number;
};

const ChapterFrame = forwardRef<ChapterFrameHandle, Props>(function ChapterFrame(
  {
    html,
    restoreFraction,
    authorFamilies,
    customFontNames = null,
    documentLang,
    onProgress,
    onUsedFonts,
    onPageInfo,
    onNeedChapter,
    onFollowBookHref,
    highlights,
    chapterHref,
    onCreateHighlight,
    onUpdateHighlightPos,
    onDeleteHighlight,
    notesById,
    onSaveNote,
    onDeleteNote,
    bookPos,
    pendingHighlight,
    onHighlightLocated,
    pendingFragment = null,
    onFragmentLocated,
    fontScale = 100,
  },
  ref,
) {
  const hostRef = useRef<HTMLDivElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const iframeRef = useRef<HTMLIFrameElement>(null);
  const gen = useRef(0);
  const fractionRef = useRef(restoreFraction);
  const htmlRef = useRef(html);
  if (htmlRef.current !== html) {
    htmlRef.current = html;
    fractionRef.current = restoreFraction;
  }
  const layout = useRef<LayoutState>({
    doc: null,
    metrics: null,
    page: 0,
    pages: 1,
  });
  const onProgressRef = useRef(onProgress);
  onProgressRef.current = onProgress;
  const onUsedFontsRef = useRef(onUsedFonts);
  onUsedFontsRef.current = onUsedFonts;
  const onPageInfoRef = useRef(onPageInfo);
  onPageInfoRef.current = onPageInfo;
  const onNeedChapterRef = useRef(onNeedChapter);
  onNeedChapterRef.current = onNeedChapter;
  const onFollowBookHrefRef = useRef(onFollowBookHref);
  onFollowBookHrefRef.current = onFollowBookHref;
  const authorRef = useRef(authorFamilies);
  authorRef.current = authorFamilies;
  const customFontNamesRef = useRef(customFontNames);
  customFontNamesRef.current = customFontNames;
  const fontScaleRef = useRef(fontScale);
  fontScaleRef.current = fontScale;
  const highlightsRef = useRef(highlights);
  highlightsRef.current = highlights;
  const onCreateHighlightRef = useRef(onCreateHighlight);
  onCreateHighlightRef.current = onCreateHighlight;
  const onUpdateHighlightPosRef = useRef(onUpdateHighlightPos);
  onUpdateHighlightPosRef.current = onUpdateHighlightPos;
  const onDeleteHighlightRef = useRef(onDeleteHighlight);
  onDeleteHighlightRef.current = onDeleteHighlight;
  const onSaveNoteRef = useRef(onSaveNote);
  onSaveNoteRef.current = onSaveNote;
  const onDeleteNoteRef = useRef(onDeleteNote);
  onDeleteNoteRef.current = onDeleteNote;
  const notesByIdRef = useRef(notesById);
  notesByIdRef.current = notesById;
  const bookPosRef = useRef(bookPos);
  bookPosRef.current = bookPos;
  const onLocatedRef = useRef(onHighlightLocated);
  onLocatedRef.current = onHighlightLocated;
  const onFragLocatedRef = useRef(onFragmentLocated);
  onFragLocatedRef.current = onFragmentLocated;
  const pendingFragRef = useRef<string | null>(null);
  pendingFragRef.current = pendingFragment ?? null;
  /** Locate request; `done` marks the first placement so a font reflow can
   *  then make one precise final jump before the request is cleared. */
  const pendingRef = useRef<{ rec: HighlightRecord; done: boolean } | null>(
    null,
  );

  const wheelLock = useRef(false);
  const appliedRef = useRef<AppliedSpan[]>([]);
  /** Highlight ids whose `pos` backfill was already requested: the write is
   *  async, so without this a repaint would re-issue it every render. */
  const reconciledPos = useRef<Set<string>>(new Set());
  const paintedRef = useRef<{ doc: Document | null; hl: readonly HighlightRecord[] | null }>({
    doc: null,
    hl: null,
  });
  /** Doc currently shown in the iframe and the chapter it was built for. */
  const docForRef = useRef<{ doc: Document | null; href: string }>({
    doc: null,
    href: "",
  });
  /** Set when a mouseup lands on an existing highlight; the following click
   *  inside the chapter doc is then swallowed (no link navigation) so the
   *  delete toolbar stays the sole result. */
  const swallowDocClick = useRef(false);
  /** 备注 hover 当前展示的划线 id（mouseover 进入 / 离开时增删）。 */
  const hlHoverRef = useRef<string | null>(null);
  /** Word-note hover tooltip: viewport-fixed bubble + the marker currently
   *  hovered (mousemove keeps it anchored; leaving / page moves hide it). */
  const noteTipRef = useRef<HTMLDivElement>(null);
  const noteTipTargetRef = useRef<Element | null>(null);
  const keepHlTip = useRef(false);
  const hideHlTipTimer = useRef<number | null>(null);
  /** Cleanup for the document currently wired up in the iframe. */
  const cleanupRef = useRef<(() => void) | null>(null);
  /** 450ms post-fonts font report timer (cleared on cleanup/unmount). */
  const fontReportTimer = useRef<number | null>(null);
  /** Landing flash for a jumped-to element (e.g. note marker → note). Drawn on
   *  the parent page as a viewport-fixed div; a new jump remounts it via `key`
   *  so the fade animation restarts. */
  const [landingFlash, setLandingFlash] = useState<LandingFlash | null>(null);
  const landingFlashTimer = useRef<number | null>(null);
  const landingFlashSeq = useRef(0);
  const [toolbar, setToolbar] = useState<ToolbarState>(null);
  const [toolbarBusy, setToolbarBusy] = useState(false);
  /** 新建划线的颜色（下笔即定；记住上次选择）。 */
  const [pickColor, setPickColor] = useState<string>(lastChosenColor);
  const chooseColor = (color: string) => {
    lastChosenColor = color;
    setPickColor(color);
  };
  /** 备注编辑（浮条内联展开）：正在编辑的划线 id 与草稿。 */
  const [noteEditorId, setNoteEditorId] = useState<string | null>(null);
  const [noteDraft, setNoteDraft] = useState("");
  const noteEditorIdRef = useRef(noteEditorId);
  noteEditorIdRef.current = noteEditorId;
  /** 备注保存重入锁（双击/连点只落一次写，防伴生 md 重复插块）。 */
  const committingNote = useRef(false);
  /** 正在编辑的这条划线本来就有备注（显示「删除备注」）。 */
  const editingHasNote =
    noteEditorId !== null && (notesById[noteEditorId] ?? "") !== "";

  /** Repaint highlights on the current iframe document (doc must be ready). */
  const paintDoc = () => {
    const f = docForRef.current;
    const doc = iframeRef.current?.contentDocument ?? null;
    if (!f.doc || f.doc !== doc || !doc?.body) return;
    if (paintedRef.current.doc === doc && paintedRef.current.hl === highlightsRef.current) {
      return;
    }
    const applied = paintHighlights(doc, highlightsRef.current);
    appliedRef.current = applied ?? [];
    paintedRef.current = { doc, hl: highlightsRef.current };
  };

  /** Hide the hover tooltip (word-note or highlight-note; no-op when hidden). */
  const hideNoteTip = () => {
    noteTipTargetRef.current = null;
    hlHoverRef.current = null;
    noteTipRef.current?.classList.remove("visible");
  };

  /** rAF handle for the throttled highlight-note hover check. */
  const hlCheckRaf = useRef<number | null>(null);
  /** Last hover-check coordinates (skip re-checks while the mouse is still). */
  const hlCheckPos = useRef<{ x: number; y: number } | null>(null);

  /**
   * Place a note bubble at a parent-viewport point. `hl=true` switches to the
   * highlight-note variant (light bubble, longer text); the class follows the
   * content so a hover that only moves repositions without re-filling.
   */
  const placeNoteTip = (
    parentX: number,
    parentY: number,
    text?: string,
    hl = false,
  ) => {
    const el = noteTipRef.current;
    if (!el) return;
    if (text !== undefined) {
      if (hl) {
        // 备注浮层：换行转 <br>（内联 white-space 之外的第二层保险，不依赖
        // CSS 优先级），文本先转义防注入。
        const html = escapeHtml(text).replace(/\r\n|\r|\n/g, "<br>");
        if (el.innerHTML !== html) el.innerHTML = html;
      } else if (el.textContent !== text) {
        el.textContent = text;
      }
    }
    el.classList.toggle("hl", hl);
    el.style.whiteSpace = hl ? "pre-wrap" : "";
    const w = el.offsetWidth || (hl ? 360 : 320);
    const h = el.offsetHeight || (hl ? 120 : 60);
    let left = parentX + 14;
    let top = parentY + 16;
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    if (left + w + 8 > vw) left = parentX - w - 12;
    if (left < 4) left = 4;
    if (top + h + 8 > vh) top = parentY - h - 12;
    if (top < 4) top = 4;
    el.style.left = `${Math.round(left)}px`;
    el.style.top = `${Math.round(top)}px`;
    el.classList.add("visible");
  };

  /** Throttled hover check for highlight notes (rAF). Detects whether the
   *  cursor sits on a highlight whose id has a note in notesById, shows the
   *  note bubble, and hides it when it leaves or the note disappears. */
  const scheduleHlHoverCheck = (iframeRect: DOMRect, e: MouseEvent) => {
    const pos = { x: iframeRect.left + e.clientX, y: iframeRect.top + e.clientY };
    const prev = hlCheckPos.current;
    if (prev && Math.abs(prev.x - pos.x) < 2 && Math.abs(prev.y - pos.y) < 2) {
      return;
    }
    hlCheckPos.current = pos;
    if (hlCheckRaf.current !== null) return;
    hlCheckRaf.current = requestAnimationFrame(() => {
      hlCheckRaf.current = null;
      if (noteTipTargetRef.current) return; // word note owns the bubble
      if (noteEditorIdRef.current) {
        // 正在编辑备注：正文上不再浮现该备注浮窗（与编辑卡重复）。
        if (hlHoverRef.current) hideNoteTip();
        return;
      }
      const doc = iframeRef.current?.contentDocument ?? null;
      if (!doc || !doc.body) return;
      const char = charAtPoint(doc, e.clientX, e.clientY);
      const span = char !== null ? spanAtChar(appliedRef.current, char) : null;
      const note = span ? (notesByIdRef.current[span.id] ?? "") : "";
      if (span && note) {
        if (hideHlTipTimer.current !== null) {
          window.clearTimeout(hideHlTipTimer.current);
          hideHlTipTimer.current = null;
        }
        if (hlHoverRef.current !== span.id) {
          hlHoverRef.current = span.id;
          placeNoteTip(pos.x, pos.y, note, true);
        } else {
          placeNoteTip(pos.x, pos.y); // move only
        }
      } else if (hlHoverRef.current && !keepHlTip.current) {
        if (hideHlTipTimer.current !== null) {
          window.clearTimeout(hideHlTipTimer.current);
        }
        hideHlTipTimer.current = window.setTimeout(() => {
          hideHlTipTimer.current = null;
          if (!keepHlTip.current) hideNoteTip();
        }, 120);
      }
    });
  };

  /**
   * Reveal the trailing back link of any word-note item that a column break
   * really split (note items refuse breaks, but one taller than a column is
   * still cut). Reads only cached geometry after the forced reflow inside
   * `relayout`, and runs again on every relayout, so the class stays in sync
   * with window size / font scale / font-loading reflows. Showing the tail
   * can itself shift a borderline item by a line, so a second pass converges
   * when the first pass changed anything.
   */
  const syncNoteCrossState = (doc: Document) => {
    const apply = () => {
      const items = doc.querySelectorAll("p.wr-note-item");
      let changed = false;
      for (const item of items) {
        const crossed = item.getClientRects().length > 1;
        if (item.classList.contains("wr-note-cross") !== crossed) {
          item.classList.toggle("wr-note-cross", crossed);
          changed = true;
        }
      }
      return changed;
    };
    if (apply()) {
      void doc.documentElement.offsetHeight;
      apply();
    }
  };

  const applyPage = (page: number, announce: boolean) => {
    const st = layout.current;
    const box = containerRef.current;
    if (!st.metrics || !box) return;
    // The content under the cursor moves, so a stale bubble must not linger.
    hideNoteTip();
    // A manual page move makes the previous landing flash point at nothing.
    setLandingFlash(null);
    const pages = Math.max(1, st.pages);
    const next = Math.min(pages - 1, Math.max(0, page));
    st.page = next;
    box.scrollLeft = scrollLeftForPage(next, st.metrics.stride);
    const fraction = fractionFromPageIndex(next, pages);
    if (announce) {
      fractionRef.current = fraction;
      onProgressRef.current(fraction);
      setToolbar(null);
    }
    onPageInfoRef.current({
      page: next,
      pages,
      columns: st.metrics.columns,
    });
  };

  /**
   * Flash a jumped-to element so the reader can see *which* note/anchor they
   * landed on — a chapter can hold dozens of notes and scrolling alone gives no
   * cue. The box is a plain viewport-fixed div on the parent page (nothing is
   * injected into the chapter, so the book's own styling stays untouched) and
   * fades out by itself. A long target (a note taller than a column) only
   * flashes its top so the overlay never becomes a full-page wash.
   */
  const flashTarget = (rect: DOMRect) => {
    const iframe = iframeRef.current;
    const box = containerRef.current;
    if (!iframe || !box || (rect.width <= 0 && rect.height <= 0)) return;
    const iframeRect = iframe.getBoundingClientRect();
    const boxRect = box.getBoundingClientRect();
    const pad = 3;
    const maxHeight = 160;
    // Anchor on the rect's top-left; clamp inside the reading area so the flash
    // never covers the top bar.
    let left = iframeRect.left + rect.left - pad;
    let top = iframeRect.top + rect.top - pad;
    let width = Math.max(rect.width, 2) + pad * 2;
    let height = Math.min(Math.max(rect.height, 2) + pad * 2, maxHeight);
    const right = boxRect.right - 2;
    const bottom = boxRect.bottom - 2;
    left = Math.min(Math.max(left, boxRect.left + 2), right - 8);
    top = Math.min(Math.max(top, boxRect.top + 2), bottom - 8);
    width = Math.min(width, right - left);
    height = Math.min(height, bottom - top);
    if (width <= 0 || height <= 0) return;
    landingFlashSeq.current += 1;
    setLandingFlash({ left, top, width, height, key: landingFlashSeq.current });
    if (landingFlashTimer.current !== null) {
      window.clearTimeout(landingFlashTimer.current);
    }
    landingFlashTimer.current = window.setTimeout(() => {
      landingFlashTimer.current = null;
      setLandingFlash(null);
    }, 1500);
  };

  /** Scroll the flow so a highlight's span sits on the current page. */
  const locateRecord = (doc: Document, rec: HighlightRecord): boolean => {
    const st = layout.current;
    if (!st.metrics) return false;
    const range = rangeForRecord(doc, rec);
    if (!range) return false;
    const rect = range.getBoundingClientRect();
    const rootRect = doc.documentElement.getBoundingClientRect();
    const x = rect.left - rootRect.left;
    const page = Math.floor(x / st.metrics.stride);
    applyPage(page, true);
    return true;
  };

  /**
   * Scroll the flow so an element's first fragment sits on the current page.
   * In the multi-column flow a long target (e.g. a note block that crosses a
   * page break) is split into several fragments; use the first one so the
   * jump lands on the page where the target actually starts. `getClientRects`
   * is empty for zero-size anchors (an empty `<a id=…>`), fall back to the
   * bounding box, which still carries the inline position.
   */
  const jumpToFragment = (doc: Document, frag: string) => {
    const st = layout.current;
    if (!frag || !st.metrics) return;
    // IDs may be raw CJK while TOC/link fragments are percent-encoded (or the
    // other way around): try both forms before giving up.
    const decoded = decodeUriPart(frag);
    const el =
      doc.getElementById(frag) ??
      (decoded !== frag ? doc.getElementById(decoded) : null);
    if (!el) return;
    const rootRect = doc.documentElement.getBoundingClientRect();
    const rects = el.getClientRects();
    const r = rects.length > 0 ? rects[0] : el.getBoundingClientRect();
    applyPage(Math.floor((r.left - rootRect.left) / st.metrics.stride), true);
    // Show where we landed (note markers, in-book anchors): the page alone is
    // ambiguous when a chapter has dozens of notes.
    flashTarget(r);
  };

  /**
   * Links inside a chapter are rewritten to the app's own origin
   * (`http://icedreader.localhost/book/{id}/...`) so the book's images and CSS
   * load. A plain click would navigate the iframe away from its `srcDoc` to
   * that cross-origin resource, breaking pagination and leaving the reader
   * unable to page. Intercept: same-file anchors scroll to the element's page,
   * other files hand the navigation to the reader (chapter switch).
   *
   * Fragment-only hrefs (`#…`) never leave the `about:srcdoc` base and are
   * handled as same-file anchors too — the Rust note expansion emits absolute
   * URLs for word notes, but some in-book anchor links stay `#…`.
   */
  const followBookLink = (doc: Document, rawHref: string) => {
    const st = layout.current;
    if (!st.metrics) return;
    if (rawHref.startsWith("#")) {
      jumpToFragment(doc, rawHref.slice(1));
      return;
    }
    let url: URL;
    try {
      // srcDoc's location is about:srcdoc, which cannot resolve relative URLs;
      // resolve against the chapter's own synthetic book path instead.
      const base = `http://icedreader.localhost/${chapterHref.replace(/^\/+/, "")}`;
      url = new URL(rawHref, base);
    } catch {
      return;
    }
    if (url.protocol !== "http:" && url.protocol !== "https:") return;
    if (url.hostname !== "icedreader.localhost") return;
    // Rewritten book links are absolute under `http://icedreader.localhost/book/{id}/`;
    // strip that prefix to recover the spine-style path (e.g. text/part0008.html).
    let bookPath = url.pathname;
    const prefix = /^\/book\/[^/]+\//.exec(bookPath);
    if (prefix) bookPath = bookPath.slice(prefix[0].length);
    const path = normHref(bookPath, false);
    if (!path) return;
    const currentPath = normHref(chapterHref, false);
    if (path === currentPath) {
      jumpToFragment(doc, url.hash.slice(1));
      return;
    }
    onFollowBookHrefRef.current?.(`${bookPath}${url.hash || ""}`);
  };

  /**
   * Place the pending highlight onto the visible page. The first placement
   * happens as soon as the chapter is laid out; when fonts are still loading
   * (which can reflow the columns), a second precise jump runs once
   * `document.fonts.ready` resolves.
   */
  const tryLocate = () => {
    const pending = pendingRef.current;
    if (!pending) return;
    if (normHref(pending.rec.href, true) !== normHref(docForRef.current.href, true)) {
      return;
    }
    const doc = docForRef.current.doc;
    if (!doc?.body || !layout.current.metrics) return;
    if (pending.done) return;
    if (!locateRecord(doc, pending.rec)) return;
    pending.done = true;
    const fonts = (doc as Document & { fonts?: FontFaceSet }).fonts;
    if (fonts && fonts.status !== "loaded") {
      void fonts.ready.then(() => {
        if (!pendingRef.current || pendingRef.current.rec.id !== pending.rec.id) {
          return;
        }
        const now = docForRef.current;
        if (
          now.doc?.body &&
          layout.current.metrics &&
          normHref(pending.rec.href, true) === normHref(now.href, true)
        ) {
          locateRecord(now.doc, pending.rec);
        }
        pendingRef.current = null;
        onLocatedRef.current();
      });
      return;
    }
    pendingRef.current = null;
    onLocatedRef.current();
  };

  const relayout = (keepFraction: boolean) => {
    const host = hostRef.current;
    const box = containerRef.current;
    const iframe = iframeRef.current;
    const doc = iframe?.contentDocument;
    if (!host || !box || !iframe || !doc?.documentElement || !doc.body) return;
    const portrait = host.clientHeight > host.clientWidth;
    host.classList.toggle("portrait", portrait);
    const width = box.clientWidth;
    const height = box.clientHeight;
    if (width < 8 || height < 8) return;

    // 整页封面（卷首背景图）必须与标题共用一整页：分成两栏时 body 的背景按
    // 整幅居中，而 h1 只落在第一栏，最大化后标题会跑到图的左边、白带错位。
    // 强制单栏（gap=0、栏宽=整页宽）后，标题与背景图同轴，也不再报「双栏」。
    const cover = ensureCoverFit(doc);
    const base = flowMetrics(width, height, portrait);
    const metrics: FlowMetrics = cover
      ? { ...base, columns: 1, columnWidth: width, gap: 0 }
      : base;
    let style = doc.getElementById(FLOW_STYLE_ID) as HTMLStyleElement | null;
    if (!style) {
      style = doc.createElement("style");
      style.id = FLOW_STYLE_ID;
      doc.head.appendChild(style);
    }
    doc.documentElement.classList.add(FLOW_STYLE_ID);
    style.textContent = flowCss(metrics, fontScaleRef.current);
    doc.documentElement.style.setProperty("width", `${metrics.stride}px`, "important");
    void doc.documentElement.offsetHeight;
    ensureWordNoteStyle(doc);
    syncNoteCrossState(doc);

    const pages = pageCountFromContent(contentWidth(doc), metrics.stride);
    iframe.style.width = `${pages * metrics.stride}px`;
    iframe.style.height = "100%";

    const bg = paperBackground(doc);
    if (bg) host.style.background = bg;

    layout.current.doc = doc;
    layout.current.metrics = metrics;
    layout.current.pages = pages;
    const page = keepFraction
      ? pageIndexFromFraction(fractionRef.current, pages)
      : 0;
    applyPage(page, false);
    tryLocate();
    reconcilePositions();
    const frag = pendingFragRef.current;
    if (frag) {
      jumpToFragment(doc, frag);
      pendingFragRef.current = null;
      onFragLocatedRef.current?.();
    }
  };

  const goPage = (delta: number): "ok" | "before" | "after" => {
    const st = layout.current;
    if (!st.metrics) return "ok";
    const next = st.page + delta;
    if (next < 0) return "before";
    if (next >= st.pages) return "after";
    applyPage(next, true);
    return "ok";
  };

  useImperativeHandle(
    ref,
    () => ({
      goPage,
      goToPage: (page: number) => applyPage(page, true),
      goToFraction: (fraction: number) => {
        const st = layout.current;
        if (!st.metrics || st.pages <= 0) return;
        applyPage(pageIndexFromFraction(fraction, st.pages), true);
      },
      goToFragment: (frag: string) => {
        const doc = iframeRef.current?.contentDocument;
        if (doc) jumpToFragment(doc, frag);
      },
    }),
    [],
  );

  useEffect(() => {
    fractionRef.current = restoreFraction;
  }, [restoreFraction, html]);

  // Chapter content changed: the old doc's toolbar is stale and its anchor
  // would be committed against the wrong chapter, so drop it now. The landing
  // flash points into the old document's coordinates, so it goes too.
  useEffect(() => {
    setToolbar(null);
    setToolbarBusy(false);
    setLandingFlash(null);
  }, [html]);

  // Clear timers and the current document's listeners on unmount so they cannot
  // fire into a dead component (notifies used fonts for the old book, etc.).
  useEffect(
    () => () => {
      if (landingFlashTimer.current !== null) {
        window.clearTimeout(landingFlashTimer.current);
      }
      cleanupRef.current?.();
      cleanupRef.current = null;
      gen.current += 1;
      if (fontReportTimer.current !== null) {
        window.clearTimeout(fontReportTimer.current);
        fontReportTimer.current = null;
      }
      if (hideHlTipTimer.current !== null) {
        window.clearTimeout(hideHlTipTimer.current);
        hideHlTipTimer.current = null;
      }
    },
    [],
  );

  useEffect(() => {
    relayout(true);
  }, [fontScale]);

  useEffect(() => {
    const f = docForRef.current;
    if (f.href === chapterHref) paintDoc();
  }, [highlights, chapterHref]);

  // 权重（bookPos）或划线变化时，给还没有 pos 的划线补上全书位置。
  useEffect(() => {
    reconcilePositions();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [highlights, bookPos, chapterHref]);

  useEffect(() => {
    if (pendingHighlight) {
      const cur = pendingRef.current;
      if (!cur || cur.rec.id !== pendingHighlight.id) {
        pendingRef.current = { rec: pendingHighlight, done: false };
      }
      // Same chapter already rendered: locate immediately; a cross-chapter
      // jump waits for the next iframe load -> relayout -> tryLocate.
      tryLocate();
    } else {
      pendingRef.current = null;
    }
  }, [pendingHighlight]);

  const turn = (dir: -1 | 1) => {
    setToolbar(null);
    const result = goPage(dir);
    if (result === "before") onNeedChapterRef.current(-1);
    if (result === "after") onNeedChapterRef.current(1);
  };

  const hideToolbar = () => {
    setToolbar(null);
    setNoteEditorId(null);
  };

  /** Show a highlight; called with parent-viewport coordinates. */
  const docMouseUp = (e: MouseEvent, doc: Document, iframe: HTMLIFrameElement) => {
    const iframeRect = iframe.getBoundingClientRect();
    const parentX = iframeRect.left + e.clientX;
    const parentY = iframeRect.top + e.clientY;
    const sel = doc.getSelection();
    const text = sel ? sel.toString() : "";
    // 浮条半宽以内不可能贴左缘；钳到视口内（transform 用 translateX(-50%)）。
    const vw = window.innerWidth;
    const clampX = (x: number) => Math.min(Math.max(x, 96), vw - 96);

    if (sel && !sel.isCollapsed && text.trim()) {
      if (!highlightSupported(doc)) return;
      const range = sel.getRangeAt(0);
      const anchor = anchorFromRange(doc, range);
      if (!anchor) return;
      const info = anchorOverlapInfo(doc, highlightsRef.current, anchor);
      const rect = range.getBoundingClientRect();
      const x = clampX(iframeRect.left + rect.left + rect.width / 2);
      const y = iframeRect.top + rect.top;
      setToolbar({
        kind: "create",
        x,
        y,
        href: chapterHref,
        anchor,
        overlaps: info.overlapIds.length > 0,
        containedId: info.containedId,
      });
      return;
    }

    // No text selection: clicking inside an existing highlight offers delete.
    const char = charAtPoint(doc, e.clientX, e.clientY);
    const span = char !== null ? spanAtChar(appliedRef.current, char) : null;
    if (span) {
      swallowDocClick.current = true;
      setToolbar({
        kind: "delete",
        x: clampX(parentX),
        y: parentY,
        id: span.id,
      });
    } else {
      setToolbar(null);
      closeNoteEditor();
    }
  };

  /** Whole-book position (0–1) of an anchor's start char, from this
   *  chapter's first char offset (`bookPos.start`) and the chapter's own text
   *  node chars — the same raw-visible-text regime as the Rust weights. */
  const computeAnchorPos = (anchor: HighlightAnchor): number | null => {
    const doc = iframeRef.current?.contentDocument;
    const bp = bookPosRef.current;
    if (!doc || !bp || bp.total <= 0) return null;
    const texts = collectTexts(doc);
    const prefix = textPrefix(texts);
    if (anchor.start.seq < 0 || anchor.start.seq >= texts.length) return null;
    const from = charOfPoint(prefix, anchor.start);
    return Math.min(1, Math.max(0, (bp.start + from) / bp.total));
  };

  /**
   * Backfill `pos` for highlights of this chapter that were stroked before the
   * chapter weights arrived (`pos: null`, a fresh import's first open). Runs
   * after each relayout and whenever the weights or the highlight list change.
   * Ids are remembered so the async round-trip cannot re-issue the write.
   */
  const reconcilePositions = () => {
    const bp = bookPosRef.current;
    const doc = docForRef.current.doc;
    if (!bp || bp.total <= 0 || !doc?.body || !layout.current.metrics) return;
    const texts = collectTexts(doc);
    const prefix = textPrefix(texts);
    for (const rec of highlightsRef.current) {
      if (rec.pos !== null || reconciledPos.current.has(rec.id)) continue;
      if (rec.startText < 0 || rec.startText >= texts.length) continue;
      const node = texts[rec.startText];
      const from =
        prefix[rec.startText] +
        Math.min(Math.max(0, rec.startOffset), node.data.length);
      const pos = Math.min(1, Math.max(0, (bp.start + from) / bp.total));
      reconciledPos.current.add(rec.id);
      onUpdateHighlightPosRef.current(rec.id, pos);
    }
  };

  const doCreate = async (href: string, anchor: HighlightAnchor) => {
    if (toolbarBusy) return;
    setToolbarBusy(true);
    try {
      const pos = computeAnchorPos(anchor);
      const created = await onCreateHighlightRef.current(
        href,
        anchor,
        pickColor,
        pos,
      );
      if (!created) return;
      setToolbar(null);
      const doc = iframeRef.current?.contentDocument;
      doc?.getSelection()?.removeAllRanges();
    } finally {
      setToolbarBusy(false);
    }
  };

  const doDelete = async (id: string) => {
    if (toolbarBusy) return;
    setToolbarBusy(true);
    try {
      await onDeleteHighlightRef.current(id);
      setToolbar(null);
      setNoteEditorId(null);
      const doc = iframeRef.current?.contentDocument;
      doc?.getSelection()?.removeAllRanges();
    } finally {
      setToolbarBusy(false);
    }
  };

  /** Open the note editor for one highlight (draft = its current note). */
  const openNoteEditor = (id: string) => {
    hideNoteTip();
    setNoteDraft(notesByIdRef.current[id] ?? "");
    setNoteEditorId(id);
  };
  const closeNoteEditor = () => {
    setNoteEditorId(null);
    setNoteDraft("");
  };
  /** Persist the note draft (or clear it when empty) then close. */
  const commitNoteEditor = async () => {
    if (toolbarBusy || !noteEditorId) return;
    if (committingNote.current) return;
    committingNote.current = true;
    setToolbarBusy(true);
    try {
      const saved = await onSaveNoteRef.current(noteEditorId, noteDraft);
      // Keep the editor and draft open on failure so the user can retry.
      if (!saved) return;
      closeNoteEditor();
      setToolbar(null);
      const doc = iframeRef.current?.contentDocument;
      doc?.getSelection()?.removeAllRanges();
    } finally {
      committingNote.current = false;
      setToolbarBusy(false);
    }
  };

  /** Delete the note being edited for real; the highlight itself stays. */
  const doDeleteNote = async () => {
    if (toolbarBusy || !noteEditorId) return;
    setToolbarBusy(true);
    try {
      // 取消确认时停在这里：备注编辑器与草稿都留着。
      if (!(await onDeleteNoteRef.current(noteEditorId))) return;
      closeNoteEditor();
      setToolbar(null);
      const doc = iframeRef.current?.contentDocument;
      doc?.getSelection()?.removeAllRanges();
    } finally {
      setToolbarBusy(false);
    }
  };

  return (
    <div className="flow-host" ref={hostRef}>
      {/* The iframe fills the whole container and swallows pointer/wheel
          events (its document handles them: wheel paging, link routing,
          highlight toolbars). Click-to-turn does not exist by design; 翻页走
          左右键 / 滚轮 / 顶栏按钮（见 README 与 AGENTS）。 */}
      <div className="flow-container" ref={containerRef}>
        <iframe
          ref={iframeRef}
          id="iced-chapter"
          className="chapter"
          title="chapter"
          scrolling="no"
          srcDoc={ensureHtmlLang(html, documentLang)}
          sandbox="allow-same-origin"
          onLoad={() => {
            // Finish the previous document's listeners before wiring the new
            // one. Doing this at the start of the new load (instead of a
            // load listener registered by the old load) guarantees the old
            // cleanup cannot run after the new load has filled appliedRef.
            cleanupRef.current?.();
            cleanupRef.current = null;
            const iframe = iframeRef.current;
            const box = containerRef.current;
            const doc = iframe?.contentDocument;
            if (!iframe || !box || !doc) return;
            const token = ++gen.current;
            const live = () => token === gen.current;
            docForRef.current = { doc, href: chapterHref };

            const paint = (keep: boolean) => {
              if (!live()) return;
              relayout(keep);
              paintDoc();
            };

            paint(true);
            requestAnimationFrame(() => {
              paint(true);
              const ready = doc.fonts?.ready ?? Promise.resolve();
              void ready.then(() => {
                if (!live()) return;
                paint(true);
                onUsedFontsRef.current(
                  collectUsedFonts(
                    doc,
                    authorRef.current,
                    customFontNamesRef.current,
                  ),
                );
                if (fontReportTimer.current !== null) {
                  window.clearTimeout(fontReportTimer.current);
                }
                fontReportTimer.current = window.setTimeout(() => {
                  fontReportTimer.current = null;
                  if (!live()) return;
                  paint(true);
                  onUsedFontsRef.current(
                    collectUsedFonts(
                      doc,
                      authorRef.current,
                      customFontNamesRef.current,
                    ),
                  );
                }, 450);
              });
            });

            const onDocWheel = (e: WheelEvent) => {
              if (Math.abs(e.deltaY) < 4 && Math.abs(e.deltaX) < 4) return;
              e.preventDefault();
              if (wheelLock.current) return;
              wheelLock.current = true;
              window.setTimeout(() => {
                wheelLock.current = false;
              }, 280);
              turn(e.deltaY > 0 || e.deltaX > 0 ? 1 : -1);
            };
            doc.addEventListener("wheel", onDocWheel, { passive: false });

            const onDocMouseUp = (e: MouseEvent) => {
              if (!live()) return;
              docMouseUp(e, doc, iframe);
            };
            doc.addEventListener("mouseup", onDocMouseUp);

            const routeBookAnchor = (e: Event, href: string) => {
              e.preventDefault();
              e.stopPropagation();
              followBookLink(doc, href);
            };
            const onDocClick = (e: MouseEvent) => {
              if (!live()) return;
              if (swallowDocClick.current) {
                swallowDocClick.current = false;
                e.preventDefault();
                e.stopPropagation();
                return;
              }
              const target = e.target as Element | null;
              const anchor = target?.closest?.("a[href]") as HTMLAnchorElement | null;
              if (!anchor) return;
              routeBookAnchor(e, anchor.getAttribute("href") ?? anchor.href);
            };
            const onDocAuxClick = (e: MouseEvent) => {
              if (!live()) return;
              const target = e.target as Element | null;
              const anchor = target?.closest?.("a[href]") as HTMLAnchorElement | null;
              if (!anchor) return;
              routeBookAnchor(e, anchor.getAttribute("href") ?? anchor.href);
            };
            const onDocKeyDown = (e: KeyboardEvent) => {
              if (!live()) return;
              if (e.key === "ArrowRight" || e.key === "PageDown") {
                e.preventDefault();
                turn(1);
                return;
              }
              if (e.key === "ArrowLeft" || e.key === "PageUp") {
                e.preventDefault();
                turn(-1);
                return;
              }
              if (e.key === "Escape" || e.code === "F11" || e.key === "F11") {
                e.preventDefault();
                window.dispatchEvent(
                  new KeyboardEvent("keydown", {
                    key: e.key,
                    code: e.code,
                    bubbles: true,
                    cancelable: true,
                  }),
                );
              }
            };
            doc.addEventListener("click", onDocClick);
            doc.addEventListener("auxclick", onDocAuxClick);
            doc.addEventListener("keydown", onDocKeyDown);

            // Word-note hover tooltip: a dark bubble (black bg, light text) in
            // the parent-page DOM. The marker carries its full note text in
            // `data-note` and has no `title`, so this is the only tooltip that
            // ever appears.
            const onDocMouseOver = (e: MouseEvent) => {
              if (!live()) return;
              const marker = (e.target as Element | null)?.closest?.(
                "a.wr-note",
              ) as Element | null;
              if (!marker) {
                if (noteTipTargetRef.current) hideNoteTip();
                return;
              }
              const text = marker.getAttribute("data-note") ?? "";
              if (!text) {
                hideNoteTip();
                return;
              }
              noteTipTargetRef.current = marker;
              const iframeRect = iframe.getBoundingClientRect();
              placeNoteTip(
                iframeRect.left + e.clientX,
                iframeRect.top + e.clientY,
                text,
              );
            };
            const onDocMouseMove = (e: MouseEvent) => {
              const iframeRect = iframe.getBoundingClientRect();
              if (noteTipTargetRef.current) {
                const marker = (e.target as Element | null)?.closest?.(
                  "a.wr-note",
                ) as Element | null;
                if (!marker) {
                  hideNoteTip();
                  return;
                }
                placeNoteTip(
                  iframeRect.left + e.clientX,
                  iframeRect.top + e.clientY,
                );
                return;
              }
              // Highlight-note hover, throttled to a rAF.
              scheduleHlHoverCheck(iframeRect, e);
            };
            doc.addEventListener("mouseover", onDocMouseOver);
            doc.addEventListener("mousemove", onDocMouseMove);

            // Coalesce resize ticks to one relayout per frame: `paint` forces
            // layout (`offsetHeight`, Range.getBoundingClientRect), and dragging
            // a window fires many observer callbacks per frame.
            let roRaf: number | null = null;
            const ro = new ResizeObserver(() => {
              if (!live() || roRaf !== null) return;
              roRaf = requestAnimationFrame(() => {
                roRaf = null;
                if (!live()) return;
                paint(true);
              });
            });
            ro.observe(box);
            if (hostRef.current) ro.observe(hostRef.current);

            const cleanup = () => {
              gen.current += 1;
              if (hlCheckRaf.current !== null) {
                cancelAnimationFrame(hlCheckRaf.current);
                hlCheckRaf.current = null;
              }
              if (roRaf !== null) cancelAnimationFrame(roRaf);
              ro.disconnect();
              doc.removeEventListener("wheel", onDocWheel);
              doc.removeEventListener("mouseup", onDocMouseUp);
              doc.removeEventListener("click", onDocClick);
              doc.removeEventListener("auxclick", onDocAuxClick);
              doc.removeEventListener("keydown", onDocKeyDown);
              doc.removeEventListener("mouseover", onDocMouseOver);
              doc.removeEventListener("mousemove", onDocMouseMove);
              if (fontReportTimer.current !== null) {
                window.clearTimeout(fontReportTimer.current);
                fontReportTimer.current = null;
              }
              hideNoteTip();
              appliedRef.current = [];
              paintedRef.current = { doc: null, hl: null };
            };
            cleanupRef.current = cleanup;
          }}
        />
      </div>

      {/* Word-note hover bubble (parent-page DOM, viewport-fixed, dark). */}
      <div
        className="note-tip"
        ref={noteTipRef}
        role="tooltip"
        onWheel={(e) => e.stopPropagation()}
        onMouseEnter={() => {
          keepHlTip.current = true;
          if (hideHlTipTimer.current !== null) {
            window.clearTimeout(hideHlTipTimer.current);
            hideHlTipTimer.current = null;
          }
        }}
        onMouseLeave={() => {
          keepHlTip.current = false;
          hideNoteTip();
        }}
      />

      {/* Landing flash for a jumped-to element (note marker → note, in-book
          anchors). Parent-page overlay: the chapter itself is never touched. */}
      {landingFlash && (
        <div
          key={landingFlash.key}
          className="jump-flash"
          style={{
            left: landingFlash.left,
            top: landingFlash.top,
            width: landingFlash.width,
            height: landingFlash.height,
          }}
        />
      )}

      {toolbar && (
        <div
          className={`hl-pop ${toolbar.y < 90 ? "below" : "above"}`}
          style={{ left: toolbar.x, top: toolbar.y }}
          onMouseDown={(e) => e.stopPropagation()}
        >
          {toolbar.kind === "create" ? (
            toolbar.overlaps && !toolbar.containedId ? (
              <>
                <span className="hl-pop-hint">与已有划线重叠</span>
                <button
                  type="button"
                  className="btn ghost small icon"
                  aria-label="关闭"
                  title="关闭"
                  onClick={hideToolbar}
                >
                  ✕
                </button>
              </>
            ) : toolbar.overlaps ? (
              <>
                <button
                  type="button"
                  className="btn ghost small danger"
                  disabled={toolbarBusy}
                  title="已划线的这处文字，点击删除此划线"
                  onClick={() => void doDelete(toolbar.containedId!)}
                >
                  删除此划线
                </button>
                <button
                  type="button"
                  className="btn ghost small icon"
                  aria-label="关闭"
                  title="关闭"
                  onClick={hideToolbar}
                >
                  ✕
                </button>
              </>
            ) : (
              <>
                <span className="hl-colors" role="group" aria-label="划线颜色">
                  {Object.entries(HIGHLIGHT_COLORS).map(([color, v]) => (
                    <button
                      key={color}
                      type="button"
                      className={`hl-swatch${pickColor === color ? " selected" : ""}`}
                      style={{ background: v.bg }}
                      title={v.label}
                      aria-label={v.label}
                      aria-pressed={pickColor === color}
                      onClick={() => chooseColor(color)}
                    />
                  ))}
                </span>
                <button
                  type="button"
                  className="btn ghost small paint"
                  disabled={toolbarBusy}
                  style={{
                    background: HIGHLIGHT_COLORS[pickColor]?.bg ?? undefined,
                  }}
                  onClick={() => void doCreate(toolbar.href, toolbar.anchor)}
                >
                  划线
                </button>
                <button
                  type="button"
                  className="btn ghost small icon"
                  aria-label="关闭"
                  title="关闭"
                  onClick={hideToolbar}
                >
                  ✕
                </button>
              </>
            )
          ) : noteEditorId === toolbar.id ? (
            <>
              <span className="hl-pop-hint">正在编辑备注</span>
              <button
                type="button"
                className="btn ghost small icon"
                aria-label="关闭"
                title="关闭"
                onClick={() => {
                  closeNoteEditor();
                  setToolbar(null);
                }}
              >
                ✕
              </button>
            </>
          ) : (
            <>
              <button
                type="button"
                className={`btn ghost small note${notesById[toolbar.id] ? " has" : ""}`}
                disabled={toolbarBusy}
                title={
                  notesById[toolbar.id]
                    ? "编辑备注（伴生 md 该划线条目的用户区）"
                    : "写备注（追加到伴生 md 该划线条目）"
                }
                onClick={() => openNoteEditor(toolbar.id)}
              >
                {notesById[toolbar.id] ? "✎ 编辑备注" : "✎ 备注"}
              </button>
              <button
                type="button"
                className="btn ghost small danger"
                disabled={toolbarBusy}
                onClick={() => void doDelete(toolbar.id)}
              >
                删除划线
              </button>
              <button
                type="button"
                className="btn ghost small icon"
                aria-label="关闭"
                title="关闭"
                onClick={hideToolbar}
              >
                ✕
              </button>
            </>
          )}
        </div>
      )}

      {noteEditorId && toolbar?.kind === "delete" && (
        <div
          className="hl-note-card"
          style={{ left: "50%", top: "50%", transform: "translate(-50%, -50%)" }}
          onMouseDown={(e) => e.stopPropagation()}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.stopPropagation();
              closeNoteEditor();
            }
          }}
        >
          <textarea
            autoFocus
            value={noteDraft}
            placeholder="写备注…（多行可换行）"
            onChange={(e) => setNoteDraft(e.target.value)}
            rows={4}
          />
          <div className="hl-note-actions">
            <button
              type="button"
              className="btn small paint"
              disabled={toolbarBusy}
              onClick={() => void commitNoteEditor()}
            >
              保存备注
            </button>
            {editingHasNote && (
              <button
                type="button"
                className="btn small ghost danger"
                disabled={toolbarBusy}
                title="从伴生 md 里真删这条备注（划线保留）"
                onClick={() => void doDeleteNote()}
              >
                删除备注
              </button>
            )}
            <button
              type="button"
              className="btn small ghost"
              disabled={toolbarBusy}
              onClick={closeNoteEditor}
            >
              取消
            </button>
          </div>
          <p className="hl-note-hint">
            划线连同摘录已存入书的伴生 md；备注写进该条目的用户区，可在外部 md 软件继续编辑；「删除备注」只删备注、划线保留，删除划线会先确认，并连同备注一起真删。
          </p>
        </div>
      )}
    </div>
  );
});

export default ChapterFrame;
