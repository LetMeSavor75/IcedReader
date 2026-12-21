import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState, type MouseEvent } from "react";
import { fmtBytes } from "./format";
import { useModalDialog } from "./modal";
import type { BookMetaFields, BookMetaView, LibraryEntry } from "./types";

/**
 * 拼接预览 —— 镜像 core::book_meta::join_title（裁决永远在 Rust 侧发生）：
 * `书名 [ _ 副标题] [ - 卷册] [ - 作者] [ - 译者 译] [ - 出版年份]
 * [ - 出版社] [ - ISBN…]`。` _ ` 只出现在书名与副标题之间，其后一律
 * ` - `；空段整体跳过；书名必填（为空则不拼接）；ISBN 未自带前缀时补
 * ASCII「ISBN 」、译者未自带结尾「译」时补「 译」。
 */
export function joinPreview(f: {
  title: string;
  subtitle: string;
  volume: string;
  author: string;
  translator: string;
  year: string;
  publisher: string;
  isbn: string;
}): string {
  const cleanTitle = (s: string) => s.replace(/\s+/g, " ").trim();
  const foldPeople = (s: string) => cleanTitle(s.replace(/\u3001/g, ", "));
  const title = cleanTitle(f.title);
  if (!title) return "";
  let head = title;
  const subtitle = cleanTitle(f.subtitle);
  if (subtitle) head += " _ " + subtitle;
  const parts = [head];
  const volume = cleanTitle(f.volume);
  if (volume) parts.push(volume);
  const author = foldPeople(f.author);
  if (author) parts.push(author);
  const translator = foldPeople(f.translator);
  if (translator) parts.push(/译$/.test(translator) ? translator : `${translator} 译`);
  for (const v of [cleanTitle(f.year), cleanTitle(f.publisher)]) {
    if (v) parts.push(v);
  }
  const isbn = cleanTitle(f.isbn);
  if (isbn) parts.push(/^isbn/i.test(isbn) ? isbn : `ISBN ${isbn}`);
  return parts.join(" - ");
}

type Props = {
  entry: LibraryEntry;
  onClose: () => void;
  /** 保存成功后才调用（App 负责刷新书架并关闭面板）。 */
  onSaved: () => void;
};

/**
 * 输入框里的值被裁掉时才挂 title：短值不弹多余提示，长值鼠标一停能看全。
 * 事件委托挂在表单上，八个输入框共用一份逻辑（只读框、拼接预览的 title
 * 在 JSX 上写死）。
 */
function tipOverflowOnHover(e: MouseEvent<HTMLElement>) {
  const el = e.target as HTMLElement;
  if (el instanceof HTMLInputElement) {
    el.title = el.scrollWidth > el.clientWidth ? el.value : "";
  }
}

/** 指针离开时清掉，免得值改短之后还挂着上一次的旧提示。 */
function clearOverflowTip(e: MouseEvent<HTMLElement>) {
  const el = e.target as HTMLElement;
  if (el instanceof HTMLInputElement) el.title = "";
}

