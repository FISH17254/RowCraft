import { invoke } from "@tauri-apps/api/core";
import { ICONS } from "./icons";
import {
  CellHAlign,
  ConnectionConfig,
  DbKind,
  ForeignKeyInfo,
  IndexInfo,
  TableSchemaDetail,
} from "./types";

interface DesignerCol {
  name: string;
  origName: string;
  dataType: string;
  nullable: boolean;
  isPk: boolean;
  isAutoInc: boolean;
  defaultVal: string;
  comment: string;
}

const DATA_TYPES = [
  "BIGINT", "INTEGER", "INT", "SMALLINT", "VARCHAR(64)", "VARCHAR(128)", "VARCHAR(255)",
  "TEXT", "BOOLEAN", "NUMERIC(12,2)", "DECIMAL(12,2)", "DOUBLE PRECISION",
  "TIMESTAMP", "TIMESTAMPTZ", "DATE", "JSONB", "JSON", "UUID", "BYTEA",
];

function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

function quoteId(name: string, kind: DbKind): string {
  return kind === "MySql" ? `\`${name.replace(/`/g, "``")}\`` : `"${name.replace(/"/g, '""')}"`;
}

export interface DesignerCallbacks {
  getConn: () => ConnectionConfig | undefined;
  getCellAlign: () => CellHAlign;
  onStatus: (msg: string, isErr?: boolean) => void;
  onDdlExecuted: (database: string) => void;
}

export class TableDesignerController {
  readonly tabId: string;
  readonly connId: string;
  readonly database: string;
  readonly schema: string;
  readonly isNew: boolean;
  tableName: string;
  tableComment = "";
  autoIncSeq = "";
  autoIncNext = "";
  autoIncStep = "1";
  columns: DesignerCol[] = [];
  origColumns: DesignerCol[] = [];
  indexes: IndexInfo[] = [];
  foreignKeys: ForeignKeyInfo[] = [];
  activeSubTab: "fields" | "indexes" | "fks" | "autoinc" | "options" | "sql" = "fields";
  private cb: DesignerCallbacks;
  private rootEl: HTMLElement | null = null;

  constructor(
    tabId: string,
    connId: string,
    database: string,
    schema: string,
    existing: TableSchemaDetail | null,
    cb: DesignerCallbacks
  ) {
    this.tabId = tabId;
    this.connId = connId;
    this.database = database;
    this.schema = schema || "public";
    this.cb = cb;

    if (existing) {
      this.isNew = false;
      this.tableName = existing.table_name;
      this.tableComment = existing.table_comment || "";
      this.autoIncSeq = existing.auto_inc_sequence || "";
      this.autoIncNext = existing.auto_inc_next != null ? String(existing.auto_inc_next) : "";
      this.autoIncStep = existing.auto_inc_step != null ? String(existing.auto_inc_step) : "1";
      this.columns = existing.columns.map((c) => ({
        name: c.name,
        origName: c.name,
        dataType: c.data_type,
        nullable: c.nullable,
        isPk: c.is_primary_key,
        isAutoInc: c.is_auto_increment,
        defaultVal: c.default_value ?? "",
        comment: c.comment || "",
      }));
      this.origColumns = this.columns.map((c) => ({ ...c }));
      this.indexes = existing.indexes.map((x) => ({ ...x, columns: [...x.columns] }));
      this.foreignKeys = existing.foreign_keys.map((x) => ({ ...x }));
    } else {
      this.isNew = true;
      this.tableName = "new_table";
      this.columns = [
        { name: "id", origName: "", dataType: "BIGINT", nullable: false, isPk: true, isAutoInc: true, defaultVal: "", comment: "主键 ID" },
        { name: "name", origName: "", dataType: "VARCHAR(128)", nullable: false, isPk: false, isAutoInc: false, defaultVal: "", comment: "名称" },
        { name: "created_at", origName: "", dataType: "TIMESTAMP", nullable: false, isPk: false, isAutoInc: false, defaultVal: "CURRENT_TIMESTAMP", comment: "创建时间" },
      ];
    }
  }

