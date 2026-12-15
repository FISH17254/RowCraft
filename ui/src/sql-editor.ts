import * as monaco from "monaco-editor";
import { invoke } from "@tauri-apps/api/core";
import { ICONS } from "./icons";
import {
  CellHAlign,
  ColumnInfo,
  ConnectionConfig,
  QueryResultSet,
  SqlHistoryItem,
  TableMeta,
  ThemeMode,
  cellDisplay,
  cellIsNull,
} from "./types";

let monacoReady = false;
let completionTables: TableMeta[] = [];
let completionCols: ColumnInfo[] = [];

const SQL_KEYWORDS = [
  "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE",
  "CREATE", "TABLE", "ALTER", "DROP", "INDEX", "JOIN", "LEFT JOIN", "INNER JOIN",
  "RIGHT JOIN", "ON", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET", "DISTINCT",
  "AS", "AND", "OR", "NOT", "IN", "BETWEEN", "LIKE", "ILIKE", "IS NULL", "IS NOT NULL",
  "COUNT", "SUM", "AVG", "MIN", "MAX", "CASE", "WHEN", "THEN", "ELSE", "END", "UNION",
  "WITH", "BEGIN", "COMMIT", "ROLLBACK", "EXPLAIN", "ANALYZE",
];

function ensureMonacoInit() {
  if (monacoReady) return;
  monacoReady = true;
  (self as unknown as { MonacoEnvironment?: unknown }).MonacoEnvironment = {
    getWorker() {
      const blob = new Blob(["self.onmessage = () => {};"], { type: "application/javascript" });
      return new Worker(URL.createObjectURL(blob));
    },
  };

  monaco.languages.registerCompletionItemProvider("sql", {
    triggerCharacters: [".", " "],
    provideCompletionItems(model, position) {
      const word = model.getWordUntilPosition(position);
      const range = {
        startLineNumber: position.lineNumber,
        endLineNumber: position.lineNumber,
        startColumn: word.startColumn,
        endColumn: word.endColumn,
      };
      const suggestions: monaco.languages.CompletionItem[] = [];
      for (const kw of SQL_KEYWORDS) {
        suggestions.push({
          label: kw,
          kind: monaco.languages.CompletionItemKind.Keyword,
          insertText: kw,
          range,
        });
      }
      for (const t of completionTables) {
        suggestions.push({
          label: t.name,
          kind: monaco.languages.CompletionItemKind.Class,
          detail: `${t.kind} (${t.schema})${t.comment ? " · " + t.comment : ""}`,
          insertText: t.name,
          range,
        });
      }
      for (const c of completionCols) {
        suggestions.push({
          label: c.name,
          kind: monaco.languages.CompletionItemKind.Field,
          detail: `${c.data_type}${c.comment ? " · " + c.comment : ""}`,
          insertText: c.name,
          range,
        });
      }
      return { suggestions };
    },
  });
}

export function setSqlAutocompleteContext(tables: TableMeta[], cols: ColumnInfo[]) {
  completionTables = tables;
  completionCols = cols;
}

export interface SqlTabCallbacks {
  getConn: () => ConnectionConfig | undefined;
  getTheme: () => ThemeMode;
  getCellAlign: () => CellHAlign;
  getTables: () => TableMeta[];
  getKnownCols: () => ColumnInfo[];
  getHistory: () => SqlHistoryItem[];
  onRecordHistory: (item: SqlHistoryItem) => void;
  onSaveQuery: (title: string, sql: string) => void;
  onStatus: (msg: string, isErr?: boolean) => void;
}

function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

export class SqlEditorController {
  readonly tabId: string;
  readonly connId: string;
  readonly database: string;
  title: string;
  sql: string;
  running = false;
  results: QueryResultSet[] = [];
  activeResultIdx = 0;
  lastError: string | null = null;
  showHistory = false;

