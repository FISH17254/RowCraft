import "./styles.css";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { ICONS } from "./icons";
import { type GridLayout, TableGridController, canCloseGrids } from "./grid";
import { SqlEditorController, setSqlAutocompleteContext } from "./sql-editor";
import { TableDesignerController } from "./designer";
import { RedisViewController } from "./redis-view";
import { openRollbackHistoryModal } from "./rollback-diff";
import {
  AppPersistedState,
  COLOR_SWATCHES,
  CellHAlign,
  ColumnInfo,
  ConnectionConfig,
  DbKind,
  OperationLogEntry,
  TableLoadProgressPayload,
  TableMeta,
  TableSchemaDetail,
  TlsMode,
  dbLabel,
  dbShortTag,
  newConnectionTemplate,
  resolveTagColor,
} from "./types";

interface ConnRuntime {
  connected: boolean;
  loading: boolean;
  expanded: boolean;
  databases: string[];
  expandedDbs: Set<string>;
  expandedSchemas: Set<string>;
  tablesByDb: Map<string, TableMeta[]>;
}

type WorkspaceTab =
  | { kind: "objects"; tabId: string; connId: string; database: string; filter: string }
  | { kind: "table"; tabId: string; ctrl: TableGridController }
  | { kind: "sql"; tabId: string; ctrl: SqlEditorController }
  | { kind: "designer"; tabId: string; ctrl: TableDesignerController }
  | { kind: "redis"; tabId: string; ctrl: RedisViewController };

function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

class RowCraftStudio {
  state!: AppPersistedState;
  runtime = new Map<string, ConnRuntime>();
  tabs: WorkspaceTab[] = [];
  activeTabIdx = 0;
  activeConnId: string | null = null;
  activeDatabase = "";
  treeFilter = "";
  showInspector = true;
  inspectorTab: "info" | "indexes" | "fks" | "ddl" = "info";
  inspectedSchema: TableSchemaDetail | null = null;
  inspectedCol: ColumnInfo | null = null;
  inspectedSelInfo: string | null = null;
  statusMsg = "RowCraft 就绪 — 双击左侧连接以打开数据库";
  statusErr = false;
  toastTimer: number | null = null;

  // Shell DOM refs
  private ribbonEl!: HTMLElement;
  private treeEl!: HTMLElement;
  private tabsEl!: HTMLElement;
  private paneEl!: HTMLElement;
  private inspectorEl!: HTMLElement;
  private inspectorBodyEl!: HTMLElement;
  private statusEl!: HTMLElement;
  private mountedTabId: string | null = null;

  private workspace: Record<string, unknown> = {};
  private writes = Promise.resolve();

  private saveWorkspace(key: string, value: unknown) {
    if (value === null) delete this.workspace[key];
    else this.workspace[key] = value;
    const task = this.writes.then(() => invoke<void>("update_workspace", {key, value}));
    this.writes = task.catch(err => this.setStatus(`工作区保存失败：${err}`, true));
    return task;
  }

  async init() {
    this.state = await invoke<AppPersistedState>("load_app_state");
    if (this.state.cell_h_align === "Auto") {
      this.state.cell_h_align = "Center";
    }
    document.documentElement.dataset.theme = this.state.theme === "Dark" ? "dark" : "light";
    document.documentElement.dataset.align = this.state.cell_h_align;

    let workspaceError = "";
    try { this.workspace = await invoke("load_workspace"); }
    catch (err) { workspaceError = String(err); }
    this.buildShell();
    this.renderRibbon();
    this.renderSidebar();
    this.renderTabsAndPane();
    this.renderInspector();
    this.renderStatusBar();
    if (workspaceError) this.setStatus("工作区读取失败，已暂停受保护操作：" + workspaceError, true);

    // Only restore text. Never auto-connect or execute a draft.
    for (const [key, data] of Object.entries(this.workspace)) {
      if (!key.startsWith("draft:")) continue;
      const d = data as {connId:string; database:string; title:string; sql:string};
      if (!d || typeof d.sql !== "string" || !this.findConn(d.connId)) continue;
      this.activeConnId = d.connId;
      this.activeDatabase = d.database;
      this.openNewSqlTab(d.sql, d.title, key.slice(6));
    }

    // Listen to Rust real-time streaming row progress
    await listen<TableLoadProgressPayload>("table-load-progress", (ev) => {
      for (const t of this.tabs) {
        if (t.kind === "table" && t.tabId === ev.payload.tab_id) {
          t.ctrl.onProgress(ev.payload);
        }
      }
    });

    // Global keyboard shortcuts
    window.addEventListener("keydown", (e) => {
      const ctrl = e.ctrlKey || e.metaKey;
      if (ctrl && e.key.toLowerCase() === "k") {
        e.preventDefault();
        this.openQuickJump();
      } else if (ctrl && e.key.toLowerCase() === "s") {
        e.preventDefault();
        const active = this.tabs[this.activeTabIdx];
        if (active?.kind === "table") {
          active.ctrl.saveFromShortcut();
        }
      } else if (ctrl && (e.key.toLowerCase() === "p" || e.key.toLowerCase() === "r")) {
        e.preventDefault();
        if (e.key.toLowerCase() === "r") {
          void this.refreshActive();
        }
      }
    });

    // Suppress Edge WebView2 default browser context menu ("返回/刷新/另存为/打印") on desktop UI chrome
    window.addEventListener("contextmenu", (e) => {
      const target = e.target as HTMLElement | null;
      if (target && target.closest('input, textarea, [contenteditable="true"], .monaco-editor')) {
        return;
      }
      e.preventDefault();
    });
  }

  private async persist() {
    try {
      await invoke("save_app_state", { state: this.state });
    } catch (err) {
      this.setStatus(`保存配置失败: ${err}`, true);
    }
  }

  private findConn(id: string | null): ConnectionConfig | undefined {
    if (!id) return undefined;
    return this.state.connections.find((c) => c.id === id);
  }

  private getRuntime(id: string): ConnRuntime {
    let rt = this.runtime.get(id);
    if (!rt) {
      rt = { connected: false, loading: false, expanded: false, databases: [], expandedDbs: new Set(), expandedSchemas: new Set(), tablesByDb: new Map() };
      this.runtime.set(id, rt);
    }
    return rt;
  }

  setStatus(msg: string, isErr = false) {
    this.statusMsg = msg;
    this.statusErr = isErr;
    this.renderStatusBar();
    this.showToast(msg, isErr);
  }

  private showToast(msg: string, isErr: boolean) {
    document.querySelectorAll(".nc-toast").forEach((t) => t.remove());
    const toast = document.createElement("div");
    toast.className = `nc-toast${isErr ? " err" : ""}`;
    toast.innerHTML = `<span style="color:${isErr ? "var(--danger)" : "var(--success)"}">${isErr ? "●" : "✓"}</span><span>${escapeHtml(msg)}</span>`;
    document.body.appendChild(toast);
    if (this.toastTimer) window.clearTimeout(this.toastTimer);
    this.toastTimer = window.setTimeout(() => toast.remove(), isErr ? 4600 : 3000);
  }

  private buildShell() {
    const app = document.getElementById("app")!;
    app.innerHTML = `
      <div class="nc-shell">
        <div class="nc-menubar">
          <button class="nc-menu-btn" data-m="file">文件</button>
          <button class="nc-menu-btn" data-m="edit">编辑</button>
          <button class="nc-menu-btn" data-m="view">查看</button>
          <button class="nc-menu-btn" data-m="table">表</button>
          <button class="nc-menu-btn" data-m="help">帮助</button>
        </div>
        <div class="nc-ribbon" id="nc_ribbon"></div>
        <div class="nc-body">
          <aside class="nc-sidebar" id="nc_sidebar">
            <div class="nc-sidebar-head">
              <span class="nc-sidebar-title">连接导航</span>
              <button class="nc-icon-btn" id="nc_add_conn_top" title="新建连接">${ICONS.plus}</button>
            </div>
            <input class="nc-sidebar-search" id="nc_tree_search" placeholder="筛选连接 / 库 / 表..." />
            <div class="nc-tree" id="nc_tree"></div>
            <div class="nc-sidebar-foot">
              <button class="nc-sidebar-add" id="nc_add_conn_btm">+ 新建连接</button>
            </div>
          </aside>
          <div class="nc-splitter" id="nc_split_left"></div>
          <main class="nc-center">
            <div class="nc-tabs" id="nc_tabs"></div>
            <div class="nc-pane" id="nc_pane"></div>
          </main>
          <div class="nc-splitter" id="nc_split_right"></div>
          <aside class="nc-inspector" id="nc_inspector">
            <div class="nc-inspector-tabs" id="nc_insp_tabs"></div>
            <div class="nc-inspector-body" id="nc_insp_body"></div>
          </aside>
        </div>
        <footer class="nc-statusbar" id="nc_status"></footer>
      </div>
    `;

    this.ribbonEl = document.getElementById("nc_ribbon")!;
    this.treeEl = document.getElementById("nc_tree")!;
    this.tabsEl = document.getElementById("nc_tabs")!;
    this.paneEl = document.getElementById("nc_pane")!;
    this.inspectorEl = document.getElementById("nc_inspector")!;
    this.inspectorBodyEl = document.getElementById("nc_insp_body")!;
    this.statusEl = document.getElementById("nc_status")!;

    document.getElementById("nc_add_conn_top")!.onclick = () => this.openConnectionModal(null);
    document.getElementById("nc_add_conn_btm")!.onclick = () => this.openConnectionModal(null);

    const searchIn = document.getElementById("nc_tree_search") as HTMLInputElement;
    searchIn.oninput = () => {
      this.treeFilter = searchIn.value.trim().toLowerCase();
      this.renderSidebar();
    };

    // Menu dropdowns
    app.querySelectorAll<HTMLButtonElement>(".nc-menu-btn").forEach((btn) => {
      btn.onclick = () => this.openTopMenu(btn, btn.dataset.m!);
    });

    // Resizable sidebar & inspector splitters
    this.wireSplitter(document.getElementById("nc_split_left")!, document.getElementById("nc_sidebar")!, "left");
    this.wireSplitter(document.getElementById("nc_split_right")!, this.inspectorEl, "right");
  }

  private wireSplitter(handle: HTMLElement, panel: HTMLElement, side: "left" | "right") {
    let dragging = false;
    let startX = 0;
    let startW = 0;
    handle.onmousedown = (e) => {
      e.preventDefault();
      dragging = true;
      startX = e.clientX;
      startW = panel.getBoundingClientRect().width;
    };
    window.addEventListener("mousemove", (e) => {
      if (!dragging) return;
      const dx = e.clientX - startX;
      const next = side === "left" ? startW + dx : startW - dx;
      panel.style.width = `${Math.max(190, Math.min(440, next))}px`;
    });
    window.addEventListener("mouseup", () => { dragging = false; });
  }

