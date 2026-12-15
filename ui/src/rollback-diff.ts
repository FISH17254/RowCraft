import { OperationLogEntry, RollbackRowDiff } from "./types";

export interface ResolvedOpDiff {
  columns: string[];
  pkCol: string;
  rows: RollbackRowDiff[];
  fromFallbackSql: boolean;
}

function escapeHtml(s: string): string {
  return String(s ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/** Clean a SQL literal token (removing PG ::type casts, outer parens, and SQL single-quote escaping). */
function cleanSqlLiteral(raw: string): string {
  let s = raw.trim();
  // Strip PG casts like ('abc')::text or (65)::int8 or NULL::text
  while (true) {
    const castMatch = s.match(/^([\s\S]+?)::[a-zA-Z0-9_\s\[\](),]+$/);
    if (castMatch) {
      s = castMatch[1].trim();
      continue;
    }
    if (s.startsWith("(") && s.endsWith(")") && isBalancedParens(s.slice(1, -1))) {
      s = s.slice(1, -1).trim();
      continue;
    }
    break;
  }
  if (/^null$/i.test(s)) return "NULL";
  if (s.startsWith("'") && s.endsWith("'") && s.length >= 2) {
    return s.slice(1, -1).replace(/''/g, "'");
  }
  return s;
}

function isBalancedParens(s: string): boolean {
  let depth = 0;
  let inStr = false;
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (inStr) {
      if (ch === "'" && s[i + 1] === "'") {
        i++;
      } else if (ch === "'") {
        inStr = false;
      }
    } else {
      if (ch === "'") inStr = true;
      else if (ch === "(") depth++;
      else if (ch === ")") {
        depth--;
        if (depth < 0) return false;
      }
    }
  }
  return depth === 0;
}

/** Split top-level comma-separated SQL items respecting quotes and nested parens. */
function splitSqlTopLevel(input: string): string[] {
  const out: string[] = [];
  let cur = "";
  let depth = 0;
  let inStr = false;
  for (let i = 0; i < input.length; i++) {
    const ch = input[i];
    if (inStr) {
      cur += ch;
      if (ch === "'" && input[i + 1] === "'") {
        cur += input[++i];
      } else if (ch === "'") {
        inStr = false;
      }
    } else {
      if (ch === "'") {
        inStr = true;
        cur += ch;
      } else if (ch === "(") {
        depth++;
        cur += ch;
      } else if (ch === ")") {
        depth = Math.max(0, depth - 1);
        cur += ch;
      } else if (ch === "," && depth === 0) {
        out.push(cur.trim());
        cur = "";
      } else {
        cur += ch;
      }
    }
  }
  if (cur.trim().length > 0) out.push(cur.trim());
  return out;
}

/** Extract top-level tuple groups `( ... ), ( ... )` from a VALUES clause. */
function parseValuesTuples(valuesBody: string): string[][] {
  const tuples: string[][] = [];
  let i = 0;
  const n = valuesBody.length;
  while (i < n) {
    if (valuesBody[i] === "(") {
      let depth = 1;
      let inStr = false;
      const start = i + 1;
      i++;
      while (i < n && depth > 0) {
        const ch = valuesBody[i];
        if (inStr) {
          if (ch === "'" && valuesBody[i + 1] === "'") i++;
          else if (ch === "'") inStr = false;
        } else {
          if (ch === "'") inStr = true;
          else if (ch === "(") depth++;
          else if (ch === ")") depth--;
        }
        i++;
      }
      const inner = valuesBody.slice(start, i - 1);
      tuples.push(splitSqlTopLevel(inner).map(cleanSqlLiteral));
    } else {
      i++;
    }
  }
  return tuples;
}

interface ParsedUpdateMap {
  pkCols: string[];
  changedCols: string[];
  /** pkKey -> { col -> value } */
  byPk: Map<string, Record<string, string>>;
}

function unquoteIdent(s: string): string {
  const t = s.trim();
  if ((t.startsWith('"') && t.endsWith('"')) || (t.startsWith("`") && t.endsWith("`"))) {
    return t.slice(1, -1).replace(/""/g, '"').replace(/``/g, "`");
  }
  return t;
}

/** Parse PostgreSQL batched `UPDATE ... SET ... FROM (VALUES ...) AS _v(...) WHERE ...` or simple `UPDATE ... SET ... WHERE ...`. */
function parseUpdateStatements(stmts: string[]): ParsedUpdateMap {
  const pkColSet = new Set<string>();
  const changedColSet = new Set<string>();
  const byPk = new Map<string, Record<string, string>>();

  for (const sql of stmts) {
    const trimmed = sql.trim();
    if (!/^update\b/i.test(trimmed)) continue;

    // 1. PostgreSQL FROM (VALUES ...) AS _v(...)
    const pgBatch = trimmed.match(
      /SET\s+([\s\S]+?)\s+FROM\s+\(\s*VALUES\s+([\s\S]+?)\)\s+AS\s+_v\s*\(([^)]+)\)\s+WHERE\s+([\s\S]+?);?$/i
    );
    if (pgBatch) {
      const setClause = pgBatch[1];
      const valuesClause = pgBatch[2];
      const aliasCols = splitSqlTopLevel(pgBatch[3]).map(unquoteIdent);
      const whereClause = pgBatch[4];

      // Map alias col name (e.g. __c_0) -> real column name, and mask alias __m_0 -> real col
      const aliasToReal = new Map<string, string>();
      const maskToReal = new Map<string, string>();
      for (const assign of splitSqlTopLevel(setClause)) {
        const eqIdx = assign.indexOf("=");
        if (eqIdx < 0) continue;
        const realCol = unquoteIdent(assign.slice(0, eqIdx));
        const rhs = assign.slice(eqIdx + 1);
        const valAlias = rhs.match(/_v\."(__c_\d+)"/i);
        if (valAlias) aliasToReal.set(valAlias[1], realCol);
        const maskAlias = rhs.match(/_v\."(__m_\d+)"/i);
        if (maskAlias) maskToReal.set(maskAlias[1], realCol);
      }

      const pkAliasToReal = new Map<string, string>();
      const whereRe = /_t\.("[^"]+"|`[^`]+`|\w+)\s*=\s*_v\."(__pk_\d+)"/gi;
      let wm: RegExpExecArray | null;
      while ((wm = whereRe.exec(whereClause)) !== null) {
        const realPk = unquoteIdent(wm[1]);
        pkAliasToReal.set(wm[2], realPk);
        pkColSet.add(realPk);
      }

      const tuples = parseValuesTuples(valuesClause);
      for (const tup of tuples) {
        const pkParts: string[] = [];
        const pkVals: Record<string, string> = {};
        const rowVals: Record<string, string> = {};
        const activeMasks = new Map<string, boolean>();

        aliasCols.forEach((al, idx) => {
          const val = tup[idx] ?? "NULL";
          if (maskToReal.has(al)) {
            activeMasks.set(maskToReal.get(al)!, val.toLowerCase() === "true" || val === "1" || val === "t");
          }
        });

        aliasCols.forEach((al, idx) => {
          const val = tup[idx] ?? "NULL";
          if (pkAliasToReal.has(al)) {
            const realPk = pkAliasToReal.get(al)!;
            pkVals[realPk] = val;
            pkParts.push(pkAliasToReal.size > 1 ? `${realPk}=${val}` : val);
          } else if (aliasToReal.has(al)) {
            const realCol = aliasToReal.get(al)!;
            if (!activeMasks.has(realCol) || activeMasks.get(realCol)) {
              rowVals[realCol] = val;
              changedColSet.add(realCol);
            }
          }
        });

        const pkKey = pkParts.join(", ") || "—";
        const merged = { ...(byPk.get(pkKey) ?? {}), ...pkVals, ...rowVals };
        byPk.set(pkKey, merged);
      }
      continue;
    }

    // 2. Simple UPDATE tbl SET col1 = v1, col2 = v2 WHERE pk = val
    const simple = trimmed.match(/SET\s+([\s\S]+?)\s+WHERE\s+([\s\S]+?);?$/i);
    if (simple) {
      const setParts = splitSqlTopLevel(simple[1]);
      const whereClause = simple[2];
      const rowVals: Record<string, string> = {};
      for (const p of setParts) {
        const eqIdx = p.indexOf("=");
        if (eqIdx < 0) continue;
        const c = unquoteIdent(p.slice(0, eqIdx));
        const v = cleanSqlLiteral(p.slice(eqIdx + 1));
        rowVals[c] = v;
        changedColSet.add(c);
      }
      const pkParts: string[] = [];
      const pkMatches = whereClause.split(/\s+AND\s+/i);
      for (const cond of pkMatches) {
        const m = cond.match(/^\s*("[^"]+"|`[^`]+`|\w+)\s*=\s*([\s\S]+)$/);
        if (m) {
          const c = unquoteIdent(m[1]);
          const v = cleanSqlLiteral(m[2]);
          pkColSet.add(c);
          rowVals[c] = v;
          pkParts.push(pkMatches.length > 1 ? `${c}=${v}` : v);
        }
      }
      const pkKey = pkParts.join(", ") || "—";
      byPk.set(pkKey, { ...(byPk.get(pkKey) ?? {}), ...rowVals });
    }
  }

  return {
    pkCols: Array.from(pkColSet),
    changedCols: Array.from(changedColSet),
    byPk,
  };
}

/** Parse `INSERT INTO tbl (c1, c2) VALUES (...), (...)` statements. */
function parseInsertStatements(stmts: string[]): { cols: string[]; rows: Record<string, string>[] } {
  let cols: string[] = [];
  const rows: Record<string, string>[] = [];
  for (const sql of stmts) {
    const m = sql.trim().match(/^INSERT\s+INTO\s+[\s\S]+?\(([^)]+)\)\s+VALUES\s+([\s\S]+?);?$/i);
    if (!m) continue;
    const cList = splitSqlTopLevel(m[1]).map(unquoteIdent);
    if (cols.length === 0) cols = cList;
    for (const tup of parseValuesTuples(m[2])) {
      const rec: Record<string, string> = {};
      cList.forEach((c, idx) => {
        rec[c] = tup[idx] ?? "NULL";
      });
      rows.push(rec);
    }
  }
  return { cols, rows };
}