  private cb: SqlTabCallbacks;
  private editor: monaco.editor.IStandaloneCodeEditor | null = null;
  private rootEl: HTMLElement | null = null;
  private resultsEl: HTMLElement | null = null;

  constructor(
    tabId: string,
    connId: string,
    database: string,
    title: string,
    initialSql: string,
    cb: SqlTabCallbacks
  ) {
    this.tabId = tabId;
    this.connId = connId;
    this.database = database;
    this.title = title;
    this.sql = initialSql;
    this.cb = cb;
  }

  setTheme(theme: ThemeMode) {
    monaco.editor.setTheme(theme === "Dark" ? "vs-dark" : "vs");
  }

  mount(container: HTMLElement) {
    ensureMonacoInit();
    setSqlAutocompleteContext(this.cb.getTables(), this.cb.getKnownCols());
    this.rootEl = container;
    container.innerHTML = "";

    const root = document.createElement("div");
    root.className = "sql-root";

    // Toolbar
    const tb = document.createElement("div");
    tb.className = "sql-toolbar";
    tb.innerHTML = `
      <button class="btn btn-sm btn-primary" data-a="run">${ICONS.play} 运行 (Ctrl+Enter / F5)</button>
      <button class="btn btn-sm" data-a="run-sel">运行选中</button>
      <button class="btn btn-sm" data-a="fmt">美化 SQL</button>
      <button class="btn btn-sm" data-a="save">保存查询</button>
      <button class="btn btn-sm" data-a="hist">历史记录</button>
      <span class="nc-vsep"></span>
      <span style="color:var(--text-muted);font-size:11.5px">库: ${escapeHtml(this.database || "default")} · Monaco SQL 引擎（支持表名/字段智能补全）</span>
    `;
    tb.addEventListener("click", (e) => {
      const btn = (e.target as HTMLElement).closest("button");
      if (!btn) return;
      const a = btn.dataset.a;
      if (a === "run") void this.runSql(false);
      else if (a === "run-sel") void this.runSql(true);
      else if (a === "fmt") void this.formatCurrent();
      else if (a === "save") {
        const name = window.prompt("输入保存的查询名称：", this.title);
        if (name && name.trim()) {
          this.title = name.trim();
          this.cb.onSaveQuery(this.title, this.getSql());
        }
      } else if (a === "hist") {
        this.showHistory = !this.showHistory;
        this.renderResults();
      }
    });
    root.appendChild(tb);

    // Monaco container
    const monacoWrap = document.createElement("div");
    monacoWrap.className = "sql-monaco-wrap";
    root.appendChild(monacoWrap);

    // Results pane
    this.resultsEl = document.createElement("div");
    this.resultsEl.className = "sql-results-wrap";
    root.appendChild(this.resultsEl);

    container.appendChild(root);

    this.editor = monaco.editor.create(monacoWrap, {
      value: this.sql,
      language: "sql",
      theme: this.cb.getTheme() === "Dark" ? "vs-dark" : "vs",
      fontFamily: "'Cascadia Code', 'Consolas', 'Microsoft YaHei UI', monospace",
      fontSize: 13,
      lineHeight: 21,
      minimap: { enabled: false },
      automaticLayout: true,
      scrollBeyondLastLine: false,
      wordWrap: "on",
      padding: { top: 8, bottom: 8 },
    });

    this.editor.onDidChangeModelContent(() => {
      this.sql = this.editor?.getValue() ?? "";
    });
    this.editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.Enter, () => {
      void this.runSql(false);
    });
    this.editor.addCommand(monaco.KeyCode.F5, () => {
      void this.runSql(false);
    });

