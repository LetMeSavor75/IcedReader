export type Metadata = {
  title: string;
  authors: string[];
  language: string | null;
  publisher: string | null;
  identifiers: string[];
  description: string | null;
  coverHref: string | null;
};

export type TocNode = {
  label: string;
  href: string | null;
  children: TocNode[];
};

export type SpineItem = {
  id: string;
  href: string;
  mediaType: string;
  title?: string | null;
};

export type Locator = {
  href: string;
  fraction: number;
  cfi: string | null;
};

/**
 * One user highlight. Anchored inside one chapter by the global text-node
 * sequence + in-node offset (stable because chapter HTML is deterministic),
 * plus an excerpt used for validation/display. `href` matches the spine unit.
 * `color` is chosen at stroke time and never edited afterwards (换色 = 删除
 * 重划): yellow = 重点 (default), green = 摘抄. `pos` is the whole-book
 * position 0–1 from per-chapter raw visible-text char weights (same char
 * regime as the front-end text nodes), written into the companion md. It is `null`
 * when the weights are not known yet (a fresh import's first open) and is
 * backfilled by `set_annotation_pos` once they arrive — never faked as 0.
 */
export type HighlightRecord = {
  id: string;
  href: string;
  startText: number;
  startOffset: number;
  endText: number;
  endOffset: number;
  /** 折成一行的摘录全文（块的 `text:` 字段）：重新锚定用的可搜索文本，也是
   *  划线列表展示的那一行。**完整选区**，不做长度截断。 */
  text: string;
  /** `text` 里的段落切点（字节下标，指向段落之间的连接空格），人读的摘抄行
   *  据此折成一条一段的 `> ` 引用。前端不读它，只为形状完整。 */
  paras: number[];
  color: string;
  pos: number | null;
  createdAt: number;
};

export type LibraryEntry = {
  path: string;
  fileName: string;
  title: string;
  authors: string[];
  progressKey: string;
  chapterIndex: number | null;
  chapterCount: number | null;
  chapterTitle: string | null;
  fraction: number | null;
  updatedAt: number | null;
  hasCover: boolean;
  coverRev: string;
  /** 书籍文件字节数（0 = 取不到）。书架 tooltip / 编辑元数据面板显示。 */
  sizeBytes: number;
  openError: string | null;
  /** 优/良/中 from the cached first-import signals (null when unknown). */
  quality: string | null;
  /** 支持该评级的正面事实（正文字数、无乱码、作者、标识符…）。 */
  qualityPlus: string[];
  /** 把它从更高评级拉下来的扣分项（乱码、缺作者、无标识符…），无则为空。 */
  qualityMinus: string[];
  /** Other library books judged the same book (hint only). */
  duplicates: string[];
};

/** 编辑元数据面板（get_book_meta）的载荷。 */
export type BookMetaView = {
  fileName: string;
  /** 主书名 — 预填伴生 md 值或清洗后的当前书名（必填）。 */
  title: string;
  subtitle: string;
  volume: string;
  /** 作者 — 预填伴生 md 值或原书 dc:creator（多名用、连接）。 */
  author: string;
  /** 译者 — 拼入标题时自动补结尾「译」。 */
  translator: string;
  /** 出版年份。 */
  year: string;
  publisher: string;
  isbn: string;
  /** 这本书现在的名字（上方字段的拼接结果；字段都空时为基准书名）。
   *  面板预览与书架/文件名用的都是它。 */
  joinedTitle: string;
};

/** 保存到 set_book_meta 的字段（名字永远是这些字段的拼接结果）。 */
export type BookMetaFields = {
  title: string;
  subtitle: string;
  volume: string;
  author: string;
  translator: string;
  year: string;
  publisher: string;
  isbn: string;
};

export type OpenedBook = {
  id: string;
  /** `"epub"` | `"pdf"` — the reading shell branches on this (AGENTS「改 UI 时」). */
  format: string;
  path: string;
  progressKey: string;
  progress: Locator | null;
  metadata: Metadata;
  toc: TocNode[];
  spine: SpineItem[];
  /** Per-chapter raw visible-text char counts (spine order). Whole-book
   *  position weights for the 全书% readout and 按位置跳转. */
  chapterChars: number[];
  /** 打开时的格式特有提示（中文，可直接显示）。EPUB 恒为空数组；PDF 正文若用了
   *  未嵌入的非标准字体，这里有一条「可能缺字」提示。 */
  warnings: string[];
  /** 每页 `[宽, 高]`（PDF 单位，只用比例）。PDF 连续纸带靠它从第一帧就铺出正确
   *  占位（滚动条长度、跳页都准），不必等图片加载。EPUB 恒为空数组。 */
  pageSizes: [number, number][];
};

