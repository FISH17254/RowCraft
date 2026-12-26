# RowCraft

> **纯 Rust 驱动的高性能轻量级数据库工作台** — 极速启动 · 低内存占用 · 单事务批量写入 · 可视化表对比与一键原子回滚。

基于 **Rust + Tauri 2.0 + TypeScript + Monaco Editor** 构建，覆盖 **PostgreSQL / MySQL / MariaDB / SQLite / Redis** 五大常见引擎，内置纯 Rust SSH 跳板机隧道，专注于**流畅的大表编辑体验**与**安全高效的批量变更管理**。

---

## 核心优势

### 1. Rust 原生引擎重构，秒级启动
- 底层数据库驱动、连接池、SSH 隧道、SQL 编译与导出引擎 100% 由纯 Rust 编写（`tokio-postgres` / `sqlx` / `redis` / 原生 SQLite / `makiko` SSH），零 JVM、零 Electron 运行时开销。
- 原生编译产物轻量小巧（Windows 可一键编译为无外部 DLL 依赖的单文件可执行程序），点击即开。

### 2. 单事务批量提交 + 乐观行锁防覆盖 + 一键原子回滚
- **告别逐行 `UPDATE`**：
  - **PostgreSQL**：自动编译为单条 `UPDATE ... FROM (VALUES ...) AS _v(...)`（多列异构修改自动生成布尔掩码列）+ 批量 `INSERT` + `WHERE pk IN (...)` 批量 `DELETE`；
  - **MySQL / SQLite**：自动编译为单条 `UPDATE ... SET col = CASE ... END WHERE pk IN (...)` + 批量 `INSERT / DELETE`；
  - **Redis**：通过 `MULTI / EXEC` Pipeline 将多次写操作合并为单次网络往返。
- **并发冲突保护与局部行刷新**：提交前使用独立事务连接锁行校验原始快照（PG/MySQL `FOR UPDATE`、SQLite `BEGIN IMMEDIATE`，兼容无主键表与 `NULL` 字段），任意记录被他人修改或删除即中止整批；普通更新提交后仅按主键回读并局部刷新受影响行，滚动位置与相邻行零抖动。
- **可视化前后表对比 & 一键原子回滚**：每次保存自动记录行级快照与逆向 SQL，支持 **「同行左右对比 / 上下整行对比 / 逆向 SQL」** 三种视图切换与大批量修改分片加载，独立会话事务执行回滚绝不污染连接池，并严格按**当前已连接数据库**隔离展示。

### 3. 企业级安全与极低内存占用
- **本地凭据 AES-256-GCM 加密存储**：数据库密码与 SSH 口令不再明文落盘在 `config.json`，自动加密隔离至 `secrets.json`（由 `secret.key` 保护），操作历史独立拆分至 `history.json`，并自动兼容迁移旧版配置。
- **原生 TLS / SSL 加密连接**：PostgreSQL 与 MySQL 均支持 `Disable / Prefer / Require / Verify-CA / Verify-Full` 五档 TLS 模式与自定义 CA 证书，直连云数据库（AWS RDS / 阿里云 RDS / Supabase / Neon 等），且支持只读模式与生产库原生二次确认弹窗保护。
- **二进制字段只读防误改**：引入独立 `CellValue::Bytes` 类型保护 `BLOB / BYTEA / GEOMETRY` 数据，防止文本误改损坏原二进制，并可在底部面板以 **十六进制 (Hex)** 模式只读查看。
- **60fps 增量虚拟滚动**：数据表与 SQL 查询结果均采用 `requestAnimationFrame` 合帧 + 增量行复用虚拟滚动，轻松应对万行级宽表。

### 4. 更多工程级细节体验
- **Excel 级表格编辑与列布局**：支持单击/拖拽列头整列选中、列头悬浮拖拽换位、右键冻结列、矩形框选批量改值（实时镜像预览，无需滚动到底部）、填充柄向下填充、双击单元格行内编辑、底部 **文本 / JSON 格式化 / 十六进制 (Hex)** 三模式值检查器与公式栏；
- **清晰的三态边框反馈**：选中态蓝色实线、编辑/未保存态琥珀色虚线、提交后翠绿色虚线；`Ctrl+S` 保存及刷新后**完整保留原滚动位置与选区**；
- **24 种运算符智能筛选**：支持空格 `AND`、逗号 `OR`、显式逻辑组合与可叠加圆角筛选标签（Chips），全局模糊 / 精确一键切换，自动防范数值溢出与通配符注入；
- **专业开发工具套件**：
  - 内置 **Monaco SQL 编辑器**（按标签隔离防串库智能补全、Token 级 SQL 美化、**一键 `EXPLAIN` 执行计划**、草稿自动保存恢复、多结果集虚拟网格无截断浏览、一键导出 `.xlsx` / CSV / JSON）；
  - **PostgreSQL 多 Schema 分层树**（按 `public` 等 Schema 清晰折叠浏览，支持跨库/跨模式搜索）；
  - **可视化表结构设计器**（字段、主键/自增序列、索引、外键与 DDL 实时预览）；
  - **Redis 键值工作台**（DB0~DB15、`SCAN` 过滤、String / Hash / List / Set / ZSet 浏览编辑与 CLI）；
  - **导入导出向导**（支持 `.xlsx` / CSV / JSON / SQL 转储，自定义表头名称/注释）；
  - **`Ctrl+K` 全局快速跳转**、双击列边框自适应列宽、全局 `左 | 中 | 右` 对齐切换、明暗双主题、连接分组与颜色标签；