  private openTopMenu(anchor: HTMLElement, kind: string) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const rect = anchor.getBoundingClientRect();
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    const items: ([string, () => void] | "sep")[] =
      kind === "file"
        ? [
            ["新建 PostgreSQL 连接", () => this.openConnectionModal(null, "Postgres")],
            ["新建 MySQL 连接", () => this.openConnectionModal(null, "MySql")],
            ["打开 SQLite 数据库", () => this.openConnectionModal(null, "Sqlite")],
            ["新建 Redis 连接", () => this.openConnectionModal(null, "Redis")],
            "sep",
            ["运行本地 .sql 脚本...", () => void this.runSqlFileOnActive()],
          ]
        : kind === "edit"
          ? [
              ["全局快速跳转 (Ctrl+K)", () => this.openQuickJump()],
              ["操作历史 & 一键回滚", () => this.openOpHistoryModal()],
            ]
          : kind === "view"
            ? [
                [`切换${this.state.theme === "Dark" ? "浅色" : "深色"}主题`, () => this.toggleTheme()],
                [`${this.showInspector ? "隐藏" : "显示"}右侧属性检查器`, () => this.toggleInspector()],
              ]
            : kind === "table"
              ? [
                  ["新建表设计", () => this.openNewDesigner()],
                  ["新建 SQL 查询", () => this.openNewSqlTab()],
                ]
              : [
                  ["RowCraft (Tauri 2.0 + 纯 Rust 引擎)", () => this.setStatus("RowCraft · DirectWrite ClearType + Monaco SQL + 纯 Rust 异步引擎")],
                ];