    this.renderResults();
  }

  unmount() {
    if (this.editor) {
      this.sql = this.editor.getValue();
      this.editor.dispose();
      this.editor = null;
    }
    this.rootEl = null;
    this.resultsEl = null;
  }

  getSql(): string {
    return this.editor ? this.editor.getValue() : this.sql;
  }

  private async formatCurrent() {
    const src = this.getSql();
    try {
      const formatted = await invoke<string>("format_sql_text", { sql: src });
      this.sql = formatted;
      this.editor?.setValue(formatted);
    } catch (err) {
      this.cb.onStatus(`格式化失败: ${err}`, true);
    }
  }

  async runSql(selectionOnly: boolean) {
    const cfg = this.cb.getConn();
    if (!cfg || this.running) return;
    let toRun = this.getSql();
    if (selectionOnly && this.editor) {
      const sel = this.editor.getSelection();
      if (sel && !sel.isEmpty()) {
        toRun = this.editor.getModel()?.getValueInRange(sel) ?? toRun;
      }
    }
    if (!toRun.trim()) return;

    this.running = true;
    this.lastError = null;
    this.showHistory = false;
    this.renderResults();

    const ts = new Date().toLocaleTimeString("zh-CN", { hour12: false });
    try {
      const list = await invoke<QueryResultSet[]>("execute_sql_script", {
        cfg,
        database: this.database,
        sql: toRun,
      });
      this.running = false;
      this.results = list;
      this.activeResultIdx = 0;
      const totalMs = list.reduce((s, r) => s + r.elapsed_ms, 0);
      const message = list[list.length - 1]?.message ?? "执行成功";
      this.cb.onRecordHistory({
        timestamp: ts,
        connection_name: cfg.name,
        database: this.database,
        sql: toRun,
        elapsed_ms: totalMs,
        success: true,
        message,
      });
      this.cb.onStatus(`SQL 执行完成（${list.length} 个结果集，总耗时 ${totalMs} ms）`);
      this.renderResults();
    } catch (err) {
      this.running = false;
      this.lastError = String(err);
      this.cb.onRecordHistory({
        timestamp: ts,
        connection_name: cfg.name,
        database: this.database,
        sql: toRun,
        elapsed_ms: 0,
        success: false,
        message: String(err),
      });
      this.cb.onStatus(`SQL 执行失败: ${err}`, true);
      this.renderResults();
    }
  }

  renderResults() {
    if (!this.resultsEl) return;
    const el = this.resultsEl;
    el.innerHTML = "";

    if (this.running) {
      el.innerHTML = `<div style="display:flex;align-items:center;justify-content:center;gap:8px;height:100%;color:var(--text-muted)"><span class="nc-spinner"></span> 正在执行 SQL...</div>`;
      return;
    }

    if (this.showHistory) {
      const hist = this.cb.getHistory();
      const wrap = document.createElement("div");
      wrap.style.cssText = "flex:1;overflow:auto;padding:8px 10px";
      if (hist.length === 0) {
        wrap.innerHTML = `<div style="color:var(--text-muted)">暂无 SQL 执行历史</div>`;
      } else {
        for (let i = hist.length - 1; i >= 0; i--) {
          const h = hist[i];
          const card = document.createElement("div");
          card.style.cssText =
            "border:1px solid var(--border);border-radius:6px;padding:7px 10px;margin-bottom:6px;background:var(--bg-panel);cursor:pointer";
          card.innerHTML = `
            <div style="display:flex;justify-content:space-between;font-size:11.5px;margin-bottom:4px">
              <span style="color:${h.success ? "var(--success)" : "var(--danger)"}">${h.success ? "✓" : "✗"} ${escapeHtml(h.timestamp)} · ${escapeHtml(h.connection_name)}/${escapeHtml(h.database)} · ${h.elapsed_ms} ms</span>
              <span style="color:var(--text-muted)">${escapeHtml(h.message)}</span>
            </div>
            <div style="font-family:var(--font-mono);font-size:11.5px;white-space:pre-wrap;color:var(--text-secondary)">${escapeHtml(h.sql.slice(0, 260))}</div>
          `;
          card.onclick = () => {
            this.sql = h.sql;
            this.editor?.setValue(h.sql);
            this.showHistory = false;
            this.renderResults();
          };
          wrap.appendChild(card);
        }
      }
      el.appendChild(wrap);
      return;
    }

    if (this.lastError) {
      el.innerHTML = `<div style="padding:12px;color:var(--danger);font-family:var(--font-mono);white-space:pre-wrap;user-select:text">✗ ${escapeHtml(this.lastError)}</div>`;
      return;
    }

    if (this.results.length === 0) {
      el.innerHTML = `<div style="padding:16px;color:var(--text-muted)">按 Ctrl+Enter 或 F5 执行 SQL 语句，支持多语句与结果集导出 (.xlsx / CSV / JSON)</div>`;
      return;
    }

    const active = this.results[this.activeResultIdx] ?? this.results[0];
    const bar = document.createElement("div");
    bar.style.cssText =
      "display:flex;align-items:center;gap:6px;padding:4px 8px;border-bottom:1px solid var(--border);background:var(--bg-chrome)";
    this.results.forEach((r, idx) => {
      const b = document.createElement("button");
      b.className = `btn btn-sm btn-ghost${idx === this.activeResultIdx ? " active" : ""}`;
      b.textContent = `结果 ${idx + 1} (${r.rows.length} 行 · ${r.elapsed_ms}ms)`;
      b.onclick = () => {
        this.activeResultIdx = idx;
        this.renderResults();
      };
      bar.appendChild(b);
    });

    if (active.columns.length > 0) {
      const right = document.createElement("div");
      right.style.cssText = "margin-left:auto;display:flex;gap:5px";
      for (const [fmt, lbl] of [["xlsx", "导出 .xlsx"], ["csv", "导出 CSV"], ["json", "导出 JSON"]] as const) {
        const eb = document.createElement("button");
        eb.className = "btn btn-sm";
        eb.textContent = lbl;
        eb.onclick = async () => {
          const cfg = this.cb.getConn();
          if (!cfg) return;
          try {
            const msg = await invoke<string | null>("export_sql_result", {
              dbKind: cfg.kind,
              format: fmt,
              resultSet: active,
            });
            if (msg) this.cb.onStatus(msg);
          } catch (err) {
            this.cb.onStatus(`导出失败: ${err}`, true);
          }
        };
        right.appendChild(eb);
      }
      bar.appendChild(right);
    }
    el.appendChild(bar);

    if (active.columns.length === 0) {
      const msgDiv = document.createElement("div");
      msgDiv.style.cssText = "padding:14px;color:var(--success);font-size:13px";
      msgDiv.textContent = `✓ ${active.message}`;
      el.appendChild(msgDiv);
      return;
    }

    const wrap = document.createElement("div");
    wrap.style.cssText = "flex:1;overflow:auto";
    const align = this.cb.getCellAlign().toLowerCase();
    const tbl = document.createElement("table");
    tbl.className = "nc-std-table";
    const thead = document.createElement("thead");
    thead.innerHTML = `<tr><th class="nc-col-fixed-center" style="width:44px">#</th>${active.columns.map((c) => `<th>${escapeHtml(c.name)}</th>`).join("")}</tr>`;
    const tbody = document.createElement("tbody");
    const limit = Math.min(active.rows.length, 2000);
    for (let r = 0; r < limit; r++) {
      const tr = document.createElement("tr");
      const cells = active.rows[r]
        .map((v) => {
          const isNull = cellIsNull(v);
          return `<td style="text-align:${align};${isNull ? "color:var(--text-muted);font-style:italic" : ""}">${escapeHtml(cellDisplay(v))}</td>`;
        })
        .join("");
      tr.innerHTML = `<td class="nc-col-fixed-center" style="color:var(--text-muted);background:var(--bg-chrome)">${r + 1}</td>${cells}`;
      tbody.appendChild(tr);
    }
    tbl.append(thead, tbody);
    wrap.appendChild(tbl);
    el.appendChild(wrap);
  }
}