  generateDdl(): string {
    const cfg = this.cb.getConn();
    const kind: DbKind = cfg?.kind ?? "Postgres";
    const tblRef =
      kind === "Sqlite"
        ? quoteId(this.tableName, kind)
        : kind === "MySql"
          ? `${quoteId(this.database || this.schema, kind)}.${quoteId(this.tableName, kind)}`
          : `${quoteId(this.schema, kind)}.${quoteId(this.tableName, kind)}`;

    if (this.isNew) {
      const lines: string[] = [];
      for (const c of this.columns) {
        if (!c.name.trim()) continue;
        let dt = c.dataType || "VARCHAR(255)";
        let extra = "";
        if (c.isAutoInc) {
          if (kind === "Postgres") {
            dt = dt.toUpperCase().includes("BIG") ? "BIGSERIAL" : "SERIAL";
          } else if (kind === "MySql") {
            extra += " AUTO_INCREMENT";
          } else if (kind === "Sqlite") {
            dt = "INTEGER";
            extra += " PRIMARY KEY AUTOINCREMENT";
          }
        }
        let line = `  ${quoteId(c.name, kind)} ${dt}`;
        if (!c.nullable && !extra.includes("PRIMARY KEY")) line += " NOT NULL";
        if (c.defaultVal.trim() && !c.isAutoInc) line += ` DEFAULT ${c.defaultVal.trim()}`;
        line += extra;
        if (kind === "MySql" && c.comment.trim()) {
          line += ` COMMENT '${c.comment.replace(/'/g, "''")}'`;
        }
        lines.push(line);
      }
      const pks = this.columns.filter((c) => c.isPk && c.name.trim());
      if (pks.length > 0 && !(kind === "Sqlite" && pks.length === 1 && pks[0].isAutoInc)) {
        lines.push(`  PRIMARY KEY (${pks.map((c) => quoteId(c.name, kind)).join(", ")})`);
      }
      let sql = `CREATE TABLE ${tblRef} (\n${lines.join(",\n")}\n)`;
      if (kind === "MySql" && this.tableComment.trim()) {
        sql += ` COMMENT='${this.tableComment.replace(/'/g, "''")}'`;
      }
      sql += ";";

      if (kind === "Postgres") {
        if (this.tableComment.trim()) {
          sql += `\nCOMMENT ON TABLE ${tblRef} IS '${this.tableComment.replace(/'/g, "''")}';`;
        }
        for (const c of this.columns) {
          if (c.name.trim() && c.comment.trim()) {
            sql += `\nCOMMENT ON COLUMN ${tblRef}.${quoteId(c.name, kind)} IS '${c.comment.replace(/'/g, "''")}';`;
          }
        }
      }
      return sql;
    }

    // Alter existing table diff
    const stmts: string[] = [];
    const origMap = new Map(this.origColumns.map((c) => [c.origName, c]));
    const curOrigNames = new Set(this.columns.map((c) => c.origName).filter(Boolean));

    for (const oc of this.origColumns) {
      if (!curOrigNames.has(oc.origName)) {
        stmts.push(`ALTER TABLE ${tblRef} DROP COLUMN ${quoteId(oc.origName, kind)};`);
      }
    }
    for (const c of this.columns) {
      if (!c.name.trim()) continue;
      if (!c.origName) {
        let s = `ALTER TABLE ${tblRef} ADD COLUMN ${quoteId(c.name, kind)} ${c.dataType}`;
        if (!c.nullable) s += " NOT NULL";
        if (c.defaultVal.trim()) s += ` DEFAULT ${c.defaultVal.trim()}`;
        if (kind === "MySql" && c.comment.trim()) {
          s += ` COMMENT '${c.comment.replace(/'/g, "''")}'`;
        }
        s += ";";
        stmts.push(s);
        if (kind === "Postgres" && c.comment.trim()) {
          stmts.push(`COMMENT ON COLUMN ${tblRef}.${quoteId(c.name, kind)} IS '${c.comment.replace(/'/g, "''")}';`);
        }
      } else {
        const oc = origMap.get(c.origName);
        if (!oc) continue;
        if (c.name !== oc.name) {
          stmts.push(`ALTER TABLE ${tblRef} RENAME COLUMN ${quoteId(oc.name, kind)} TO ${quoteId(c.name, kind)};`);
        }
        if (kind === "Postgres") {
          if (c.dataType !== oc.dataType) {
            stmts.push(`ALTER TABLE ${tblRef} ALTER COLUMN ${quoteId(c.name, kind)} TYPE ${c.dataType};`);
          }
          if (c.nullable !== oc.nullable) {
            stmts.push(
              `ALTER TABLE ${tblRef} ALTER COLUMN ${quoteId(c.name, kind)} ${c.nullable ? "DROP NOT NULL" : "SET NOT NULL"};`
            );
          }
          if (c.defaultVal !== oc.defaultVal) {
            stmts.push(
              c.defaultVal.trim()
                ? `ALTER TABLE ${tblRef} ALTER COLUMN ${quoteId(c.name, kind)} SET DEFAULT ${c.defaultVal.trim()};`
                : `ALTER TABLE ${tblRef} ALTER COLUMN ${quoteId(c.name, kind)} DROP DEFAULT;`
            );
          }
          if (c.comment !== oc.comment) {
            stmts.push(`COMMENT ON COLUMN ${tblRef}.${quoteId(c.name, kind)} IS '${c.comment.replace(/'/g, "''")}';`);
          }
        } else if (kind === "MySql") {
          if (
            c.dataType !== oc.dataType ||
            c.nullable !== oc.nullable ||
            c.defaultVal !== oc.defaultVal ||
            c.comment !== oc.comment
          ) {
            let s = `ALTER TABLE ${tblRef} MODIFY COLUMN ${quoteId(c.name, kind)} ${c.dataType}`;
            s += c.nullable ? " NULL" : " NOT NULL";
            if (c.defaultVal.trim()) s += ` DEFAULT ${c.defaultVal.trim()}`;
            if (c.comment.trim()) s += ` COMMENT '${c.comment.replace(/'/g, "''")}'`;
            stmts.push(`${s};`);
          }
        }
      }
    }
    if (kind === "Postgres" && this.autoIncSeq.trim() && this.autoIncNext.trim()) {
      const nextNum = parseInt(this.autoIncNext.trim(), 10);
      if (!Number.isNaN(nextNum)) {
        stmts.push(`SELECT setval('${this.autoIncSeq.trim()}', ${nextNum}, false);`);
      }
    }
    return stmts.join("\n") || "-- 当前表结构无待提交变更";
  }