export type FontSlotId = "serif" | "sans" | "mono" | "cjk";

export type FontFile = {
  /** Actual stored file name in data/fonts/ (key = slot in settings.json). */
  file: string;
  /** Family name read from the font file's `name` table (absent for WOFF/WOFF2 or unreadable files). */
  familyName?: string | null;
};

export type PublisherFontDecl = {
  selector: string;
  value: string;
  source: string;
};

export type UsedFontSource = "specified" | "custom" | "fallback" | "generic";

export type UsedFontEntry = {
  family: string;
  glyphCount: number;
  source: UsedFontSource;
  sample: string;
  via?: string;
};

export type UsedFontReport = {
  fonts: UsedFontEntry[];
  missingSpecified: string[];
  error?: string;
};

export type PublisherFontReport = {
  declarations: PublisherFontDecl[];
  faces: string[];
  unloadableFaces?: string[];
  truncated: boolean;
};

export type ChapterPayload = {
  html: string;
  publisherFonts: PublisherFontReport;
};

export type FontSettings = {
  useOriginalFonts: boolean;
  fonts: {
    serif: FontFile | null;
    sans: FontFile | null;
    mono: FontFile | null;
    cjk: FontFile | null;
  };
  missingSlots: FontSlotId[];
  customFontsActive: boolean;
  fontScale: number;
};

export const FONT_SLOTS: { id: FontSlotId; label: string }[] = [
  { id: "serif", label: "衬线（serif）" },
  { id: "sans", label: "无衬线（sans）" },
  { id: "mono", label: "等宽（mono）" },
  { id: "cjk", label: "中文 / CJK" },
];

export function slotLabel(id: FontSlotId): string {
  return FONT_SLOTS.find((s) => s.id === id)?.label ?? id;
}

export function decodeUriPart(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

export function normHref(href: string, keepFragment = false): string {
  const hash = href.indexOf("#");
  const filePart = decodeUriPart(
    (hash >= 0 ? href.slice(0, hash) : href).split("?")[0],
  )
    .replace(/^\/+/, "")
    .toLowerCase();
  if (!keepFragment || hash < 0) return filePart;
  const fragment = decodeUriPart(href.slice(hash + 1).split("?")[0]);
  return fragment ? `${filePart}#${fragment}` : filePart;
}

export function chapterIndex(spine: SpineItem[], href: string | undefined): number {
  if (!href) return -1;
  const exact = normHref(href, true);
  const exactIdx = spine.findIndex((item) => normHref(item.href, true) === exact);
  if (exactIdx >= 0) return exactIdx;
  const file = normHref(href);
  return spine.findIndex((item) => normHref(item.href) === file);
}

/** 同书对照（compare_books）的载荷。规则见 docs/ideas/book-compare.md。 */

/** 这几本文件之间是什么关系。 */
export type CompareRelationKind =
  | "sameTypesetting"
  | "nearTypesetting"
  | "sameEdition"
  | "contained"
  | "partition"
  | "unrelated";

export type CompareAxisGroup =
  | "content"
  | "apparatus"
  | "packaging"
  | "provenance";

/** `presented` = 只摆数字不判优劣；`incomparable` = 数据缺失，比不了。 */
export type CompareVerdict =
  | "tie"
  | "winner"
  | "shared"
  | "incomparable"
  | "presented";

export type CompareCellMark = "best" | "worst" | "tie" | "unknown";

export type CompareCell = {
  display: string;
  num: number | null;
  mark: CompareCellMark;
};

export type CompareAxis = {
  key: string;
  label: string;
  group: CompareAxisGroup;
  /** 这项是怎么量出来的，显示在行标题的悬停里。 */
  note: string | null;
  cells: CompareCell[];
  verdict: CompareVerdict;
  /** 该轴胜出的列下标，只有 winner / shared 时非空。 */
  winners: number[];
};

export type CompareColumn = {
  fileName: string;
  title: string;
  /** 这本书自己的 优/良/中，与本次对照无关。 */
  quality: string | null;
  sizeBytes: number;
};

/** 两本同回目时的逐章差额，用来画条带。 */
export type CompareChapterDiff = {
  labels: string[];
  /** chars[b] - chars[a]，正数表示第二本这一章更长。 */
  deltas: number[];
  identical: boolean[];
};

export type BookComparison = {
  kind: CompareRelationKind;
  kindNote: string;
  columns: CompareColumn[];
  axes: CompareAxis[];
  chapterDiff: CompareChapterDiff | null;
  /** 倾向保留的列下标；只有唯一赢家时非空。 */
  lean: number | null;
  /** 它凭什么赢，一行一个轴。 */
  leanReason: string[];
  conclusion: string[];
};
