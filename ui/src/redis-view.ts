import { invoke } from "@tauri-apps/api/core";
import { ConnectionConfig, RedisBatchOp, RedisKeyDetail, RedisKeyInfo } from "./types";

function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

export interface RedisTabCallbacks {
  getConn: () => ConnectionConfig | undefined;
  onStatus: (msg: string, isErr?: boolean) => void;
}

export class RedisViewController {
  readonly tabId: string;
  readonly connId: string;
  dbIndex: number;
  pattern = "*";
  keys: RedisKeyInfo[] = [];
  selectedKey: string | null = null;
  detail: RedisKeyDetail | null = null;
  cliLog: string[] = [];
  serverInfo = "";
  activeView: "keys" | "cli" | "info" = "keys";
  private cb: RedisTabCallbacks;
  private rootEl: HTMLElement | null = null;

  constructor(tabId: string, connId: string, dbIndex: number, cb: RedisTabCallbacks) {
    this.tabId = tabId;
    this.connId = connId;
    this.dbIndex = dbIndex;
    this.cb = cb;
  }

  mount(container: HTMLElement) {
    this.rootEl = container;
    this.render();
    if (this.keys.length === 0) void this.scan();
  }

  unmount() {
    this.rootEl = null;
  }

  async scan() {
    const cfg = this.cb.getConn();
    if (!cfg) return;
    try {
      this.keys = await invoke<RedisKeyInfo[]>("redis_scan_keys", {
        cfg,
        dbIndex: this.dbIndex,
        pattern: this.pattern || "*",
        limit: 500,
      });
      this.render();
    } catch (err) {
      this.cb.onStatus(`Redis SCAN 失败: ${err}`, true);
    }
  }

  async loadKey(key: string) {
    const cfg = this.cb.getConn();
    if (!cfg) return;
    this.selectedKey = key;
    try {
      this.detail = await invoke<RedisKeyDetail>("redis_get_key", {
        cfg,
        dbIndex: this.dbIndex,
        key,
      });
      this.render();
    } catch (err) {
      this.cb.onStatus(`读取 Key 失败: ${err}`, true);
    }
  }