/**
 * Resolve structured before/after table diff for an OperationLogEntry.
 * Uses exact Rust row snapshots when available, and gracefully parses SQL for legacy config.json entries!
 */
export function resolveOpDiff(op: OperationLogEntry): ResolvedOpDiff {
  if (op.diff_rows && op.diff_rows.length > 0) {
    const pkCol = op.diff_pk_col || op.diff_columns?.[0] || "id";
    const columns =
      op.diff_columns && op.diff_columns.length > 0
        ? op.diff_columns
        : Array.from(
            new Set([
              pkCol,
              ...op.diff_rows.flatMap((r) => [
                ...Object.keys(r.before ?? {}),
                ...Object.keys(r.after ?? {}),
              ]),
            ])
          );
    return { columns, pkCol, rows: op.diff_rows, fromFallbackSql: false };
  }

  // Fallback for historical entries saved before snapshot tracking existed
  const fwdUpd = parseUpdateStatements(op.forward_sql ?? []);
  const rbUpd = parseUpdateStatements(op.rollback_sql ?? []);
  const fwdIns = parseInsertStatements(op.forward_sql ?? []);
  const rbIns = parseInsertStatements(op.rollback_sql ?? []); // rollback INSERT = restores deleted rows!

  const colSet = new Set<string>();
  const pkCol = rbUpd.pkCols[0] || fwdUpd.pkCols[0] || fwdIns.cols[0] || rbIns.cols[0] || "id";
  colSet.add(pkCol);
  for (const c of [...rbUpd.pkCols, ...rbUpd.changedCols, ...fwdUpd.changedCols, ...fwdIns.cols, ...rbIns.cols]) {
    colSet.add(c);
  }

  const rows: RollbackRowDiff[] = [];

  // 1) Updates
  for (const [pk, afterVals] of rbUpd.byPk.entries()) {
    const beforeVals = fwdUpd.byPk.get(pk) ?? {};
    const changed = Object.keys(afterVals).filter((c) => !rbUpd.pkCols.includes(c));
    const before: Record<string, string> = { ...afterVals };
    for (const c of changed) {
      before[c] = beforeVals[c] ?? "(当前库值)";
    }
    rows.push({
      kind: "update",
      pk,
      before,
      after: afterVals,
      changed_cols: changed,
    });
  }

  // 2) Inserts (original op inserted -> rollback deletes)
  for (const rec of fwdIns.rows) {
    rows.push({
      kind: "insert",
      pk: rec[pkCol] ?? "—",
      before: rec,
      after: null,
      changed_cols: Object.keys(rec),
    });
  }

  // 3) Deletes (original op deleted -> rollback re-inserts)
  for (const rec of rbIns.rows) {
    rows.push({
      kind: "delete",
      pk: rec[pkCol] ?? "—",
      before: null,
      after: rec,
      changed_cols: Object.keys(rec),
    });
  }

  return {
    columns: Array.from(colSet),
    pkCol,
    rows,
    fromFallbackSql: true,
  };
}