    for (const it of items) {
      if (it === "sep") {
        const s = document.createElement("div");
        s.className = "nc-popup-sep";
        menu.appendChild(s);
      } else {
        const b = document.createElement("button");
        b.className = "nc-popup-item";
        b.textContent = it[0];
        b.onclick = () => { menu.remove(); it[1](); };
        menu.appendChild(b);
      }
    }
    document.body.appendChild(menu);
    menu.style.left = `${rect.left}px`;
    menu.style.top = `${rect.bottom + 2}px`;
    const dismiss = (ev: MouseEvent) => {
      if (!menu.contains(ev.target as Node) && ev.target !== anchor) {
        menu.remove();
        window.removeEventListener("mousedown", dismiss);
      }
    };
    setTimeout(() => window.addEventListener("mousedown", dismiss), 0);
  }

  private getConnectedConnIds(): Set<string> {
    const ids = new Set<string>();
    for (const [id, rt] of this.runtime.entries()) {
      if (rt.connected) ids.add(id);
    }
    return ids;
  }

  private getConnectedOpHistory(): OperationLogEntry[] {
    const connectedIds = this.getConnectedConnIds();
    if (connectedIds.size === 0) return [];
    return this.state.op_history.filter((o) => connectedIds.has(o.conn_id));
  }

  private renderRibbon() {
    const hasConn = this.activeConnId !== null;
    const activeTab = this.tabs[this.activeTabIdx];
    const rbCount = this.getConnectedOpHistory().filter((o) => !o.rolled_back && o.rollback_sql.length > 0).length;

    this.ribbonEl.innerHTML = `
      <button class="nc-ribbon-btn" data-r="conn">${ICONS.connect}<span>连接</span></button>
      <button class="nc-ribbon-btn ${activeTab?.kind === "sql" ? "active" : ""}" data-r="query" ${!hasConn ? "disabled" : ""}>${ICONS.query}<span>查询</span></button>
      <span class="nc-vsep"></span>
      <button class="nc-ribbon-btn ${activeTab?.kind === "objects" ? "active" : ""}" data-r="obj" ${!hasConn ? "disabled" : ""}>${ICONS.objects}<span>对象</span></button>
      <button class="nc-ribbon-btn ${activeTab?.kind === "designer" ? "active" : ""}" data-r="design" ${!hasConn ? "disabled" : ""}>${ICONS.designer}<span>设计表</span></button>
      <button class="nc-ribbon-btn ${activeTab?.kind === "redis" ? "active" : ""}" data-r="redis">${ICONS.redis}<span>Redis</span></button>
      <button class="nc-ribbon-btn" data-r="refresh" ${!hasConn ? "disabled" : ""}>${ICONS.refresh}<span>刷新</span></button>

      <div class="nc-ribbon-right">
        <button class="nc-tool-chip ${this.state.search_mode === "Exact" ? "active" : ""}" data-r="smode" title="切换全站搜索模式（精确 / 模糊）">
          ${this.state.search_mode === "Exact" ? "精确" : "模糊"}
        </button>
        <div class="nc-pill-group" title="全局表格水平对齐（竖直始终居中）">
          <button class="${this.state.cell_h_align === "Left" ? "active" : ""}" data-al="Left">左</button>
          <button class="${this.state.cell_h_align === "Center" ? "active" : ""}" data-al="Center">中</button>
          <button class="${this.state.cell_h_align === "Right" ? "active" : ""}" data-al="Right">右</button>
        </div>
        <span class="nc-vsep"></span>
        <button class="nc-tool-chip" data-r="history" title="数据库操作历史与一键事务回滚">
          ${ICONS.rollback}<span>回滚</span>${rbCount > 0 ? `<span class="nc-badge-cnt">${rbCount}</span>` : ""}
        </button>
        <button class="nc-tool-chip" data-r="qk" title="全局快速跳转 (Ctrl+K)">Ctrl+K</button>
        <button class="nc-tool-chip" data-r="theme">${this.state.theme === "Dark" ? "浅色" : "深色"}</button>
        <button class="nc-tool-chip ${this.showInspector ? "active" : ""}" data-r="insp">信息</button>
      </div>
    `;

    this.ribbonEl.querySelectorAll<HTMLButtonElement>("[data-r]").forEach((btn) => {
      btn.onclick = () => {
        const r = btn.dataset.r;
        if (r === "conn") this.openConnectionModal(null);
        else if (r === "query") this.openNewSqlTab();
        else if (r === "obj" && this.activeConnId && this.activeDatabase) {
          void this.selectDatabase(this.activeConnId, this.activeDatabase);
        } else if (r === "design") this.openNewDesigner();
        else if (r === "redis") this.openRedisAction();
        else if (r === "refresh") void this.refreshActive();
        else if (r === "smode") {
          this.state.search_mode = this.state.search_mode === "Exact" ? "Fuzzy" : "Exact";
          void this.persist();
          this.renderRibbon();
          this.renderStatusBar();
          this.setStatus(`全站搜索模式已切换为「${this.state.search_mode === "Exact" ? "精确" : "模糊"}」`);
        } else if (r === "history") this.openOpHistoryModal();
        else if (r === "qk") this.openQuickJump();
        else if (r === "theme") this.toggleTheme();
        else if (r === "insp") this.toggleInspector();
      };
    });

    this.ribbonEl.querySelectorAll<HTMLButtonElement>("[data-al]").forEach((btn) => {
      btn.onclick = () => {
        this.state.cell_h_align = btn.dataset.al as CellHAlign;
        document.documentElement.dataset.align = this.state.cell_h_align;
        void this.persist();
        this.renderRibbon();
        for (const t of this.tabs) {
          if (t.kind === "table") t.ctrl.onAlignChanged();
          else if (t.kind === "sql") t.ctrl.renderResults();
          else if (t.kind === "designer") t.ctrl.render();
        }
        const cur = this.tabs[this.activeTabIdx];
        if (cur?.kind === "objects") {
          this.renderObjectListPane(cur);
        }
      };
    });
  }

  private toggleTheme() {
    this.state.theme = this.state.theme === "Dark" ? "Light" : "Dark";
    document.documentElement.dataset.theme = this.state.theme === "Dark" ? "dark" : "light";
    for (const t of this.tabs) {
      if (t.kind === "sql") t.ctrl.setTheme(this.state.theme);
    }
    void this.persist();
    this.renderRibbon();
  }

  private toggleInspector() {
    this.showInspector = !this.showInspector;
    this.inspectorEl.style.display = this.showInspector ? "flex" : "none";
    this.renderRibbon();
  }

  private renderSidebar() {
    const q = this.treeFilter;
    this.treeEl.innerHTML = "";

    for (const conn of this.state.connections) {
      const rt = this.getRuntime(conn.id);
      const connMatches =
        !q ||
        conn.name.toLowerCase().includes(q) ||
        conn.host.toLowerCase().includes(q) ||
        rt.databases.some(
          (db) =>
            db.toLowerCase().includes(q) ||
            (rt.tablesByDb.get(db) ?? []).some((t) => t.name.toLowerCase().includes(q) || t.schema.toLowerCase().includes(q))
        );
      if (!connMatches) continue;

      const tagColor = resolveTagColor(conn.color_tag);
      const tlsOn = conn.tls_mode && conn.tls_mode !== "Disable";
      const row = document.createElement("div");
      row.className = `nc-tree-row${this.activeConnId === conn.id ? " active" : ""}`;
      row.title = rt.connected
        ? "双击刷新连接 · 单击展开/收起 · 右键管理"
        : "双击打开连接 · 右键管理（防误触）";
      row.innerHTML = `
        ${tagColor ? `<span class="nc-color-bar" style="background:${tagColor}"></span>` : ""}
        <span style="display:inline-flex;color:var(--text-muted)">${rt.expanded && rt.connected ? ICONS.chevronDown : ICONS.chevronRight}</span>
        <span class="nc-status-dot ${rt.loading ? "loading" : rt.connected ? "connected" : "idle"}"></span>
        <span class="nc-db-badge ${conn.kind}">${dbShortTag(conn.kind)}</span>
        ${tlsOn ? `<span class="nc-tls-badge" title="TLS 加密模式: ${escapeHtml(conn.tls_mode!)}">TLS</span>` : ""}
        ${conn.ssh_enabled ? `<span class="nc-ssh-badge" title="SSH 隧道: ${escapeHtml(conn.ssh_username)}@${escapeHtml(conn.ssh_host)}:${conn.ssh_port} -> ${escapeHtml(conn.host)}:${conn.port}">SSH</span>` : ""}
        <span class="label">${conn.read_only ? "【只读】" : ""}${this.workspace["production:" + conn.id] ? "【生产】" : ""}${escapeHtml(conn.name)}</span>
      `;
      // Safe-connect: ONLY double-click connects; single-click on already-connected toggles fold!
      row.onclick = () => {
        if (rt.connected) {
          rt.expanded = !rt.expanded;
          this.renderSidebar();
        }
      };
      row.ondblclick = () => {
        void this.connectById(conn.id);
      };
      row.oncontextmenu = (e) => {
        e.preventDefault();
        this.openConnContextMenu(e.clientX, e.clientY, conn, rt.connected);
      };
      this.treeEl.appendChild(row);

      if (rt.connected && rt.expanded) {
        const dbWrap = document.createElement("div");
        dbWrap.className = "nc-tree-children";

        for (const db of rt.databases) {
          const tables = rt.tablesByDb.get(db) ?? [];
          const dbMatches = !q || db.toLowerCase().includes(q) || tables.some((t) => t.name.toLowerCase().includes(q));
          if (!dbMatches) continue;

          const dbExpanded = rt.expandedDbs.has(db);
          const dbRow = document.createElement("div");
          dbRow.className = `nc-tree-row${this.activeConnId === conn.id && this.activeDatabase === db ? " active" : ""}`;
          dbRow.innerHTML = `
            <span style="display:inline-flex;color:var(--text-muted)">${dbExpanded ? ICONS.chevronDown : ICONS.chevronRight}</span>
            ${ICONS.dbIcon}
            <span class="label">${escapeHtml(db)}</span>
            ${tables.length > 0 ? `<span class="count">${tables.length}</span>` : ""}
          `;
          dbRow.onclick = () => {
            if (conn.kind === "Redis") {
              const idx = parseInt(db.replace("db", ""), 10) || 0;
              this.openRedisTab(conn.id, idx);
              return;
            }
            if (dbExpanded) {
              rt.expandedDbs.delete(db);
              this.renderSidebar();
            } else {
              rt.expandedDbs.add(db);
              void this.selectDatabase(conn.id, db);
            }
          };
          dbRow.ondblclick = () => {
            if (conn.kind !== "Redis") {
              rt.expandedDbs.add(db);
              void this.selectDatabase(conn.id, db);
            }
          };
          dbRow.oncontextmenu = (e) => {
            e.preventDefault();
            this.openDbContextMenu(e.clientX, e.clientY, conn, db);
          };
          dbWrap.appendChild(dbRow);

          if (dbExpanded && tables.length > 0) {
            const tblWrap = document.createElement("div");
            tblWrap.className = "nc-tree-children";

            const mountTableRow = (parent: HTMLElement, t: TableMeta) => {
              const tRow = document.createElement("div");
              tRow.className = "nc-tree-row";
              tRow.title = `${t.schema}.${t.name}${t.comment ? `\n${t.comment}` : ""}`;
              tRow.innerHTML = `
                ${ICONS.tableIcon}
                <span class="label">${escapeHtml(t.name)}</span>
                ${t.row_estimate != null ? `<span class="count">${t.row_estimate}</span>` : ""}
              `;
              tRow.onclick = () => void this.inspectTable(conn.id, db, t.schema, t.name);
              tRow.ondblclick = () => this.openTableTab(conn.id, db, t.schema, t.name);
              tRow.oncontextmenu = (e) => {
                e.preventDefault();
                this.openTableContextMenu(e.clientX, e.clientY, conn, db, t);
              };
              parent.appendChild(tRow);
            };

            if (conn.kind === "Postgres") {
              // Group PostgreSQL tables cleanly by Schema (`public` first, then alphabetical)
              const bySchema = new Map<string, TableMeta[]>();
              for (const t of tables) {
                const sch = t.schema || "public";
                if (!bySchema.has(sch)) bySchema.set(sch, []);
                bySchema.get(sch)!.push(t);
              }
              const schemaNames = Array.from(bySchema.keys()).sort((a, b) => {
                if (a === "public") return -1;
                if (b === "public") return 1;
                return a.localeCompare(b);
              });
              // Auto-expand `public` (or the sole schema) on first view
              if (schemaNames.length > 0) {
                const autoSch = schemaNames.includes("public") ? "public" : schemaNames[0];
                const autoKey = `${db}::${autoSch}`;
                const anyTouched = schemaNames.some(
                  (s) => rt.expandedSchemas.has(`${db}::${s}`) || rt.expandedSchemas.has(`!${db}::${s}`)
                );
                if (!anyTouched) rt.expandedSchemas.add(autoKey);
              }

              for (const sch of schemaNames) {
                const sTables = bySchema.get(sch)!;
                const matched = q
                  ? sTables.filter(
                      (t) =>
                        t.name.toLowerCase().includes(q) ||
                        sch.toLowerCase().includes(q) ||
                        db.toLowerCase().includes(q)
                    )
                  : sTables;
                if (matched.length === 0) continue;

                const schKey = `${db}::${sch}`;
                const schExpanded = q ? true : rt.expandedSchemas.has(schKey);
                const schRow = document.createElement("div");
                schRow.className = "nc-tree-row";
                schRow.innerHTML = `
                  <span style="display:inline-flex;color:var(--text-muted)">${schExpanded ? ICONS.chevronDown : ICONS.chevronRight}</span>
                  <span class="nc-schema-tag">S</span>
                  <span class="label">${escapeHtml(sch)}</span>
                  <span class="count">${matched.length}</span>
                `;
                schRow.onclick = () => {
                  if (rt.expandedSchemas.has(schKey)) {
                    rt.expandedSchemas.delete(schKey);
                    rt.expandedSchemas.add(`!${schKey}`);
                  } else {
                    rt.expandedSchemas.delete(`!${schKey}`);
                    rt.expandedSchemas.add(schKey);
                  }
                  this.renderSidebar();
                };
                tblWrap.appendChild(schRow);

                if (schExpanded) {
                  const schChild = document.createElement("div");
                  schChild.className = "nc-tree-children";
                  for (const t of matched) mountTableRow(schChild, t);
                  tblWrap.appendChild(schChild);
                }
              }
            } else {
              for (const t of tables) {
                if (q && !t.name.toLowerCase().includes(q) && !db.toLowerCase().includes(q)) continue;
                mountTableRow(tblWrap, t);
              }
            }
            dbWrap.appendChild(tblWrap);
          }
        }
        this.treeEl.appendChild(dbWrap);
      }
    }
  }

  private openConnContextMenu(x: number, y: number, conn: ConnectionConfig, connected: boolean) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    const items: ([string, () => void, boolean?] | "sep")[] = [
      [connected ? "重新连接" : "打开连接", () => void this.connectById(conn.id)],
      ...(connected ? ([["关闭连接", () => void this.disconnectById(conn.id)]] as [string, () => void][]) : []),
      "sep",
      ["编辑连接", () => this.openConnectionModal(conn)],
      ["复制连接", async () => {
        const dup: ConnectionConfig = { ...conn, id: crypto.randomUUID(), name: `${conn.name} (副本)` };
        if (this.workspace["production:" + conn.id]) {
          try { await this.saveWorkspace("production:" + dup.id,true); } catch { return; }
        }
        this.state.connections.push(dup);
        void this.persist();
        this.renderSidebar();
      }],
      ["删除连接", async () => {
        if (!window.confirm(`确定删除连接「${conn.name}」吗？`)) return;
        if (!await this.disconnectById(conn.id)) return;
        this.state.connections = this.state.connections.filter((c) => c.id !== conn.id);
        for (const [k,v] of Object.entries(this.workspace)) {
          if (k === "production:" + conn.id || (k.startsWith("draft:") && (v as {connId?:string})?.connId === conn.id)) {
            void this.saveWorkspace(k,null);
          }
        }
        void this.persist();
        this.renderSidebar();
      }, true],
    ];
    this.mountPopupMenu(menu, x, y, items);
  }

  private openDbContextMenu(x: number, y: number, conn: ConnectionConfig, db: string) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    this.mountPopupMenu(menu, x, y, [
      ["打开对象列表", () => void this.selectDatabase(conn.id, db)],
      ["新建 SQL 查询", () => { this.activeConnId = conn.id; this.activeDatabase = db; this.openNewSqlTab(); }],
      ["新建表设计", () => { this.activeConnId = conn.id; this.activeDatabase = db; this.openNewDesigner(); }],
      "sep",
      ["刷新表列表", () => void this.loadTablesForDb(conn.id, db)],
      ["运行本地 .sql 文件...", () => void this.runSqlFile(conn, db)],
    ]);
  }

  private openTableContextMenu(x: number, y: number, conn: ConnectionConfig, db: string, t: TableMeta) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    this.mountPopupMenu(menu, x, y, [
      ["打开数据表", () => this.openTableTab(conn.id, db, t.schema, t.name)],
      ["设计表结构", () => void this.openEditDesigner(conn.id, db, t.schema, t.name)],
      ["查看表属性 / DDL", () => void this.inspectTable(conn.id, db, t.schema, t.name)],
      "sep",
      ["转储 SQL（结构 + 数据）...", () => void this.dumpTable(conn, db, t.schema, t.name, true)],
      ["转储 SQL（仅结构）...", () => void this.dumpTable(conn, db, t.schema, t.name, false)],
    ]);
  }

  private mountPopupMenu(menu: HTMLElement, x: number, y: number, items: ([string, () => void, boolean?] | "sep")[]) {
    for (const it of items) {
      if (it === "sep") {
        const s = document.createElement("div");
        s.className = "nc-popup-sep";
        menu.appendChild(s);
      } else {
        const b = document.createElement("button");
        b.className = `nc-popup-item${it[2] ? " danger" : ""}`;
        b.textContent = it[0];
        b.onclick = () => { menu.remove(); it[1](); };
        menu.appendChild(b);
      }
    }
    document.body.appendChild(menu);
    menu.style.left = `${Math.min(window.innerWidth - 200, x)}px`;
    menu.style.top = `${Math.min(window.innerHeight - 240, y)}px`;
    const dismiss = (ev: MouseEvent) => {
      if (!menu.contains(ev.target as Node)) { menu.remove(); window.removeEventListener("mousedown", dismiss); }
    };
    setTimeout(() => window.addEventListener("mousedown", dismiss), 0);
  }

  async connectById(connId: string) {
    const cfg = this.findConn(connId);
    if (!cfg) return;
    const rt = this.getRuntime(connId);
    rt.loading = true;
    this.renderSidebar();
    this.setStatus(`正在连接「${cfg.name}」${cfg.ssh_enabled ? "（SSH 隧道）" : ""}...`);

    try {
      const dbs = await invoke<string[]>("connect_and_load_databases", { cfg });
      rt.loading = false;
      rt.connected = true;
      rt.expanded = true;
      rt.databases = dbs;
      this.activeConnId = connId;
      this.setStatus(`已连接「${cfg.name}」（共 ${dbs.length} 个数据库）`);
      this.renderSidebar();
      this.renderRibbon();

      if (cfg.kind === "Redis") {
        this.openRedisTab(connId, cfg.redis_db || 0);
      } else {
        const preferred =
          (cfg.database && dbs.includes(cfg.database) ? cfg.database : null) ??
          (dbs.includes("postgres") ? "postgres" : dbs[0]);
        if (preferred) {
          rt.expandedDbs.add(preferred);
          await this.selectDatabase(connId, preferred);
        }
      }
    } catch (err) {
      rt.loading = false;
      rt.connected = false;
      this.renderSidebar();
      this.setStatus(`连接失败: ${err}`, true);
    }
  }

  async disconnectById(connId: string) {
    const cfg = this.findConn(connId);
    if (!this.canCloseTables(this.tabs.filter(t => t.kind === "table" && t.ctrl.connId === connId))) return false;
    const rt = this.getRuntime(connId);
    rt.connected = false;
    rt.loading = false;
    rt.expanded = false;
    rt.databases = [];
    rt.expandedDbs.clear();
    rt.expandedSchemas.clear();
    rt.tablesByDb.clear();

    this.tabs = this.tabs.filter((t) => {
      const match =
        (t.kind === "objects" && t.connId === connId) ||
        (t.kind !== "objects" && t.ctrl.connId === connId);
      if (match) this.disposeTab(t, true);
      return !match;
    });
    if (this.activeTabIdx >= this.tabs.length) this.activeTabIdx = Math.max(0, this.tabs.length - 1);
    if (this.activeConnId === connId) {
      this.activeConnId = null;
      this.activeDatabase = "";
      this.inspectedSchema = null;
    }
    this.mountedTabId = null;
    this.renderSidebar();
    this.renderRibbon();
    this.renderTabsAndPane();
    this.renderInspector();
    try {
      await invoke("close_connection", { connId });
    } catch (err) {
      this.setStatus(`本地标签已关闭，但断开连接失败：${err}`, true);
      return false;
    }
    this.setStatus(`已关闭连接「${cfg?.name ?? connId}」`);
    return true;
  }

  async loadTablesForDb(connId: string, database: string) {
    const cfg = this.findConn(connId);
    if (!cfg) return;
    try {
      const tables = await invoke<TableMeta[]>("load_tables", { cfg, database });
      const rt = this.getRuntime(connId);
      rt.tablesByDb.set(database, tables);
      setSqlAutocompleteContext(tables, this.inspectedSchema?.columns ?? []);
      this.renderSidebar();
      if (this.tabs[this.activeTabIdx]?.kind === "objects") {
        this.renderActivePane();
      }
      this.setStatus(`已加载 ${tables.length} 个对象 (${database})`);
    } catch (err) {
      this.setStatus(`加载表列表失败: ${err}`, true);
    }
  }

  async selectDatabase(connId: string, database: string) {
    this.activeConnId = connId;
    this.activeDatabase = database;
    const objIdx = this.tabs.findIndex((t) => t.kind === "objects");
    if (objIdx >= 0) {
      const tab = this.tabs[objIdx];
      if (tab.kind === "objects") {
        tab.connId = connId;
        tab.database = database;
      }
      this.activeTabIdx = objIdx;
    } else {
      this.tabs.unshift({ kind: "objects", tabId: crypto.randomUUID(), connId, database, filter: "" });
      this.activeTabIdx = 0;
    }
    this.mountedTabId = null;
    this.renderRibbon();
    this.renderTabsAndPane();
    await this.loadTablesForDb(connId, database);
  }

  openTableTab(connId: string, database: string, schema: string, table: string) {
    this.activeConnId = connId;
    this.activeDatabase = database;
    const existingIdx = this.tabs.findIndex(
      (t) =>
        t.kind === "table" &&
        t.ctrl.connId === connId &&
        t.ctrl.database === database &&
        t.ctrl.table === table
    );
    if (existingIdx >= 0) {
      this.activeTabIdx = existingIdx;
      this.renderTabsAndPane();
      return;
    }

    const tabId = crypto.randomUUID();
    const tblKey = `${connId}::${database}::${schema}::${table}`;
    const savedHidden = this.state.hidden_columns_by_table[tblKey] ?? [];
    const layoutKey = "layout:" + JSON.stringify([connId,database,schema,table]);
    const ctrl = new TableGridController(tabId, connId, database, schema, table, savedHidden, {
      layout: this.workspace[layoutKey] as GridLayout | undefined,
      onLayout: layout => { void this.saveWorkspace(layoutKey, layout); },
      getConn: () => this.findConn(connId),
      getSearchMode: () => this.state.search_mode,
      getCellAlign: () => this.state.cell_h_align,
      onStatus: (m, e) => this.setStatus(m, e),
      onOpenDesigner: (sch, tbl) => void this.openEditDesigner(connId, database, sch, tbl),
      onSchemaUpdated: (detail, col, selInfo) => {
        this.inspectedSchema = detail;
        this.inspectedCol = col;
        this.inspectedSelInfo = selInfo;
        setSqlAutocompleteContext(this.getRuntime(connId).tablesByDb.get(database) ?? [], detail.columns);
        this.renderInspector();
      },
      onHiddenColsChanged: (cols) => {
        if (cols.length === 0) delete this.state.hidden_columns_by_table[tblKey];
        else this.state.hidden_columns_by_table[tblKey] = cols;
        void this.persist();
      },
      onBatchCommitted: (resp, sch, tbl) => {
        const cfg = this.findConn(connId);
        const savedRt = Math.max(0, resp.plan.naive_statement_count - resp.plan.batch_statement_count);
        this.setStatus(
          `批量写入成功！${resp.plan.naive_statement_count} 行修改（更新 ${resp.plan.update_rows} / 新增 ${resp.plan.insert_rows} / 删除 ${resp.plan.delete_rows}）合并为 ${resp.plan.batch_statement_count} 条 SQL（节省 ${savedRt} 次往返），耗时 ${resp.elapsed_ms} ms · ${resp.refreshed_rows ? "仅刷新 " + resp.refreshed_rows.length + " 行" : "重新加载当前页"}`
        );
        if (cfg && resp.rollback_sql.length > 0) {
          const entry: OperationLogEntry = {
            id: crypto.randomUUID(),
            timestamp: new Date().toLocaleString("zh-CN", { hour12: false }),
            conn_id: cfg.id,
            conn_name: cfg.name,
            db_kind: cfg.kind,
            database,
            schema: sch,
            table: tbl,
            summary: `更新 ${resp.plan.update_rows} 行 · 新增 ${resp.plan.insert_rows} 行 · 删除 ${resp.plan.delete_rows} 行`,
            forward_sql: resp.plan.statements,
            rollback_sql: resp.rollback_sql,
            rolled_back: false,
            diff_columns: resp.diff_columns,
            diff_pk_col: resp.diff_pk_col,
            diff_rows: resp.diff_rows,
          };
          this.state.op_history.push(entry);
          if (this.state.op_history.length > 100) this.state.op_history.shift();
          void this.persist();
          this.renderRibbon();
        }
      },
    });

    this.tabs.push({ kind: "table", tabId, ctrl });
    this.activeTabIdx = this.tabs.length - 1;
    this.renderRibbon();
    this.renderTabsAndPane();
    void ctrl.reload(true);
  }

  openNewSqlTab(initialSql = "-- 输入 SQL 语句，按 Ctrl+Enter 或 F5 执行\nSELECT 1;\n", title?: string, restoreId?: string) {
    if (!this.activeConnId) return;
    const connId = this.activeConnId;
    const database = this.activeDatabase;
    const cfg = this.findConn(connId);
    if (!cfg) return;
    if (cfg.kind === "Redis") {
      this.openRedisTab(connId, cfg.redis_db || 0);
      return;
    }
    const num = this.tabs.filter((t) => t.kind === "sql").length + 1;
    const tabId = restoreId ?? crypto.randomUUID();
    const ctrl: SqlEditorController = new SqlEditorController(tabId, connId, database, title ?? `查询 ${num}`, initialSql, {
      onDraft: sql => {
        void this.saveWorkspace("draft:" + tabId, {connId, database, title: ctrl.title, sql});
      },
      getConn: () => this.findConn(connId),
      getTheme: () => this.state.theme,
      getCellAlign: () => this.state.cell_h_align,
      getTables: () => this.getRuntime(connId).tablesByDb.get(database) ?? [],
      getKnownCols: () => this.inspectedSchema?.columns ?? [],
      getHistory: () => this.state.sql_history,
      onRecordHistory: (item) => {
        this.state.sql_history.push(item);
        if (this.state.sql_history.length > 150) this.state.sql_history.shift();
        void this.persist();
      },
      onSaveQuery: (name, sql) => {
        this.state.saved_queries.push({
          id: crypto.randomUUID(),
          connection_id: connId,
          title: name,
          sql,
          updated_at: new Date().toLocaleString("zh-CN", { hour12: false }),
        });
        void this.persist();
        this.renderTabs();
        this.setStatus(`已保存查询「${name}」`);
      },
      onStatus: (m, e) => this.setStatus(m, e),
    });
    this.tabs.push({ kind: "sql", tabId, ctrl });
    this.activeTabIdx = this.tabs.length - 1;
    this.renderRibbon();
    this.renderTabsAndPane();
  }

  openNewDesigner() {
    if (!this.activeConnId) return;
    const cfg = this.findConn(this.activeConnId);
    if (!cfg || cfg.kind === "Redis") return;
    const schema = cfg.kind === "Postgres" ? "public" : cfg.kind === "Sqlite" ? "main" : this.activeDatabase;
    const tabId = crypto.randomUUID();
    const connId = this.activeConnId;
    const database = this.activeDatabase;
    const ctrl = new TableDesignerController(tabId, connId, database, schema, null, {
      getConn: () => this.findConn(connId),
      getCellAlign: () => this.state.cell_h_align,
      onStatus: (m, e) => this.setStatus(m, e),
      onDdlExecuted: (db) => void this.loadTablesForDb(connId, db),
    });
    this.tabs.push({ kind: "designer", tabId, ctrl });
    this.activeTabIdx = this.tabs.length - 1;
    this.renderRibbon();
    this.renderTabsAndPane();
  }

  async openEditDesigner(connId: string, database: string, schema: string, table: string) {
    const cfg = this.findConn(connId);
    if (!cfg || cfg.kind === "Redis") return;
    try {
      const detail = await invoke<TableSchemaDetail>("load_table_schema", { cfg, database, schema, table });
      const tabId = crypto.randomUUID();
      const ctrl = new TableDesignerController(tabId, connId, database, schema, detail, {
        getConn: () => this.findConn(connId),
        getCellAlign: () => this.state.cell_h_align,
        onStatus: (m, e) => this.setStatus(m, e),
        onDdlExecuted: (db) => void this.loadTablesForDb(connId, db),
      });
      this.tabs.push({ kind: "designer", tabId, ctrl });
      this.activeTabIdx = this.tabs.length - 1;
      this.renderRibbon();
      this.renderTabsAndPane();
    } catch (err) {
      this.setStatus(`读取表结构失败: ${err}`, true);
    }
  }

  private openRedisAction() {
    const rc = this.state.connections.find((c) => c.kind === "Redis");
    if (rc) {
      this.openRedisTab(rc.id, rc.redis_db || 0);
    } else {
      this.openConnectionModal(null, "Redis");
    }
  }

  openRedisTab(connId: string, dbIndex: number) {
    this.activeConnId = connId;
    const tabId = crypto.randomUUID();
    const ctrl = new RedisViewController(tabId, connId, dbIndex, {
      getConn: () => this.findConn(connId),
      onStatus: (m, e) => this.setStatus(m, e),
    });
    this.tabs.push({ kind: "redis", tabId, ctrl });
    this.activeTabIdx = this.tabs.length - 1;
    this.renderRibbon();
    this.renderTabsAndPane();
  }

  async inspectTable(connId: string, database: string, schema: string, table: string) {
    const cfg = this.findConn(connId);
    if (!cfg || cfg.kind === "Redis") return;
    try {
      const detail = await invoke<TableSchemaDetail>("load_table_schema", { cfg, database, schema, table });
      this.inspectedSchema = detail;
      this.inspectedCol = detail.columns[0] ?? null;
      this.inspectedSelInfo = null;
      this.renderInspector();
    } catch (err) {
      this.setStatus(`读取表属性失败: ${err}`, true);
    }
  }

  private async refreshActive() {
    const tab = this.tabs[this.activeTabIdx];
    if (tab?.kind === "table") {
      await tab.ctrl.reload(true, true);
    } else if (tab?.kind === "redis") {
      await tab.ctrl.scan();
    } else if (this.activeConnId && this.activeDatabase) {
      await this.loadTablesForDb(this.activeConnId, this.activeDatabase);
    }
  }

  private async dumpTable(cfg: ConnectionConfig, database: string, schema: string, table: string, withData: boolean) {
    try {
      const msg = await invoke<string | null>("dump_table_sql", { cfg, database, schema, table, withData });
      if (msg) this.setStatus(msg);
    } catch (err) {
      this.setStatus(`转储失败: ${err}`, true);
    }
  }

  private async runSqlFile(cfg: ConnectionConfig, database: string) {
    try {
      const msg = await invoke<string | null>("run_sql_file_dialog", { cfg, database });
      if (msg) {
        this.setStatus(msg);
        void this.loadTablesForDb(cfg.id, database);
      }
    } catch (err) {
      this.setStatus(`执行 SQL 脚本失败: ${err}`, true);
    }
  }

  private async runSqlFileOnActive() {
    const cfg = this.findConn(this.activeConnId);
    if (!cfg || !this.activeDatabase) {
      this.setStatus("请先连接并选中一个数据库", true);
      return;
    }
    await this.runSqlFile(cfg, this.activeDatabase);
  }

  private renderTabsAndPane() {
    this.renderTabs();
    this.renderActivePane();
  }

  private disposeTab(tab: WorkspaceTab, keepDraft = false) {
    if (tab.kind === "table") {
      tab.ctrl.unmount();
      void invoke("close_table_tab", { tabId: tab.tabId }).catch(() => {});
    } else if (tab.kind === "sql") {
      tab.ctrl.unmount();
      if (!keepDraft) void this.saveWorkspace("draft:" + tab.tabId, null);
    } else if (tab.kind === "designer") {
      tab.ctrl.unmount();
    } else if (tab.kind === "redis") {
      tab.ctrl.unmount();
    }
  }

  private canCloseTables(tabs: WorkspaceTab[]): boolean {
    return canCloseGrids(tabs.flatMap(t => t.kind === "table" ? [t.ctrl] : []),
      message => this.setStatus(message, true));
  }

  private closeTabsByFilter(keepPredicate: (t: WorkspaceTab, i: number) => boolean) {
    if (!this.canCloseTables(this.tabs.filter((t, i) => !keepPredicate(t, i)))) return;
    const activeId = this.tabs[this.activeTabIdx]?.tabId ?? null;
    const kept: WorkspaceTab[] = [];
    this.tabs.forEach((t, i) => {
      if (keepPredicate(t, i)) {
        kept.push(t);
      } else {
        this.disposeTab(t);
      }
    });
    this.tabs = kept;
    if (activeId) {
      const nextIdx = this.tabs.findIndex((t) => t.tabId === activeId);
      this.activeTabIdx = nextIdx >= 0 ? nextIdx : Math.max(0, Math.min(this.activeTabIdx, this.tabs.length - 1));
    } else {
      this.activeTabIdx = Math.max(0, Math.min(this.activeTabIdx, this.tabs.length - 1));
    }
    this.mountedTabId = null;
    this.renderRibbon();
    this.renderTabsAndPane();
  }

  private openTabContextMenu(x: number, y: number, idx: number, tab: WorkspaceTab) {
    document.querySelectorAll(".nc-popup-menu").forEach((m) => m.remove());
    const menu = document.createElement("div");
    menu.className = "nc-popup-menu";
    const items: ([string, () => void, boolean?] | "sep")[] = [];

    if (tab.kind === "table") {
      items.push(["刷新此表数据", () => void tab.ctrl.reload(true, true)]);
      items.push(["复制表名", () => { void navigator.clipboard.writeText(tab.ctrl.table); this.setStatus(`已复制表名: ${tab.ctrl.table}`); }]);
      items.push("sep");
    } else if (tab.kind === "objects") {
      items.push(["刷新对象列表", () => void this.loadTablesForDb(tab.connId, tab.database)]);
      items.push("sep");
    } else if (tab.kind === "redis") {
      items.push(["刷新键值列表", () => void tab.ctrl.scan()]);
      items.push("sep");
    }

    items.push(["关闭此标签页", () => this.closeTabsByFilter((_, i) => i !== idx)]);
    if (this.tabs.length > 1) {
      items.push(["关闭其他标签页", () => this.closeTabsByFilter((_, i) => i === idx)]);
    }
    if (idx < this.tabs.length - 1) {
      items.push(["关闭右侧标签页", () => this.closeTabsByFilter((_, i) => i <= idx)]);
    }
    if (idx > 0) {
      items.push(["关闭左侧标签页", () => this.closeTabsByFilter((_, i) => i >= idx)]);
    }
    items.push("sep");
    items.push(["关闭全部标签页", () => this.closeTabsByFilter(() => false), true]);

    this.mountPopupMenu(menu, x, y, items);
  }

  private renderTabs() {
    this.tabsEl.innerHTML = "";
    this.tabs.forEach((tab, idx) => {
      const el = document.createElement("div");
      el.className = `nc-tab${idx === this.activeTabIdx ? " active" : ""}`;
      const title =
        tab.kind === "objects"
          ? "对象"
          : tab.kind === "table"
            ? `${tab.ctrl.table} @${tab.ctrl.database}.${tab.ctrl.schema}`
            : tab.kind === "sql"
              ? tab.ctrl.title
              : tab.kind === "designer"
                ? `设计: ${tab.ctrl.tableName}`
                : `Redis db${tab.ctrl.dbIndex}`;
      el.innerHTML = `<span>${escapeHtml(title)}</span><button class="nc-tab-close" title="关闭">×</button>`;
      el.onclick = (e) => {
        if ((e.target as HTMLElement).classList.contains("nc-tab-close")) return;
        this.activeTabIdx = idx;
        this.renderRibbon();
        this.renderTabsAndPane();
      };
      // Middle-click directly closes the tab
      el.addEventListener("auxclick", (e) => {
        if (e.button === 1) {
          e.preventDefault();
          this.closeTabsByFilter((_, i) => i !== idx);
        }
      });
      // Right-click opens Desktop-style tab context menu (never browser default menu!)
      el.addEventListener("contextmenu", (e) => {
        e.preventDefault();
        e.stopPropagation();
        this.openTabContextMenu(e.clientX, e.clientY, idx, tab);
      });
      (el.querySelector(".nc-tab-close") as HTMLElement).onclick = (e) => {
        e.stopPropagation();
        this.closeTabsByFilter((_, i) => i !== idx);
      };
      this.tabsEl.appendChild(el);
    });
  }

  private renderActivePane() {
    const tab = this.tabs[this.activeTabIdx];
    if (!tab) {
      this.mountedTabId = null;
      this.paneEl.innerHTML = `
        <div class="nc-welcome">
          <h1>RowCraft</h1>
          <p>纯 Rust 原生高性能数据库工作台 · Tauri 2.0 DirectWrite 锐利渲染 · 双击左侧连接打开数据库</p>
          <div class="nc-welcome-actions">
            <button class="btn" data-w="Postgres">+ 新建 PostgreSQL</button>
            <button class="btn" data-w="MySql">+ 新建 MySQL</button>
            <button class="btn" data-w="Sqlite">+ 打开 SQLite</button>
            <button class="btn" data-w="Redis">+ 新建 Redis</button>
          </div>
        </div>
      `;
      this.paneEl.querySelectorAll<HTMLButtonElement>("[data-w]").forEach((b) => {
        b.onclick = () => this.openConnectionModal(null, b.dataset.w as DbKind);
      });
      return;
    }

    // Unmount previous Monaco / controller cleanly when switching tabs
    if (this.mountedTabId && this.mountedTabId !== tab.tabId) {
      for (const t of this.tabs) {
        if (t.tabId === this.mountedTabId) {
          if (t.kind === "table") t.ctrl.unmount();
          else if (t.kind === "sql") t.ctrl.unmount();
          else if (t.kind === "designer") t.ctrl.unmount();
          else if (t.kind === "redis") t.ctrl.unmount();
        }
      }
    }
    this.mountedTabId = tab.tabId;

    if (tab.kind === "objects") {
      this.renderObjectListPane(tab);
    } else if (tab.kind === "table") {
      tab.ctrl.mount(this.paneEl);
    } else if (tab.kind === "sql") {
      tab.ctrl.mount(this.paneEl);
    } else if (tab.kind === "designer") {
      tab.ctrl.mount(this.paneEl);
    } else if (tab.kind === "redis") {
      tab.ctrl.mount(this.paneEl);
    }
  }

  private renderObjectListPane(tab: Extract<WorkspaceTab, { kind: "objects" }>) {
    const conn = this.findConn(tab.connId);
    const tables = this.getRuntime(tab.connId).tablesByDb.get(tab.database) ?? [];

    this.paneEl.innerHTML = "";
    const wrap = document.createElement("div");
    wrap.className = "nc-obj-wrap";

    const bar = document.createElement("div");
    bar.className = "nc-obj-bar";
    bar.innerHTML = `
      <span style="font-size:13px">${escapeHtml(conn?.name ?? "")} / <strong>${escapeHtml(tab.database)}</strong></span>
      <button class="btn btn-sm btn-primary" data-o="newtbl">+ 新建表</button>
      <button class="btn btn-sm" data-o="newsql">新建查询</button>
      <button class="btn btn-sm" data-o="ref">刷新</button>
      <input data-ofilt value="${escapeHtml(tab.filter)}" placeholder="搜索表名或注释..." style="margin-left:auto;height:25px;width:210px;border:1px solid var(--border);border-radius:5px;padding:0 8px;background:var(--bg-panel)" />
    `;
    (bar.querySelector('[data-o="newtbl"]') as HTMLElement).onclick = () => this.openNewDesigner();
    (bar.querySelector('[data-o="newsql"]') as HTMLElement).onclick = () => this.openNewSqlTab();
    (bar.querySelector('[data-o="ref"]') as HTMLElement).onclick = () => void this.loadTablesForDb(tab.connId, tab.database);
    wrap.appendChild(bar);

    const tw = document.createElement("div");
    tw.className = "nc-obj-table-wrap";
    const tbl = document.createElement("table");
    tbl.className = "nc-std-table";
    tbl.innerHTML = `<thead><tr><th>名称</th><th style="width:90px">类型</th><th style="width:90px">Schema</th><th style="width:100px">估算行数</th><th style="width:105px">引擎</th><th>注释</th><th class="nc-col-fixed-center" style="width:128px">操作</th></tr></thead>`;
    const tb = document.createElement("tbody");

    const renderRows = () => {
      tb.innerHTML = "";
      const q = tab.filter.trim().toLowerCase();
      const filtered = q
        ? tables.filter((t) => t.name.toLowerCase().includes(q) || t.comment.toLowerCase().includes(q))
        : tables;
      for (const t of filtered) {
        const tr = document.createElement("tr");
        tr.innerHTML = `
          <td style="cursor:pointer">${escapeHtml(t.name)}</td>
          <td><span class="nc-kind-pill">${escapeHtml(t.kind)}</span></td>
          <td style="color:var(--text-secondary)">${escapeHtml(t.schema)}</td>
          <td>${t.row_estimate != null ? t.row_estimate.toLocaleString("en-US") : "—"}</td>
          <td style="color:var(--text-secondary)">${escapeHtml(t.engine)}</td>
          <td style="color:var(--text-secondary)">${escapeHtml(t.comment)}</td>
          <td class="nc-col-fixed-center">
            <button class="btn btn-sm btn-ghost" data-open>打开</button>
            <button class="btn btn-sm btn-ghost" data-des>设计</button>
          </td>
        `;
        tr.ondblclick = () => this.openTableTab(tab.connId, tab.database, t.schema, t.name);
        tr.onclick = () => void this.inspectTable(tab.connId, tab.database, t.schema, t.name);
        (tr.querySelector("[data-open]") as HTMLElement).onclick = (e) => {
          e.stopPropagation();
          this.openTableTab(tab.connId, tab.database, t.schema, t.name);
        };
        (tr.querySelector("[data-des]") as HTMLElement).onclick = (e) => {
          e.stopPropagation();
          void this.openEditDesigner(tab.connId, tab.database, t.schema, t.name);
        };
        tb.appendChild(tr);
      }
    };

    const fi = bar.querySelector<HTMLInputElement>("[data-ofilt]")!;
    fi.oninput = () => {
      tab.filter = fi.value;
      renderRows();
    };

    renderRows();
    tbl.appendChild(tb);
    tw.appendChild(tbl);
    wrap.appendChild(tw);
    this.paneEl.appendChild(wrap);
  }

  private renderInspector() {
    const tabsBar = document.getElementById("nc_insp_tabs")!;
    tabsBar.innerHTML = "";
    const defs: [typeof this.inspectorTab, string][] = [
      ["info", "信息"],
      ["indexes", "索引"],
      ["fks", "外键"],
      ["ddl", "DDL"],
    ];
    for (const [id, lbl] of defs) {
      const b = document.createElement("button");
      b.className = this.inspectorTab === id ? "active" : "";
      b.textContent = lbl;
      b.onclick = () => {
        this.inspectorTab = id;
        this.renderInspector();
      };
      tabsBar.appendChild(b);
    }

    const body = this.inspectorBodyEl;
    const s = this.inspectedSchema;
    if (!s) {
      body.innerHTML = `<div style="color:var(--text-muted)">选中数据表或任意单元格即可查看字段元信息。</div>`;
      return;
    }

    if (this.inspectorTab === "info") {
      const col = this.inspectedCol;
      body.innerHTML = `
        <div class="nc-kv"><div class="nc-kv-label">数据表</div><div class="nc-kv-val">${escapeHtml(s.schema)}.${escapeHtml(s.table_name)}</div></div>
        ${s.table_comment ? `<div class="nc-kv"><div class="nc-kv-label">表注释</div><div class="nc-kv-val">${escapeHtml(s.table_comment)}</div></div>` : ""}
        ${s.auto_inc_sequence || s.auto_inc_next != null ? `<div class="nc-kv"><div class="nc-kv-label">自增序列</div><div class="nc-kv-val">${escapeHtml(s.auto_inc_sequence ?? "AUTO_INCREMENT")} (next=${s.auto_inc_next ?? "?"})</div></div>` : ""}
        ${this.inspectedSelInfo ? `<div style="background:var(--accent-soft);border:1px solid rgba(37,99,235,0.22);border-radius:6px;padding:7px 9px;margin:8px 0;font-size:11.5px;color:var(--accent)">${escapeHtml(this.inspectedSelInfo)}</div>` : ""}
        ${col ? `
          <div style="border-top:1px solid var(--border);margin:8px 0;padding-top:8px">
            <div class="nc-kv"><div class="nc-kv-label">当前字段</div><div class="nc-kv-val">${col.is_primary_key ? '<span class="tv-col-pk">PK </span>' : ""}${escapeHtml(col.name)}${col.is_auto_increment ? ' <span class="nc-kind-pill">自增</span>' : ""}</div></div>
            <div class="nc-kv"><div class="nc-kv-label">数据类型</div><div class="nc-kv-val">${escapeHtml(col.data_type)}</div></div>
            <div class="nc-kv"><div class="nc-kv-label">允许 NULL</div><div class="nc-kv-val">${col.nullable ? "是" : "否"}</div></div>
            <div class="nc-kv"><div class="nc-kv-label">默认值</div><div class="nc-kv-val">${escapeHtml(col.default_value ?? "—")}</div></div>
            <div class="nc-kv"><div class="nc-kv-label">注释</div><div class="nc-kv-val">${escapeHtml(col.comment || "—")}</div></div>
          </div>
        ` : ""}
        <div style="border-top:1px solid var(--border);margin-top:8px;padding-top:8px">
          <div class="nc-kv-label" style="margin-bottom:4px">全部字段 (${s.columns.length})</div>
          ${s.columns
            .map(
              (c) =>
                `<div style="display:flex;justify-content:space-between;padding:2px 0;font-size:11.5px"><span>${c.is_primary_key ? '<span class="tv-col-pk">PK </span>' : ""}${escapeHtml(c.name)}</span><span style="color:var(--text-muted)">${escapeHtml(c.data_type)}</span></div>`
            )
            .join("")}
        </div>
      `;
    } else if (this.inspectorTab === "indexes") {
      body.innerHTML =
        s.indexes.length === 0
          ? `<div style="color:var(--text-muted)">无索引</div>`
          : s.indexes
              .map(
                (i) =>
                  `<div style="border:1px solid var(--border);border-radius:6px;padding:7px;margin-bottom:6px"><div><strong>${escapeHtml(i.name)}</strong> ${i.is_unique ? '<span class="nc-kind-pill">UNIQUE</span>' : ""}</div><div style="color:var(--text-muted);font-size:11.5px;margin-top:3px">${escapeHtml(i.columns.join(", "))} (${escapeHtml(i.index_type)})</div></div>`
              )
              .join("");
    } else if (this.inspectorTab === "fks") {
      body.innerHTML =
        s.foreign_keys.length === 0
          ? `<div style="color:var(--text-muted)">无外键约束</div>`
          : s.foreign_keys
              .map(
                (f) =>
                  `<div style="border:1px solid var(--border);border-radius:6px;padding:7px;margin-bottom:6px"><div>${escapeHtml(f.name)}</div><div style="color:var(--text-muted);font-size:11.5px;margin-top:3px">${escapeHtml(f.from_column)} → ${escapeHtml(f.to_table)}.${escapeHtml(f.to_column)}</div></div>`
              )
              .join("");
    } else {
      body.innerHTML = `<button class="btn btn-sm" id="nc_copy_ddl">复制 DDL</button><pre class="nc-ddl-pre">${escapeHtml(s.ddl)}</pre>`;
      document.getElementById("nc_copy_ddl")!.onclick = () => {
        void navigator.clipboard.writeText(s.ddl);
        this.setStatus("已复制建表 DDL");
      };
    }
  }

  private renderStatusBar() {
    this.statusEl.innerHTML = `
      <span class="${this.statusErr ? "err" : ""}">${escapeHtml(this.statusMsg)}</span>
      <span>搜索模式: ${this.state.search_mode === "Exact" ? "精确" : "模糊"}  |  Tauri 2.0 + 纯 Rust 原生引擎</span>
    `;
  }

  // ===== CONNECTION MODAL (常规 | SSH 隧道 + 8 色块 + 自由取色器 + URI 导入) =====
  private openConnectionModal(existing: ConnectionConfig | null, defaultKind: DbKind = "Postgres") {
    const isEdit = existing !== null;
    const draft: ConnectionConfig = existing
      ? { tls_mode: "Disable", tls_ca_cert: "", tls_accept_invalid_certs: false, ...existing }
      : newConnectionTemplate(defaultKind);
    let production = !!this.workspace["production:" + draft.id];
    let activeTab: "general" | "tls" | "ssh" = "general";

    const backdrop = document.createElement("div");
    backdrop.className = "nc-backdrop";

    const renderModal = () => {
      const tlsActive = draft.tls_mode && draft.tls_mode !== "Disable";
      backdrop.innerHTML = `
        <div class="nc-modal" style="width:520px">
          <div class="nc-modal-head">
            <span>${isEdit ? "编辑" : "新建"} ${dbLabel(draft.kind)} 连接</span>
            <button class="nc-icon-btn" data-x>✕</button>
          </div>
          <div class="nc-modal-body" style="display:flex;flex-direction:column;gap:10px">
            ${!isEdit ? `
              <div style="display:flex;gap:5px;flex-wrap:wrap">
                ${(["Postgres", "MySql", "Sqlite", "Redis"] as DbKind[])
                  .map(
                    (k) =>
                      `<button class="btn btn-sm ${draft.kind === k ? "btn-primary" : ""}" data-dk="${k}">[${dbShortTag(k)}] ${dbLabel(k)}</button>`
                  )
                  .join("")}
              </div>
              <div style="display:flex;gap:6px">
                <input data-uri placeholder="粘贴 postgres:// / mysql:// / redis:// / sqlite:// 一键解析" style="flex:1;height:26px;border:1px solid var(--border);border-radius:5px;padding:0 8px;background:var(--bg-panel)" />
                <button class="btn btn-sm" data-parse-uri>解析</button>
              </div>
            ` : ""}
            ${draft.kind !== "Sqlite" ? `
              <div style="display:flex;gap:6px;border-bottom:1px solid var(--border);padding-bottom:6px">
                <button class="btn btn-sm btn-ghost ${activeTab === "general" ? "active" : ""}" data-mt="general">常规</button>
                ${draft.kind === "Postgres" || draft.kind === "MySql" ? `<button class="btn btn-sm btn-ghost ${activeTab === "tls" ? "active" : ""}" data-mt="tls">TLS / SSL${tlsActive ? " ●" : ""}</button>` : ""}
                <button class="btn btn-sm btn-ghost ${activeTab === "ssh" ? "active" : ""}" data-mt="ssh">SSH 隧道${draft.ssh_enabled ? " ●" : ""}</button>
              </div>
            ` : ""}
            ${activeTab === "tls" && (draft.kind === "Postgres" || draft.kind === "MySql") ? `
              <div class="nc-form-grid">
                <span>TLS 模式:</span>
                <select data-f="tls_mode">
                  <option value="Disable" ${draft.tls_mode === "Disable" ? "selected" : ""}>禁用 (Disable)</option>
                  <option value="Prefer" ${draft.tls_mode === "Prefer" ? "selected" : ""}>优先加密，失败回退 (Prefer)</option>
                  <option value="Require" ${draft.tls_mode === "Require" ? "selected" : ""}>强制加密 (Require · 适用于大多数云库)</option>
                  <option value="VerifyCa" ${draft.tls_mode === "VerifyCa" ? "selected" : ""}>校验 CA 证书 (Verify-CA)</option>
                  <option value="VerifyFull" ${draft.tls_mode === "VerifyFull" ? "selected" : ""}>校验 CA 与主机名 (Verify-Full)</option>
                </select>
                <span>CA 证书 (可选):</span>
                <div style="display:flex;gap:6px">
                  <input data-f="tls_ca_cert" value="${escapeHtml(draft.tls_ca_cert ?? "")}" placeholder="留空则使用系统根证书" style="flex:1" ${!tlsActive ? "disabled" : ""} />
                  <button class="btn btn-sm" data-pick-ca ${!tlsActive ? "disabled" : ""}>浏览...</button>
                </div>
                <span>自签名证书:</span>
                <label style="display:flex;align-items:center;gap:6px;cursor:pointer;${!tlsActive ? "opacity:0.45;pointer-events:none" : ""}">
                  <input type="checkbox" data-f="tls_accept_invalid_certs" ${draft.tls_accept_invalid_certs ? "checked" : ""} />
                  <span>Require 模式下允许自签名证书</span>
                </label>
              </div>
              <div style="background:var(--accent-soft);border-radius:6px;padding:6px 10px;font-size:11.5px;color:var(--accent)">
                使用系统原生 Schannel TLS 加密通道，支持阿里云 RDS / AWS RDS / Supabase / Neon 等要求 SSL 的云数据库。
              </div>
            ` : activeTab === "ssh" && draft.kind !== "Sqlite" ? `
              <label style="display:flex;align-items:center;gap:6px;cursor:pointer">
                <input type="checkbox" data-f="ssh_enabled" ${draft.ssh_enabled ? "checked" : ""} />
                <span>启用 SSH 隧道（通过跳板机加密转发访问内网数据库）</span>
              </label>
              <div class="nc-form-grid" style="${draft.ssh_enabled ? "" : "opacity:0.45;pointer-events:none"}">
                <span>SSH 主机:</span><input data-f="ssh_host" value="${escapeHtml(draft.ssh_host)}" placeholder="例如 198.51.100.10" />
                <span>SSH 端口:</span><input data-f="ssh_port" value="${draft.ssh_port || 22}" style="width:120px" />
                <span>SSH 用户名:</span><input data-f="ssh_username" value="${escapeHtml(draft.ssh_username)}" placeholder="root" />
                <span>SSH 密码:</span><input type="password" data-f="ssh_password" value="${escapeHtml(draft.ssh_password)}" placeholder="密码认证时填写" />
                <span>SSH 私钥 (可选):</span>
                <div style="display:flex;gap:6px">
                  <input data-f="ssh_private_key" value="${escapeHtml(draft.ssh_private_key)}" placeholder="留空则使用密码认证" style="flex:1" />
                  <button class="btn btn-sm" data-pick-key>浏览...</button>
                </div>
                <span>私钥口令:</span><input type="password" data-f="ssh_passphrase" value="${escapeHtml(draft.ssh_passphrase)}" placeholder="无加密可留空" />
              </div>
              <div style="background:var(--accent-soft);border-radius:6px;padding:6px 10px;font-size:11.5px;color:var(--accent)">
                转发链路: 本机随机端口 ==&gt; SSH (${escapeHtml(draft.ssh_username || "root")}@${escapeHtml(draft.ssh_host || "<SSH主机>")}:${draft.ssh_port || 22}) ==&gt; 目标库 ${escapeHtml(draft.host)}:${draft.port}
              </div>
            ` : `
              <div class="nc-form-grid">
                <span>连接名称:</span><input data-f="name" value="${escapeHtml(draft.name)}" />
                ${draft.kind === "Sqlite" ? `
                  <span>数据库文件:</span>
                  <div style="display:flex;gap:6px">
                    <input data-f="file_path" value="${escapeHtml(draft.file_path)}" placeholder="选择 .db / .sqlite 文件" style="flex:1" />
                    <button class="btn btn-sm" data-pick-sq>浏览...</button>
                  </div>
                ` : `
                  <span>主机 (Host):</span><input data-f="host" value="${escapeHtml(draft.host)}" />
                  <span>端口 (Port):</span><input data-f="port" value="${draft.port}" style="width:120px" />
                  <span>用户名:</span><input data-f="username" value="${escapeHtml(draft.username)}" />
                  <span>密码:</span><input type="password" data-f="password" value="${escapeHtml(draft.password)}" />
                  ${draft.kind === "Redis"
                    ? `<span>默认库 (0-15):</span><input type="number" min="0" max="15" data-f="redis_db" value="${draft.redis_db}" style="width:120px" />`
                    : `<span>初始数据库:</span><input data-f="database" value="${escapeHtml(draft.database)}" placeholder="${draft.kind === "Postgres" ? "postgres" : "可留空列出全部库"}" />`}
                `}
                <span>操作保护:</span><div>
                  <label><input type="checkbox" data-f="read_only" ${draft.read_only ? "checked" : ""}> 只读（浏览及导出）</label>
                  <label><input type="checkbox" data-f="production" ${production ? "checked" : ""}> 生产库 · 执行前确认</label>
                </div>
                <span>颜色标识:</span>
                <div class="nc-swatches">
                  <span class="nc-swatch clear ${!draft.color_tag ? "active" : ""}" data-col="" title="无颜色">×</span>
                  ${COLOR_SWATCHES.map(
                    (hex) =>
                      `<span class="nc-swatch ${resolveTagColor(draft.color_tag) === hex ? "active" : ""}" style="background:${hex}" data-col="${hex}"></span>`
                  ).join("")}
                  <label class="nc-swatch clear" title="自由选择任意颜色" style="position:relative;overflow:hidden">
                    +
                    <input type="color" data-custom-col value="${resolveTagColor(draft.color_tag) ?? "#3B82F6"}" style="position:absolute;inset:0;opacity:0;cursor:pointer" />
                  </label>
                  <button class="btn btn-sm" data-rand-col title="随机颜色">随机</button>
                </div>
              </div>
            `}
            <div data-test-out style="font-size:12px;min-height:18px"></div>
          </div>
          <div class="nc-modal-foot">
            <button class="btn" data-test>测试连接</button>
            <div style="display:flex;gap:8px">
              <button class="btn" data-x>取消</button>
              <button class="btn btn-primary" data-save>保存并连接</button>
            </div>
          </div>
        </div>
      `;

      const bindField = (name: string, fn: (val: string) => void) => {
        const el = backdrop.querySelector<HTMLInputElement>(`[data-f="${name}"]`);
        if (el) el.oninput = () => fn(el.value);
      };
      bindField("name", (v) => { draft.name = v; });
      bindField("host", (v) => { draft.host = v; });
      bindField("port", (v) => { const n = parseInt(v, 10); if (!Number.isNaN(n)) draft.port = n; });
      bindField("username", (v) => { draft.username = v; });
      bindField("password", (v) => { draft.password = v; });
      bindField("database", (v) => { draft.database = v; });
      bindField("file_path", (v) => { draft.file_path = v; });
      bindField("redis_db", (v) => { draft.redis_db = Math.max(0, Math.min(15, parseInt(v, 10) || 0)); });
      bindField("ssh_host", (v) => { draft.ssh_host = v; });
      bindField("ssh_port", (v) => { const n = parseInt(v, 10); if (!Number.isNaN(n)) draft.ssh_port = n; });
      bindField("ssh_username", (v) => { draft.ssh_username = v; });
      bindField("ssh_password", (v) => { draft.ssh_password = v; });
      bindField("ssh_private_key", (v) => { draft.ssh_private_key = v; });
      bindField("ssh_passphrase", (v) => { draft.ssh_passphrase = v; });
      bindField("tls_ca_cert", (v) => { draft.tls_ca_cert = v; });

      const tlsSel = backdrop.querySelector<HTMLSelectElement>('[data-f="tls_mode"]');
      if (tlsSel) tlsSel.onchange = () => { draft.tls_mode = tlsSel.value as TlsMode; renderModal(); };
      const tlsInv = backdrop.querySelector<HTMLInputElement>('[data-f="tls_accept_invalid_certs"]');
      if (tlsInv) tlsInv.onchange = () => { draft.tls_accept_invalid_certs = tlsInv.checked; };
      const pickCa = backdrop.querySelector<HTMLElement>("[data-pick-ca]");
      if (pickCa) pickCa.onclick = async () => {
        const p = await invoke<string | null>("pick_tls_ca_file");
        if (p) { draft.tls_ca_cert = p; renderModal(); }
      };

      const ro = backdrop.querySelector<HTMLInputElement>('[data-f="read_only"]');
      if (ro) ro.onchange = () => { draft.read_only = ro.checked; };
      const prod = backdrop.querySelector<HTMLInputElement>('[data-f="production"]');
      if (prod) prod.onchange = () => { production = prod.checked; };
      const sshChk = backdrop.querySelector<HTMLInputElement>('[data-f="ssh_enabled"]');
      if (sshChk) sshChk.onchange = () => { draft.ssh_enabled = sshChk.checked; renderModal(); };

      backdrop.querySelectorAll<HTMLButtonElement>("[data-dk]").forEach((b) => {
        b.onclick = () => {
          const prevId = draft.id;
          Object.assign(draft, newConnectionTemplate(b.dataset.dk as DbKind), { id: prevId });
          activeTab = "general";
          renderModal();
        };
      });
      backdrop.querySelectorAll<HTMLButtonElement>("[data-mt]").forEach((b) => {
        b.onclick = () => { activeTab = b.dataset.mt as "general" | "tls" | "ssh"; renderModal(); };
      });
      backdrop.querySelectorAll<HTMLElement>("[data-col]").forEach((s) => {
        s.onclick = () => { draft.color_tag = s.dataset.col ?? ""; renderModal(); };
      });
      const customCol = backdrop.querySelector<HTMLInputElement>("[data-custom-col]");
      if (customCol) customCol.onchange = () => { draft.color_tag = customCol.value.toUpperCase(); renderModal(); };
      const randCol = backdrop.querySelector<HTMLElement>("[data-rand-col]");
      if (randCol) randCol.onclick = () => {
        const hex = `#${Math.floor(Math.random() * 0xffffff).toString(16).padStart(6, "0").toUpperCase()}`;
        draft.color_tag = hex;
        renderModal();
      };

      const pickSq = backdrop.querySelector<HTMLElement>("[data-pick-sq]");
      if (pickSq) pickSq.onclick = async () => {
        const p = await invoke<string | null>("pick_sqlite_file");
        if (p) { draft.file_path = p; renderModal(); }
      };
      const pickKey = backdrop.querySelector<HTMLElement>("[data-pick-key]");
      if (pickKey) pickKey.onclick = async () => {
        const p = await invoke<string | null>("pick_ssh_key_file");
        if (p) { draft.ssh_private_key = p; renderModal(); }
      };
      const parseBtn = backdrop.querySelector<HTMLElement>("[data-parse-uri]");
      if (parseBtn) parseBtn.onclick = async () => {
        const uri = (backdrop.querySelector("[data-uri]") as HTMLInputElement).value.trim();
        if (!uri) return;
        try {
          const parsed = await invoke<ConnectionConfig>("parse_connection_uri", { uri });
          Object.assign(draft, parsed, { id: draft.id });
          renderModal();
        } catch (err) {
          (backdrop.querySelector("[data-test-out]") as HTMLElement).innerHTML = `<span style="color:var(--danger)">✗ ${escapeHtml(String(err))}</span>`;
        }
      };

      backdrop.querySelectorAll("[data-x]").forEach((el) => ((el as HTMLElement).onclick = () => backdrop.remove()));
      (backdrop.querySelector("[data-test]") as HTMLElement).onclick = async () => {
        const out = backdrop.querySelector("[data-test-out]") as HTMLElement;
        out.innerHTML = `<span style="color:var(--text-muted)">正在测试连接...</span>`;
        try {
          const msg = await invoke<string>("test_connection", { cfg: draft });
          out.innerHTML = `<span style="color:var(--success)">✓ ${escapeHtml(msg)}</span>`;
        } catch (err) {
          out.innerHTML = `<span style="color:var(--danger)">✗ ${escapeHtml(String(err))}</span>`;
        }
      };
      (backdrop.querySelector("[data-save]") as HTMLElement).onclick = async () => {
        try {
          await this.saveWorkspace("production:" + draft.id, production || null);
        } catch { return; }
        const idx = this.state.connections.findIndex((c) => c.id === draft.id);
        if (idx >= 0) {
          this.state.connections[idx] = { ...draft };
          await invoke("close_connection", { connId: draft.id }).catch(() => {});
        } else {
          this.state.connections.push({ ...draft });
        }
        await this.persist();
        backdrop.remove();
        this.renderSidebar();
        void this.connectById(draft.id);
      };
    };

    renderModal();
    document.body.appendChild(backdrop);
  }

  // ===== OPERATION HISTORY & ONE-CLICK ATOMIC ROLLBACK MODAL (TABLE DIFF + SQL + LEFT/CENTER/RIGHT!) =====
  private openOpHistoryModal() {
    openRollbackHistoryModal({
      getConnectedInfo: () => {
        const ids = this.getConnectedConnIds();
        const names = Array.from(ids)
          .map((id) => this.findConn(id)?.name)
          .filter((n): n is string => Boolean(n));
        return { ids, names, history: this.getConnectedOpHistory() };
      },
      onClearConnected: async () => {
        const curIds = this.getConnectedConnIds();
        this.state.op_history = this.state.op_history.filter((o) => !curIds.has(o.conn_id));
        await this.persist();
        this.renderRibbon();
      },
      onNotify: (msg, isErr) => this.setStatus(msg, isErr),
      onExecuteRollback: async (op) => {
        const cfg = this.findConn(op.conn_id);
        if (!cfg) {
          this.setStatus("找不到原连接配置，无法回滚", true);
          return false;
        }
        try {
          const msg = await invoke<string>("rollback_operation", {
            cfg,
            database: op.database,
            statements: op.rollback_sql,
          });
          op.rolled_back = true;
          await this.persist();
          this.renderRibbon();
          this.setStatus(msg);
          for (const t of this.tabs) {
            if (t.kind === "table" && t.ctrl.connId === op.conn_id && t.ctrl.table === op.table) {
              void t.ctrl.reload(false, true);
            }
          }
          return true;
        } catch (err) {
          this.setStatus(`回滚失败（已自动撤销事务）: ${err}`, true);
          return false;
        }
      },
    });
  }

  // ===== CTRL+K GLOBAL QUICK JUMP =====
  private openQuickJump() {
    const backdrop = document.createElement("div");
    backdrop.className = "nc-backdrop";
    backdrop.style.alignItems = "flex-start";
    backdrop.style.paddingTop = "80px";

    const items: { title: string; sub: string; kind: DbKind; run: () => void }[] = [];
    for (const c of this.state.connections) {
      items.push({
        title: c.name,
        sub: `连接 · ${c.host}:${c.port}`,
        kind: c.kind,
        run: () => void this.connectById(c.id),
      });
      const rt = this.runtime.get(c.id);
      if (rt?.connected) {
        for (const [db, tbls] of rt.tablesByDb.entries()) {
          for (const t of tbls) {
            items.push({
              title: t.name,
              sub: `${c.name} / ${db} · ${t.kind}`,
              kind: c.kind,
              run: () => this.openTableTab(c.id, db, t.schema, t.name),
            });
          }
        }
      }
    }

    backdrop.innerHTML = `
      <div class="nc-modal" style="width:540px">
        <div class="nc-modal-head">
          <span>全局快速跳转 (Ctrl+K)</span>
          <button class="nc-icon-btn" data-x>✕</button>
        </div>
        <div class="nc-modal-body" style="display:flex;flex-direction:column;gap:8px">
          <input data-q placeholder="搜索连接或表名... (Enter 打开，ESC 退出)" style="height:32px;border:1px solid var(--accent);border-radius:6px;padding:0 10px;background:var(--bg-panel);outline:none" />
          <div data-list style="max-height:320px;overflow-y:auto;display:flex;flex-direction:column;gap:4px"></div>
        </div>
      </div>
    `;
    const qIn = backdrop.querySelector<HTMLInputElement>("[data-q]")!;
    const listEl = backdrop.querySelector<HTMLElement>("[data-list]")!;
    let selIdx = 0;
    let filtered = items.slice(0, 24);

    const draw = () => {
      const q = qIn.value.trim().toLowerCase();
      filtered = items.filter((it) => !q || it.title.toLowerCase().includes(q) || it.sub.toLowerCase().includes(q)).slice(0, 24);
      if (selIdx >= filtered.length) selIdx = 0;
      listEl.innerHTML = "";
      filtered.forEach((it, i) => {
        const row = document.createElement("div");
        row.style.cssText = `display:flex;align-items:center;justify-content:space-between;padding:7px 10px;border-radius:6px;cursor:pointer;background:${i === selIdx ? "var(--accent-soft)" : "var(--bg-chrome)"};color:${i === selIdx ? "var(--accent)" : "var(--text-primary)"}`;
        row.innerHTML = `<span><span class="nc-db-badge ${it.kind}" style="margin-right:6px">${dbShortTag(it.kind)}</span>${escapeHtml(it.title)}</span><span style="font-size:11.5px;color:var(--text-muted)">${escapeHtml(it.sub)}</span>`;
        row.onclick = () => { backdrop.remove(); it.run(); };
        listEl.appendChild(row);
      });
    };
    qIn.oninput = draw;
    qIn.onkeydown = (e) => {
      if (e.key === "Escape") backdrop.remove();
      else if (e.key === "ArrowDown") { e.preventDefault(); selIdx = (selIdx + 1) % Math.max(1, filtered.length); draw(); }
      else if (e.key === "ArrowUp") { e.preventDefault(); selIdx = (selIdx - 1 + Math.max(1, filtered.length)) % Math.max(1, filtered.length); draw(); }
      else if (e.key === "Enter" && filtered[selIdx]) { backdrop.remove(); filtered[selIdx].run(); }
    };
    backdrop.querySelectorAll("[data-x]").forEach((el) => ((el as HTMLElement).onclick = () => backdrop.remove()));
    backdrop.onclick = (e) => { if (e.target === backdrop) backdrop.remove(); };
    document.body.appendChild(backdrop);
    draw();
    qIn.focus();
  }
}

const studio = new RowCraftStudio();
void studio.init();