  render() {
    if (!this.rootEl) return;
    this.rootEl.innerHTML = "";
    const root = document.createElement("div");
    root.className = "rd-root";

    const bar = document.createElement("div");
    bar.className = "rd-bar";
    bar.innerHTML = `
      <select data-db style="height:26px;border:1px solid var(--border);border-radius:5px;padding:0 6px;background:var(--bg-panel)">
        ${Array.from({ length: 16 }, (_, i) => `<option value="${i}" ${i === this.dbIndex ? "selected" : ""}>db${i}</option>`).join("")}
      </select>
      <input data-pat value="${escapeHtml(this.pattern)}" placeholder="SCAN 匹配模式，如 user:*" style="height:26px;width:220px;border:1px solid var(--border);border-radius:5px;padding:0 8px;background:var(--bg-panel)" />
      <button class="btn btn-sm btn-primary" data-scan>SCAN 刷新</button>
      <span class="nc-vsep"></span>
      <button class="btn btn-sm btn-ghost ${this.activeView === "keys" ? "active" : ""}" data-v="keys">键值浏览 (${this.keys.length})</button>
      <button class="btn btn-sm btn-ghost ${this.activeView === "cli" ? "active" : ""}" data-v="cli">CLI 控制台</button>
      <button class="btn btn-sm btn-ghost ${this.activeView === "info" ? "active" : ""}" data-v="info">服务信息</button>
    `;
    (bar.querySelector("[data-db]") as HTMLSelectElement).onchange = (e) => {
      this.dbIndex = Number((e.target as HTMLSelectElement).value);
      this.detail = null;
      void this.scan();
    };
    const patIn = bar.querySelector<HTMLInputElement>("[data-pat]")!;
    patIn.oninput = () => { this.pattern = patIn.value; };
    patIn.onkeydown = (e) => { if (e.key === "Enter") void this.scan(); };
    (bar.querySelector("[data-scan]") as HTMLElement).onclick = () => void this.scan();
    bar.querySelectorAll<HTMLButtonElement>("[data-v]").forEach((b) => {
      b.onclick = async () => {
        this.activeView = b.dataset.v as typeof this.activeView;
        if (this.activeView === "info" && !this.serverInfo) {
          const cfg = this.cb.getConn();
          if (cfg) {
            this.serverInfo = await invoke<string>("redis_server_info", { cfg, dbIndex: this.dbIndex }).catch(String);
          }
        }
        this.render();
      };
    });
    root.appendChild(bar);

    if (this.activeView === "keys") {
      const split = document.createElement("div");
      split.className = "rd-split";
      const klist = document.createElement("div");
      klist.className = "rd-keys";
      for (const k of this.keys) {
        const row = document.createElement("div");
        row.className = `rd-key-row${this.selectedKey === k.key ? " active" : ""}`;
        row.innerHTML = `<span class="nc-kind-pill">${escapeHtml(k.key_type)}</span><span style="flex:1;overflow:hidden;text-overflow:ellipsis">${escapeHtml(k.key)}</span><span style="color:var(--text-muted);font-size:11px">${k.ttl >= 0 ? `${k.ttl}s` : "∞"}</span>`;
        row.onclick = () => void this.loadKey(k.key);
        klist.appendChild(row);
      }

      const det = document.createElement("div");
      det.className = "rd-detail";
      if (!this.detail) {
        det.innerHTML = `<div style="color:var(--text-muted)">点击左侧 Key 查看或编辑内容</div>`;
      } else {
        const d = this.detail;
        const valText =
          "String" in d.value
            ? d.value.String
            : JSON.stringify(d.value, null, 2);
        const isStr = "String" in d.value;
        det.innerHTML = `
          <div style="display:flex;align-items:center;gap:8px">
            <strong>${escapeHtml(d.key)}</strong>
            <span class="nc-kind-pill">${escapeHtml(d.key_type)}</span>
            <span style="color:var(--text-muted)">TTL: ${d.ttl >= 0 ? `${d.ttl}s` : "永不过期"}</span>
            <button class="btn btn-sm btn-danger" style="margin-left:auto" data-del-key>删除 Key</button>
          </div>
          <textarea data-rval style="flex:1;font-family:var(--font-mono);font-size:12px;border:1px solid var(--border);border-radius:6px;padding:8px;background:var(--bg-canvas)" ${isStr ? "" : "readonly"}>${escapeHtml(valText)}</textarea>
          ${isStr ? `<div><button class="btn btn-sm btn-primary" data-save-str>Pipeline 保存值</button></div>` : ""}
        `;
        (det.querySelector("[data-del-key]") as HTMLElement).onclick = async () => {
          const cfg = this.cb.getConn();
          if (!cfg) return;
          const ops: RedisBatchOp[] = [{ op: "DeleteKey", key: d.key, field: "", value: "", ttl: null }];
          await invoke("redis_apply_batch", { cfg, dbIndex: this.dbIndex, ops });
          this.detail = null;
          this.cb.onStatus(`已删除 Key: ${d.key}`);
          void this.scan();
        };
        const saveBtn = det.querySelector<HTMLElement>("[data-save-str]");
        if (saveBtn) {
          saveBtn.onclick = async () => {
            const cfg = this.cb.getConn();
            if (!cfg) return;
            const newVal = (det.querySelector("[data-rval]") as HTMLTextAreaElement).value;
            const ops: RedisBatchOp[] = [{ op: "SetString", key: d.key, field: "", value: newVal, ttl: null }];
            await invoke("redis_apply_batch", { cfg, dbIndex: this.dbIndex, ops });
            this.cb.onStatus(`已保存 Key: ${d.key}`);
            void this.loadKey(d.key);
          };
        }
      }
      split.append(klist, det);
      root.appendChild(split);
    } else if (this.activeView === "cli") {
      const pre = document.createElement("pre");
      pre.className = "nc-ddl-pre";
      pre.style.cssText = "flex:1;overflow:auto;margin:0";
      pre.textContent = this.cliLog.join("\n\n") || "输入 Redis 命令（如 PING / GET foo / INFO），按 Enter 执行...";
      const cmdRow = document.createElement("div");
      cmdRow.style.cssText = "display:flex;gap:6px";
      const inp = document.createElement("input");
      inp.placeholder = "例如: PING";
      inp.style.cssText = "flex:1;height:28px;border:1px solid var(--border);border-radius:5px;padding:0 8px;font-family:var(--font-mono);background:var(--bg-panel)";
      const run = async () => {
        const cmd = inp.value.trim();
        const cfg = this.cb.getConn();
        if (!cmd || !cfg) return;
        inp.value = "";
        try {
          const [out, ms] = await invoke<[string, number]>("redis_cli_command", { cfg, dbIndex: this.dbIndex, command: cmd });
          this.cliLog.push(`> ${cmd} (${ms}ms)\n${out}`);
          this.render();
        } catch (err) {
          this.cliLog.push(`> ${cmd}\nERROR: ${err}`);
          this.render();
        }
      };
      inp.onkeydown = (e) => { if (e.key === "Enter") void run(); };
      const btn = document.createElement("button");
      btn.className = "btn btn-sm btn-primary";
      btn.textContent = "执行";
      btn.onclick = () => void run();
      cmdRow.append(inp, btn);
      root.append(pre, cmdRow);
    } else {
      root.innerHTML += `<pre class="nc-ddl-pre" style="flex:1;overflow:auto;margin:0">${escapeHtml(this.serverInfo || "加载中...")}</pre>`;
    }

    this.rootEl.appendChild(root);
  }
}