function kindMeta(kind: string): { cls: string; text: string } {
  if (kind === "insert") return { cls: "rb-badge-ins", text: "删除新增行" };
  if (kind === "delete") return { cls: "rb-badge-del", text: "恢复已删行" };
  return { cls: "rb-badge-upd", text: "还原修改" };
}

function parseSummaryCounts(summary: string): { upd: number; ins: number; del: number } {
  const u = summary.match(/更新\s*(\d+)/);
  const i = summary.match(/新增\s*(\d+)/);
  const d = summary.match(/删除\s*(\d+)/);
  return {
    upd: u ? Number(u[1]) : 0,
    ins: i ? Number(i[1]) : 0,
    del: d ? Number(d[1]) : 0,
  };
}

export const DEFAULT_DIFF_PAGE_ROWS = 40;
export const DIFF_PAGE_STEP = 100;

function renderMoreBar(opId: string, shown: number, total: number): string {
  if (shown >= total) return "";
  const remaining = total - shown;
  const nextStep = Math.min(DIFF_PAGE_STEP, remaining);
  return `<div class="rb-more-bar">
    <span>当前已渲染 <strong>${shown}</strong> / ${total} 行（分片加载以保持 60fps 流畅滚动）</span>
    <span class="rb-more-actions">
      <button class="btn btn-sm" data-more="${escapeHtml(opId)}:${shown + DIFF_PAGE_STEP}">加载更多 +${nextStep} 行</button>
      ${remaining > DIFF_PAGE_STEP ? `<button class="btn btn-sm" data-more="${escapeHtml(opId)}:${total}">显示全部 ${total} 行</button>` : ""}
    </span>
  </div>`;
}

