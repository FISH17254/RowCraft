import { invoke } from "@tauri-apps/api/core";
import { ICONS } from "./icons";
import {
  BatchApplyResponse,
  BatchChangeSet,
  CellHAlign,
  CellValue,
  ColumnInfo,
  CompiledBatchPlan,
  ConnectionConfig,
  FILTER_OPERATORS,
  FetchTablePageResponse,
  FilterOperator,
  RowUpdateEntry,
  SearchChip,
  SearchMode,
  TableLoadProgressPayload,
  TableSchemaDetail,
  cellBytesHex,
  cellDisplay,
  cellEquals,
  cellIsBytes,
  cellIsNull,
  cellText,
  makeCellText,
} from "./types";

function formatHexDumpFromHex(hex: string): string {
  const clean = hex.replace(/[^0-9a-fA-F]/g, "").toLowerCase();
  const totalBytes = Math.floor(clean.length / 2);
  if (totalBytes === 0) return "(空二进制数据)";
  const maxBytes = Math.min(totalBytes, 4096);
  const lines: string[] = [];
  for (let off = 0; off < maxBytes; off += 16) {
    const end = Math.min(off + 16, maxBytes);
    const hexCols: string[] = [];
    let ascii = "";
    for (let i = off; i < off + 16; i++) {
      if (i < end) {
        const pair = clean.slice(i * 2, i * 2 + 2).toUpperCase();
        hexCols.push(pair);
        const byte = parseInt(pair, 16);
        ascii += byte >= 0x20 && byte <= 0x7e ? String.fromCharCode(byte) : ".";
      } else {
        hexCols.push("  ");
        ascii += " ";
      }
    }
    lines.push(`${off.toString(16).padStart(6, "0")}  ${hexCols.slice(0, 8).join(" ")}  ${hexCols.slice(8).join(" ")}  |${ascii}|`);
  }
  if (totalBytes > maxBytes) {
    lines.push(`... 共 ${totalBytes} 字节，仅展示前 ${maxBytes} 字节`);
  }
  return lines.join("\n");
}

function formatHexDumpFromText(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let hex = "";
  const cap = Math.min(bytes.length, 4096);
  for (let i = 0; i < cap; i++) hex += bytes[i].toString(16).padStart(2, "0");
  return formatHexDumpFromHex(hex);
}

const ROW_H = 25;

export interface CellCoord {
  row: number;
  col: number; // index into full columns array
}

export interface CellRange {
  anchor: CellCoord;
  focus: CellCoord;
}

interface UndoEntry {
  cells: [number, number, CellValue][];
}

export interface GridLayout {
  order: string[];
  widths: Record<string, number>;
  frozen: number;
  pageSize: number;
}
export interface TableTabCallbacks {
  layout?: GridLayout;
  onLayout?: (layout: GridLayout) => void;
  getConn: () => ConnectionConfig | undefined;
  getSearchMode: () => SearchMode;
  getCellAlign: () => CellHAlign;
  onStatus: (msg: string, isErr?: boolean) => void;
  onOpenDesigner: (schema: string, table: string) => void;
  onSchemaUpdated: (detail: TableSchemaDetail, focusedCol: ColumnInfo | null, selInfo: string | null) => void;
  onHiddenColsChanged: (hiddenCols: string[]) => void;
  onBatchCommitted: (resp: BatchApplyResponse, schema: string, table: string) => void;
}

function fmtNum(n: number): string {
  return n.toLocaleString("en-US");
}