- **开箱自动初始化配置**：首次启动自动创建 `~/.rowcraft/config.json`（也可通过环境变量 `ROWCRAFT_CONFIG_DIR` 指定独立便携目录）。

---

## 界面预览

### 1. 批量编辑 & 三态边框反馈（保存后原地保留选区与翠绿虚线标识）
![批量编辑与三态边框](docs/screenshots/01-grid-batch-edit.png)

### 2. 操作历史前后表对比 & 一键原子回滚
![回滚前后表对比](docs/screenshots/02-rollback-diff.png)

### 3. 智能多条件筛选（叠加 Chips）与右侧元数据检查器
![智能筛选与数据网格](docs/screenshots/03-smart-search-grid.png)

### 4. Monaco SQL 编辑器与毫秒级查询结果集
![Monaco SQL 工作台](docs/screenshots/04-sql-editor-monaco.png)

### 5. 暗色主题 & 可视化表结构设计器
![暗色表结构设计器](docs/screenshots/05-dark-mode-designer.png)

---

## 项目结构

```text
rowcraft/
├── build.ps1                 # Windows 一键源码构建脚本（免 Visual Studio）
├── package.json              # Vite + TypeScript + Monaco Editor 前端配置
├── ui/                       # 前端工作台源码
│   └── src/
│       ├── main.ts           # 主框架、侧边栏连接树、标签页与快捷键
│       ├── grid.ts           # 增量虚拟滚动 Excel 级数据网格
│       ├── rollback-diff.ts  # 回滚历史弹窗、表对比与分片渲染引擎
│       ├── sql-editor.ts     # Monaco SQL 工作台
│       ├── designer.ts       # 可视化表结构设计器
│       ├── redis-view.ts     # Redis 键浏览器与 CLI
│       └── styles.css        # 明暗双主题与全局对齐样式系统
├── src-tauri/                # Tauri 2.0 桌面外壳 + 纯 Rust 核心引擎
│   ├── src/
│   │   ├── main.rs           # Tauri IPC 命令层与单事务回滚快照生成
│   │   ├── state.rs          # 持久化连接池、SSH 隧道池与流式页缓存
│   │   ├── model/            # 数据模型与自动初始化配置存储 (~/.rowcraft/config.json)
│   │   └── engine/           # PostgreSQL / MySQL / SQLite / Redis / SSH / 批量编译 / 智能筛选 / 导入导出
│   └── .tools/windres.rs     # 纯 Rust 图标与清单资源嵌入工具
└── docs/screenshots/         # 功能演示截图
```

---

## 从源码构建

本项目以纯源码形式发布，不附带预编译二进制安装包，请按需在本地自行编译构建。

### 环境要求
- [Rust](https://www.rust-lang.org/)（推荐 `stable-x86_64-pc-windows-gnu` 或 MSVC 工具链）
- [Node.js](https://nodejs.org/) 18+

### Windows（免 Visual Studio，使用 Rust GNU 工具链一键构建）

```powershell
# 1. 安装前端依赖
npm install

# 2. 一键构建前端与纯 Rust 单文件可执行程序
.\build.ps1

# 如需编译完成后自动运行：
.\build.ps1 -Run
```

构建产物位于 `src-tauri/target/release/rowcraft-studio.exe`。

### 通用手动构建 / 单元测试

```bash
# 前端类型检查与打包
npm install
npx tsc --noEmit
npm run build

# 运行 Rust 单元测试与 IPC 契约测试
cd src-tauri
cargo test

# 编译发布版
cargo build --release
```

### 配置文件说明
- 首次启动时若配置文件不存在，程序会自动创建 `~/.rowcraft/config.json`。
- 如需多环境隔离或便携模式运行，可设置环境变量 `ROWCRAFT_CONFIG_DIR` 指向自定义配置目录。

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