export function renderSideBySideTable(
  diff: ResolvedOpDiff,
  onlyChangedCols: boolean,
  rowLimit = DEFAULT_DIFF_PAGE_ROWS,
  opId = ""
): string {
  if (diff.rows.length === 0) {
    return `<div class="rb-empty-sub">该条历史记录无法解析行对比，请切换至「&lt;/&gt; 逆向 SQL」查看完整回滚语句。</div>`;
  }
  const changedSet = new Set<string>();
  diff.rows.forEach((r) => r.changed_cols.forEach((c) => changedSet.add(c)));
  const pkCols = diff.pkCol.split(",").map((s) => s.trim());
  const nonPkCols = diff.columns.filter((c) => !pkCols.includes(c));
  const colsToShow = onlyChangedCols
    ? nonPkCols.filter((c) => changedSet.has(c))
    : nonPkCols;
  const finalCols = colsToShow.length > 0 ? colsToShow : nonPkCols;

  const limit = Math.max(1, rowLimit);
  const visibleRows = diff.rows.slice(0, limit);
  const hasMore = diff.rows.length > visibleRows.length;
  const needInnerScroll = visibleRows.length > 10;

  let head = `<tr><th class="rb-col-fixed-center" style="width:90px">回滚动作</th><th style="width:88px">${escapeHtml(diff.pkCol)} <span class="tv-col-pk">PK</span></th>`;
  for (const col of finalCols) {
    head += `<th>${escapeHtml(col)} · <span class="rb-txt-old">回滚前(当前)</span> → <span class="rb-txt-new">回滚后(恢复)</span></th>`;
  }
  head += `</tr>`;

  const body = visibleRows
    .map((row) => {
      const km = kindMeta(row.kind);
      let tds = `<td class="rb-col-fixed-center"><span class="rb-badge ${km.cls}">${km.text}</span></td>`;
      tds += `<td class="rb-pk-cell">${escapeHtml(row.pk)}</td>`;

      for (const col of finalCols) {
        const isChanged = row.changed_cols.includes(col);
        if (row.kind === "insert") {
          const cur = row.before?.[col] ?? "NULL";
          tds += `<td class="rb-val-col"><div class="rb-cell-flex"><span class="rb-chip-old rb-strike" title="${escapeHtml(cur)}">${escapeHtml(cur)}</span><span class="rb-arrow">→</span><span class="rb-note-del">(整行删除)</span></div></td>`;
        } else if (row.kind === "delete") {
          const restored = row.after?.[col] ?? "NULL";
          tds += `<td class="rb-val-col"><div class="rb-cell-flex"><span class="rb-note-muted">(已不存在)</span><span class="rb-arrow">→</span><span class="rb-chip-new" title="${escapeHtml(restored)}">${escapeHtml(restored)}</span></div></td>`;
        } else if (isChanged) {
          const cur = row.before?.[col] ?? "NULL";
          const restored = row.after?.[col] ?? "NULL";
          tds += `<td class="rb-val-col"><div class="rb-cell-flex"><span class="rb-chip-old" title="${escapeHtml(cur)}">${escapeHtml(cur)}</span><span class="rb-arrow">→</span><span class="rb-chip-new" title="${escapeHtml(restored)}">${escapeHtml(restored)}</span></div></td>`;
        } else {
          const same = row.before?.[col] ?? row.after?.[col] ?? "NULL";
          tds += `<td class="rb-same-val rb-val-col" title="${escapeHtml(same)}">${escapeHtml(same)}</td>`;
        }
      }
      return `<tr>${tds}</tr>`;
    })
    .join("");

  const wrapCls = `rb-tbl-wrap${needInnerScroll ? " rb-tbl-scroll" : ""}${hasMore ? " has-more" : ""}`;
  return `<div class="${wrapCls}"><table class="rb-diff-tbl"><thead>${head}</thead><tbody>${body}</tbody></table></div>${renderMoreBar(opId, visibleRows.length, diff.rows.length)}`;
}