function escapeHtml(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function parseTsvGrid(text: string): string[][] {
  const cleaned = text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  const lines = cleaned.endsWith("\n") ? cleaned.slice(0, -1).split("\n") : cleaned.split("\n");
  return lines.map((l) => l.split("\t"));
}

export function canCloseGrids(grids: TableGridController[], warn: (message: string) => void): boolean {
  const busy = grids.find(grid => grid.busy);
  if (busy) {
    warn(`表 ${busy.table} 正在处理数据，请稍后再关闭`);
    return false;
  }
  const dirty: string[] = [];
  for (const grid of grids) {
    grid.commitInlineEdit();
    if (grid.pendingCount()) dirty.push(grid.table);
  }
  return !dirty.length || window.confirm(`以下表有未保存的修改：${dirty.join("、")}。确定放弃修改并关闭吗？`);
}

export class TableGridController {
  readonly tabId: string;
  readonly connId: string;
  readonly database: string;
  readonly schema: string;
  readonly table: string;
  private cb: TableTabCallbacks;

  // Data & Schema
  detail: TableSchemaDetail | null = null;
  columns: ColumnInfo[] = [];
  colWidths: number[] = [];
  hiddenCols = new Set<string>();
  rowCache = new Map<number, CellValue[]>(); // immutable original rows by row idx
  totalLoaded = 0;
  totalCount = 0;
  streamingPaged = false;
  fetchingSlices = new Set<number>();

  // Pagination & Sort & Search
  page = 1;
  pageSize = 500;
  sortCol: string | null = null;
  sortDesc = false;
  searchField = "all";
  searchOp: FilterOperator = "Smart";
  searchInput = "";
  searchChips: SearchChip[] = [];
  lastWhereSql: string | null = null;
  showSearchBar = true;
  showWhereSql = false;
  showBatchReplace = false;
  showCellDrawer = false;
  private drawerMode: "text" | "json" | "hex" = "text";
  lastElapsedMs = 0;

  // Loading state
  loading = false;
  private saving = false;
  private importing = false;
  private pageVersion = 0;

  get busy() {
    return this.loading || this.saving || this.importing;
  }

  private syncBusy() {
    const grid = this.loadingEl?.parentElement;
    if (grid) grid.inert = this.busy;
  }
  loadLoaded = 0;
  loadTarget = 500;
  loadStage = "正在连接数据库...";
  loadStartedAt = performance.now();
  lastError: string | null = null;

  // Zero-clone batch editing state
  dirtyCells = new Map<string, CellValue>(); // "r:c" -> CellValue
  savedCells = new Set<string>(); // "r:c" recently committed to DB (renders saved dashed border)
  insertedRows: CellValue[][] = [];
  deletedRows = new Set<number>();
  undoStack: UndoEntry[] = [];

  // Selection & inline editor
  selection: CellRange | null = null;
  editingCell: CellCoord | null = null;
  editTargetRange: CellRange | null = null;
  editBuf = "";
  isImeComposing = false;
  dragMode: "none" | "cells" | "rows" | "cols" | "fill" | "resize" = "none";
  fillTarget: CellRange | null = null;
  resizeCol = -1;
  resizeStartX = 0;
  resizeStartW = 120;
  resizeMoved = false;
  dragMoved = false;
  colSelectAnchor = -1;
  private lastCellClick = { row: -1, col: -1, time: 0 };
  private boundMouseMove: ((e: MouseEvent) => void) | null = null;
  private boundMouseUp: (() => void) | null = null;
  private measureCtx: CanvasRenderingContext2D | null = null;

  // DOM mounts
  private rootEl: HTMLElement | null = null;
  private actionBarEl: HTMLElement | null = null;
  private viewportEl: HTMLElement | null = null;
  private rowsLayerEl: HTMLElement | null = null;
  private headerEl: HTMLElement | null = null;
  private loadingEl: HTMLElement | null = null;
  private fxInputEl: HTMLInputElement | null = null;
  private drawerTextareaEl: HTMLTextAreaElement | null = null;
  private coordEl: HTMLElement | null = null;
  private footerEl: HTMLElement | null = null;
  private pageRightEl: HTMLElement | null = null;
  private savedScrollLeft = 0;
  private savedScrollTop = 0;
  private renderedRowEls = new Map<number, HTMLElement>();
  private renderedStartRow = -1;
  private renderedEndRow = -1;
  private scrollRafId: number | null = null;
  private lastSizerW = -1;
  private lastSizerH = -1;
  private mounted = false;

  constructor(
    tabId: string,
    connId: string,
    database: string,
    schema: string,
    table: string,
    initialHidden: string[],
    cb: TableTabCallbacks
  ) {
    this.tabId = tabId;
    this.connId = connId;
    this.database = database;
    this.schema = schema;
    this.table = table;
    for (const c of initialHidden) this.hiddenCols.add(c);
    this.cb = cb;
    this.layout = cb.layout;
    if (this.layout && Number.isInteger(this.layout.pageSize)) {
      this.pageSize = Math.min(500000, Math.max(500,this.layout.pageSize));
    }
  }

  private layout?: GridLayout;
  // UI indexes follow the displayed order; IPC indexes always follow SELECT *.
  private source: number[] = [];
  private frozen = 0;
  private cancelHeaderDrag?: () => void;

  // Snapshot only the visible cells once. Moving the pointer never rebuilds the grid.
  private floatColumn(cell: HTMLElement, from: number, grabX: number) {
    const preview = document.createElement("div");
    preview.className = "tv-column-float";
    preview.setAttribute("aria-hidden", "true");
    const head = document.createElement("div");
    head.textContent = this.columns[from].name;
    preview.appendChild(head);
    const rect = cell.getBoundingClientRect();
    const bottom = this.viewportEl!.getBoundingClientRect().bottom;
    const originals: HTMLElement[] = [];
    const rows = [...this.renderedRowEls].sort(([a], [b]) => a - b);
    for (const [, row] of rows) {
      const bounds = row.getBoundingClientRect();
      if (bounds.bottom <= rect.bottom || bounds.top >= bottom) continue;
      const original = row.querySelector<HTMLElement>(`.tv-cell[data-col="${from}"]`);
      if (!original) continue;
      originals.push(original);
      if (preview.childElementCount > 4) continue;
      const sample = document.createElement("div");
      sample.textContent = (original.querySelector("input")?.value ?? original.textContent ?? "").slice(0, 160);
      preview.appendChild(sample);
    }
    for (const original of originals) original.classList.add("tv-lifted-source");
    preview.style.width = Math.min(320, Math.max(108, rect.width)) + "px";
    document.body.appendChild(preview);
    const width = preview.offsetWidth;
    const height = preview.offsetHeight;
    const offset = width * (grabX - rect.left) / Math.max(1, rect.width);
    return {
      move(x: number, y: number) {
        const left = Math.max(6, Math.min(innerWidth - width - 6, x - offset));
        const top = y + 16 + height < innerHeight ? y + 16 : Math.max(6, y - height - 16);
        preview.style.transform = `translate3d(${Math.round(left)}px,${Math.round(top)}px,0)`;
      },
      remove() {
        preview.remove();
        for (const original of originals) original.classList.remove("tv-lifted-source");
      },
    };
  }

  // Do not use HTML5 drag/drop: the desktop WebView may consume native drops.
  private beginHeaderDrag(e: PointerEvent, cell: HTMLElement, from: number) {
    if (!e.isPrimary || e.button !== 0 || e.shiftKey || this.busy) return;
    if ((e.target as Element).closest(".tv-col-resizer, .tv-sort-btn")) return;
    const header = this.headerEl;
    const vp = this.viewportEl;
    if (!header || !vp) return;
    e.preventDefault();
    this.cancelHeaderDrag?.();
    const id = e.pointerId;
    const ctrl = new AbortController();
    const options = { signal: ctrl.signal };
    let preview: ReturnType<TableGridController["floatColumn"]> | undefined;
    let target: HTMLElement | null = null;
    const cleanup = () => {
      ctrl.abort();
      this.cancelHeaderDrag = undefined;
      preview?.remove();
      target?.classList.remove("drop-before", "drop-after");
      cell.classList.remove("moving-col");
      if (cell.hasPointerCapture(id)) cell.releasePointerCapture(id);
    };
    const update = (ev: PointerEvent) => {
      if (!preview) {
        if (Math.abs(ev.clientX - e.clientX) < 5) return;
        preview = this.floatColumn(cell, from, e.clientX);
        cell.classList.add("moving-col");
      }
      preview.move(ev.clientX, ev.clientY);
      const rect = header.getBoundingClientRect();
      const bounds = vp.getBoundingClientRect();
      const x = ev.clientX;
      const inside = ev.clientY >= rect.top - 8 && ev.clientY <= rect.bottom + 24 &&
        x >= bounds.left && x < bounds.right;
      const hit = inside ? document.elementFromPoint(x, rect.top + rect.height / 2)
        ?.closest<HTMLElement>(".tv-col-hdr") : null;
      target?.classList.remove("drop-before", "drop-after");
      target = hit && hit.parentElement === header && hit !== cell ? hit : null;
      if (target) target.classList.add(Number(target.dataset.col) < from ? "drop-before" : "drop-after");
    };
    cell.setPointerCapture(id);
    this.cancelHeaderDrag = cleanup;
    cell.addEventListener("pointermove", ev => {
      if (ev.pointerId === id) update(ev);
    }, options);
    cell.addEventListener("pointerup", ev => {
      if (ev.pointerId !== id) return;
      update(ev);
      const to = target ? Number(target.dataset.col) : null;
      cleanup();
      if (!preview) this.selectColumnRange(from, from);
      else if (to !== null) this.reorder(from, to);
    }, options);
    cell.addEventListener("lostpointercapture", cleanup, options);
    cell.addEventListener("pointercancel", cleanup, options);
    window.addEventListener("blur", cleanup, options);
    window.addEventListener("keydown", ev => {
      if (ev.key === "Escape") cleanup();
    }, options);
  }

  private project(row: CellValue[]) {
    return this.source.length ? this.source.map(i => row[i]) : row;
  }

  private original<T>(row: T[]): T[] {
    if (!this.source.length) return row;
    const result: T[] = [];
    this.source.forEach((src, i) => { result[src] = row[i]; });
    return result;
  }

  private rememberLayout() {
    this.layout = {
      order: this.columns.map(c => c.name), frozen: this.frozen, pageSize: this.pageSize,
      widths: Object.fromEntries(this.columns.map((c,i) => [c.name,this.colWidths[i]])),
    };
    this.cb.onLayout?.(this.layout);
  }

  private reorder(from: number, to: number) {
    if (this.busy || from === to || !this.columns[from] || !this.columns[to]) return;
    this.commitInlineEdit();
    if (this.pendingCount()) return this.cb.onStatus("请先保存或放弃修改再调整列顺序",true);
    const move = <T,>(items: T[]) => items.splice(to,0,items.splice(from,1)[0]);
    if (!this.source.length) this.source = this.columns.map((_,i) => i);
    move(this.source);
    move(this.columns);
    move(this.colWidths);
    this.rowCache.forEach(row => move(row));
    this.selection = null;
    this.savedCells.clear();
    this.undoStack = [];
    this.rememberLayout();
    this.renderFull();
  }

  private pin(el: HTMLElement, ci: number, header: boolean) {
    if (ci >= this.frozen) return;
    let left = 44;
    for (let i=0; i<ci; i++) if (!this.hiddenCols.has(this.columns[i].name)) left += this.colWidths[i] ?? 120;
    Object.assign(el.style, {position:"sticky", left:left+"px", zIndex:"3",
      backgroundColor:header ? "var(--bg-header)" : "var(--bg-canvas)", boxShadow:"1px 0 var(--border-strong)"});
  }

  visibleColIndices(): number[] {
    const out: number[] = [];
    for (let i = 0; i < this.columns.length; i++) {
      if (!this.hiddenCols.has(this.columns[i].name)) out.push(i);
    }
    return out.length > 0 ? out : this.columns.map((_, i) => i);
  }

  totalDisplayRows(): number {
    return this.totalLoaded + this.insertedRows.length;
  }

  pendingCount(): number {
    return this.dirtyCells.size + this.insertedRows.length + this.deletedRows.size;
  }

  getCell(r: number, c: number): CellValue {
    if (r < this.totalLoaded) {
      const k = `${r}:${c}`;
      if (this.dirtyCells.has(k)) return this.dirtyCells.get(k)!;
      const row = this.rowCache.get(r);
      return row?.[c] ?? "Null";
    }
    const ins = this.insertedRows[r - this.totalLoaded];
    return ins?.[c] ?? "Null";
  }

  private setCellRaw(r: number, c: number, val: CellValue): CellValue | null {
    if (c < 0 || c >= this.columns.length) return null;
    const prev = this.getCell(r, c);
    if (cellEquals(prev, val)) return null;
    if (r < this.totalLoaded) {
      if (this.deletedRows.has(r)) return null;
      const orig = this.rowCache.get(r)?.[c] ?? "Null";
      const k = `${r}:${c}`;
      this.savedCells.delete(k);
      if (cellEquals(orig, val)) {
        this.dirtyCells.delete(k);
      } else {
        this.dirtyCells.set(k, val);
      }
      return prev;
    }
    const ins = this.insertedRows[r - this.totalLoaded];
    if (ins && c < ins.length) {
      ins[c] = val;
      return prev;
    }
    return null;
  }

  applyBatchCellEdits(edits: [number, number, CellValue][]): number {
    if (this.busy) return 0;
    if (edits.some(([r, c]) =>
      r < 0 || r >= this.totalDisplayRows() || c < 0 || c >= this.columns.length ||
      (r < this.totalLoaded && !this.rowCache.has(r))
    )) {
      this.cb.onStatus("选区包含未加载的行，请加载后再编辑", true);
      return 0;
    }
    if (edits.some(([r]) => r < this.totalLoaded) && !this.hasRowKey()) return 0;
    const undo: [number, number, CellValue][] = [];
    for (const [r, c, v] of edits) {
      const prev = this.setCellRaw(r, c, v);
      if (prev !== null) undo.push([r, c, prev]);
    }
    if (undo.length > 0) {
      this.undoStack.push({ cells: undo });
      if (this.undoStack.length > 50) this.undoStack.shift();
      this.syncFormulaBar();
      this.renderVisibleRows();
      this.renderFooter();
    }
    return undo.length;
  }

  undoLastBatch(): number {
    const batch = this.undoStack.pop();
    if (!batch) return 0;
    let n = 0;
    for (let i = batch.cells.length - 1; i >= 0; i--) {
      const [r, c, prev] = batch.cells[i];
      if (this.setCellRaw(r, c, prev) !== null) n++;
    }
    this.syncFormulaBar();
    this.renderVisibleRows();
    this.renderFooter();
    return n;
  }

  private resetEdits() {
    this.dirtyCells.clear();
    this.insertedRows = [];
    this.deletedRows.clear();
    this.undoStack = [];
    this.editingCell = null;
    this.editTargetRange = null;
  }

  clearPendingEdits() {
    this.resetEdits();
    this.syncFormulaBar();
    this.renderVisibleRows();
    this.renderFooter();
  }

  selectionBounds(sel: CellRange | null = this.selection): [number, number, number, number] | null {
    if (!sel) return null;
    return [
      Math.min(sel.anchor.row, sel.focus.row),
      Math.max(sel.anchor.row, sel.focus.row),
      Math.min(sel.anchor.col, sel.focus.col),
      Math.max(sel.anchor.col, sel.focus.col),
    ];
  }

  onProgress(payload: TableLoadProgressPayload) {
    if (payload.tab_id !== this.tabId) return;
    this.loadLoaded = payload.loaded_rows;
    this.loadTarget = payload.target_rows;
    this.loadStage = payload.stage;
    this.updateLoadingOverlay();
  }

  async reload(refreshSchema = false, preservePosition = false, change?: () => void) {
    if (this.busy) return;
    this.commitInlineEdit();
    if (this.pendingCount()) {
      this.cb.onStatus("请先保存或撤销表格修改，再刷新、翻页、排序或筛选", true);
      this.renderFooter();
      return;
    }
    const before = {
      page: this.page, pageSize: this.pageSize, sortCol: this.sortCol, sortDesc: this.sortDesc,
      searchChips: [...this.searchChips], searchInput: this.searchInput,
      searchField: this.searchField, searchOp: this.searchOp,
    };
    const cfg = this.cb.getConn();
    if (!cfg) return;
    change?.();
    const prevScrollLeft = this.viewportEl ? this.viewportEl.scrollLeft : this.savedScrollLeft;
    const prevScrollTop = this.viewportEl ? this.viewportEl.scrollTop : this.savedScrollTop;
    const prevSel = this.selection;

    this.loading = true;
    this.syncBusy();
    this.lastError = null;
    this.loadLoaded = 0;
    this.loadTarget = this.pageSize;
    this.loadStage = refreshSchema ? "正在读取表结构与数据..." : "正在流式拉取数据...";
    this.loadStartedAt = performance.now();
    this.updateLoadingOverlay();

    try {
      const fetchPage = (page: number) => invoke<FetchTablePageResponse>("fetch_table_page", {
        args: {
          tab_id: this.tabId,
          cfg,
          database: this.database,
          schema: this.schema,
          table: this.table,
          chips: this.searchChips,
          live_field: this.searchField,
          live_keyword: this.searchInput,
          mode: this.cb.getSearchMode(),
          sort_col: this.sortCol,
          sort_desc: this.sortDesc,
          page,
          page_size: this.pageSize,
          refresh_schema: refreshSchema,
        },
      });
      let resp = await fetchPage(this.page);
      // Deleting the final record on the last page may shrink the result set.
      const lastPage = Math.max(1, Math.ceil(resp.total_count / this.pageSize));
      if (!resp.total_loaded && this.page > lastPage) {
        this.page = lastPage;
        resp = await fetchPage(lastPage);
      }
      this.loading = false;
      this.syncBusy();
      this.pageVersion++;
      this.savedCells.clear();
      this.lastElapsedMs = resp.elapsed_ms;
      this.totalLoaded = resp.total_loaded;
      this.totalCount = resp.total_count;
      this.streamingPaged = resp.streaming_paged;
      this.lastWhereSql = resp.where_sql;

      const sameCols =
        this.columns.length === resp.detail.columns.length &&
        this.columns.every((c, i) => c.name === resp.detail.columns[i].name);

      this.detail = resp.detail;
      const raw = resp.detail.columns;
      const rank = new Map(this.layout?.order?.map((name,i) => [name,i]));
      const order = raw.map((_,i) => i).sort((a,b) =>
        (rank.get(raw[a].name) ?? raw.length) - (rank.get(raw[b].name) ?? raw.length));
      this.source = order.some((n,i) => n !== i) ? order : [];
      this.columns = order.map(i => raw[i]);
      this.frozen = Math.max(0,Math.min(raw.length,this.layout?.frozen ?? 0));
      this.rowCache.clear();
      this.fetchingSlices.clear();
      resp.rows.forEach((row, i) => this.rowCache.set(i, this.project(row)));

      if (!this.sortCol && this.columns.length > 0) {
        // SQLite defaults to the first column; other drivers prefer the PK.
        const pk = cfg.kind === "Sqlite" ? raw[0]
          : raw.find((c) => c.is_primary_key) ?? raw[0];
        this.sortCol = pk.name;
        this.sortDesc = false;
      }

      if (!sameCols || this.colWidths.length !== this.columns.length) {
        this.autoFitAllColumns();
        this.columns.forEach((c,i) => {
          const width = this.layout?.widths?.[c.name];
          if (width && Number.isFinite(width)) this.colWidths[i] = Math.min(1000,Math.max(52,width));
        });
      }
      if (this.pageSize !== before.pageSize) this.rememberLayout();

      this.dirtyCells.clear();
      this.insertedRows = [];
      this.deletedRows.clear();
      this.undoStack = [];
      this.editingCell = null;
      this.editTargetRange = null;

      if (this.totalLoaded > 0 && this.columns.length > 0) {
        if (preservePosition && sameCols && prevSel) {
          const maxR = this.totalLoaded - 1;
          const maxC = this.columns.length - 1;
          this.selection = {
            anchor: { row: Math.max(0, Math.min(prevSel.anchor.row, maxR)), col: Math.max(0, Math.min(prevSel.anchor.col, maxC)) },
            focus: { row: Math.max(0, Math.min(prevSel.focus.row, maxR)), col: Math.max(0, Math.min(prevSel.focus.col, maxC)) },
          };
        } else {
          const firstVis = this.visibleColIndices()[0] ?? 0;
          this.selection = {
            anchor: { row: 0, col: firstVis },
            focus: { row: 0, col: firstVis },
          };
        }
      } else {
        this.selection = null;
      }

      // Preserve horizontal scroll across same-table reloads, and preserve vertical scroll on save/refresh!
      this.savedScrollLeft = sameCols ? prevScrollLeft : 0;
      this.savedScrollTop = preservePosition && sameCols ? prevScrollTop : 0;

      this.renderFull();
      this.notifyInspector();
    } catch (err) {
      if (this.loading) Object.assign(this, before);
      this.loading = false;
      this.syncBusy();
      this.renderFooter();
      this.lastError = String(err);
      this.updateLoadingOverlay();
      this.cb.onStatus(`查询表数据失败: ${err}`, true);
    }
  }

  private measureTextPx(text: string, font = '12.5px "Microsoft YaHei UI", "Segoe UI", sans-serif'): number {
    if (!this.measureCtx) {
      try {
        const c = document.createElement("canvas");
        this.measureCtx = c.getContext("2d");
      } catch {
        this.measureCtx = null;
      }
    }
    if (this.measureCtx) {
      this.measureCtx.font = font;
      return this.measureCtx.measureText(text).width;
    }
    let w = 0;
    for (let k = 0; k < text.length; k++) {
      w += text.charCodeAt(k) > 255 ? 13 : 7.5;
    }
    return w;
  }

  autoFitAllColumns() {
    this.colWidths = this.columns.map((col, ci) => this.computeFitWidth(ci, col));
  }

  autoFitColumn(ci: number) {
    const col = this.columns[ci];
    if (!col) return;
    const w = this.computeFitWidth(ci, col);
    this.colWidths[ci] = w;
    this.rememberLayout();
    this.renderGridHeader();
    this.renderVisibleRows();
    this.cb.onStatus(`已自适应列「${col.name}」宽度 (${w}px)`);
  }

  computeFitWidth(ci: number, col: ColumnInfo): number {
    // Measure exact header text + up to 300 loaded/inserted rows using Canvas measureText (ignoring comments!)
    const headerTitle = `${col.is_primary_key ? "PK " : ""}${col.name}`;
    let maxPx = this.measureTextPx(headerTitle, '500 12px "Microsoft YaHei UI", "Segoe UI", sans-serif') + 53;
    const total = this.totalDisplayRows();
    const sampleN = Math.min(total, 300);
    for (let r = 0; r < sampleN; r++) {
      const v = this.getCell(r, ci);
      const s = cellDisplay(v);
      const trimmed = s.length > 80 ? s.slice(0, 80) : s;
      const w = this.measureTextPx(trimmed) + 20;
      if (w > maxPx) maxPx = w;
    }
    return Math.round(Math.max(72, Math.min(520, maxPx)));
  }

  private detachWindowListeners() {
    this.cancelHeaderDrag?.();
    if (this.boundMouseMove) {
      window.removeEventListener("mousemove", this.boundMouseMove);
      this.boundMouseMove = null;
    }
    if (this.boundMouseUp) {
      window.removeEventListener("mouseup", this.boundMouseUp);
      this.boundMouseUp = null;
    }
  }

  mount(container: HTMLElement) {
    this.rootEl = container;
    this.mounted = true;
    this.renderFull();
  }

  unmount() {
    this.detachWindowListeners();
    if (this.scrollRafId !== null && typeof cancelAnimationFrame !== "undefined") {
      cancelAnimationFrame(this.scrollRafId);
      this.scrollRafId = null;
    }
    this.renderedRowEls.clear();
    this.renderedStartRow = -1;
    this.renderedEndRow = -1;
    this.lastSizerW = -1;
    this.lastSizerH = -1;
    this.mounted = false;
    this.rootEl = null;
  }

  onAlignChanged() {
    if (this.mounted) {
      this.renderGridHeader();
      this.renderVisibleRows();
    }
  }

  private notifyInspector() {
    if (!this.detail) return;
    const focused = this.selection ? this.columns[this.selection.focus.col] ?? null : this.columns[0] ?? null;
    let selInfo: string | null = null;
    const b = this.selectionBounds();
    if (b) {
      const [r0, r1, c0, c1] = b;
      const rc = r1 - r0 + 1;
      const cc = c1 - c0 + 1;
      selInfo =
        rc === 1 && cc === 1
          ? `第 ${r0 + 1} 行 · 列「${this.columns[c0]?.name ?? ""}」`
          : `已框选 ${rc} 行 × ${cc} 列（共 ${rc * cc} 格：R${r0 + 1}:R${r1 + 1}, C${c0 + 1}:C${c1 + 1}）`;
    }
    this.cb.onSchemaUpdated(this.detail, focused, selInfo);
  }

  renderFull() {
    if (!this.rootEl) return;
    this.rootEl.innerHTML = "";
    const root = document.createElement("div");
    root.className = "tv-root";

    // 1. Sub-toolbar (Desktop duotone icons)
    const sub = document.createElement("div");
    sub.className = "tv-subbar";
    sub.innerHTML = `
      <button class="btn btn-sm btn-ghost ${this.showCellDrawer ? "active" : ""}" data-act="drawer" title="底部多行单元格编辑器">${ICONS.cellEdit} 单元格编辑</button>
      <button class="btn btn-sm btn-ghost ${this.showSearchBar ? "active" : ""}" data-act="searchbar" title="智能筛选与搜索">${ICONS.filter} 筛选 & 搜索</button>
      <button class="btn btn-sm btn-ghost ${this.showBatchReplace ? "active" : ""}" data-act="replace" title="批量查找替换">${ICONS.replace} 批量替换</button>
      <button class="btn btn-sm btn-ghost" data-act="cols" title="选择显示/隐藏列">${ICONS.columns} 显示列${this.hiddenCols.size > 0 ? ` (${this.columns.length - this.hiddenCols.size}/${this.columns.length})` : ""}</button>
      <button class="btn btn-sm btn-ghost" data-act="autofit" title="一键自适应全部列宽">${ICONS.autofit} 自适应列宽</button>
      <span class="nc-vsep"></span>
      <button class="btn btn-sm btn-ghost" data-act="import" title="从 CSV / JSON 导入数据">${ICONS.importIcon} 导入</button>
      <button class="btn btn-sm btn-ghost" data-act="export" title="打开导出向导（支持 .xlsx / CSV / JSON / SQL）">${ICONS.exportIcon} 导出</button>
      <button class="btn btn-sm btn-ghost" data-act="design" title="打开表结构设计器">${ICONS.designer} 设计表</button>
      <button class="btn btn-sm btn-ghost" data-act="preview-sql" style="margin-left:auto" title="预览待提交的批量 SQL">预览 SQL</button>
    `;
    sub.addEventListener("click", (e) => {
      const btn = (e.target as HTMLElement).closest("button");
      if (!btn) return;
      const act = btn.dataset.act;
      if (act === "drawer") {
        this.showCellDrawer = !this.showCellDrawer;
        this.renderFull();
      } else if (act === "searchbar") {
        this.showSearchBar = !this.showSearchBar;
        this.renderFull();
      } else if (act === "replace") {
        this.showBatchReplace = !this.showBatchReplace;
        this.renderFull();
      } else if (act === "cols") {
        this.openColumnPicker(btn);
      } else if (act === "autofit") {
        this.autoFitAllColumns();
        this.rememberLayout();
        this.renderGridHeader();
        this.renderVisibleRows();
        this.cb.onStatus("已按内容自适应全部列宽");
      } else if (act === "import") {
        void this.handleImport();
      } else if (act === "export") {
        this.openExportWizard();
      } else if (act === "design") {
        this.cb.onOpenDesigner(this.schema, this.table);
      } else if (act === "preview-sql") {
        void this.openBatchPreviewModal();
      }
    });
    root.appendChild(sub);

    // 2. Smart Search + 24-operator Filter Bar
    if (this.showSearchBar) {
      const sb = document.createElement("div");
      sb.className = "tv-searchbar";

      const fieldSel = document.createElement("select");
      fieldSel.style.width = "116px";
      const allOpt = new Option("全部字段", "all", false, this.searchField === "all");
      fieldSel.add(allOpt);
      for (const col of this.columns) {
        fieldSel.add(new Option(col.name, col.name, false, this.searchField === col.name));
      }
      fieldSel.onchange = () => {
        this.searchField = fieldSel.value;
      };
      sb.appendChild(fieldSel);

      const opSel = document.createElement("select");
      opSel.style.width = "122px";
      for (const op of FILTER_OPERATORS) {
        opSel.add(new Option(op.label, op.id, false, this.searchOp === op.id));
      }
      const syncOpInputState = () => {
        const meta = FILTER_OPERATORS.find((o) => o.id === this.searchOp);
        const needs = meta ? meta.needsValue : true;
        kwInput.disabled = !needs;
        kwInput.placeholder = needs
          ? `${this.cb.getSearchMode() === "Exact" ? "精确" : "模糊"}搜索：逗号=OR，空格=AND，回车叠加条件并查询`
          : `当前条件（${meta?.label ?? ""}）无需输入值，直接点「查询」或回车`;
      };
      opSel.onchange = () => {
        this.searchOp = opSel.value as FilterOperator;
        syncOpInputState();
      };
      sb.appendChild(opSel);

      const kwInput = document.createElement("input");
      kwInput.type = "text";
      kwInput.style.flex = "1";
      kwInput.style.minWidth = "180px";
      kwInput.value = this.searchInput;
      syncOpInputState();
      kwInput.oninput = () => {
        this.searchInput = kwInput.value;
      };
      kwInput.onkeydown = (e) => {
        if (e.key === "Enter" && !e.isComposing) {
          this.pushCurrentChipAndReload();
        }
      };
      sb.appendChild(kwInput);

      const qBtn = document.createElement("button");
      qBtn.className = "btn btn-sm btn-primary";
      qBtn.textContent = "查询";
      qBtn.onclick = () => this.pushCurrentChipAndReload();
      sb.appendChild(qBtn);

      const rBtn = document.createElement("button");
      rBtn.className = "btn btn-sm";
      rBtn.textContent = "重置";
      rBtn.onclick = () => {
        void this.reload(false, false, () => {
          this.searchInput = "";
          this.searchChips = [];
          this.searchField = "all";
          this.searchOp = "Smart";
          this.page = 1;
        });
      };
      sb.appendChild(rBtn);

      const sqlBtn = document.createElement("button");
      sqlBtn.className = `btn btn-sm ${this.showWhereSql ? "active" : ""}`;
      sqlBtn.textContent = "SQL";
      sqlBtn.title = "显示/隐藏生成的 WHERE 条件";
      sqlBtn.onclick = () => {
        this.showWhereSql = !this.showWhereSql;
        this.renderFull();
      };
      sb.appendChild(sqlBtn);

      root.appendChild(sb);

      if (this.searchChips.length > 0) {
        const chipsBar = document.createElement("div");
        chipsBar.className = "tv-chips";
        this.searchChips.forEach((chip, idx) => {
          const el = document.createElement("span");
          el.className = "tv-chip";
          const opLabel = FILTER_OPERATORS.find((o) => o.id === chip.op)?.label ?? chip.op;
          const fLbl = chip.field_label || (chip.field === "all" ? "全部字段" : chip.field);
          el.innerHTML = `<span>${escapeHtml(fLbl)} ${escapeHtml(opLabel)} ${escapeHtml(chip.keyword)}</span><button title="移除">×</button>`;
          el.querySelector("button")!.onclick = () => {
            void this.reload(false, false, () => {
              this.searchChips.splice(idx, 1);
              this.page = 1;
            });
          };
          chipsBar.appendChild(el);
        });
        root.appendChild(chipsBar);
      }

      if (this.showWhereSql && this.lastWhereSql) {
        const wb = document.createElement("div");
        wb.className = "tv-where-bar";
        wb.textContent = `WHERE ${this.lastWhereSql}`;
        root.appendChild(wb);
      }
    }

    // 2b. Optional Batch Find & Replace Bar
    if (this.showBatchReplace) {
      const rb = document.createElement("div");
      rb.className = "tv-searchbar";
      const colSel = document.createElement("select");
      colSel.add(new Option("全部列", "-1"));
      this.columns.forEach((c, i) => colSel.add(new Option(c.name, String(i))));
      const findIn = document.createElement("input");
      findIn.placeholder = "查找内容...";
      findIn.style.width = "160px";
      const repIn = document.createElement("input");
      repIn.placeholder = "替换为...";
      repIn.style.width = "160px";
      const goBtn = document.createElement("button");
      goBtn.className = "btn btn-sm btn-primary";
      goBtn.textContent = "本页批量替换";
      goBtn.onclick = () => {
        const needle = findIn.value;
        if (!needle) return;
        const targetCol = Number(colSel.value);
        const edits: [number, number, CellValue][] = [];
        const cols = targetCol >= 0 ? [targetCol] : this.columns.map((_, i) => i);
        for (let r = 0; r < this.totalDisplayRows(); r++) {
          if (this.deletedRows.has(r)) continue;
          for (const c of cols) {
            const v = this.getCell(r, c);
            if (!cellIsNull(v) && cellText(v).includes(needle)) {
              edits.push([r, c, makeCellText(cellText(v).split(needle).join(repIn.value))]);
            }
          }
        }
        const n = this.applyBatchCellEdits(edits);
        this.cb.onStatus(`已批量替换 ${n} 个单元格（按 Ctrl+S 保存提交）`);
      };
      rb.append(colSel, findIn, repIn, goBtn);
      root.appendChild(rb);
    }

    // 3. Top CRUD Action Bar (swapped to top right above grid header!)
    this.actionBarEl = document.createElement("div");
    this.actionBarEl.className = "tv-actionbar";
    root.appendChild(this.actionBarEl);

    // 4. Virtualized Grid Viewport
    const vp = document.createElement("div");
    vp.className = "tv-grid-viewport";
    vp.tabIndex = 0;
    this.viewportEl = vp;

    const sizer = document.createElement("div");
    sizer.className = "tv-grid-sizer";
    this.headerEl = document.createElement("div");
    this.headerEl.className = "tv-grid-header";
    this.rowsLayerEl = document.createElement("div");
    this.rowsLayerEl.className = "tv-rows-layer";
    sizer.append(this.headerEl, this.rowsLayerEl);
    vp.appendChild(sizer);

    vp.addEventListener(
      "scroll",
      () => {
        this.savedScrollLeft = vp.scrollLeft;
        this.savedScrollTop = vp.scrollTop;
        if (this.scrollRafId === null) {
          if (typeof requestAnimationFrame !== "undefined") {
            this.scrollRafId = requestAnimationFrame(() => {
              this.scrollRafId = null;
              this.renderVisibleRows(false);
            });
          } else {
            this.renderVisibleRows(false);
          }
        }
      },
      { passive: true }
    );
    this.bindGridInteractions(vp);
    root.appendChild(vp);

    // 4b. Optional Multiline Cell Drawer (Text / JSON / Hex Inspector with BLOB protection)
    this.drawerTextareaEl = null;
    if (this.showCellDrawer) {
      const drawer = document.createElement("div");
      drawer.style.cssText =
        "height:126px;border-top:1px solid var(--border);padding:6px 10px;display:flex;flex-direction:column;gap:5px;background:var(--bg-panel);flex-shrink:0";
      const focusCell = this.selection ? this.getCell(this.selection.focus.row, this.selection.focus.col) : undefined;
      const isBlob = cellIsBytes(focusCell);
      if (isBlob && this.drawerMode !== "hex") this.drawerMode = "hex";

      const bar = document.createElement("div");
      bar.style.cssText = "display:flex;align-items:center;gap:6px;flex-wrap:wrap";
      const modeGroup = document.createElement("div");
      modeGroup.className = "nc-pill-group";
      const modes: ["text" | "json" | "hex", string][] = [
        ["text", "文本"],
        ["json", "JSON 格式化"],
        ["hex", "十六进制 (Hex)"],
      ];
      for (const [m, lbl] of modes) {
        const b = document.createElement("button");
        b.className = this.drawerMode === m ? "active" : "";
        b.textContent = lbl;
        b.onclick = () => {
          this.drawerMode = m;
          this.renderFull();
        };
        modeGroup.appendChild(b);
      }
      bar.appendChild(modeGroup);
      if (isBlob) {
        const badge = document.createElement("span");
        badge.className = "nc-kind-pill";
        badge.textContent = `只读二进制 · ${Math.floor(cellBytesHex(focusCell).length / 2)} 字节`;
        bar.appendChild(badge);
      }

      const bodyRow = document.createElement("div");
      bodyRow.style.cssText = "flex:1;min-height:0;display:flex;gap:8px";
      const ta = document.createElement("textarea");
      this.drawerTextareaEl = ta;
      ta.style.cssText =
        "flex:1;resize:none;border:1px solid var(--border);border-radius:5px;padding:6px;font-family:var(--font-mono);font-size:12px;background:var(--bg-canvas);outline:none";
      const focusVal = cellText(focusCell);
      if (this.drawerMode === "hex") {
        ta.readOnly = true;
        ta.value = isBlob ? formatHexDumpFromHex(cellBytesHex(focusCell)) : formatHexDumpFromText(focusVal);
      } else if (this.drawerMode === "json") {
        ta.readOnly = isBlob;
        try {
          ta.value = focusVal.trim() ? JSON.stringify(JSON.parse(focusVal), null, 2) : "";
        } catch {
          ta.value = focusVal;
        }
      } else {
        ta.readOnly = isBlob;
        ta.value = focusVal;
      }

      const side = document.createElement("div");
      side.style.cssText = "display:flex;flex-direction:column;gap:5px";
      const ok = document.createElement("button");
      ok.className = "btn btn-sm btn-primary";
      ok.textContent = "写入选区";
      ok.disabled = isBlob || this.drawerMode === "hex";
      ok.onclick = () => this.applyFormulaValue(makeCellText(ta.value));
      const fmtJson = document.createElement("button");
      fmtJson.className = "btn btn-sm";
      fmtJson.textContent = this.drawerMode === "json" ? "压缩 JSON" : "格式化 JSON";
      fmtJson.disabled = isBlob || this.drawerMode === "hex";
      fmtJson.onclick = () => {
        try {
          const parsed = JSON.parse(ta.value);
          ta.value = this.drawerMode === "json" ? JSON.stringify(parsed) : JSON.stringify(parsed, null, 2);
        } catch {
          this.cb.onStatus("当前内容不是合法 JSON", true);
        }
      };
      side.append(ok, fmtJson);
      bodyRow.append(ta, side);
      drawer.append(bar, bodyRow);
      root.appendChild(drawer);
    }

    // 5. Loading Overlay (centered inside table pane!)
    this.loadingEl = document.createElement("div");
    this.loadingEl.className = "tv-loading-overlay";
    this.loadingEl.style.display = "none";
    root.appendChild(this.loadingEl);

    // 6. Bottom Footer Bar: Left = Formula / Batch Value Bar (swapped from top!), Right = Pagination
    this.footerEl = document.createElement("div");
    this.footerEl.className = "tv-footer";

    const fx = document.createElement("div");
    fx.className = "tv-footer-fx";
    this.coordEl = document.createElement("span");
    this.coordEl.className = "tv-coord";
    this.coordEl.textContent = "—";
    const fxLbl = document.createElement("span");
    fxLbl.style.cssText = "color:var(--text-muted);font-style:italic;font-family:serif;font-size:13px";
    fxLbl.textContent = "fx";
    this.fxInputEl = document.createElement("input");
    this.fxInputEl.className = "tv-fx-input";
    this.fxInputEl.placeholder = "输入新值按 Enter 同步写入全部选中单元格...";
    this.fxInputEl.onkeydown = (e) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
        e.preventDefault();
        e.stopPropagation();
        this.applyFormulaValue(makeCellText(this.fxInputEl!.value));
        this.saveFromShortcut();
        return;
      }
      if (e.key === "Enter" && !e.isComposing) {
        this.applyFormulaValue(makeCellText(this.fxInputEl!.value));
      }
    };

    const applyBtn = document.createElement("button");
    applyBtn.className = "btn btn-sm";
    applyBtn.textContent = "应用";
    applyBtn.onclick = () => this.applyFormulaValue(makeCellText(this.fxInputEl!.value));

    const nullBtn = document.createElement("button");
    nullBtn.className = "btn btn-sm";
    nullBtn.textContent = "设 NULL";
    nullBtn.onclick = () => this.applyFormulaValue("Null");

    const fillBtn = document.createElement("button");
    fillBtn.className = "btn btn-sm";
    fillBtn.textContent = "向下填充";
    fillBtn.onclick = () => this.fillDownSelection();

    const undoBtn = document.createElement("button");
    undoBtn.className = "btn btn-sm";
    undoBtn.textContent = "撤销";
    undoBtn.onclick = () => {
      const n = this.undoLastBatch();
      if (n > 0) this.cb.onStatus(`已撤销 ${n} 格修改`);
    };

    fx.append(this.coordEl, fxLbl, this.fxInputEl, applyBtn, nullBtn, fillBtn, undoBtn);
    this.pageRightEl = document.createElement("div");
    this.pageRightEl.className = "tv-footer-right";
    this.footerEl.append(fx, this.pageRightEl);
    root.appendChild(this.footerEl);

    if (this.scrollRafId !== null && typeof cancelAnimationFrame !== "undefined") {
      cancelAnimationFrame(this.scrollRafId);
      this.scrollRafId = null;
    }
    this.renderedRowEls.clear();
    this.renderedStartRow = -1;
    this.renderedEndRow = -1;
    this.lastSizerW = -1;
    this.lastSizerH = -1;

    this.rootEl.appendChild(root);
    this.syncBusy();
    this.renderGridHeader();
    // Restore exact horizontal & vertical scroll position before rendering visible rows!
    const targetL = this.savedScrollLeft;
    const targetT = this.savedScrollTop;
    vp.scrollLeft = targetL;
    vp.scrollTop = targetT;
    this.renderVisibleRows(true);
    this.syncFormulaBar();
    this.renderFooter();
    this.updateLoadingOverlay();
    if ((targetL > 0 || targetT > 0) && typeof requestAnimationFrame !== "undefined") {
      requestAnimationFrame(() => {
        if (this.viewportEl === vp) {
          vp.scrollLeft = targetL;
          vp.scrollTop = targetT;
          this.renderVisibleRows(false);
        }
      });
    }
  }

  private pushCurrentChipAndReload() {
    void this.reload(false, false, () => {
      const kw = this.searchInput.trim();
      const opMeta = FILTER_OPERATORS.find((o) => o.id === this.searchOp);
      if (kw || (opMeta && !opMeta.needsValue)) {
        if (this.searchChips.length < 16) {
          const exists = this.searchChips.some(
            (c) => c.field === this.searchField && c.op === this.searchOp && c.keyword === kw
          );
          if (!exists) {
            const field_label = this.searchField === "all" ? "全部字段" : this.searchField;
            this.searchChips.push({
              field: this.searchField,
              field_label,
              op: this.searchOp,
              keyword: kw,
            });
          }
        }
        this.searchInput = "";
      }
      this.page = 1;
    });
  }

  private hasAnyComment(): boolean {
    return this.visibleColIndices().some((ci) => (this.columns[ci]?.comment ?? "").trim().length > 0);
  }

  private selectColumnRange(anchorCol: number, focusCol: number) {
    const totalRows = this.totalDisplayRows();
    if (totalRows <= 0) return;
    this.commitInlineEdit();
    // Anchor at bottom, focus at top (row 0) so immediate batch typing always mounts on-screen!
    this.selection = {
      anchor: { row: totalRows - 1, col: anchorCol },
      focus: { row: 0, col: focusCol },
    };
    this.syncFormulaBar();
    this.syncHeaderSelectionClasses();
    this.renderVisibleRows();
    this.renderFooter();
    this.notifyInspector();
    this.viewportEl?.focus();
  }

  private toggleSortColumn(colName: string) {
    void this.reload(false, false, () => {
      if (this.sortCol === colName) {
        this.sortDesc = !this.sortDesc;
      } else {
        this.sortCol = colName;
        this.sortDesc = false;
      }
      this.page = 1;
    });
  }

  private syncHeaderSelectionClasses() {
    if (!this.headerEl) return;
    const selB = this.selectionBounds();
    const totalRows = this.totalDisplayRows();
    const isFullColSel = selB !== null && totalRows > 0 && selB[0] === 0 && selB[1] === totalRows - 1;
    this.headerEl.querySelectorAll<HTMLElement>(".tv-col-hdr").forEach((el) => {
      const ci = Number(el.dataset.col);
      const active = isFullColSel && selB !== null && ci >= selB[2] && ci <= selB[3];
      el.classList.toggle("col-sel", active);
    });
  }

  private applyColumnWidthInPlace(ci: number, newW: number) {
    this.colWidths[ci] = newW;
    if (!this.headerEl || !this.rowsLayerEl) return;
    const visCols = this.visibleColIndices();
    const totalW = 44 + visCols.reduce((sum, idx) => sum + (this.colWidths[idx] ?? 120), 0);

    const sizer = this.headerEl.parentElement;
    if (sizer) sizer.style.width = `${totalW}px`;
    this.headerEl.style.width = `${totalW}px`;

    const hdrCell = this.headerEl.querySelector<HTMLElement>(`.tv-col-hdr[data-col="${ci}"]`);
    if (hdrCell) hdrCell.style.width = `${newW}px`;

    this.rowsLayerEl.querySelectorAll<HTMLElement>(".tv-row").forEach((row) => {
      row.style.width = `${totalW}px`;
      const c = row.querySelector<HTMLElement>(`.tv-cell[data-col="${ci}"]`);
      if (c) c.style.width = `${newW}px`;
    });

    this.updateSelectionOverlayGeometry();
  }

  private computeRangeRect(bounds: [number, number, number, number]): { left: number; top: number; width: number; height: number } | null {
    const [r0, r1, c0, c1] = bounds;
    const visCols = this.visibleColIndices();
    let x = 44;
    let left = -1;
    let right = -1;
    for (const ci of visCols) {
      const w = this.colWidths[ci] ?? 120;
      if (ci >= c0 && ci <= c1) {
        if (left < 0) left = x;
        right = x + w;
      }
      x += w;
    }
    if (left < 0 || right <= left) return null;
    return {
      left,
      top: r0 * ROW_H,
      width: right - left,
      height: (r1 - r0 + 1) * ROW_H,
    };
  }

  private updateSelectionOverlayGeometry() {
    if (!this.rowsLayerEl) return;
    const selBox = this.rowsLayerEl.querySelector<HTMLElement>(".tv-sel-box");
    const selB = this.selectionBounds();
    if (selBox && selB) {
      const rect = this.computeRangeRect(selB);
      if (rect) {
        selBox.style.left = `${rect.left}px`;
        selBox.style.top = `${rect.top}px`;
        selBox.style.width = `${rect.width}px`;
        selBox.style.height = `${rect.height}px`;
      }
    }
  }

  private syncBatchEditPreview() {
    if (this.fxInputEl) {
      this.fxInputEl.value = this.editBuf;
    }
    if (!this.rowsLayerEl || !this.editingCell || !this.editTargetRange) return;
    const tb = this.selectionBounds(this.editTargetRange);
    if (!tb) return;
    const [r0, r1, c0, c1] = tb;
    if (r0 === r1 && c0 === c1) return;
    const ec = this.editingCell;
    const isNullStr = this.editBuf.toUpperCase() === "NULL";
    const displayTxt = isNullStr ? "NULL" : this.editBuf;
    this.rowsLayerEl.querySelectorAll<HTMLElement>(".tv-cell").forEach((cellEl) => {
      const r = Number(cellEl.dataset.row);
      const c = Number(cellEl.dataset.col);
      if (r === ec.row && c === ec.col) return;
      if (r >= r0 && r <= r1 && c >= c0 && c <= c1) {
        const sp = cellEl.querySelector("span");
        if (sp) sp.textContent = displayTxt;
        cellEl.classList.toggle("null-val", isNullStr);
      }
    });
  }

  private renderGridHeader() {
    this.cancelHeaderDrag?.();
    if (!this.headerEl || !this.viewportEl) return;
    const visCols = this.visibleColIndices();
    const headerH = this.hasAnyComment() ? 38 : 28;
    const totalW = 44 + visCols.reduce((sum, ci) => sum + (this.colWidths[ci] ?? 120), 0);

    const sizer = this.headerEl.parentElement!;
    sizer.style.width = `${totalW}px`;
    sizer.style.height = `${headerH + this.totalDisplayRows() * ROW_H + 8}px`;

    this.headerEl.style.height = `${headerH}px`;
    this.headerEl.style.width = `${totalW}px`;
    this.headerEl.innerHTML = "";

    const corner = document.createElement("div");
    corner.className = "tv-corner";
    corner.textContent = "◢";
    corner.title = "全选本页";
    corner.onclick = () => {
      if (this.totalDisplayRows() > 0 && visCols.length > 0) {
        this.commitInlineEdit();
        this.selection = {
          anchor: { row: 0, col: visCols[0] },
          focus: { row: this.totalDisplayRows() - 1, col: visCols[visCols.length - 1] },
        };
        this.syncFormulaBar();
        this.syncHeaderSelectionClasses();
        this.renderVisibleRows();
        this.renderFooter();
        this.notifyInspector();
        this.viewportEl?.focus();
      }
    };
    this.headerEl.appendChild(corner);

    const showComments = this.hasAnyComment();
    const selB = this.selectionBounds();
    const totalRows = this.totalDisplayRows();
    const isFullColSel = selB !== null && totalRows > 0 && selB[0] === 0 && selB[1] === totalRows - 1;

    for (const ci of visCols) {
      const col = this.columns[ci];
      const w = this.colWidths[ci] ?? 120;
      const isSorted = this.sortCol === col.name;
      const sortCls = isSorted ? (this.sortDesc ? " sort-desc" : " sort-asc") : "";
      const colSelCls = isFullColSel && selB !== null && ci >= selB[2] && ci <= selB[3] ? " col-sel" : "";

      const cell = document.createElement("div");
      cell.className = `tv-col-hdr${sortCls}${colSelCls}`;
      cell.style.width = `${w}px`;
      cell.dataset.col = String(ci);
      cell.title = `${col.name} (${col.data_type})${col.comment ? `\n注释: ${col.comment}` : ""}\n按住列名左右拖动换位 · 单击选列 · Shift 拖动多选\n点击右侧排序图标或双击表头排序 · 双击列边框自适应列宽 · 右键更多`;

      const inner = document.createElement("div");
      inner.className = "tv-col-hdr-inner";
      inner.innerHTML = `
        <div class="tv-col-name">
          ${col.is_primary_key ? '<span class="tv-col-pk">PK</span>' : ""}
          <span>${escapeHtml(col.name)}</span>
        </div>
        ${showComments ? `<div class="tv-col-comment">${escapeHtml(col.comment || "")}</div>` : ""}
      `;
      cell.appendChild(inner);

      const sortBtn = document.createElement("button");
      sortBtn.type = "button";
      sortBtn.className = `tv-sort-btn${isSorted ? (this.sortDesc ? " desc" : " asc") : ""}`;
      sortBtn.textContent = isSorted ? (this.sortDesc ? "↓" : "↑") : "⇅";
      sortBtn.title = isSorted
        ? this.sortDesc
          ? "当前降序 (DESC)，点击切换升序"
          : "当前升序 (ASC)，点击切换降序"
        : "点击按此列升序排序";
      sortBtn.addEventListener("mousedown", (e) => {
        e.stopPropagation();
      });
      sortBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        this.toggleSortColumn(col.name);
      });
      sortBtn.addEventListener("dblclick", (e) => {
        e.stopPropagation();
      });
      cell.appendChild(sortBtn);

      cell.addEventListener("pointerdown", e => this.beginHeaderDrag(e, cell, ci));
      cell.addEventListener("mousedown", (e) => {
        if (e.button !== 0 || !e.shiftKey) return;
        const t = e.target as HTMLElement;
        if (t.closest(".tv-col-resizer") || t.closest(".tv-sort-btn")) return;
        e.preventDefault();
        const anchorC = e.shiftKey && this.selection ? this.selection.anchor.col : ci;
        this.colSelectAnchor = anchorC;
        this.dragMode = "cols";
        this.selectColumnRange(anchorC, ci);
      });

      // Double-click header body -> toggle ASC/DESC sort
      cell.addEventListener("dblclick", (e) => {
        const t = e.target as HTMLElement;
        if (t.closest(".tv-col-resizer") || t.closest(".tv-sort-btn")) return;
        e.stopPropagation();
        this.toggleSortColumn(col.name);
      });

      cell.addEventListener("contextmenu", (e) => {
        e.preventDefault();
        this.openHeaderContextMenu(e.clientX, e.clientY, ci, col);
      });

      const resizer = document.createElement("div");
      resizer.className = "tv-col-resizer";
      resizer.title = "拖动调整列宽 · 双击自适应此列宽";
      resizer.addEventListener("mousedown", (e) => {
        if (e.button !== 0) return;
        e.stopPropagation();
        e.preventDefault();
        this.dragMode = "resize";
        this.resizeCol = ci;
        this.resizeStartX = e.clientX;
        this.resizeStartW = this.colWidths[ci] ?? 120;
        this.resizeMoved = false;
      });
      resizer.addEventListener("click", (e) => {
        e.stopPropagation();
      });
      resizer.addEventListener("dblclick", (e) => {
        e.stopPropagation();
        e.preventDefault();
        this.dragMode = "none";
        this.resizeCol = -1;
        this.autoFitColumn(ci);
      });
      cell.appendChild(resizer);
      this.pin(cell,ci,true);
      const handle = document.createElement("span");
      handle.className = "tv-col-grip";
      handle.textContent = "⠿";
      handle.title = "按住此处或列名左右拖动换位";
      cell.prepend(handle);
      this.headerEl.appendChild(cell);
    }
  }

  private buildRowElement(
    r: number,
    visCols: number[],
    totalW: number,
    align: CellHAlign,
    selB: [number, number, number, number] | null
  ): HTMLElement {
    const rowEl = document.createElement("div");
    const isIns = r >= this.totalLoaded;
    const isDel = !isIns && this.deletedRows.has(r);
    rowEl.className = `tv-row${isIns ? " inserted" : ""}${isDel ? " deleted" : ""}`;
    rowEl.style.top = `${r * ROW_H}px`;
    rowEl.style.width = `${totalW}px`;
    rowEl.dataset.row = String(r);

    const gutter = document.createElement("div");
    const rowSel = selB && r >= selB[0] && r <= selB[1];
    gutter.className = `tv-gutter${rowSel ? " sel" : ""}`;
    gutter.textContent = isIns ? `+${r - this.totalLoaded + 1}` : String((this.page - 1) * this.pageSize + r + 1);
    gutter.dataset.gutterRow = String(r);
    rowEl.appendChild(gutter);

    const editTb = this.editingCell && this.editTargetRange ? this.selectionBounds(this.editTargetRange) : null;

    for (const ci of visCols) {
      const w = this.colWidths[ci] ?? 120;
      const val = this.getCell(r, ci);
      const isNull = cellIsNull(val);
      const isBlob = cellIsBytes(val);
      const isDirty = !isIns && this.dirtyCells.has(`${r}:${ci}`);
      const isSaved = !isIns && !isDirty && this.savedCells.has(`${r}:${ci}`);
      const inSel = selB !== null && r >= selB[0] && r <= selB[1] && ci >= selB[2] && ci <= selB[3];
      const isFocus = this.selection?.focus.row === r && this.selection?.focus.col === ci;
      const isEditing = this.editingCell?.row === r && this.editingCell?.col === ci;

      const cellEl = document.createElement("div");
      cellEl.className = `tv-cell align-${align}${isNull ? " null-val" : ""}${isBlob ? " blob-val" : ""}${isDirty ? " dirty" : ""}${isSaved ? " saved" : ""}${inSel ? " sel" : ""}${isFocus ? " focus" : ""}`;
      cellEl.style.width = `${w}px`;
      this.pin(cellEl,ci,false);
      cellEl.dataset.row = String(r);
      cellEl.dataset.col = String(ci);

      if (isEditing) {
        const inp = document.createElement("input");
        inp.type = "text";
        inp.className = "tv-inline-input";
        inp.value = this.editBuf;
        inp.addEventListener("compositionstart", () => {
          this.isImeComposing = true;
        });
        inp.addEventListener("compositionupdate", () => {
          this.editBuf = inp.value;
          this.syncBatchEditPreview();
        });
        inp.addEventListener("compositionend", () => {
          this.isImeComposing = false;
          this.editBuf = inp.value;
          this.syncBatchEditPreview();
        });
        inp.addEventListener("input", () => {
          this.editBuf = inp.value;
          this.syncBatchEditPreview();
        });
        inp.addEventListener("keydown", (e) => {
          e.stopPropagation();
          if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
            e.preventDefault();
            this.saveFromShortcut();
            return;
          }
          if (e.isComposing || this.isImeComposing) return;
          if (e.key === "Escape") {
            e.preventDefault();
            this.editingCell = null;
            this.editTargetRange = null;
            this.syncFormulaBar();
            this.renderVisibleRows(true);
            this.viewportEl?.focus();
          } else if (e.key === "Enter" || e.key === "Tab") {
            e.preventDefault();
            const isTab = e.key === "Tab";
            const curR = r;
            const curC = ci;
            const targetWasMulti =
              this.editTargetRange !== null &&
              (() => {
                const tb = this.selectionBounds(this.editTargetRange);
                return tb !== null && (tb[1] > tb[0] || tb[3] > tb[2]);
              })();
            this.commitInlineEdit();
            const vc = this.visibleColIndices();
            if (isTab) {
              const pos = vc.indexOf(curC);
              if (pos >= 0 && pos + 1 < vc.length) {
                this.selection = { anchor: { row: curR, col: vc[pos + 1] }, focus: { row: curR, col: vc[pos + 1] } };
              }
            } else if (!targetWasMulti && curR + 1 < this.totalDisplayRows()) {
              this.selection = { anchor: { row: curR + 1, col: curC }, focus: { row: curR + 1, col: curC } };
            }
            this.syncFormulaBar();
            this.syncHeaderSelectionClasses();
            this.renderVisibleRows(true);
            this.viewportEl?.focus();
          }
        });
        inp.addEventListener("blur", () => {
          if (this.editingCell?.row === r && this.editingCell?.col === ci) {
            this.commitInlineEdit();
          }
        });
        cellEl.appendChild(inp);
        queueMicrotask(() => {
          inp.focus();
          inp.setSelectionRange(inp.value.length, inp.value.length);
        });
      } else {
        const sp = document.createElement("span");
        const livePreview =
          editTb !== null && r >= editTb[0] && r <= editTb[1] && ci >= editTb[2] && ci <= editTb[3];
        if (livePreview) {
          const isNullPreview = this.editBuf.toUpperCase() === "NULL";
          sp.textContent = isNullPreview ? "NULL" : this.editBuf;
          cellEl.classList.toggle("null-val", isNullPreview);
        } else {
          sp.textContent = cellDisplay(val);
        }
        cellEl.appendChild(sp);
      }
      rowEl.appendChild(cellEl);
    }
    return rowEl;
  }

  renderVisibleRows(forceFull = true) {
    if (!this.viewportEl || !this.rowsLayerEl || !this.headerEl) return;
    const totalRows = this.totalDisplayRows();
    const scrollTop = this.viewportEl.scrollTop;
    const vpH = this.viewportEl.clientHeight || 600;
    const startRow = Math.max(0, Math.floor(scrollTop / ROW_H) - 8);
    const endRow = Math.min(totalRows, Math.ceil((scrollTop + vpH) / ROW_H) + 10);

    // Fetch missing slices lazily for massive (>5k) pages!
    if (this.streamingPaged && !this.loading) {
      const blockStart = Math.floor(startRow / 500) * 500;
      const blockEnd = Math.floor(Math.max(0, endRow - 1) / 500) * 500;
      // Evict whole cold slices only. Never invalidate rows referenced by edits or undo.
      if (this.rowCache.size > 12000 && !this.pendingCount() && !this.undoStack.length && !this.editingCell) {
        for (const r of this.rowCache.keys()) {
          if (r < blockStart - 2000 || r >= blockEnd + 2500) this.rowCache.delete(r);
        }
      }
      for (let b = blockStart; b <= blockEnd; b += 500) {
        if (b < this.totalLoaded && !this.rowCache.has(b) && !this.fetchingSlices.has(b)) {
          const version = this.pageVersion;
          this.fetchingSlices.add(b);
          void invoke<CellValue[][]>("get_table_rows_slice", {
            tabId: this.tabId,
            start: b,
            count: 500,
          }).then((slice) => {
            if (version !== this.pageVersion) return;
            if (!slice.length) throw new Error("数据缓存已失效，请刷新表格");
            slice.forEach((row, idx) => this.rowCache.set(b + idx, this.project(row)));
            this.fetchingSlices.delete(b);
            this.renderVisibleRows(true);
          }).catch((err) => {
            if (version !== this.pageVersion) return;
            this.fetchingSlices.delete(b);
            this.cb.onStatus(`加载数据行失败: ${err}`, true);
          });
        }
      }
    }

    // FAST PATH: during pure horizontal scroll or sub-row vertical scroll, ZERO DOM mutations!
    if (!forceFull && startRow === this.renderedStartRow && endRow === this.renderedEndRow && this.renderedRowEls.size > 0) {
      return;
    }

    const visCols = this.visibleColIndices();
    const totalW = 44 + visCols.reduce((sum, ci) => sum + (this.colWidths[ci] ?? 120), 0);
    const align = this.cb.getCellAlign();
    const selB = this.selectionBounds();

    // INCREMENTAL SCROLL PATH: only remove rows that left viewport & mount rows that entered viewport!
    if (!forceFull && this.renderedRowEls.size > 0) {
      const activeEditRow = this.editingCell?.row ?? -1;
      for (const [r, el] of this.renderedRowEls.entries()) {
        if ((r < startRow || r >= endRow) && r !== activeEditRow) {
          el.remove();
          this.renderedRowEls.delete(r);
        }
      }
      const addFrag = document.createDocumentFragment();
      for (let r = startRow; r < endRow; r++) {
        if (!this.renderedRowEls.has(r)) {
          const rowEl = this.buildRowElement(r, visCols, totalW, align, selB);
          this.renderedRowEls.set(r, rowEl);
          addFrag.appendChild(rowEl);
        }
      }
      if (addFrag.childNodes.length > 0) {
        // Insert before overlay box so .tv-sel-box always stays on top in DOM order
        const selBox = this.rowsLayerEl.querySelector(".tv-sel-box");
        if (selBox) this.rowsLayerEl.insertBefore(addFrag, selBox);
        else this.rowsLayerEl.appendChild(addFrag);
      }
      this.renderedStartRow = startRow;
      this.renderedEndRow = endRow;
      return;
    }

    // FULL SYNC PATH (selection, edit, sort, resize, align, reload)
    const headerH = this.hasAnyComment() ? 38 : 28;
    const targetH = headerH + totalRows * ROW_H + 8;
    if (totalW !== this.lastSizerW || targetH !== this.lastSizerH) {
      const sizer = this.headerEl.parentElement!;
      sizer.style.width = `${totalW}px`;
      sizer.style.height = `${targetH}px`;
      this.lastSizerW = totalW;
      this.lastSizerH = targetH;
    }

    const fillB = this.fillTarget ? this.selectionBounds(this.fillTarget) : null;
    const frag = document.createDocumentFragment();
    this.renderedRowEls.clear();

    for (let r = startRow; r < endRow; r++) {
      const rowEl = this.buildRowElement(r, visCols, totalW, align, selB);
      this.renderedRowEls.set(r, rowEl);
      frag.appendChild(rowEl);
    }

    // Solid blue selection frame (dashed amber while actively editing!) + Fill Handle
    if (selB) {
      const rect = this.computeRangeRect(selB);
      if (rect) {
        const selBox = document.createElement("div");
        selBox.className = `tv-sel-box${this.editingCell ? " editing" : ""}`;
        selBox.style.left = `${rect.left}px`;
        selBox.style.top = `${rect.top}px`;
        selBox.style.width = `${rect.width}px`;
        selBox.style.height = `${rect.height}px`;
        if (!this.editingCell) {
          const fh = document.createElement("div");
          fh.className = "tv-fill-handle";
          fh.title = "拖动向下/向右自动填充";
          fh.addEventListener("mousedown", (e) => {
            e.stopPropagation();
            e.preventDefault();
            this.dragMode = "fill";
            this.fillTarget = this.selection;
          });
          selBox.appendChild(fh);
        }
        frag.appendChild(selBox);
      }
    }

    // Fill-handle drag preview dashed green overlay
    if (this.dragMode === "fill" && fillB) {
      const frect = this.computeRangeRect(fillB);
      if (frect) {
        const fbox = document.createElement("div");
        fbox.className = "tv-fill-box";
        fbox.style.left = `${frect.left}px`;
        fbox.style.top = `${frect.top}px`;
        fbox.style.width = `${frect.width}px`;
        fbox.style.height = `${frect.height}px`;
        frag.appendChild(fbox);
      }
    }

    this.rowsLayerEl.innerHTML = "";
    this.rowsLayerEl.appendChild(frag);
    this.renderedStartRow = startRow;
    this.renderedEndRow = endRow;
    this.syncHeaderSelectionClasses();
  }

  private bindGridInteractions(vp: HTMLElement) {
    vp.addEventListener("mousedown", (e) => {
      if (e.button !== 0) return;
      const target = e.target as HTMLElement;
      if (target.classList.contains("tv-inline-input")) return;

      const gutter = target.closest("[data-gutter-row]") as HTMLElement | null;
      if (gutter) {
        e.preventDefault();
        this.commitInlineEdit();
        const r = Number(gutter.dataset.gutterRow);
        const vis = this.visibleColIndices();
        const anchorR = e.shiftKey && this.selection ? this.selection.anchor.row : r;
        this.selection = {
          anchor: { row: anchorR, col: vis[0] ?? 0 },
          focus: { row: r, col: vis[vis.length - 1] ?? 0 },
        };
        this.dragMode = "rows";
        this.syncFormulaBar();
        this.renderVisibleRows();
        this.renderFooter();
        this.notifyInspector();
        vp.focus();
        return;
      }

      const cellEl = target.closest(".tv-cell") as HTMLElement | null;
      if (cellEl) {
        const r = Number(cellEl.dataset.row);
        const c = Number(cellEl.dataset.col);
        if (this.editingCell && (this.editingCell.row !== r || this.editingCell.col !== c)) {
          this.commitInlineEdit();
        }
        if (!this.editingCell) {
          const now = performance.now();
          const isDbl =
            !e.shiftKey &&
            (e.detail >= 2 ||
              (this.lastCellClick.row === r &&
                this.lastCellClick.col === c &&
                now - this.lastCellClick.time < 420));
          if (isDbl) {
            e.preventDefault();
            this.dragMode = "none";
            this.dragMoved = false;
            this.lastCellClick = { row: -1, col: -1, time: 0 };
            this.selection = { anchor: { row: r, col: c }, focus: { row: r, col: c } };
            this.syncFormulaBar();
            this.startInlineEdit({ row: r, col: c }, cellText(this.getCell(r, c)));
            this.renderFooter();
            this.notifyInspector();
            return;
          }

          this.lastCellClick = { row: r, col: c, time: now };
          this.dragMode = "cells";
          this.dragMoved = false;
          if (e.shiftKey && this.selection) {
            this.selection = { anchor: this.selection.anchor, focus: { row: r, col: c } };
          } else {
            this.selection = { anchor: { row: r, col: c }, focus: { row: r, col: c } };
          }
          this.syncFormulaBar();
          this.renderVisibleRows();
          this.renderFooter();
          this.notifyInspector();
          vp.focus();
        }
      }
    });

    vp.addEventListener("dblclick", (e) => {
      if (this.editingCell) return;
      const cellEl = (e.target as HTMLElement).closest(".tv-cell") as HTMLElement | null;
      if (!cellEl) return;
      const r = Number(cellEl.dataset.row);
      const c = Number(cellEl.dataset.col);
      this.selection = { anchor: { row: r, col: c }, focus: { row: r, col: c } };
      this.startInlineEdit({ row: r, col: c }, cellText(this.getCell(r, c)));
    });

    vp.addEventListener("contextmenu", (e) => {
      const cellEl = (e.target as HTMLElement).closest(".tv-cell") as HTMLElement | null;
      if (!cellEl) return;
      e.preventDefault();
      const r = Number(cellEl.dataset.row);
      const c = Number(cellEl.dataset.col);
      const b = this.selectionBounds();
      if (!b || r < b[0] || r > b[1] || c < b[2] || c > b[3]) {
        this.selection = { anchor: { row: r, col: c }, focus: { row: r, col: c } };
        this.renderVisibleRows();
      }
      this.openCellContextMenu(e.clientX, e.clientY, r, c);
    });

    const onMouseMove = (e: MouseEvent) => {
      if (this.dragMode === "none") return;
      if (this.dragMode === "resize" && this.resizeCol >= 0) {
        const dx = e.clientX - this.resizeStartX;
        if (!this.resizeMoved && Math.abs(dx) < 3) return;
        this.resizeMoved = true;
        const newW = Math.max(52, Math.min(520, Math.round(this.resizeStartW + dx)));
        this.applyColumnWidthInPlace(this.resizeCol, newW);
        return;
      }
      const el = document.elementFromPoint(e.clientX, e.clientY) as HTMLElement | null;
      if (!el) return;
      if (this.dragMode === "cols") {
        const hdrEl = el.closest(".tv-col-hdr") as HTMLElement | null;
        if (hdrEl && this.colSelectAnchor >= 0) {
          const ci = Number(hdrEl.dataset.col);
          if (!Number.isNaN(ci)) {
            this.selectColumnRange(this.colSelectAnchor, ci);
          }
        }
      } else if (this.dragMode === "rows") {
        const rowEl = el.closest("[data-row]") as HTMLElement | null;
        if (rowEl && this.selection) {
          const r = Number(rowEl.dataset.row);
          const vis = this.visibleColIndices();
          this.selection.focus = { row: r, col: vis[vis.length - 1] ?? 0 };
          this.renderVisibleRows();
          this.renderFooter();
        }
      } else if (this.dragMode === "cells") {
        const cellEl = el.closest(".tv-cell") as HTMLElement | null;
        if (cellEl && this.selection) {
          const nr = Number(cellEl.dataset.row);
          const nc = Number(cellEl.dataset.col);
          if (this.selection.focus.row !== nr || this.selection.focus.col !== nc) {
            this.dragMoved = true;
            this.selection.focus = { row: nr, col: nc };
            this.renderVisibleRows();
            this.renderFooter();
          }
        }
      } else if (this.dragMode === "fill" && this.selection) {
        const cellEl = el.closest(".tv-cell") as HTMLElement | null;
        if (cellEl) {
          const r = Number(cellEl.dataset.row);
          const c = Number(cellEl.dataset.col);
          const [sr0, sr1, sc0, sc1] = this.selectionBounds()!;
          const dr = Math.max(Math.abs(r - sr1), Math.abs(r - sr0));
          const dc = Math.max(Math.abs(c - sc1), Math.abs(c - sc0));
          this.fillTarget =
            dr >= dc
              ? { anchor: { row: Math.min(sr0, r), col: sc0 }, focus: { row: Math.max(sr1, r), col: sc1 } }
              : { anchor: { row: sr0, col: Math.min(sc0, c) }, focus: { row: sr1, col: Math.max(sc1, c) } };
          this.renderVisibleRows();
        }
      }
    };

    const onMouseUp = () => {
      if (this.dragMode === "none") return;
      const prevMode = this.dragMode;
      if (prevMode === "resize" && this.resizeMoved) {
        this.rememberLayout();
        this.renderGridHeader();
        this.renderVisibleRows();
      }
      const moved = this.dragMoved;
      if (prevMode === "fill" && this.selection && this.fillTarget) {
        const n = this.applyFillHandle(this.selection, this.fillTarget);
        this.selection = this.fillTarget;
        this.fillTarget = null;
        if (n > 0) this.cb.onStatus(`Excel 自动填充完成：已批量更新 ${n} 个单元格（按 Ctrl+S 提交）`);
      }
      this.dragMode = "none";
      this.dragMoved = false;
      this.resizeCol = -1;
      this.colSelectAnchor = -1;
      if (this.mounted && prevMode !== "resize" && !(prevMode === "cells" && !moved)) {
        this.renderVisibleRows();
        this.renderFooter();
        this.notifyInspector();
      }
    };

    this.detachWindowListeners();
    this.boundMouseMove = onMouseMove;
    this.boundMouseUp = onMouseUp;
    window.addEventListener("mousemove", onMouseMove);
    window.addEventListener("mouseup", onMouseUp);

    // Keyboard shortcuts (Excel + Desktop + native Ctrl+C / Ctrl+V + Chinese IME!)
    vp.addEventListener("keydown", (e) => {
      if (this.editingCell) return;
      const ctrl = e.ctrlKey || e.metaKey;
      if (ctrl && e.key.toLowerCase() === "s") {
        e.preventDefault();
        if (this.pendingCount() > 0) void this.commitBatchToDb();
        return;
      }
      if (ctrl && e.key.toLowerCase() === "z") {
        e.preventDefault();
        const n = this.undoLastBatch();
        if (n > 0) this.cb.onStatus(`已撤销 ${n} 格修改`);
        return;
      }
      if (ctrl && e.key.toLowerCase() === "d") {
        e.preventDefault();
        this.fillDownSelection();
        return;
      }
      if (ctrl && e.key.toLowerCase() === "c") {
        e.preventDefault();
        void this.copySelectionToClipboard();
        return;
      }
      if (ctrl && e.key.toLowerCase() === "v") {
        e.preventDefault();
        void navigator.clipboard.readText().then((txt) => this.pasteTsvText(txt));
        return;
      }
      if (e.key === "Delete" || e.key === "Backspace") {
        e.preventDefault();
        this.applyFormulaValue("Null");
        return;
      }
      if (e.key === "F2" || e.key === "Enter") {
        if (this.selection) {
          e.preventDefault();
          const { row, col } = this.selection.focus;
          this.startInlineEdit({ row, col }, cellText(this.getCell(row, col)));
        }
        return;
      }
      // Arrow navigation
      const vis = this.visibleColIndices();
      if (["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"].includes(e.key) && this.totalDisplayRows() > 0 && vis.length > 0) {
        e.preventDefault();
        const cur = this.selection ?? { anchor: { row: 0, col: vis[0] }, focus: { row: 0, col: vis[0] } };
        let nr = cur.focus.row;
        let vi = Math.max(0, vis.indexOf(cur.focus.col));
        if (e.key === "ArrowUp") nr = Math.max(0, nr - 1);
        if (e.key === "ArrowDown") nr = Math.min(this.totalDisplayRows() - 1, nr + 1);
        if (e.key === "ArrowLeft") vi = Math.max(0, vi - 1);
        if (e.key === "ArrowRight") vi = Math.min(vis.length - 1, vi + 1);
        const nf = { row: nr, col: vis[vi] };
        this.selection = e.shiftKey ? { anchor: cur.anchor, focus: nf } : { anchor: nf, focus: nf };
        this.syncFormulaBar();
        this.renderVisibleRows();
        this.renderFooter();
        this.notifyInspector();
        return;
      }
      // Direct printable typing (or Chinese IME Process key) starts inline edit immediately
      if (!ctrl && !e.altKey && this.selection) {
        if (e.key.length === 1) {
          e.preventDefault();
          this.startInlineEdit(this.selection.focus, e.key);
        } else if (e.key === "Process") {
          this.startInlineEdit(this.selection.focus, "");
        }
      }
    });
  }

  startInlineEdit(cell: CellCoord, initialText: string) {
    const curVal = this.getCell(cell.row, cell.col);
    if (cellIsBytes(curVal)) {
      this.cb.onStatus("二进制 (BLOB / BYTEA) 字段受只读保护，防止文本覆盖破坏原数据；可点击「单元格编辑」查看十六进制 Hex", true);
      return;
    }
    const target = this.selection ?? { anchor: cell, focus: cell };
    const tb = this.selectionBounds(target);
    let editCell = { ...cell };

    // CRITICAL FIX: Virtual scrolling only mounts visible rows! If focus cell is off-screen
    // (e.g. selecting an entire 500-row column while viewing top or middle rows), mount the
    // inline <input> on a visible row inside the selection right in front of the user!
    if (this.viewportEl && this.totalDisplayRows() > 0) {
      const vpTop = this.viewportEl.scrollTop;
      const vpH = this.viewportEl.clientHeight || 600;
      const visStart = Math.max(0, Math.floor(vpTop / ROW_H));
      const visEnd = Math.min(this.totalDisplayRows() - 1, Math.max(visStart, Math.floor((vpTop + vpH) / ROW_H) - 2));
      if (editCell.row < visStart || editCell.row > visEnd) {
        if (tb && tb[1] >= visStart && tb[0] <= visEnd) {
          editCell.row = Math.max(tb[0], Math.min(tb[1], visStart));
        } else {
          this.viewportEl.scrollTop = Math.max(0, editCell.row * ROW_H - ROW_H * 2);
        }
      }
    }

    this.editingCell = editCell;
    this.editTargetRange = target;
    this.editBuf = initialText;
    this.renderVisibleRows();
    this.syncBatchEditPreview();
  }

  commitInlineEdit(): number {
    if (!this.editingCell) return 0;
    const ec = this.editingCell;
    const target = this.editTargetRange ?? { anchor: ec, focus: ec };
    this.editingCell = null;
    this.editTargetRange = null;
    const [r0, r1, c0, c1] = this.selectionBounds(target)!;
    const val: CellValue = this.editBuf.toUpperCase() === "NULL" ? "Null" : makeCellText(this.editBuf);
    const edits: [number, number, CellValue][] = [];
    for (let r = r0; r <= r1; r++) {
      for (let c = c0; c <= c1; c++) {
        if (!this.hiddenCols.has(this.columns[c]?.name ?? "")) {
          edits.push([r, c, val]);
        }
      }
    }
    const n = this.applyBatchCellEdits(edits);
    if (n > 1) {
      this.cb.onStatus(`已同步批量修改 ${n} 个选中单元格（按 Ctrl+S 合并为 1 条 SQL 写入）`);
    }
    this.renderVisibleRows();
    return n;
  }

  private applyFormulaValue(val: CellValue) {
    const b = this.selectionBounds();
    if (!b) return;
    const [r0, r1, c0, c1] = b;
    const edits: [number, number, CellValue][] = [];
    for (let r = r0; r <= r1; r++) {
      for (let c = c0; c <= c1; c++) {
        if (!this.hiddenCols.has(this.columns[c]?.name ?? "")) {
          edits.push([r, c, val]);
        }
      }
    }
    const n = this.applyBatchCellEdits(edits);
    if (n > 0) this.cb.onStatus(`已更新 ${n} 个单元格（按 Ctrl+S 保存）`);
  }

  private fillDownSelection() {
    const b = this.selectionBounds();
    if (!b) return;
    const [r0, r1, c0, c1] = b;
    if (r1 <= r0) return;
    const edits: [number, number, CellValue][] = [];
    for (let c = c0; c <= c1; c++) {
      if (this.hiddenCols.has(this.columns[c]?.name ?? "")) continue;
      const top = this.getCell(r0, c);
      for (let r = r0 + 1; r <= r1; r++) edits.push([r, c, top]);
    }
    const n = this.applyBatchCellEdits(edits);
    if (n > 0) this.cb.onStatus(`已向下填充 ${n} 个单元格`);
  }

  private applyFillHandle(src: CellRange, dst: CellRange): number {
    const [sr0, sr1, sc0, sc1] = this.selectionBounds(src)!;
    const [dr0, dr1, dc0, dc1] = this.selectionBounds(dst)!;
    const visCols = this.visibleColIndices();
    const srcVisCols = visCols.filter((c) => c >= sc0 && c <= sc1);
    const dstVisCols = visCols.filter((c) => c >= dc0 && c <= dc1);
    if (srcVisCols.length === 0) return 0;
    const srcH = sr1 - sr0 + 1;
    const srcW = srcVisCols.length;
    const edits: [number, number, CellValue][] = [];
    for (let r = dr0; r <= dr1; r++) {
      for (let ciPos = 0; ciPos < dstVisCols.length; ciPos++) {
        const c = dstVisCols[ciPos];
        if (r >= sr0 && r <= sr1 && c >= sc0 && c <= sc1) continue;
        const origR = sr0 + (((r - sr0) % srcH) + srcH) % srcH;
        const srcStartVisIdx = visCols.indexOf(srcVisCols[0]);
        const curVisIdx = visCols.indexOf(c);
        const origC = srcVisCols[(((curVisIdx - srcStartVisIdx) % srcW) + srcW) % srcW];
        edits.push([r, c, this.getCell(origR, origC)]);
      }
    }
    return this.applyBatchCellEdits(edits);
  }

  private rangeLoaded(start: number, end: number): boolean {
    for (let r = start; r <= end && r < this.totalLoaded; r++) {
      if (!this.rowCache.has(r)) {
        this.cb.onStatus("选区包含未加载的行，请加载后重试", true);
        return false;
      }
    }
    return true;
  }

  private async copySelectionToClipboard() {
    const b = this.selectionBounds();
    if (!b) return;
    const [r0, r1, c0, c1] = b;
    if (!this.rangeLoaded(r0, r1)) return;
    const lines: string[] = [];
    for (let r = r0; r <= r1; r++) {
      const rowVals: string[] = [];
      for (let c = c0; c <= c1; c++) {
        if (this.hiddenCols.has(this.columns[c]?.name ?? "")) continue;
        rowVals.push(cellDisplay(this.getCell(r, c)));
      }
      lines.push(rowVals.join("\t"));
    }
    const tsv = lines.join("\n");
    await navigator.clipboard.writeText(tsv);
    const rc = r1 - r0 + 1;
    const visCnt = this.visibleColIndices().length;
    const cc = c1 - c0 + 1;
    this.cb.onStatus(
      cc >= visCnt
        ? `已复制 ${rc} 整行（点左下角「+」新增行后按 Ctrl+V 可直接粘贴）`
        : `已复制选中 ${rc} × ${cc} 单元格 (TSV)`
    );
  }

  private pasteTsvText(text: string) {
    if (!text) return;
    const grid = parseTsvGrid(text);
    if (grid.length === 0) return;
    const b = this.selectionBounds();
    const visCols = this.visibleColIndices();
    const startR = b ? b[0] : 0;
    if (this.busy || !this.rangeLoaded(startR, startR + grid.length - 1)) return;
    if (startR < this.totalLoaded && !this.hasRowKey()) return;
    const isFullRowPaste = grid[0].length >= visCols.length && grid[0].length > 1;
    const startVisIdx = isFullRowPaste && startR >= this.totalLoaded
      ? 0
      : b
        ? Math.max(0, visCols.indexOf(b[2]))
        : 0;
    const edits: [number, number, CellValue][] = [];

    // Single-value broadcast paste across multi-cell selection (skipping hidden columns)!
    if (grid.length === 1 && grid[0].length === 1 && b && (b[1] > b[0] || b[3] > b[2])) {
      const raw = grid[0][0];
      const v: CellValue = raw === "NULL" ? "Null" : makeCellText(raw);
      for (let r = b[0]; r <= b[1]; r++) {
        for (let c = b[2]; c <= b[3]; c++) {
          if (!this.hiddenCols.has(this.columns[c]?.name ?? "")) {
            edits.push([r, c, v]);
          }
        }
      }
    } else {
      for (let dr = 0; dr < grid.length; dr++) {
        const targetR = startR + dr;
        while (targetR >= this.totalDisplayRows()) {
          this.insertedRows.push(this.columns.map(() => "Null" as CellValue));
        }
        const isNewRow = targetR >= this.totalLoaded;
        for (let dc = 0; dc < grid[dr].length; dc++) {
          const targetC = visCols[startVisIdx + dc];
          if (targetC === undefined || targetC >= this.columns.length) break;
          const col = this.columns[targetC];
          // Auto-null auto-increment PK when pasting a full row into a new `+` row!
          if (isNewRow && isFullRowPaste && col.is_primary_key && col.is_auto_increment) {
            edits.push([targetR, targetC, "Null"]);
          } else {
            const raw = grid[dr][dc];
            edits.push([targetR, targetC, raw === "NULL" ? "Null" : makeCellText(raw)]);
          }
        }
      }
    }
    const n = this.applyBatchCellEdits(edits);
    if (n > 0) {
      const onNew = startR >= this.totalLoaded;
      const hasAutoPk = this.columns.some((c) => c.is_primary_key && c.is_auto_increment);
      this.cb.onStatus(
        onNew && isFullRowPaste && hasAutoPk
          ? `已粘贴 ${n} 个单元格到新增行（自增主键已自动置空以生成新 ID，按 Ctrl+S 保存）`
          : `已粘贴 ${n} 个单元格（按 Ctrl+S 合并为批量 SQL 写入）`
      );
    }
  }

  private syncFormulaBar() {
    if (!this.coordEl || !this.fxInputEl) return;
    const b = this.selectionBounds();
    if (!b) {
      this.coordEl.textContent = "—";
      this.fxInputEl.value = "";
      if (this.drawerTextareaEl) this.drawerTextareaEl.value = "";
      return;
    }
    const [r0, r1, c0, c1] = b;
    this.coordEl.textContent =
      r0 === r1 && c0 === c1 ? `R${r0 + 1}C${c0 + 1}` : `R${r0 + 1}:${r1 + 1} C${c0 + 1}:${c1 + 1}`;
    const focusCell = this.getCell(this.selection!.focus.row, this.selection!.focus.col);
    const txt = cellText(focusCell);
    this.fxInputEl.value = cellIsBytes(focusCell) ? cellDisplay(focusCell) : txt;
    this.fxInputEl.readOnly = cellIsBytes(focusCell);
    if (this.drawerTextareaEl) {
      if (this.drawerMode === "hex" || cellIsBytes(focusCell)) {
        this.drawerTextareaEl.readOnly = true;
        this.drawerTextareaEl.value = cellIsBytes(focusCell)
          ? formatHexDumpFromHex(cellBytesHex(focusCell))
          : formatHexDumpFromText(txt);
      } else if (this.drawerMode === "json") {
        this.drawerTextareaEl.readOnly = false;
        try {
          this.drawerTextareaEl.value = txt.trim() ? JSON.stringify(JSON.parse(txt), null, 2) : "";
        } catch {
          this.drawerTextareaEl.value = txt;
        }
      } else {
        this.drawerTextareaEl.readOnly = false;
        this.drawerTextareaEl.value = txt;
      }
    }
  }

  private hasRowKey(): boolean {
    if (this.columns.some(c => c.is_primary_key)) return true;
    this.cb.onStatus("未识别到主键，无法唯一定位记录。表格仅支持查询和新增。", true);
    return false;
  }

  private buildChangeSet(): BatchChangeSet | null {
    const targets = new Set(this.deletedRows);
    for (const key of this.dirtyCells.keys()) targets.add(Number(key.split(":")[0]));
    for (const r of targets) {
      if (this.rowCache.get(r)?.length !== this.columns.length) {
        this.cb.onStatus(`第 ${r + 1} 行尚未完整加载，无法定位原记录，请加载后重试`, true);
        return null;
      }
    }
    const pkIndices = this.columns
      .map((c, i) => (c.is_primary_key ? i : -1))
      .filter((i) => i >= 0);
    if (targets.size && !this.hasRowKey()) return null;
    for (const r of targets) {
      if (pkIndices.some(ci => cellIsNull(this.rowCache.get(r)![ci]))) {
        this.cb.onStatus("原记录主键包含 NULL，无法唯一定位记录", true);
        return null;
      }
    }

    const rowPk = (r: number): [string, CellValue][] =>
      [...pkIndices].sort((a,b) => (this.source[a] ?? a) - (this.source[b] ?? b))
        .map((ci) => [this.columns[ci].name, this.rowCache.get(r)![ci]]);

    const byRow = new Map<number, Record<string, CellValue>>();
    for (const [k, val] of this.dirtyCells.entries()) {
      const [rs, cs] = k.split(":");
      const r = Number(rs);
      const c = Number(cs);
      if (this.deletedRows.has(r)) continue;
      if (!byRow.has(r)) byRow.set(r, Object.create(null));
      byRow.get(r)![this.columns[c].name] = val;
    }

    const updates: RowUpdateEntry[] = [];
    for (const [r, changes] of byRow.entries()) {
      updates.push({ pk_values: rowPk(r), changes });
    }
    const deletes: [string, CellValue][][] = Array.from(this.deletedRows).map((r) => rowPk(r));

    return {
      schema: this.schema,
      table: this.table,
      columns: this.original(this.columns),
      updates,
      inserts: this.insertedRows.map(row => this.original(row)),
      deletes,
    };
  }

  private rowIdentityKey(r: number): string {
    const pkIndices = this.columns
      .map((c, i) => (c.is_primary_key ? i : -1))
      .filter((i) => i >= 0);
    if (pkIndices.length === 0) return `#${r}`;
    const row = this.rowCache.get(r);
    return JSON.stringify(pkIndices.map(ci => row?.[ci]));
  }

  saveFromShortcut() {
    if (this.editingCell) {
      this.commitInlineEdit();
    }
    if (this.pendingCount() > 0) {
      void this.commitBatchToDb();
    }
  }

  private refreshSavedRows(patch: [number, CellValue[]][]) {
    // Ignore late slices from before COMMIT. Future slices read the patched Rust cache.
    this.pageVersion++;
    this.fetchingSlices.clear();
    this.savedCells = new Set(this.dirtyCells.keys());
    this.resetEdits();
    this.rowsLayerEl?.querySelectorAll(".tv-cell.saved").forEach(el => el.classList.remove("saved"));
    const visible = this.visibleColIndices();
    const width = 44 + visible.reduce((w, i) => w + (this.colWidths[i] ?? 120), 0);
    const bounds = this.selectionBounds();
    for (const [r, row] of patch) {
      this.rowCache.set(r, this.project(row));
      const old = this.renderedRowEls.get(r);
      if (!old || !this.mounted) continue;
      const next = this.buildRowElement(r, visible, width, this.cb.getCellAlign(), bounds);
      old.replaceWith(next);
      this.renderedRowEls.set(r, next);
    }
    this.syncFormulaBar();
    if (this.mounted && this.streamingPaged) this.renderVisibleRows(false);
    this.renderFooter();
  }

  async commitBatchToDb(forceOverwrite = false) {
    if (this.busy) return;
    this.commitInlineEdit();
    const cfg = this.cb.getConn();
    if (!cfg) return;
    if (this.pendingCount() === 0) return;

    const changes = this.buildChangeSet();
    if (!changes) return;
    const dirtyList: [number, number, CellValue][] = [];
    // Snapshot row identities + edited column indices so saved dashed borders persist after reload!
    const savedByRowId = new Map<string, number[]>();
    const savedByRowIdx = new Map<number, number[]>();
    for (const [k, v] of this.dirtyCells.entries()) {
      const [rs, cs] = k.split(":");
      const r = Number(rs);
      const c = Number(cs);
      dirtyList.push([r, this.source[c] ?? c, v]);
      if (!this.deletedRows.has(r)) {
        const idKey = this.rowIdentityKey(r);
        if (!savedByRowId.has(idKey)) savedByRowId.set(idKey, []);
        savedByRowId.get(idKey)!.push(c);
        if (!savedByRowIdx.has(r)) savedByRowIdx.set(r, []);
        savedByRowIdx.get(r)!.push(c);
      }
    }

    let committed = false;
    try {
      this.saving = true;
      this.syncBusy();
      const resp = await invoke<BatchApplyResponse>("apply_table_batch", {
        tabId: this.tabId,
        cfg,
        database: this.database,
        changes,
        deletedRowIndices: Array.from(this.deletedRows),
        dirtyCellsList: dirtyList,
        forceOverwrite,
      });
      committed = true;
      if (resp.refreshed_rows?.length && resp.refreshed_rows.length === changes.updates.length &&
          !changes.inserts.length && !changes.deletes.length) {
        this.refreshSavedRows(resp.refreshed_rows);
        this.cb.onBatchCommitted(resp, this.schema, this.table);
        return;
      }
      this.clearPendingEdits();
      this.cb.onBatchCommitted(resp, this.schema, this.table);
      this.saving = false;
      await this.reload(false, true);
      if (this.lastError) {
        this.cb.onStatus(`写入已成功，刷新失败，请手动刷新：${this.lastError}`, true);
        return;
      }

      // Highlight just-saved cells with emerald dashed borders!
      this.savedCells.clear();
      const hasPk = this.columns.some((c) => c.is_primary_key);
      for (const r of this.rowCache.keys()) {
        const cols = hasPk ? savedByRowId.get(this.rowIdentityKey(r)) : savedByRowIdx.get(r);
        if (cols) {
          for (const c of cols) this.savedCells.add(`${r}:${c}`);
        }
      }
      this.renderVisibleRows();
      this.renderFooter();
    } catch (err) {
      const msg = String(err);
      if (!committed && !forceOverwrite && msg.includes("并发冲突")) {
        this.saving = false;
        this.syncBusy();
        this.openConflictModal(msg);
        this.cb.onStatus("检测到字段并发冲突，未提交本批次，请在弹窗中选择处理方式", true);
        return;
      }
      this.cb.onStatus(committed ? `已写入，界面更新失败，请刷新：${msg}` : `批量写入失败: ${msg}`, true);
    } finally {
      this.saving = false;
      this.syncBusy();
    }
  }

  private openConflictModal(conflictMsg: string) {
    const lines = conflictMsg.split(/\r?\n/).filter((l) => l.trim().length > 0);
    const headline = lines[0] ?? "并发冲突：检测到目标字段已被其他会话修改。";
    const details = lines.slice(1);
    const backdrop = document.createElement("div");
    backdrop.className = "nc-backdrop";
    backdrop.innerHTML = `
      <div class="nc-modal" style="width:580px;max-width:92vw">
        <div class="nc-modal-head">
          <span style="color:var(--danger);font-weight:600">⚠ 检测到字段并发冲突</span>
          <button class="nc-icon-btn" data-x>✕</button>
        </div>
        <div class="nc-modal-body" style="display:flex;flex-direction:column;gap:10px">
          <div style="font-size:12.5px;color:var(--text-primary);line-height:1.5">${escapeHtml(headline)}</div>
          ${
            details.length > 0
              ? `<pre class="nc-ddl-pre" style="max-height:240px;overflow:auto;white-space:pre-wrap;word-break:break-all;margin:0">${escapeHtml(details.join("\n"))}</pre>`
              : ""
          }
          <div style="font-size:11.5px;color:var(--text-muted);line-height:1.5">
            • 仅校验您实际修改的列（无关列的后台更新已自动忽略）；<br/>
            • 可选择保留当前修改、放弃修改并刷新最新数据，或强制以您的修改覆盖库中当前值。
          </div>
        </div>
        <div class="nc-modal-foot" style="display:flex;justify-content:space-between;align-items:center;gap:8px">
          <button class="btn" data-discard-refresh>放弃修改并刷新</button>
          <div style="display:flex;gap:8px">
            <button class="btn" data-x>关闭（保留修改）</button>
            <button class="btn btn-danger" data-force>强制覆盖提交</button>
          </div>
        </div>
      </div>
    `;
    const close = () => backdrop.remove();
    backdrop.querySelectorAll("[data-x]").forEach((el) => ((el as HTMLElement).onclick = close));
    (backdrop.querySelector("[data-discard-refresh]") as HTMLElement).onclick = () => {
      close();
      this.clearPendingEdits();
      void this.reload(false, true);
    };
    (backdrop.querySelector("[data-force]") as HTMLElement).onclick = () => {
      close();
      void this.commitBatchToDb(true);
    };
    document.body.appendChild(backdrop);
  }

  private renderFooter() {
    const pending = this.pendingCount();
    const totalPages = Math.max(1, Math.ceil(Math.max(1, this.totalCount) / this.pageSize));
    const b = this.selectionBounds();
    const selTxt = b
      ? `已选 ${b[1] - b[0] + 1} 行 ${b[3] - b[2] + 1} 列 (${(b[1] - b[0] + 1) * (b[3] - b[2] + 1)} 格)`
      : "";

    // Top CRUD Action Bar (swapped to top right above table header!)
    if (this.actionBarEl) {
      this.actionBarEl.innerHTML = `
        <button class="btn btn-sm" data-f="add" title="新增一行">${ICONS.plus}</button>
        <button class="btn btn-sm btn-danger" data-f="del" title="标记删除选中行">${ICONS.minus}</button>
        <button class="btn btn-sm ${pending > 0 ? "btn-success" : ""}" data-f="save" ${pending === 0 ? "disabled" : ""} title="真批量 SQL 提交全部修改 (Ctrl+S)">${ICONS.check} 保存${pending > 0 ? ` (${pending})` : ""}</button>
        <button class="btn btn-sm btn-danger" data-f="discard" ${pending === 0 ? "disabled" : ""} title="放弃全部未保存修改">×</button>
        <button class="btn btn-sm" data-f="refresh" title="重新读取表结构与当前页数据">↻ 刷新</button>
        <span class="nc-vsep"></span>
        <span style="color:var(--text-muted);font-size:11.5px">${selTxt}</span>
        ${this.savedCells.size > 0 && pending === 0 ? `<span style="margin-left:auto;font-size:11.5px;color:var(--success)">✓ 刚保存 ${this.savedCells.size} 格（绿色虚线标识）</span>` : ""}
      `;
      this.actionBarEl.querySelectorAll("button").forEach((btn) => {
        btn.onclick = () => {
          if (this.busy) return;
          const f = btn.dataset.f;
          if (f === "add") {
            const newRow = this.columns.map(() => "Null" as CellValue);
            this.insertedRows.push(newRow);
            const r = this.totalDisplayRows() - 1;
            const firstVis = this.visibleColIndices()[0] ?? 0;
            this.selection = { anchor: { row: r, col: firstVis }, focus: { row: r, col: firstVis } };
            this.renderVisibleRows();
            this.renderFooter();
            if (this.viewportEl) this.viewportEl.scrollTop = this.viewportEl.scrollHeight;
          } else if (f === "del") {
            const sb = this.selectionBounds();
            if (!sb) return;
            if (sb[0] < this.totalLoaded && !this.hasRowKey()) return;
            const insToRm: number[] = [];
            for (let r = sb[0]; r <= sb[1]; r++) {
              if (r < this.totalLoaded) {
                if (this.deletedRows.has(r)) this.deletedRows.delete(r);
                else this.deletedRows.add(r);
              } else {
                insToRm.push(r - this.totalLoaded);
              }
            }
            insToRm.sort((a, b) => b - a).forEach((idx) => this.insertedRows.splice(idx, 1));
            const maxR = this.totalDisplayRows() - 1;
            if (maxR < 0) {
              this.selection = null;
            } else if (this.selection) {
              this.selection = {
                anchor: { row: Math.min(this.selection.anchor.row, maxR), col: this.selection.anchor.col },
                focus: { row: Math.min(this.selection.focus.row, maxR), col: this.selection.focus.col },
              };
            }
            this.syncFormulaBar();
            this.renderVisibleRows();
            this.renderFooter();
          } else if (f === "save") {
            void this.commitBatchToDb();
          } else if (f === "discard") {
            this.clearPendingEdits();
          } else if (f === "refresh") {
            void this.reload(true, true);
          }
        };
      });
    }

    // Bottom Right Pagination Controls (left side persistently hosts the fx Formula Bar!)
    if (this.pageRightEl) {
      this.pageRightEl.innerHTML = `
        <button class="btn btn-sm btn-ghost" data-f="first" ${this.page <= 1 ? "disabled" : ""}>|&lt;</button>
        <button class="btn btn-sm btn-ghost" data-f="prev" ${this.page <= 1 ? "disabled" : ""}>&lt;</button>
        <span style="font-size:11.5px">第 ${this.page} / ${totalPages} 页</span>
        <button class="btn btn-sm btn-ghost" data-f="next" ${this.page >= totalPages ? "disabled" : ""}>&gt;</button>
        <button class="btn btn-sm btn-ghost" data-f="last" ${this.page >= totalPages ? "disabled" : ""}>&gt;|</button>
        <input class="tv-psize-input" data-f="psize" value="${this.pageSize}" title="支持自定义输入 500 ~ 500,000 条/页，按 Enter 生效" />
        <button class="btn btn-sm" data-f="psize-pop" title="快捷选择 500 / 1000 / 2000 / 5000 条/页">条/页</button>
        <span style="color:var(--text-muted);font-size:11.5px">共 ${fmtNum(this.totalCount)} 条 · ${this.lastElapsedMs} ms</span>
      `;
      this.pageRightEl.querySelectorAll("button").forEach((btn) => {
        btn.onclick = () => {
          const f = btn.dataset.f;
          if (f === "psize-pop") return this.openPageSizeMenu(btn);
          const target = f === "first" ? 1 : f === "prev" ? this.page - 1
            : f === "next" ? this.page + 1 : totalPages;
          void this.reload(false, false, () => {
            this.page = Math.max(1, Math.min(totalPages, target));
          });
        };
      });

      const psInput = this.pageRightEl.querySelector<HTMLInputElement>('[data-f="psize"]');
      if (psInput) {
        const commitPs = () => {
          const raw = psInput.value.trim();
          const parsed = Number(raw);
          if (/^[0-9]+$/.test(raw) && Number.isSafeInteger(parsed) && parsed > 0) {
            const clamped = Math.max(500, Math.min(500_000, parsed));
            if (clamped !== this.pageSize) {
              void this.reload(false, false, () => {
                this.pageSize = clamped;
                this.page = 1;
              });
              return;
            }
          }
          psInput.value = String(this.pageSize);
        };
        psInput.onkeydown = (e) => {
          if (e.key === "Enter") commitPs();
        };
        psInput.onblur = commitPs;
      }
    }
  }

  private updateLoadingOverlay() {
    if (!this.loadingEl) return;
    if (!this.loading) {
      this.loadingEl.style.display = "none";
      return;
    }
    this.loadingEl.style.display = "flex";
    const elapsedSec = Math.max(0.01, (performance.now() - this.loadStartedAt) / 1000);
    const hasProgress = this.loadTarget > 0 && this.loadLoaded > 0;
    const pct = hasProgress ? Math.min(100, Math.round((this.loadLoaded / this.loadTarget) * 100)) : 0;
    const speed = hasProgress ? Math.round(this.loadLoaded / elapsedSec) : 0;

    this.loadingEl.innerHTML = `
      <div class="tv-loading-card">
        <div style="display:flex;align-items:center;gap:10px;font-size:13.5px">
          <span class="nc-spinner"></span>
          <span>${escapeHtml(this.loadStage)}</span>
        </div>
        <div class="tv-progress-track">
          <div class="tv-progress-fill ${hasProgress ? "" : "indet"}" style="${hasProgress ? `width:${pct}%` : ""}"></div>
        </div>
        <div style="display:flex;justify-content:space-between;font-size:11.5px;color:var(--text-muted)">
          <span>${hasProgress ? `已加载 ${fmtNum(this.loadLoaded)} / ${fmtNum(this.loadTarget)} 条 (${pct}%)` : `每页 ${fmtNum(this.pageSize)} 条 · ${escapeHtml(this.table)}`}</span>
          <span>${elapsedSec.toFixed(1)}s${speed > 0 ? ` · ${fmtNum(speed)} 条/秒` : ""}</span>
        </div>
      </div>
    `;
  }

  private openPageSizeMenu(anchor: HTMLElement) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const rect = anchor.getBoundingClientRect();
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    menu.style.minWidth = "112px";
    for (const sz of [...new Set([500, 1000, 2000, 5000, this.pageSize])].sort((a, b) => a - b)) {
      const btn = document.createElement("button");
      btn.className = `nc-popup-item centered${this.pageSize === sz ? " active" : ""}`;
      btn.textContent = `${sz} 条/页`;
      btn.onclick = () => {
        menu.remove();
        void this.reload(false, false, () => {
          this.pageSize = sz;
          this.page = 1;
        });
      };
      menu.appendChild(btn);
    }
    document.body.appendChild(menu);
    const mw = menu.offsetWidth;
    const mh = menu.offsetHeight;
    menu.style.left = `${Math.max(8, Math.round(rect.left + rect.width / 2 - mw / 2))}px`;
    menu.style.top = `${Math.max(8, Math.round(rect.top - mh - 6))}px`;
    const dismiss = (ev: MouseEvent) => {
      if (!menu.contains(ev.target as Node) && ev.target !== anchor) {
        menu.remove();
        window.removeEventListener("mousedown", dismiss);
      }
    };
    setTimeout(() => window.addEventListener("mousedown", dismiss), 0);
  }

  private openColumnPicker(anchor: HTMLElement) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const rect = anchor.getBoundingClientRect();
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    menu.style.cssText = "width:240px;max-height:360px;display:flex;flex-direction:column;gap:6px;padding:8px";

    const filterIn = document.createElement("input");
    filterIn.placeholder = "筛选列名...";
    filterIn.style.cssText = "height:24px;border:1px solid var(--border);border-radius:5px;padding:0 7px;background:var(--bg-chrome)";
    const acts = document.createElement("div");
    acts.style.cssText = "display:flex;gap:5px";
    const showAll = document.createElement("button");
    showAll.className = "btn btn-sm";
    showAll.style.flex = "1";
    showAll.textContent = "全部显示";
    const list = document.createElement("div");
    list.style.cssText = "overflow-y:auto;max-height:260px;display:flex;flex-direction:column;gap:2px";

    const renderList = () => {
      const q = filterIn.value.trim().toLowerCase();
      list.innerHTML = "";
      for (const col of this.columns) {
        if (q && !col.name.toLowerCase().includes(q) && !col.comment.toLowerCase().includes(q)) continue;
        const lbl = document.createElement("label");
        lbl.style.cssText = "display:flex;align-items:center;gap:6px;padding:3px 6px;border-radius:4px;cursor:pointer;font-size:12px";
        const chk = document.createElement("input");
        chk.type = "checkbox";
        chk.checked = !this.hiddenCols.has(col.name);
        chk.onchange = () => {
          if (chk.checked) this.hiddenCols.delete(col.name);
          else if (this.columns.length - this.hiddenCols.size > 1) this.hiddenCols.add(col.name);
          else {
            chk.checked = true;
            return;
          }
          this.cb.onHiddenColsChanged(Array.from(this.hiddenCols));
          this.renderGridHeader();
          this.renderVisibleRows();
        };
        const sp = document.createElement("span");
        sp.textContent = col.comment ? `${col.name} (${col.comment})` : col.name;
        sp.style.cssText = "overflow:hidden;text-overflow:ellipsis;white-space:nowrap";
        lbl.append(chk, sp);
        list.appendChild(lbl);
      }
    };
    showAll.onclick = () => {
      this.hiddenCols.clear();
      this.cb.onHiddenColsChanged([]);
      renderList();
      this.renderGridHeader();
      this.renderVisibleRows();
    };
    filterIn.oninput = renderList;
    acts.appendChild(showAll);
    menu.append(filterIn, acts, list);
    renderList();

    document.body.appendChild(menu);
    menu.style.left = `${Math.max(8, Math.min(window.innerWidth - 250, rect.left))}px`;
    menu.style.top = `${rect.bottom + 4}px`;
    const dismiss = (ev: MouseEvent) => {
      if (!menu.contains(ev.target as Node) && ev.target !== anchor) {
        menu.remove();
        window.removeEventListener("mousedown", dismiss);
      }
    };
    setTimeout(() => window.addEventListener("mousedown", dismiss), 0);
  }

  private columnMoveItems(ci: number): [string, () => void][] {
    const visible = this.visibleColIndices();
    const pos = visible.indexOf(ci);
    const items: [string, () => void][] = [];
    if (pos > 0) items.push(["向左移动一列", () => this.reorder(ci, visible[pos - 1])]);
    if (pos + 1 < visible.length) items.push(["向右移动一列", () => this.reorder(ci, visible[pos + 1])]);
    return items;
  }

  private openHeaderContextMenu(x: number, y: number, ci: number, col: ColumnInfo) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    const items: [string, () => void][] = [
      [this.frozen === ci+1 ? "取消冻结" : "冻结至此列", () => {
        this.frozen = this.frozen === ci+1 ? 0 : ci+1;
        this.rememberLayout();
        this.renderFull();
      }],
      ...this.columnMoveItems(ci),
      ["选中整列", () => this.selectColumnRange(ci, ci)],
      ["升序排列 (ASC ↑)", () => void this.reload(false, false, () => { this.sortCol = col.name; this.sortDesc = false; this.page = 1; })],
      ["降序排列 (DESC ↓)", () => void this.reload(false, false, () => { this.sortCol = col.name; this.sortDesc = true; this.page = 1; })],
      ["自适应当前列宽", () => this.autoFitColumn(ci)],
      ["隐藏当前列", () => {
        if (this.columns.length - this.hiddenCols.size <= 1) return;
        this.hiddenCols.add(col.name);
        this.cb.onHiddenColsChanged(Array.from(this.hiddenCols));
        this.renderGridHeader();
        this.renderVisibleRows();
      }],
    ];
    for (const [label, fn] of items) {
      const b = document.createElement("button");
      b.className = "nc-popup-item";
      b.textContent = label;
      b.onclick = () => { menu.remove(); fn(); };
      menu.appendChild(b);
    }
    document.body.appendChild(menu);
    menu.style.left = `${Math.min(window.innerWidth - 170, x)}px`;
    menu.style.top = `${Math.min(window.innerHeight - 160, y)}px`;
    const dismiss = (ev: MouseEvent) => {
      if (!menu.contains(ev.target as Node)) { menu.remove(); window.removeEventListener("mousedown", dismiss); }
    };
    setTimeout(() => window.addEventListener("mousedown", dismiss), 0);
  }

  private openCellContextMenu(x: number, y: number, r: number, c: number) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    const items: [string, () => void, boolean?][] = [
      ["复制选中单元格 (Ctrl+C)", () => void this.copySelectionToClipboard()],
      ["粘贴 (Ctrl+V)", () => void navigator.clipboard.readText().then((t) => this.pasteTsvText(t))],
      ["复制整行", () => {
        const vis = this.visibleColIndices();
        this.selection = { anchor: { row: r, col: vis[0] }, focus: { row: r, col: vis[vis.length - 1] } };
        this.renderVisibleRows();
        void this.copySelectionToClipboard();
      }],
      ["复制为 INSERT SQL", () => {
        const kind = this.cb.getConn()?.kind ?? "Postgres";
        const q = (id: string) =>
          kind === "MySql" ? `\`${id.replace(/`/g, "``")}\`` : `"${id.replace(/"/g, '""')}"`;
        const tblRef =
          kind === "Sqlite"
            ? q(this.table)
            : kind === "MySql"
              ? `${q(this.database || this.schema)}.${q(this.table)}`
              : `${q(this.schema)}.${q(this.table)}`;
        const cols = this.columns.map((col) => q(col.name)).join(", ");
        const vals = this.columns
          .map((_, ci) => {
            const v = this.getCell(r, ci);
            return cellIsNull(v) ? "NULL" : `'${cellText(v).replace(/'/g, "''")}'`;
          })
          .join(", ");
        void navigator.clipboard.writeText(`INSERT INTO ${tblRef} (${cols}) VALUES (${vals});`);
        this.cb.onStatus("已复制当前行为 INSERT SQL");
      }],
      ["设为 NULL (Delete)", () => this.applyFormulaValue("Null")],
      ["向下填充 (Ctrl+D)", () => this.fillDownSelection()],
      ["新增一行", () => {
        this.insertedRows.push(this.columns.map(() => "Null" as CellValue));
        this.renderVisibleRows();
        this.renderFooter();
      }],
      ["标记删除选中行", () => {
        const b = this.selectionBounds();
        if (!b || !this.hasRowKey()) return;
        for (let row = b[0]; row <= b[1]; row++) {
          if (row < this.totalLoaded) this.deletedRows.add(row);
        }
        this.renderVisibleRows();
        this.renderFooter();
      }, true],
    ];
    for (const [label, fn, isDanger] of items) {
      const b = document.createElement("button");
      b.className = `nc-popup-item${isDanger ? " danger" : ""}`;
      b.textContent = label;
      b.onclick = () => { menu.remove(); fn(); };
      menu.appendChild(b);
    }
    document.body.appendChild(menu);
    menu.style.left = `${Math.min(window.innerWidth - 190, x)}px`;
    menu.style.top = `${Math.min(window.innerHeight - 250, y)}px`;
    const dismiss = (ev: MouseEvent) => {
      if (!menu.contains(ev.target as Node)) { menu.remove(); window.removeEventListener("mousedown", dismiss); }
    };
    setTimeout(() => window.addEventListener("mousedown", dismiss), 0);
  }

  private async handleImport() {
    if (this.columns.length === 0) return;
    try {
      if (this.busy) return;
      this.importing = true;
      this.syncBusy();
      const rows = await invoke<CellValue[][] | null>("import_table_file", { columns: this.columns });
      if (!rows || rows.length === 0) return;
      for (const r of rows) this.insertedRows.push(r);
      this.renderVisibleRows();
      this.renderFooter();
      this.cb.onStatus(`已载入 ${rows.length} 行待导入数据（绿色高亮），请按 Ctrl+S 批量写入数据库`);
    } catch (err) {
      this.cb.onStatus(`导入失败: ${err}`, true);
    } finally {
      this.importing = false;
      this.syncBusy();
    }
  }

  private async openBatchPreviewModal() {
    const cfg = this.cb.getConn();
    if (!cfg) return;
    this.commitInlineEdit();
    const changes = this.buildChangeSet();
    if (!changes) return;
    try {
      const plan = await invoke<CompiledBatchPlan>("preview_batch_sql", { dbKind: cfg.kind, changes });
      const backdrop = document.createElement("div");
      backdrop.className = "nc-backdrop";
      backdrop.innerHTML = `
        <div class="nc-modal" style="width:680px">
          <div class="nc-modal-head">
            <span>真批量 SQL 预览（${plan.naive_statement_count} 行修改 → 合并为 ${plan.batch_statement_count} 条 SQL）</span>
            <button class="nc-icon-btn" data-x>✕</button>
          </div>
          <div class="nc-modal-body">
            <pre class="nc-ddl-pre" style="max-height:380px;overflow:auto">${escapeHtml(plan.statements.join("\n\n") || "-- 当前无待提交修改")}</pre>
          </div>
          <div class="nc-modal-foot">
            <button class="btn" data-copy>复制 SQL</button>
            <div style="display:flex;gap:8px">
              <button class="btn" data-x>关闭</button>
              <button class="btn btn-primary" data-commit ${plan.statements.length === 0 ? "disabled" : ""}>立即事务提交</button>
            </div>
          </div>
        </div>
      `;
      backdrop.querySelectorAll("[data-x]").forEach((el) => ((el as HTMLElement).onclick = () => backdrop.remove()));
      (backdrop.querySelector("[data-copy]") as HTMLElement).onclick = () => {
        void navigator.clipboard.writeText(plan.statements.join("\n\n"));
        this.cb.onStatus("已复制批量 SQL");
      };
      (backdrop.querySelector("[data-commit]") as HTMLElement).onclick = () => {
        backdrop.remove();
        void this.commitBatchToDb();
      };
      document.body.appendChild(backdrop);
    } catch (err) {
      this.cb.onStatus(`生成批量 SQL 失败: ${err}`, true);
    }
  }

  private openExportWizard() {
    const cfg = this.cb.getConn();
    if (!cfg || this.columns.length === 0) return;
    const selB = this.selectionBounds();
    const selectedCols = new Set<number>(this.visibleColIndices());

    const backdrop = document.createElement("div");
    backdrop.className = "nc-backdrop";
    backdrop.innerHTML = `
      <div class="nc-modal" style="width:560px">
        <div class="nc-modal-head">
          <span>导出向导 — ${escapeHtml(this.table)}</span>
          <button class="nc-icon-btn" data-x>✕</button>
        </div>
        <div class="nc-modal-body" style="display:flex;flex-direction:column;gap:12px">
          <div class="nc-form-grid">
            <span>导出格式:</span>
            <select data-f="fmt">
              <option value="xlsx">Excel 工作簿 (.xlsx)</option>
              <option value="csv">CSV 逗号分隔 (.csv)</option>
              <option value="json">JSON 数组 (.json)</option>
              <option value="sql">SQL INSERT 脚本 (.sql)</option>
            </select>
            <span>导出范围:</span>
            <select data-f="scope">
              <option value="all">当前页全部 (${fmtNum(this.totalDisplayRows())} 行)</option>
              ${selB ? `<option value="sel">仅已选行 (第 ${selB[0] + 1}~${selB[1] + 1} 行，共 ${selB[1] - selB[0] + 1} 行)</option>` : ""}
              <option value="range">自定义行范围</option>
            </select>
            <span>表头模式:</span>
            <select data-f="hmode">
              <option value="name">仅字段名</option>
              <option value="comment">仅字段注释</option>
              <option value="both">字段名 + 注释</option>
              <option value="none">无表头</option>
            </select>
            <span>高级选项:</span>
            <div style="display:flex;gap:12px;align-items:center;flex-wrap:wrap">
              <label><input type="checkbox" data-f="bom" checked /> CSV UTF-8 BOM</label>
              <label><input type="checkbox" data-f="pretty" checked /> JSON 格式化</label>
              <label><input type="checkbox" data-f="nullempty" checked /> NULL 导出为空</label>
            </div>
          </div>
          <div data-range-row style="display:none;gap:8px;align-items:center">
            <span>起始行:</span><input data-f="rs" value="1" style="width:80px;height:26px;border:1px solid var(--border);border-radius:5px;padding:0 6px" />
            <span>结束行:</span><input data-f="re" value="${Math.min(100, this.totalDisplayRows())}" style="width:80px;height:26px;border:1px solid var(--border);border-radius:5px;padding:0 6px" />
          </div>
          <div>
            <div style="display:flex;justify-content:space-between;margin-bottom:6px;font-size:12px;color:var(--text-secondary)">
              <span data-col-cnt>选择导出列 (${selectedCols.size}/${this.columns.length})</span>
              <span style="display:flex;gap:6px">
                <button class="btn btn-sm" data-col-all>全选</button>
                <button class="btn btn-sm" data-col-vis>仅当前可见列</button>
              </span>
            </div>
            <div data-cols-box style="max-height:150px;overflow-y:auto;border:1px solid var(--border);border-radius:6px;padding:6px;display:grid;grid-template-columns:1fr 1fr;gap:4px"></div>
          </div>
        </div>
        <div class="nc-modal-foot">
          <span style="font-size:11.5px;color:var(--text-muted)">纯 Rust 原生生成 .xlsx，直接写入本地磁盘</span>
          <div style="display:flex;gap:8px">
            <button class="btn" data-x>取消</button>
            <button class="btn btn-primary" data-go>选择保存位置并导出</button>
          </div>
        </div>
      </div>
    `;

    const colsBox = backdrop.querySelector("[data-cols-box]")!;
    const colCntEl = backdrop.querySelector("[data-col-cnt]")!;
    const syncColCnt = () => {
      colCntEl.textContent = `选择导出列 (${selectedCols.size}/${this.columns.length})`;
    };
    const renderCols = () => {
      colsBox.innerHTML = "";
      this.columns.forEach((col, ci) => {
        const lbl = document.createElement("label");
        lbl.style.cssText = "display:flex;align-items:center;gap:5px;font-size:12px;cursor:pointer";
        const chk = document.createElement("input");
        chk.type = "checkbox";
        chk.checked = selectedCols.has(ci);
        chk.onchange = () => {
          if (chk.checked) selectedCols.add(ci);
          else selectedCols.delete(ci);
          syncColCnt();
        };
        lbl.append(chk, document.createTextNode(col.comment ? `${col.name} (${col.comment})` : col.name));
        colsBox.appendChild(lbl);
      });
      syncColCnt();
    };
    renderCols();

    const scopeSel = backdrop.querySelector<HTMLSelectElement>('[data-f="scope"]')!;
    const rangeRow = backdrop.querySelector<HTMLElement>("[data-range-row]")!;
    scopeSel.onchange = () => {
      rangeRow.style.display = scopeSel.value === "range" ? "flex" : "none";
    };
    (backdrop.querySelector("[data-col-all]") as HTMLElement).onclick = () => {
      this.columns.forEach((_, i) => selectedCols.add(i));
      renderCols();
    };
    (backdrop.querySelector("[data-col-vis]") as HTMLElement).onclick = () => {
      selectedCols.clear();
      this.visibleColIndices().forEach((i) => selectedCols.add(i));
      renderCols();
    };
    backdrop.querySelectorAll("[data-x]").forEach((el) => ((el as HTMLElement).onclick = () => backdrop.remove()));
    (backdrop.querySelector("[data-go]") as HTMLElement).onclick = async () => {
      const colIndices = Array.from(selectedCols).sort((a, b) => a - b);
      if (colIndices.length === 0) {
        this.cb.onStatus("请至少选择 1 列导出", true);
        return;
      }
      let rowIndices: number[] | null = null;
      if (scopeSel.value === "sel" && selB) {
        rowIndices = [];
        for (let r = selB[0]; r <= selB[1]; r++) rowIndices.push(r);
      } else if (scopeSel.value === "range") {
        const rs = Math.max(1, parseInt((backdrop.querySelector('[data-f="rs"]') as HTMLInputElement).value, 10) || 1) - 1;
        const re = Math.min(this.totalDisplayRows(), parseInt((backdrop.querySelector('[data-f="re"]') as HTMLInputElement).value, 10) || this.totalDisplayRows());
        rowIndices = [];
        for (let r = rs; r < re; r++) rowIndices.push(r);
      }
      const dirtyOverlay: Record<string, CellValue> = {};
      for (const [k, v] of this.dirtyCells.entries()) {
        const [r,c] = k.split(":").map(Number);
        dirtyOverlay[`${r}:${this.source[c] ?? c}`] = v;
      }

      try {
        const msg = await invoke<string | null>("export_table_wizard", {
          args: {
            tab_id: this.tabId,
            db_kind: cfg.kind,
            schema: this.schema,
            table: this.table,
            format: (backdrop.querySelector('[data-f="fmt"]') as HTMLSelectElement).value,
            header_mode: (backdrop.querySelector('[data-f="hmode"]') as HTMLSelectElement).value,
            col_indices: colIndices.map(i => this.source[i] ?? i),
            row_indices: rowIndices,
            dirty_overlay: dirtyOverlay,
            inserted_rows: this.insertedRows.map(row => this.original(row)),
            csv_delimiter: ",",
            csv_bom: (backdrop.querySelector('[data-f="bom"]') as HTMLInputElement).checked,
            json_pretty: (backdrop.querySelector('[data-f="pretty"]') as HTMLInputElement).checked,
            include_null_as_empty: (backdrop.querySelector('[data-f="nullempty"]') as HTMLInputElement).checked,
          },
        });
        backdrop.remove();
        if (msg) this.cb.onStatus(msg);
      } catch (err) {
        this.cb.onStatus(`导出失败: ${err}`, true);
      }
    };
    document.body.appendChild(backdrop);
  }
}