export default function BookMetaPanel({ entry, onClose, onSaved }: Props) {
  const [view, setView] = useState<BookMetaView | null>(null);
  const [error, setError] = useState("");
  const [title, setTitle] = useState("");
  const [subtitle, setSubtitle] = useState("");
  const [volume, setVolume] = useState("");
  const [author, setAuthor] = useState("");
  const [translator, setTranslator] = useState("");
  const [year, setYear] = useState("");
  const [publisher, setPublisher] = useState("");
  const [isbn, setIsbn] = useState("");
  const [saving, setSaving] = useState(false);
  /** 正在从原书重新读取元数据（大书要开一遍 epub，需要反馈）。 */
  const [reading, setReading] = useState(false);
  /** 主输入框（表单异步读出来之后落焦到它）。 */
  const titleRef = useRef<HTMLInputElement | null>(null);

  // 真 modal：面板是原生 <dialog>，背景整层 inert，Esc 走 cancel（保存中不关）；
  // 点遮罩不关（见 ui/src/modal.ts）。
  const dialogRef = useModalDialog(() => {
    if (!saving) onClose();
  });

  useEffect(() => {
    let cancelled = false;
    setView(null);
    setError("");
    setSaving(false);
    invoke<BookMetaView>("get_book_meta", { fileName: entry.fileName })
      .then((v) => {
        if (cancelled) return;
        setView(v);
        setTitle(v.title);
        setSubtitle(v.subtitle);
        setVolume(v.volume);
        setAuthor(v.author);
        setTranslator(v.translator);
        setYear(v.year);
        setPublisher(v.publisher);
        setIsbn(v.isbn);
      })
      .catch((err) => {
        if (!cancelled) setError(String(err));
      });
    return () => {
      cancelled = true;
    };
  }, [entry.fileName]);

  // 表单是异步读出来的：打开时它还不存在，读完（表单出现）后再补一次落焦，
  // 否则焦点会停在头部的「关闭」按钮上。
  useEffect(() => {
    if (view) titleRef.current?.focus();
  }, [view]);

  const fields = {
    title,
    subtitle,
    volume,
    author,
    translator,
    year,
    publisher,
    isbn,
  };
  const joined = view ? joinPreview(fields) : "";
  // 书名必填：留空时不能保存（标题只能回退原书名，走不了拼接）。
  const titleMissing = view !== null && title.trim() === "";

  const save = async () => {
    if (!view || saving || reading || titleMissing) return;
    setSaving(true);
    setError("");
    try {
      const payload: BookMetaFields = { ...fields };
      await invoke("set_book_meta", { fileName: entry.fileName, fields: payload });
      onSaved();
    } catch (err) {
      setError(String(err));
      setSaving(false);
    }
  };

  /** 清空手填、从 epub 重新读原书元数据填充表单；不自动保存。 */
  const reread = async () => {
    if (saving || reading || !view) return;
    setReading(true);
    setError("");
    try {
      const v = await invoke<BookMetaView>("reread_book_meta", {
        fileName: entry.fileName,
      });
      setTitle(v.title);
      setSubtitle(v.subtitle);
      setVolume(v.volume);
      setAuthor(v.author);
      setTranslator(v.translator);
      setYear(v.year);
      setPublisher(v.publisher);
      setIsbn(v.isbn);
    } catch (err) {
      setError(String(err));
    } finally {
      setReading(false);
    }
  };

  return (
    <dialog ref={dialogRef} className="meta-modal" aria-label="编辑书籍信息">
      <header className="meta-head">
        <div className="meta-head-text">
          <strong>编辑书籍信息</strong>
          <span className="meta-file">
            <span className="meta-file-name" title={entry.fileName}>
              {entry.fileName}
            </span>
            <span
              className="meta-file-size"
              title={
                entry.sizeBytes > 0
                  ? `书籍文件大小：${entry.sizeBytes.toLocaleString()} 字节`
                  : "书籍文件大小未知"
              }
            >
              · {fmtBytes(entry.sizeBytes)}
            </span>
          </span>
        </div>
        <button
          type="button"
          className="btn ghost small"
          onClick={onClose}
          disabled={saving}
        >
          关闭
        </button>
      </header>

      {!view && !error && <p className="meta-note">读取中…</p>}
      {error && !view && <p className="meta-error">{error}</p>}

      {view && (
        <form
          id="bookmeta-form"
          className="meta-form"
          onMouseOver={tipOverflowOnHover}
          onMouseOut={clearOverflowTip}
          onSubmit={(e) => {
            e.preventDefault();
            void save();
          }}
        >
          <div className="meta-field">
            <div className="meta-row meta-reread-row">
              <p className="meta-note">
                要从这本书自己的元数据里重新取书名 / 作者 / 出版社 / ISBN
                填表，点右边按钮；是否保存仍由你决定。
              </p>
              <button
                type="button"
                className="btn ghost small"
                onClick={() => void reread()}
                disabled={saving || reading}
                title="清空手填字段，从原书重新读取书名/作者/出版社/ISBN 填入表单；是否保存仍由你决定"
              >
                {reading ? "读取中…" : "重新读取原书元数据"}
              </button>
            </div>
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-title">
              主书名 <span className="meta-req">必填</span>
            </label>
            <input
              id="bookmeta-title"
              ref={titleRef}
              className="meta-input"
              value={title}
              onChange={(e) => setTitle(e.target.value)}
              placeholder={view.joinedTitle || "主书名"}
            />
            <p className="meta-note">
              可用 () 添加书在原文语言下的名字，例：Original Title（原文书名）。
              括号原样进显示名与文件名。
            </p>
            {titleMissing && (
              <p className="meta-error">主书名必填：留空时标题只能回退原书名，无法拼接。</p>
            )}
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-subtitle">副标题</label>
            <input
              id="bookmeta-subtitle"
              className="meta-input"
              value={subtitle}
              onChange={(e) => setSubtitle(e.target.value)}
            />
            <p className="meta-note">
              可用 () 添加书在原文语言下的名字，例：The Dark Forest（副标题）。
              括号原样进显示名与文件名。
            </p>
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-volume">卷册</label>
            <input
              id="bookmeta-volume"
              className="meta-input"
              value={volume}
              onChange={(e) => setVolume(e.target.value)}
            />
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-author">作者</label>
            <input
              id="bookmeta-author"
              className="meta-input"
              value={author}
              onChange={(e) => setAuthor(e.target.value)}
            />
            <p className="meta-note">原书有作者则已预填（多名用半角逗号连接，中文标点不进入书名）；没读到就留空，清空则不拼入标题。</p>
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-translator">译者</label>
            <input
              id="bookmeta-translator"
              className="meta-input"
              value={translator}
              onChange={(e) => setTranslator(e.target.value)}
            />
            <p className="meta-note">
              填姓名即可；拼入标题时自动补结尾「译」（你已写「译」结尾则保留原样），留空不拼入。
            </p>
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-year">出版年份</label>
            <input
              id="bookmeta-year"
              className="meta-input"
              value={year}
              onChange={(e) => setYear(e.target.value)}
            />
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-publisher">出版社</label>
            <input
              id="bookmeta-publisher"
              className="meta-input"
              value={publisher}
              onChange={(e) => setPublisher(e.target.value)}
            />
          </div>

          <div className="meta-field">
            <label htmlFor="bookmeta-isbn">ISBN</label>
            <input
              id="bookmeta-isbn"
              className="meta-input"
              value={isbn}
              onChange={(e) => setIsbn(e.target.value)}
            />
            <p className="meta-note">
              填号码即可；拼入标题时自动补 ASCII「ISBN 」前缀（你已写 ISBN 开头则保留原样）。
            </p>
          </div>

          <div className="meta-preview">
            <span className="meta-cap">拼接预览</span>
            <code className="meta-joined" title={joined || undefined}>
              {joined || "（书名必填；留空则不拼接）"}
            </code>
            {joined !== "" && (
              <p className="meta-note">
                这一串就是保存后书架显示的名字，也是库内 epub 与伴生 md
                改名后的文件名（若已有同名文件自动加 -2、-3…，进度与划线一并保留）。
              </p>
            )}
          </div>
          <p className="meta-note">
            书名 _ 副标题 - 卷册 - 作者 - 译者 译 - 出版年份 - 出版社 - ISBN。
            书名与副标题之间用 空格 _ 空格，其后各项用 空格 - 空格；
            空字段自动跳过，不会出现连续分隔符。符号由程序生成（只出半角）。
          </p>
        </form>
      )}

      {view && (
        <div className="meta-actions">
          {error && <p className="meta-error meta-actions-error">{error}</p>}
          <button
            type="submit"
            form="bookmeta-form"
            className="btn"
            disabled={saving || reading || titleMissing}
            title={
              reading ? "正在从原书读取…" : titleMissing ? "主书名必填" : undefined
            }
          >
            {saving ? "保存中…" : "保存"}
          </button>
          <button
            type="button"
            className="btn ghost"
            onClick={onClose}
            disabled={saving}
          >
            取消
          </button>
        </div>
      )}
    </dialog>
  );
}