export function renderStackedRowTable(
  diff: ResolvedOpDiff,
  onlyChangedCols: boolean,
  rowLimit = DEFAULT_DIFF_PAGE_ROWS,
  opId = ""
): string {
  if (diff.rows.length === 0) {
    return `<div class="rb-empty-sub">该条历史记录无法解析行对比，请切换至「&lt;/&gt; 逆向 SQL」查看完整回滚语句。</div>`;
  }
  const changedSet = new Set<string>();
  diff.rows.forEach((r) => r.changed_cols.forEach((c) => changedSet.add(c)));
  const pkCols = diff.pkCol.split(",").map((s) => s.trim());
  const colsToShow = onlyChangedCols
    ? diff.columns.filter((c) => pkCols.includes(c) || changedSet.has(c))
    : diff.columns;
  const finalCols = colsToShow.length > 0 ? colsToShow : diff.columns;

  const limit = Math.max(1, rowLimit);
  const visibleRows = diff.rows.slice(0, limit);
  const hasMore = diff.rows.length > visibleRows.length;
  const needInnerScroll = visibleRows.length > 5;

  const head = `<tr><th class="rb-col-fixed-center" style="width:128px">状态 / 动作</th>${finalCols
    .map((c) => `<th>${escapeHtml(c)}${pkCols.includes(c) ? ' <span class="tv-col-pk">PK</span>' : ""}</th>`)
    .join("")}</tr>`;

  const body = visibleRows
    .map((row) => {
      const km = kindMeta(row.kind);
      let out = "";
      if (row.before) {
        const cells = finalCols
          .map((c) => {
            const changed = row.changed_cols.includes(c);
            const val = row.before?.[c] ?? "NULL";
            return changed
              ? `<td class="rb-val-col"><span class="rb-chip-old" title="${escapeHtml(val)}">${escapeHtml(val)}</span></td>`
              : `<td class="rb-same-val rb-val-col" title="${escapeHtml(val)}">${escapeHtml(val)}</td>`;
          })
          .join("");
        out += `<tr class="rb-row-old"><td class="rb-col-fixed-center"><span class="rb-sign-old">−</span> 回滚前 <span class="rb-badge ${km.cls}">${km.text}</span></td>${cells}</tr>`;
      }
      if (row.after) {
        const cells = finalCols
          .map((c) => {
            const changed = row.changed_cols.includes(c);
            const val = row.after?.[c] ?? "NULL";
            return changed
              ? `<td class="rb-val-col"><span class="rb-chip-new" title="${escapeHtml(val)}">${escapeHtml(val)}</span></td>`
              : `<td class="rb-same-val rb-val-col" title="${escapeHtml(val)}">${escapeHtml(val)}</td>`;
          })
          .join("");
        out += `<tr class="rb-row-new"><td class="rb-col-fixed-center"><span class="rb-sign-new">+</span> <strong>回滚后</strong></td>${cells}</tr>`;
      }
      return out;
    })
    .join("");

  const wrapCls = `rb-tbl-wrap${needInnerScroll ? " rb-tbl-scroll" : ""}${hasMore ? " has-more" : ""}`;
  return `<div class="${wrapCls}"><table class="rb-diff-tbl"><thead>${head}</thead><tbody>${body}</tbody></table></div>${renderMoreBar(opId, visibleRows.length, diff.rows.length)}`;
}

export interface RollbackModalOptions {
  getConnectedInfo: () => { ids: Set<string>; names: string[]; history: OperationLogEntry[] };
  onExecuteRollback: (op: OperationLogEntry) => Promise<boolean>;
  onClearConnected: () => Promise<void>;
  onNotify: (msg: string, isErr?: boolean) => void;
}