  mount(container: HTMLElement) {
    this.rootEl = container;
    this.render();
  }

  unmount() {
    this.rootEl = null;
  }

  render() {
    if (!this.rootEl) return;
    this.rootEl.innerHTML = "";
    const root = document.createElement("div");
    root.className = "des-root";

    // Top bar
    const bar = document.createElement("div");
    bar.className = "des-bar";
    bar.innerHTML = `
      <span style="font-size:13px">${this.isNew ? "新建表设计" : "修改表结构"}</span>
      <span class="nc-vsep"></span>
      <span>表名:</span>
      <input data-tname value="${escapeHtml(this.tableName)}" ${this.isNew ? "" : "readonly"} style="height:26px;width:200px;border:1px solid var(--border);border-radius:5px;padding:0 8px;background:var(--bg-panel)" />
      <button class="btn btn-sm" data-add>+ 添加字段</button>
      <button class="btn btn-sm btn-primary" data-exec>保存并执行 DDL</button>
    `;
    const tn = bar.querySelector<HTMLInputElement>("[data-tname]")!;
    tn.oninput = () => { this.tableName = tn.value; };
    (bar.querySelector("[data-add]") as HTMLElement).onclick = () => {
      this.columns.push({
        name: `col_${this.columns.length + 1}`,
        origName: "",
        dataType: "VARCHAR(128)",
        nullable: true,
        isPk: false,
        isAutoInc: false,
        defaultVal: "",
        comment: "",
      });
      this.render();
    };
    (bar.querySelector("[data-exec]") as HTMLElement).onclick = async () => {
      const cfg = this.cb.getConn();
      if (!cfg) return;
      const ddl = this.generateDdl();
      if (ddl.startsWith("--")) {
        this.cb.onStatus("当前无表结构修改需要执行");
        return;
      }
      try {
        const msg = await invoke<string>("execute_ddl", { cfg, database: this.database, sql: ddl });
        this.cb.onStatus(msg);
        this.cb.onDdlExecuted(this.database);
      } catch (err) {
        this.cb.onStatus(`DDL 执行失败: ${err}`, true);
      }
    };
    root.appendChild(bar);

    // Sub tabs
    const tabs = document.createElement("div");
    tabs.className = "des-subtabs";
    const tabDefs: [typeof this.activeSubTab, string][] = [
      ["fields", `字段 (${this.columns.length})`],
      ["indexes", `索引 (${this.indexes.length})`],
      ["fks", `外键 (${this.foreignKeys.length})`],
      ["autoinc", "自增 / 序列"],
      ["options", "选项 & 注释"],
      ["sql", "SQL 预览"],
    ];
    for (const [id, label] of tabDefs) {
      const b = document.createElement("button");
      b.className = `btn btn-sm btn-ghost${this.activeSubTab === id ? " active" : ""}`;
      b.textContent = label;
      b.onclick = () => {
        this.activeSubTab = id;
        this.render();
      };
      tabs.appendChild(b);
    }
    root.appendChild(tabs);

    const body = document.createElement("div");
    body.style.cssText = "flex:1;overflow:auto";

    if (this.activeSubTab === "fields") {
      const tbl = document.createElement("table");
      tbl.className = "nc-std-table";
      tbl.innerHTML = `<thead><tr><th>字段名</th><th>数据类型</th><th class="nc-col-fixed-center" style="width:52px">可空</th><th class="nc-col-fixed-center" style="width:52px">主键</th><th class="nc-col-fixed-center" style="width:52px">自增</th><th>默认值</th><th>注释</th><th class="nc-col-fixed-center" style="width:98px">操作</th></tr></thead>`;
      const tb = document.createElement("tbody");
      this.columns.forEach((c, idx) => {
        const tr = document.createElement("tr");
        tr.innerHTML = `
          <td><input data-f="name" value="${escapeHtml(c.name)}" style="width:100%;border:none;background:transparent;outline:none" /></td>
          <td><input list="nc_dt_list" data-f="dt" value="${escapeHtml(c.dataType)}" style="width:100%;border:none;background:transparent;outline:none" /></td>
          <td class="nc-col-fixed-center"><input type="checkbox" data-f="null" ${c.nullable ? "checked" : ""} /></td>
          <td class="nc-col-fixed-center"><input type="checkbox" data-f="pk" ${c.isPk ? "checked" : ""} /></td>
          <td class="nc-col-fixed-center"><input type="checkbox" data-f="ai" ${c.isAutoInc ? "checked" : ""} /></td>
          <td><input data-f="def" value="${escapeHtml(c.defaultVal)}" style="width:100%;border:none;background:transparent;outline:none" /></td>
          <td><input data-f="cmt" value="${escapeHtml(c.comment)}" style="width:100%;border:none;background:transparent;outline:none" /></td>
          <td class="nc-col-fixed-center">
            <span class="des-row-ops">
              ${idx > 0 ? `<button class="des-row-op-btn" data-op="up" title="上移">${ICONS.arrowUp}</button>` : ""}
              ${idx < this.columns.length - 1 ? `<button class="des-row-op-btn" data-op="dn" title="下移">${ICONS.arrowDown}</button>` : ""}
              <button class="des-row-op-btn del" data-op="del" title="删除字段">${ICONS.trash}</button>
            </span>
          </td>
        `;
        (tr.querySelector('[data-f="name"]') as HTMLInputElement).oninput = (e) => { c.name = (e.target as HTMLInputElement).value; };
        (tr.querySelector('[data-f="dt"]') as HTMLInputElement).oninput = (e) => { c.dataType = (e.target as HTMLInputElement).value; };
        (tr.querySelector('[data-f="null"]') as HTMLInputElement).onchange = (e) => { c.nullable = (e.target as HTMLInputElement).checked; };
        (tr.querySelector('[data-f="pk"]') as HTMLInputElement).onchange = (e) => { c.isPk = (e.target as HTMLInputElement).checked; };
        (tr.querySelector('[data-f="ai"]') as HTMLInputElement).onchange = (e) => { c.isAutoInc = (e.target as HTMLInputElement).checked; };
        (tr.querySelector('[data-f="def"]') as HTMLInputElement).oninput = (e) => { c.defaultVal = (e.target as HTMLInputElement).value; };
        (tr.querySelector('[data-f="cmt"]') as HTMLInputElement).oninput = (e) => { c.comment = (e.target as HTMLInputElement).value; };
        tr.querySelectorAll<HTMLButtonElement>("[data-op]").forEach((btn) => {
          btn.onclick = () => {
            const op = btn.dataset.op;
            if (op === "up" && idx > 0) {
              [this.columns[idx - 1], this.columns[idx]] = [this.columns[idx], this.columns[idx - 1]];
            } else if (op === "dn" && idx + 1 < this.columns.length) {
              [this.columns[idx + 1], this.columns[idx]] = [this.columns[idx], this.columns[idx + 1]];
            } else if (op === "del") {
              this.columns.splice(idx, 1);
            }
            this.render();
          };
        });
        tb.appendChild(tr);
      });
      tbl.appendChild(tb);
      const dl = document.createElement("datalist");
      dl.id = "nc_dt_list";
      dl.innerHTML = DATA_TYPES.map((t) => `<option value="${t}"></option>`).join("");
      body.append(dl, tbl);
    } else if (this.activeSubTab === "indexes") {
      body.innerHTML =
        this.indexes.length === 0
          ? `<div style="color:var(--text-muted);padding:12px">暂无索引</div>`
          : `<table class="nc-std-table"><thead><tr><th>索引名</th><th>字段</th><th>类型</th><th>唯一</th><th>主键</th></tr></thead><tbody>${this.indexes
              .map(
                (i) =>
                  `<tr><td>${escapeHtml(i.name)}</td><td>${escapeHtml(i.columns.join(", "))}</td><td>${escapeHtml(i.index_type)}</td><td>${i.is_unique ? "是" : "否"}</td><td>${i.is_primary ? "是" : "否"}</td></tr>`
              )
              .join("")}</tbody></table>`;
    } else if (this.activeSubTab === "fks") {
      body.innerHTML =
        this.foreignKeys.length === 0
          ? `<div style="color:var(--text-muted);padding:12px">暂无外键约束</div>`
          : `<table class="nc-std-table"><thead><tr><th>名称</th><th>本表列</th><th>引用表</th><th>引用列</th><th>ON DELETE</th><th>ON UPDATE</th></tr></thead><tbody>${this.foreignKeys
              .map(
                (f) =>
                  `<tr><td>${escapeHtml(f.name)}</td><td>${escapeHtml(f.from_column)}</td><td>${escapeHtml(f.to_table)}</td><td>${escapeHtml(f.to_column)}</td><td>${escapeHtml(f.on_delete)}</td><td>${escapeHtml(f.on_update)}</td></tr>`
              )
              .join("")}</tbody></table>`;
    } else if (this.activeSubTab === "autoinc") {
      const box = document.createElement("div");
      box.className = "nc-form-grid";
      box.style.maxWidth = "480px";
      box.innerHTML = `
        <span>自增序列名:</span><input data-ai-seq value="${escapeHtml(this.autoIncSeq)}" placeholder="例如 public.table_id_seq" />
        <span>下一个自增值:</span><input data-ai-next value="${escapeHtml(this.autoIncNext)}" placeholder="例如 1001" />
        <span>步长 (Step):</span><input data-ai-step value="${escapeHtml(this.autoIncStep)}" />
      `;
      (box.querySelector("[data-ai-seq]") as HTMLInputElement).oninput = (e) => { this.autoIncSeq = (e.target as HTMLInputElement).value; };
      (box.querySelector("[data-ai-next]") as HTMLInputElement).oninput = (e) => { this.autoIncNext = (e.target as HTMLInputElement).value; };
      (box.querySelector("[data-ai-step]") as HTMLInputElement).oninput = (e) => { this.autoIncStep = (e.target as HTMLInputElement).value; };
      body.appendChild(box);
    } else if (this.activeSubTab === "options") {
      const box = document.createElement("div");
      box.className = "nc-form-grid";
      box.style.maxWidth = "520px";
      box.innerHTML = `<span>表注释:</span><input data-tcmt value="${escapeHtml(this.tableComment)}" placeholder="输入表注释..." />`;
      (box.querySelector("[data-tcmt]") as HTMLInputElement).oninput = (e) => { this.tableComment = (e.target as HTMLInputElement).value; };
      body.appendChild(box);
    } else {
      body.innerHTML = `<pre class="nc-ddl-pre">${escapeHtml(this.generateDdl())}</pre>`;
    }

    root.appendChild(body);
    this.rootEl.appendChild(root);
  }
}
