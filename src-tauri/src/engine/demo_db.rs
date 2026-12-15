use crate::engine::sqlite::SqliteConn;
use crate::model::storage::demo_db_path;
use anyhow::Result;
use std::path::PathBuf;

/// Create (or refresh if missing) a realistic 5-table relational SQLite demo database
/// with foreign keys and rich Chinese + English records for instant testing of Smart Search,
/// Batch Editing, SQL Editor, Table Designer, and ER Diagrams!
pub fn ensure_demo_database() -> Result<PathBuf> {
    let path = demo_db_path();
    if path.exists() && std::fs::metadata(&path).map(|m| m.len() > 4096).unwrap_or(false) {
        return Ok(path);
    }
    create_demo_database_at(&path)?;
    Ok(path)
}

pub fn create_demo_database_at(path: &std::path::Path) -> Result<()> {
    let path_str = path.to_string_lossy().to_string();
    let conn = SqliteConn::open(&path_str)?;

    conn.execute_script(
        r#"
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS categories (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            code VARCHAR(32) NOT NULL UNIQUE,
            name VARCHAR(64) NOT NULL,
            enabled BOOLEAN NOT NULL DEFAULT 1,
            sort_order INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            username VARCHAR(64) NOT NULL UNIQUE,
            full_name VARCHAR(64) NOT NULL,
            email VARCHAR(128) NOT NULL,
            role VARCHAR(32) NOT NULL DEFAULT 'member',
            vip_level INTEGER NOT NULL DEFAULT 0,
            enabled BOOLEAN NOT NULL DEFAULT 1,
            balance NUMERIC(12, 2) NOT NULL DEFAULT 0.00,
            city VARCHAR(64) NOT NULL DEFAULT '上海',
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE IF NOT EXISTS products (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            sku VARCHAR(32) NOT NULL UNIQUE,
            category_id INTEGER NOT NULL,
            title VARCHAR(128) NOT NULL,
            price NUMERIC(10, 2) NOT NULL,
            stock INTEGER NOT NULL DEFAULT 0,
            enabled BOOLEAN NOT NULL DEFAULT 1,
            remark TEXT,
            FOREIGN KEY (category_id) REFERENCES categories(id) ON DELETE RESTRICT
        );

        CREATE TABLE IF NOT EXISTS orders (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            order_no VARCHAR(40) NOT NULL UNIQUE,
            user_id INTEGER NOT NULL,
            status VARCHAR(24) NOT NULL DEFAULT 'pending',
            total_amount NUMERIC(12, 2) NOT NULL DEFAULT 0.00,
            payment_method VARCHAR(32) NOT NULL DEFAULT 'alipay',
            remark TEXT,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS order_items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            order_id INTEGER NOT NULL,
            product_id INTEGER NOT NULL,
            quantity INTEGER NOT NULL DEFAULT 1,
            unit_price NUMERIC(10, 2) NOT NULL,
            FOREIGN KEY (order_id) REFERENCES orders(id) ON DELETE CASCADE,
            FOREIGN KEY (product_id) REFERENCES products(id) ON DELETE RESTRICT
        );

        CREATE VIEW IF NOT EXISTS v_order_summary AS
        SELECT
            o.id,
            o.order_no,
            u.full_name AS customer_name,
            u.city,
            o.status,
            o.total_amount,
            o.payment_method,
            o.created_at
        FROM orders o
        JOIN users u ON u.id = o.user_id;
        "#,
    )?;

    // Seed categories
    conn.execute_single(
        r#"
        INSERT OR IGNORE INTO categories (id, code, name, enabled, sort_order) VALUES
          (1, 'DB_TOOLS', '数据库与研发工具', 1, 10),
          (2, 'CLOUD_SRV', '云服务器与存储', 1, 20),
          (3, 'AI_COMPUTE', 'AI 算力与模型', 1, 30),
          (4, 'SECURITY', '企业安全与审计', 1, 40),
          (5, 'LEGACY', '已归档产品线', 0, 99);
        "#,
    )?;

    // Seed 40 users in one batch INSERT
    let cities = ["上海", "北京", "深圳", "杭州", "成都", "苏州", "南京", "武汉"];
    let roles = ["admin", "architect", "developer", "analyst", "member"];
    let names = [
        "张三", "李四", "王五", "赵六", "陈明", "林晓", "周杰", "吴敏", "郑涛", "黄磊",
        "徐静", "孙宇", "马超", "朱婷", "胡歌", "郭靖", "何炅", "高圆", "罗翔", "梁朝",
        "Alice Chen", "Bob Lin", "Charlie Wu", "Diana Zhou", "Ethan Wang", "Fiona Li",
        "Grace Xu", "Henry Ma", "Iris Sun", "Jack Zhang", "Kevin Zhao", "Luna Huang",
        "Mike Guo", "Nina He", "Oscar Luo", "Paula Gao", "Quinn Liang", "Ryan Zheng",
        "Sophia Wu", "Tom Chen",
    ];
    let mut user_tuples = Vec::new();
    for (idx, name) in names.iter().enumerate() {
        let id = idx + 1;
        let uname = format!("user_{:03}", id);
        let email = format!("user{:03}@rowcraft.dev", id);
        let role = roles[idx % roles.len()];
        let vip = (idx % 5) as i32;
        let enabled = if idx % 7 == 0 { 0 } else { 1 };
        let balance = (id as f64) * 185.50;
        let city = cities[idx % cities.len()];
        user_tuples.push(format!(
            "({}, '{}', '{}', '{}', '{}', {}, {}, {:.2}, '{}', '2026-11-{:02} 10:{:02}:00')",
            id,
            uname,
            name,
            email,
            role,
            vip,
            enabled,
            balance,
            city,
            (idx % 28) + 1,
            idx % 60
        ));
    }
    conn.execute_single(&format!(
        "INSERT OR IGNORE INTO users (id, username, full_name, email, role, vip_level, enabled, balance, city, created_at) VALUES {};",
        user_tuples.join(", ")
    ))?;

    // Seed 20 products in one batch INSERT
    let products = [
        (1, "NC-PRO-01", 1, "RowCraft Enterprise 永久版", 1299.00, 500, 1, "支持 PG/MySQL/SQLite/Redis"),
        (2, "NC-TEAM-02", 1, "RowCraft 团队协作版 (5席)", 4999.00, 120, 1, "含 ER 建模与批量写入加速"),
        (3, "PG-HA-03", 2, "PostgreSQL 16 高可用集群", 2400.00, 80, 1, "主备自动切换 + GIN 索引优化"),
        (4, "MY-RDS-04", 2, "MySQL 8.4 金融级实例", 1980.00, 95, 1, "InnoDB 极致读写分离"),
        (5, "RD-CLU-05", 2, "Redis 7.4 内存集群 64GB", 1650.00, 60, 1, "毫秒级 Pipeline 批量写入"),
        (6, "SQ-EDG-06", 1, "SQLite Edge 嵌入式引擎套件", 499.00, 999, 1, "零依赖单文件高速查询"),
        (7, "AI-GPU-07", 3, "H200 推理节点按月包", 18800.00, 12, 1, "高并发大模型推理"),
        (8, "AI-SQL-08", 3, "AI 智能 SQL 调优助手", 699.00, 300, 1, "执行计划自动诊断"),
        (9, "SEC-AUD-09", 4, "数据库操作审计网关", 3200.00, 45, 1, "全量 SQL 留痕与脱敏"),
        (10, "SEC-KMS-10", 4, "企业密钥托管 KMS", 1500.00, 110, 1, "透明数据加密 TDE"),
        (11, "LEG-V1-11", 5, "旧版数据同步工具 v1", 299.00, 0, 0, "已停止维护，请升级"),
        (12, "DB-MIG-12", 1, "异构数据库零停机迁移套件", 2680.00, 75, 1, "MySQL 到 PostgreSQL 一键迁移"),
    ];
    let prod_tuples: Vec<String> = products
        .iter()
        .map(|(id, sku, cid, title, price, stock, en, rem)| {
            format!(
                "({}, '{}', {}, '{}', {:.2}, {}, {}, '{}')",
                id, sku, cid, title, price, stock, en, rem
            )
        })
        .collect();
    conn.execute_single(&format!(
        "INSERT OR IGNORE INTO products (id, sku, category_id, title, price, stock, enabled, remark) VALUES {};",
        prod_tuples.join(", ")
    ))?;

    // Seed 60 orders & order items in batch INSERTs
    let statuses = ["paid", "completed", "pending", "processing", "refunded"];
    let pay_methods = ["alipay", "wechat", "bank_transfer", "stripe"];
    let mut order_tuples = Vec::new();
    let mut item_tuples = Vec::new();
    for i in 1..=60 {
        let uid = ((i - 1) % 40) + 1;
        let pid = ((i - 1) % 12) + 1;
        let qty = (i % 4) + 1;
        let unit_price = products[pid - 1].4;
        let total = unit_price * (qty as f64);
        let status = statuses[i % statuses.len()];
        let pay = pay_methods[i % pay_methods.len()];
        let remark = if i % 5 == 0 {
            "企业加急开票"
        } else if i % 3 == 0 {
            "续费优惠订单"
        } else {
            "标准线上订单"
        };
        order_tuples.push(format!(
            "({}, 'ORD202612{:04}', {}, '{}', {:.2}, '{}', '{}', '2026-12-{:02} {:02}:15:00')",
            i,
            i,
            uid,
            status,
            total,
            pay,
            remark,
            (i % 4) + 1,
            (i % 14) + 8
        ));
        item_tuples.push(format!("({}, {}, {}, {}, {:.2})", i, i, pid, qty, unit_price));
    }
    conn.execute_single(&format!(
        "INSERT OR IGNORE INTO orders (id, order_no, user_id, status, total_amount, payment_method, remark, created_at) VALUES {};",
        order_tuples.join(", ")
    ))?;
    conn.execute_single(&format!(
        "INSERT OR IGNORE INTO order_items (id, order_id, product_id, quantity, unit_price) VALUES {};",
        item_tuples.join(", ")
    ))?;

    Ok(())
}