export function openRollbackHistoryModal(opts: RollbackModalOptions) {
  const backdrop = document.createElement("div");
  backdrop.className = "nc-backdrop";

  let statusFilter: "all" | "active" | "done" = "all";
  let searchQ = "";
  const expandedIds = new Set<string>();
  const viewModeById = new Map<string, "side" | "stacked" | "sql">();
  const onlyChangedById = new Map<string, boolean>();
  const rowLimitById = new Map<string, number>();
  const diffCache = new Map<string, ResolvedOpDiff>();
  const searchIndexCache = new Map<string, string>();
  let initializedFirst = false;
  let currentAllList: OperationLogEntry[] = [];
  let currentFiltered: OperationLogEntry[] = [];

  const getCachedDiff = (op: OperationLogEntry): ResolvedOpDiff => {
    let d = diffCache.get(op.id);
    if (!d) {
      d = resolveOpDiff(op);
      diffCache.set(op.id, d);
    }
    return d;
  };

  const getSearchHaystack = (op: OperationLogEntry): string => {
    let hay = searchIndexCache.get(op.id);
    if (hay === undefined) {
      const diffPart = op.diff_rows
        ? op.diff_rows
            .slice(0, 200)
            .map((r) => `${r.pk} ${Object.values(r.before ?? {}).join(" ")} ${Object.values(r.after ?? {}).join(" ")}`)
            .join(" ")
        : "";
      hay = `${op.conn_name} ${op.database} ${op.schema} ${op.table} ${op.summary} ${op.rollback_sql.join("\n").slice(0, 8000)} ${diffPart}`.toLowerCase();
      searchIndexCache.set(op.id, hay);
    }
    return hay;
  };

  const renderCardHtml = (op: OperationLogEntry): string => {
    const isExp = expandedIds.has(op.id);
    const vm = viewModeById.get(op.id) ?? "side";
    const onlyCh = onlyChangedById.get(op.id) ?? true;
    const rowLimit = rowLimitById.get(op.id) ?? DEFAULT_DIFF_PAGE_ROWS;
    const cnts = parseSummaryCounts(op.summary);
    const pills = [
      cnts.upd > 0 ? `<span class="rb-badge rb-badge-upd">更新 ${cnts.upd} 行</span>` : "",
      cnts.ins > 0 ? `<span class="rb-badge rb-badge-ins">新增 ${cnts.ins} 行</span>` : "",
      cnts.del > 0 ? `<span class="rb-badge rb-badge-del">删除 ${cnts.del} 行</span>` : "",
    ]
      .filter(Boolean)
      .join(" ");

    let detailHtml = "";
    if (isExp) {
      const diff = getCachedDiff(op);
      const contentHtml =
        vm === "side"
          ? renderSideBySideTable(diff, onlyCh, rowLimit, op.id)
          : vm === "stacked"
            ? renderStackedRowTable(diff, onlyCh, rowLimit, op.id)
            : `<div class="rb-sql-box">
                <button class="btn btn-sm rb-copy-btn" data-copy="${escapeHtml(op.id)}">复制 SQL</button>
                <pre class="nc-ddl-pre rb-sql-pre">${escapeHtml(op.rollback_sql.join("\n"))}</pre>
              </div>`;

      detailHtml = `
        <div class="rb-detail">
          <div class="rb-detail-bar">
            <div class="nc-pill-group">
              <button class="${vm === "side" ? "active" : ""}" data-vm="${escapeHtml(op.id)}:side">表对比 · 同行左右</button>
              <button class="${vm === "stacked" ? "active" : ""}" data-vm="${escapeHtml(op.id)}:stacked">表对比 · 上下整行</button>
              <button class="${vm === "sql" ? "active" : ""}" data-vm="${escapeHtml(op.id)}:sql">&lt;/&gt; 逆向 SQL (${op.rollback_sql.length})</button>
            </div>
            ${
              vm !== "sql"
                ? `<label class="rb-only-chk"><input type="checkbox" data-only="${escapeHtml(op.id)}" ${onlyCh ? "checked" : ""} /> 仅显示有变化的列</label>`
                : ""
            }
          </div>
          ${contentHtml}
        </div>`;
    }

    return `
      <div class="rb-card" data-op-id="${escapeHtml(op.id)}">
        <div class="rb-card-head">
          <button class="rb-card-title" data-toggle="${escapeHtml(op.id)}">
            <span class="rb-caret">${isExp ? "▾" : "▸"}</span>
            <strong>${escapeHtml(op.conn_name)} / ${escapeHtml(op.database)}.${escapeHtml(op.schema)}.${escapeHtml(op.table)}</strong>
            <span class="rb-time">${escapeHtml(op.timestamp)}</span>
          </button>
          <div style="display:flex;gap:6px;align-items:center">
            ${
              op.rolled_back
                ? `<span class="rb-badge rb-badge-del">✓ 已回滚</span>`
                : `<button class="btn btn-sm btn-danger" data-rb="${escapeHtml(op.id)}">一键回滚</button>`
            }
          </div>
        </div>
        <div class="rb-card-meta">
          <div class="rb-pills">${pills || `<span style="color:var(--text-secondary)">${escapeHtml(op.summary)}</span>`}</div>
          <button class="rb-link-btn" data-toggle="${escapeHtml(op.id)}">${isExp ? "收起对比详情" : "展开查看回滚前后表对比 & SQL"}</button>
        </div>
        ${detailHtml}
      </div>`;
  };

  // Mount modal shell ONCE so user-dragged resize dimensions, scroll position, and IME search input never reset!
  backdrop.innerHTML = `
    <div class="nc-modal resizable" style="width:920px;height:680px;max-width:94vw;max-height:90vh">
      <div class="nc-modal-head">
        <span data-rb-title>操作历史 &amp; 一键原子回滚</span>
        <button class="nc-icon-btn" data-x title="关闭 (Esc)">✕</button>
      </div>
      <div class="rb-modal-body">
        <div class="rb-top-fixed">
          <div class="rb-banner">
            <span>仅显示当前已连接数据库对应的可回滚记录。支持<strong>表格前后对比</strong>（跟随全局左/中/右对齐）与一键单事务原子还原。</span>
            <span class="rb-legend">
              <span><i class="rb-dot-old"></i>回滚前(当前)</span>
              <span><i class="rb-dot-new"></i>回滚后(恢复)</span>
            </span>
          </div>
          <div class="rb-filter-row">
            <div class="nc-pill-group">
              <button class="active" data-sf="all">全部 (0)</button>
              <button data-sf="active">可回滚 (0)</button>
              <button data-sf="done">已回滚 (0)</button>
            </div>
            <div class="rb-filter-right">
              <button class="btn btn-sm" data-toggle-all>全部收起</button>
              <input data-rb-search value="" placeholder="筛选表名、主键或变更内容..." class="rb-search-input" />
            </div>
          </div>
        </div>
        <div class="rb-list"></div>
      </div>
      <div class="nc-modal-foot">
        <button class="btn btn-sm btn-danger" data-clear>清空已连接库的历史</button>
        <button class="btn" data-x>关闭</button>
      </div>
    </div>
  `;

  const titleEl = backdrop.querySelector<HTMLElement>("[data-rb-title]")!;
  const sfButtons = Array.from(backdrop.querySelectorAll<HTMLButtonElement>("[data-sf]"));
  const toggleAllBtn = backdrop.querySelector<HTMLButtonElement>("[data-toggle-all]")!;
  const searchEl = backdrop.querySelector<HTMLInputElement>("[data-rb-search]")!;
  const listEl = backdrop.querySelector<HTMLElement>(".rb-list")!;
  const clearBtn = backdrop.querySelector<HTMLButtonElement>("[data-clear]")!;

  const closeModal = () => {
    window.removeEventListener("keydown", onEscKey);
    backdrop.remove();
  };
  const onEscKey = (e: KeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      closeModal();
    }
  };
  window.addEventListener("keydown", onEscKey);

  const syncToggleAllLabel = () => {
    const anyExpanded = currentFiltered.some((op) => expandedIds.has(op.id));
    toggleAllBtn.textContent = anyExpanded ? "全部收起" : "全部展开";
    toggleAllBtn.disabled = currentFiltered.length === 0;
  };

  /** In-place single-card DOM patch: zero scroll jump, zero sibling rebuild, zero modal resize reset! */
  const patchCard = (opId: string) => {
    const op = currentAllList.find((o) => o.id === opId);
    if (!op) return;
    const selId =
      typeof CSS !== "undefined" && typeof CSS.escape === "function"
        ? CSS.escape(opId)
        : opId.replace(/["\\]/g, "\\$&");
    const oldCard = listEl.querySelector<HTMLElement>(`.rb-card[data-op-id="${selId}"]`);
    if (!oldCard) {
      refreshList(true);
      return;
    }
    const tmp = document.createElement("div");
    tmp.innerHTML = renderCardHtml(op).trim();
    const newCard = tmp.firstElementChild;
    if (newCard) {
      oldCard.replaceWith(newCard);
    }
    syncToggleAllLabel();
  };

  const refreshList = (preserveScroll = true) => {
    const prevScrollTop = listEl.scrollTop;
    const { ids: connectedIds, names: connectedNames, history } = opts.getConnectedInfo();
    currentAllList = [...history].reverse();

    if (!initializedFirst && currentAllList.length > 0) {
      initializedFirst = true;
      expandedIds.add(currentAllList[0].id);
    }

    const activeCnt = currentAllList.filter((o) => !o.rolled_back).length;
    const doneCnt = currentAllList.filter((o) => o.rolled_back).length;
    const scopeHint =
      connectedNames.length > 0
        ? `当前已连接: ${connectedNames.join("、")}（共 ${currentAllList.length} 条记录）`
        : "当前未连接数据库";
    titleEl.textContent = `操作历史 & 一键原子回滚 · ${scopeHint}`;

    for (const b of sfButtons) {
      const key = b.dataset.sf as typeof statusFilter;
      b.classList.toggle("active", statusFilter === key);
      if (key === "all") b.textContent = `全部 (${currentAllList.length})`;
      else if (key === "active") b.textContent = `可回滚 (${activeCnt})`;
      else if (key === "done") b.textContent = `已回滚 (${doneCnt})`;
    }

    const q = searchQ.trim().toLowerCase();
    currentFiltered = currentAllList.filter((op) => {
      if (statusFilter === "active" && op.rolled_back) return false;
      if (statusFilter === "done" && !op.rolled_back) return false;
      if (!q) return true;
      return getSearchHaystack(op).includes(q);
    });

    clearBtn.disabled = currentAllList.length === 0;
    syncToggleAllLabel();

    if (currentFiltered.length === 0) {
      listEl.innerHTML = `<div class="rb-empty">${
        connectedIds.size === 0
          ? "当前未连接任何数据库。双击左侧连接数据库后，将仅展示该已连接数据库对应的可回滚记录。"
          : currentAllList.length === 0
            ? "当前已连接数据库暂无数据变更记录。在数据表修改并按 Ctrl+S 提交后，此处会自动记录前后表对比与逆向回滚 SQL。"
            : "没有匹配的回滚记录，请调整筛选条件。"
      }</div>`;
    } else {
      listEl.innerHTML = currentFiltered.map(renderCardHtml).join("");
    }

    if (preserveScroll) {
      listEl.scrollTop = prevScrollTop;
    } else {
      listEl.scrollTop = 0;
    }
  };

  // Static shell listeners (bound ONCE)
  backdrop.querySelectorAll("[data-x]").forEach((el) => ((el as HTMLElement).onclick = closeModal));
  sfButtons.forEach((b) => {
    b.onclick = () => {
      statusFilter = b.dataset.sf as typeof statusFilter;
      refreshList(false);
    };
  });
  toggleAllBtn.onclick = () => {
    const anyExpanded = currentFiltered.some((op) => expandedIds.has(op.id));
    if (anyExpanded) {
      currentFiltered.forEach((op) => expandedIds.delete(op.id));
    } else {
      currentFiltered.forEach((op) => expandedIds.add(op.id));
    }
    refreshList(true);
  };
  searchEl.oninput = () => {
    searchQ = searchEl.value;
    refreshList(false);
  };
  clearBtn.onclick = async () => {
    await opts.onClearConnected();
    diffCache.clear();
    searchIndexCache.clear();
    refreshList(false);
  };

  // Event delegation on listEl (bound ONCE)
  listEl.addEventListener("click", (e) => {
    const target = e.target as HTMLElement;

    const toggleEl = target.closest<HTMLElement>("[data-toggle]");
    if (toggleEl) {
      const id = toggleEl.dataset.toggle!;
      if (expandedIds.has(id)) expandedIds.delete(id);
      else expandedIds.add(id);
      patchCard(id);
      return;
    }

    const vmBtn = target.closest<HTMLButtonElement>("[data-vm]");
    if (vmBtn) {
      const idx = vmBtn.dataset.vm!.lastIndexOf(":");
      if (idx > 0) {
        const id = vmBtn.dataset.vm!.slice(0, idx);
        const vm = vmBtn.dataset.vm!.slice(idx + 1) as "side" | "stacked" | "sql";
        viewModeById.set(id, vm);
        patchCard(id);
      }
      return;
    }

    const moreBtn = target.closest<HTMLButtonElement>("[data-more]");
    if (moreBtn) {
      const idx = moreBtn.dataset.more!.lastIndexOf(":");
      if (idx > 0) {
        const id = moreBtn.dataset.more!.slice(0, idx);
        const nextLim = Number(moreBtn.dataset.more!.slice(idx + 1));
        if (Number.isFinite(nextLim) && nextLim > 0) {
          rowLimitById.set(id, nextLim);
          patchCard(id);
        }
      }
      return;
    }

    const copyBtn = target.closest<HTMLButtonElement>("[data-copy]");
    if (copyBtn) {
      const op = currentAllList.find((o) => o.id === copyBtn.dataset.copy);
      if (op) {
        void navigator.clipboard.writeText(op.rollback_sql.join("\n"));
        opts.onNotify("已复制逆向回滚 SQL");
      }
      return;
    }

    const rbBtn = target.closest<HTMLButtonElement>("[data-rb]");
    if (rbBtn) {
      const op = currentAllList.find((o) => o.id === rbBtn.dataset.rb);
      if (!op || rbBtn.disabled) return;
      rbBtn.disabled = true;
      rbBtn.textContent = "回滚中...";
      void opts.onExecuteRollback(op).then((ok) => {
        if (ok) {
          refreshList(true);
        } else {
          rbBtn.disabled = false;
          rbBtn.textContent = "一键回滚";
        }
      });
    }
  });

  listEl.addEventListener("change", (e) => {
    const chk = (e.target as HTMLElement).closest<HTMLInputElement>("[data-only]");
    if (chk) {
      const id = chk.dataset.only!;
      onlyChangedById.set(id, chk.checked);
      patchCard(id);
    }
  });

  refreshList(false);
  document.body.appendChild(backdrop);
}
