use super::*;

fn fixture(detail: TableSchemaDetail, rows: Vec<Row>) -> (BatchChangeSet, CachedTabData) {
    let batch = BatchChangeSet {
        schema: detail.schema.clone(), table: detail.table_name.clone(),
        columns: detail.columns.clone(), inserts: vec![], deletes: vec![],
        updates: vec![RowUpdateEntry {
            pk_values: vec![("id".into(), rows[0][0].clone())],
            changes: BTreeMap::from([("label".into(),CellValue::Text("saved".into()))])
        }]
    };
    (batch, CachedTabData {page_id: uuid::Uuid::new_v4(), sort_index: 0, filter_sql: None, custom_filter: false, detail, rows, origin: Default::default()})
}

async fn exercise(cfg: &ConnectionConfig, batch: &BatchChangeSet, cache: &CachedTabData) {
    let snapshot = || checks(cfg.kind,batch,cache,&[(0,1,CellValue::Text("saved".into()))],&[]).unwrap();
    let (_,_,rows) = apply(cfg,&cfg.database,batch,snapshot()).await.unwrap();
    let rows = rows.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1].as_display(), "saved");
    let error = apply(cfg,&cfg.database,batch,snapshot()).await.unwrap_err();
    assert!(error.to_string().contains("并发冲突"),"{error}");
}

#[tokio::test]
async fn sqlite_stable_pages_and_stale_editor() {
    let path = std::env::temp_dir().join(format!("nc-{}.db",uuid::Uuid::new_v4()));
    let mut cfg = ConnectionConfig::new_template(DbKind::Sqlite);
    cfg.file_path = path.to_string_lossy().into();
    let db = SqliteConn::open(&cfg.file_path).unwrap();
    db.execute_single("CREATE TABLE items(id INT PRIMARY KEY,label TEXT)").unwrap();
    db.execute_single("INSERT INTO items VALUES(3,'a'),(1,'a'),(2,'a')").unwrap();
    let page = |p| db.fetch_table_page("items",&[],"all","",SearchMode::Exact,Some("label"),false,p,2).unwrap();
    let (detail, first,_) = page(1);
    assert_eq!(first.rows[0][0].as_display(),"1");
    assert_eq!(page(2).1.rows[0][0].as_display(),"3");
    let (batch,cache) = fixture(detail,first.rows);
    exercise(&cfg,&batch,&cache).await;
    assert_eq!(db.execute_single("SELECT label FROM items WHERE id=1").unwrap().rows[0][0].as_display(),"saved");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn readonly_denies_free_commands() {
    let mut cfg = ConnectionConfig::new_template(DbKind::Sqlite);
    cfg.read_only = true;
    assert!(workspace::authorize(&cfg,"SQL").await.is_err());
}

#[tokio::test]
#[ignore = "run via tests/live-postgres.ps1 against disposable cluster"]
async fn live_postgres_conflict() {
    let cfg = ConnectionConfig::from_uri(&std::env::var("NC_TEST_PG").unwrap()).unwrap();
    let pg = PgSession::connect(&cfg,None).await.unwrap();
    let table = format!("nc_{}",uuid::Uuid::new_v4().simple());
    pg.execute_single(&format!("CREATE TABLE public.{table}(id INT PRIMARY KEY,label TEXT)")).await.unwrap();
    pg.execute_single(&format!("INSERT INTO public.{table} VALUES(3,'a'),(1,'a'),(2,'a')")).await.unwrap();
    let (detail,first,_) = pg.fetch_table_page("public",&table,&[],"all","",SearchMode::Exact,Some("label"),false,1,2).await.unwrap();
    assert_eq!(first.rows.len(),2);
    assert_eq!(first.rows[0][0].as_display(),"1");
    let (batch,cache) = fixture(detail,first.rows);
    exercise(&cfg,&batch,&cache).await;
    pg.execute_single(&format!("DROP TABLE public.{table}")).await.unwrap();
}

#[tokio::test]
#[ignore = "requires NC_TEST_MYSQL pointing to an isolated schema"]
async fn live_mysql_conflict() {
    let cfg = ConnectionConfig::from_uri(&std::env::var("NC_TEST_MYSQL").unwrap()).unwrap();
    let mut my = MySqlSession::connect(&cfg,None).await.unwrap();
    let table = format!("nc_{}",uuid::Uuid::new_v4().simple());
    my.execute_single(&format!("CREATE TABLE {table}(id INT PRIMARY KEY,label VARCHAR(100)) ENGINE=InnoDB")).await.unwrap();
    my.execute_single(&format!("INSERT INTO {table} VALUES(3,'a'),(1,'a'),(2,'a')")).await.unwrap();
    let (detail,first,_) = my.fetch_table_page(&cfg.database,&table,&[],"all","",SearchMode::Exact,Some("label"),false,1,2).await.unwrap();
    assert_eq!(first.rows.len(),2);
    assert_eq!(first.rows[0][0].as_display(),"1");
    let (_,second,_) = my.fetch_table_page(&cfg.database,&table,&[],"all","",SearchMode::Exact,Some("label"),false,2,2).await.unwrap();
    assert_eq!(first.rows[1][0].as_display(), "2");
    assert_eq!(second.rows.len(), 1);
    assert_eq!(second.rows[0][0].as_display(), "3");
    let (batch,cache) = fixture(detail,first.rows);
    exercise(&cfg,&batch,&cache).await;
    let saved = my.execute_single(&format!("SELECT label FROM {table} WHERE id=1")).await.unwrap();
    assert_eq!(saved.rows[0][0].as_display(), "saved");
    my.execute_single(&format!("DROP TABLE {table}")).await.unwrap();
}

#[tokio::test]
#[ignore = "requires NC_TEST_REDIS"]
async fn live_redis_ping() {
    let cfg = ConnectionConfig::from_uri(&std::env::var("NC_TEST_REDIS").unwrap()).unwrap();
    let mut redis = RedisSession::connect(&cfg,None).await.unwrap();
    let (out,_) = redis.run_cli_command("PING").await.unwrap();
    assert!(out.contains("PONG"),"{out}");
    use crate::model::{RedisBatchOpKind::*, RedisValue};
    let prefix = format!("nc:{}",uuid::Uuid::new_v4().simple());
    let text = format!("{prefix}:text");
    let hash = format!("{prefix}:hash");
    let op = |op, key: &str| RedisBatchOp {
        op, key:key.into(), field:"name".into(), value:"RowCraft 中文".into(), ttl:Some(120),
    };
    let (n,_) = redis.apply_batch_pipeline(&[
        op(SetString,&text),op(SetHashField,&hash),op(ExpireKey,&hash),
    ]).await.unwrap();
    assert_eq!(n,3);
    let pattern = format!("{prefix}:*");
    let keys = redis.scan_keys(&pattern,100).await.unwrap();
    assert_eq!(keys.len(),2);
    let a = redis.get_key_detail(&text).await.unwrap();
    assert!((1..=120).contains(&a.ttl));
    assert!(matches!(a.value, RedisValue::String(s) if s=="RowCraft 中文"));
    let h = redis.get_key_detail(&hash).await.unwrap();
    assert!((1..=120).contains(&h.ttl));
    assert!(matches!(h.value, RedisValue::Hash(pairs) if pairs==vec![("name".into(),"RowCraft 中文".into())]));
    redis.apply_batch_pipeline(&[op(DeleteKey,&text),op(DeleteKey,&hash)]).await.unwrap();
    assert!(redis.scan_keys(&pattern,100).await.unwrap().is_empty());
}

#[test]
fn workspace_round_trip() {
    if std::env::var_os("ROWCRAFT_CONFIG_DIR").is_none() { return; }
    let key = format!("draft:{}",uuid::Uuid::new_v4());
    let value = serde_json::json!({"sql":"SELECT '中文';","database":"scratch"});
    update_workspace(key.clone(),value.clone()).unwrap();
    assert_eq!(load_workspace().unwrap()[&key],value);
    update_workspace(key.clone(),serde_json::Value::Null).unwrap();
    assert!(!load_workspace().unwrap().contains_key(&key));
}

#[tokio::test]
async fn partial_refresh_matches_keys_and_checks_visibility() {
    let path = std::env::temp_dir().join(format!("nc-{}.db",uuid::Uuid::new_v4()));
    let mut cfg = ConnectionConfig::new_template(DbKind::Sqlite);
    cfg.file_path = path.to_string_lossy().into();
    let db = SqliteConn::open(&cfg.file_path).unwrap();
    db.execute_single("CREATE TABLE items(id INTEGER PRIMARY KEY,label TEXT, rev INTEGER DEFAULT 0)").unwrap();
    db.execute_single("CREATE TRIGGER bump AFTER UPDATE OF label ON items BEGIN UPDATE items SET rev=old.rev+1 WHERE id=new.id; END").unwrap();
    db.execute_single("INSERT INTO items(id,label) VALUES(1,'a'),(2,'a'),(3,'a')").unwrap();
    let (detail,rs,_) = db.fetch_table_page("items",&[],"all","",SearchMode::Exact,Some("id"),false,1,3).unwrap();
    let (mut batch,mut cache) = fixture(detail,rs.rows);
    let mut other = batch.updates[0].clone();
    other.pk_values[0].1 = CellValue::Text("3".into());
    batch.updates.push(other);
    let dirty = [(0,1,CellValue::Text("saved".into())),(2,1,CellValue::Text("saved".into()))];
    cache.filter_sql = Some("label <> 'hidden'".into());
    let make = |cache: &CachedTabData, batch: &BatchChangeSet| checks(cfg.kind,batch,cache,&dirty,&[]).unwrap();
    cache.sort_index = 1;
    assert!(make(&cache,&batch)[0].readback.is_none());
    cache.sort_index = 0;
    let mut changed_key = batch.clone();
    changed_key.updates[0].changes.insert("id".into(),CellValue::Text("7".into()));
    assert!(make(&cache,&changed_key)[0].readback.is_none());
    let (_,_,rows) = apply(&cfg,"",&batch,make(&cache,&batch)).await.unwrap();
    let mut rows = rows.unwrap();
    rows.reverse();
    assert_eq!(patch_cache(&mut cache,&dirty,rows).unwrap().len(),2);
    assert_eq!(cache.rows[0][0].as_display(),"1");
    assert_eq!(cache.rows[0][2].as_display(),"1");
    assert_eq!(cache.rows[1][1].as_display(),"a");
    assert_eq!(cache.rows[2][0].as_display(),"3");
    batch.updates[0].changes.insert("label".into(),CellValue::Text("hidden".into()));
    let (_,_,rows) = apply(&cfg,"",&batch,make(&cache,&batch)).await.unwrap();
    let rows = rows.unwrap();
    assert_eq!(rows.len(),1);
    assert!(patch_cache(&mut cache,&dirty,rows).is_none());
    assert_eq!(cache.rows[2][2].as_display(),"1");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn keyless_table_with_nulls_guarded_update_and_conflict() {
    let path = std::env::temp_dir().join(format!("nc-keyless-{}.db", uuid::Uuid::new_v4()));
    let mut cfg = ConnectionConfig::new_template(DbKind::Sqlite);
    cfg.file_path = path.to_string_lossy().into();
    let db = SqliteConn::open(&cfg.file_path).unwrap();
    db.execute_single("CREATE TABLE logs(code TEXT, note TEXT, score INT)").unwrap();
    db.execute_single("INSERT INTO logs VALUES('k1', NULL, 10), ('k2', 'ok', 20)").unwrap();

    let (detail, rs, _) = db
        .fetch_table_page("logs", &[], "all", "", SearchMode::Exact, None, false, 1, 10)
        .unwrap();
    assert!(detail.columns.iter().all(|c| !c.is_primary_key));
    let k1_idx = rs.rows.iter().position(|r| r[0].as_display() == "k1").unwrap();
    let orig_row = rs.rows[k1_idx].clone();
    let pk_vals: Vec<(String, CellValue)> = detail
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.clone(), orig_row[i].clone()))
        .collect();
    let batch = BatchChangeSet {
        schema: detail.schema.clone(),
        table: detail.table_name.clone(),
        columns: detail.columns.clone(),
        inserts: vec![],
        deletes: vec![],
        updates: vec![RowUpdateEntry {
            pk_values: pk_vals,
            changes: BTreeMap::from([("score".into(), CellValue::Text("99".into()))]),
        }],
    };
    let cache = CachedTabData {
        page_id: uuid::Uuid::new_v4(),
        sort_index: 0,
        filter_sql: None,
        custom_filter: false,
        detail,
        rows: rs.rows,
        origin: Default::default(),
    };
    let dirty = [(k1_idx, 2, CellValue::Text("99".into()))];
    let chk = checks(cfg.kind, &batch, &cache, &dirty, &[]).unwrap();
    assert!(chk[0].sql.contains("IS NULL"), "must use IS NULL for NULL locator column: {}", chk[0].sql);
    assert!(!chk[0].sql.contains("WHERE (())"), "must never emit empty WHERE (()): {}", chk[0].sql);
    assert!(chk[0].readback.is_none(), "keyless table must fall back to safe reload, not partial patch");

    let (_, _, readback) = apply(&cfg, "", &batch, chk).await.unwrap();
    assert!(readback.is_none());
    let updated = db.execute_single("SELECT score FROM logs WHERE code = 'k1'").unwrap();
    assert_eq!(updated.rows[0][0].as_display(), "99");

    // Re-running with stale snapshot must detect concurrent conflict!
    let stale_chk = checks(cfg.kind, &batch, &cache, &dirty, &[]).unwrap();
    let conflict = apply(&cfg, "", &batch, stale_chk).await.unwrap_err();
    assert!(conflict.to_string().contains("并发冲突"), "{conflict}");

    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn sqlite_blob_lossless_cellvalue_bytes_and_uri_tls_parsing() {
    let path = std::env::temp_dir().join(format!("nc-blob-{}.db", uuid::Uuid::new_v4()));
    let mut cfg = ConnectionConfig::new_template(DbKind::Sqlite);
    cfg.file_path = path.to_string_lossy().into();
    let db = SqliteConn::open(&cfg.file_path).unwrap();
    db.execute_single("CREATE TABLE files(id INTEGER PRIMARY KEY, name TEXT, payload BLOB)").unwrap();
    db.execute_single("INSERT INTO files VALUES(1, 'png', X'89504E470D0A1A0A')").unwrap();

    let (_, rs, _) = db
        .fetch_table_page("files", &[], "all", "", SearchMode::Exact, Some("id"), false, 1, 10)
        .unwrap();
    assert_eq!(rs.rows[0][2], CellValue::Bytes("89504e470d0a1a0a".into()));
    assert_eq!(
        crate::engine::batch_writer::format_sql_literal(&rs.rows[0][2], None, DbKind::Postgres),
        "decode('89504e470d0a1a0a', 'hex')"
    );
    assert_eq!(
        crate::engine::batch_writer::format_sql_literal(&rs.rows[0][2], None, DbKind::MySql),
        "X'89504e470d0a1a0a'"
    );

    let pg_uri = ConnectionConfig::from_uri("postgres://admin:pw@db.cloud.example:5432/prod?sslmode=verify-full").unwrap();
    assert_eq!(pg_uri.tls_mode, crate::model::TlsMode::VerifyFull);
    let my_uri = ConnectionConfig::from_uri("mysql://root:pw@rds.example:3306/app?ssl=true").unwrap();
    assert_eq!(my_uri.tls_mode, crate::model::TlsMode::Require);

    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn column_level_conflict_allows_unrelated_updates_and_force_overwrite() {
    let path = std::env::temp_dir().join(format!("rc-col-conflict-{}.db", uuid::Uuid::new_v4()));
    let mut cfg = ConnectionConfig::new_template(DbKind::Sqlite);
    cfg.file_path = path.to_string_lossy().into();
    let db = SqliteConn::open(&cfg.file_path).unwrap();
    db.execute_single(
        "CREATE TABLE orders(oid INTEGER PRIMARY KEY, dock_status INT, process TEXT, update_time TEXT)",
    )
    .unwrap();
    db.execute_single("INSERT INTO orders VALUES(101, 1, '43%', '17:25:30'), (102, 1, '48%', '17:25:30')")
        .unwrap();

    let (detail, rs, _) = db
        .fetch_table_page("orders", &[], "all", "", SearchMode::Exact, Some("oid"), false, 1, 10)
        .unwrap();
    let cache = CachedTabData {
        page_id: uuid::Uuid::new_v4(),
        sort_index: 0,
        filter_sql: None,
        custom_filter: false,
        detail: detail.clone(),
        rows: rs.rows.clone(),
        origin: Default::default(),
    };

    // Simulate background worker updating unrelated columns `process` & `update_time` on oid=101
    db.execute_single("UPDATE orders SET process='78%', update_time='17:34:05' WHERE oid=101")
        .unwrap();

    // User only edits `dock_status` -> 0 on oid=101: MUST SUCCEED without false conflict!
    let batch1 = BatchChangeSet {
        schema: detail.schema.clone(),
        table: detail.table_name.clone(),
        columns: detail.columns.clone(),
        inserts: vec![],
        deletes: vec![],
        updates: vec![RowUpdateEntry {
            pk_values: vec![("oid".into(), CellValue::Text("101".into()))],
            changes: BTreeMap::from([("dock_status".into(), CellValue::Text("0".into()))]),
        }],
    };
    let dirty1 = [(0, 1, CellValue::Text("0".into()))];
    let chk1 = checks(cfg.kind, &batch1, &cache, &dirty1, &[]).unwrap();
    let (_, _, readback1) = apply(&cfg, "", &batch1, chk1).await.unwrap();
    let rb = readback1.unwrap();
    assert_eq!(rb.len(), 1);
    assert_eq!(rb[0][1].as_display(), "0", "dock_status updated");
    assert_eq!(rb[0][2].as_display(), "78%", "readback brings back fresh background process");
    assert_eq!(rb[0][3].as_display(), "17:34:05", "readback brings back fresh update_time");

    // Now simulate another session modifying the SAME column `dock_status` on oid=102 (1 -> 2)
    db.execute_single("UPDATE orders SET dock_status=2 WHERE oid=102").unwrap();
    let batch2 = BatchChangeSet {
        schema: detail.schema.clone(),
        table: detail.table_name.clone(),
        columns: detail.columns.clone(),
        inserts: vec![],
        deletes: vec![],
        updates: vec![RowUpdateEntry {
            pk_values: vec![("oid".into(), CellValue::Text("102".into()))],
            changes: BTreeMap::from([("dock_status".into(), CellValue::Text("0".into()))]),
        }],
    };
    let dirty2 = [(1, 1, CellValue::Text("0".into()))];
    let chk2 = checks(cfg.kind, &batch2, &cache, &dirty2, &[]).unwrap();
    let err = apply(&cfg, "", &batch2, chk2).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("并发冲突"), "{msg}");
    assert!(msg.contains("oid=102"), "must report row PK: {msg}");
    assert!(msg.contains("dock_status"), "must report exact conflicting column: {msg}");
    assert!(msg.contains("1") && msg.contains("2"), "must report old/new values: {msg}");

    // Force overwrite succeeds cleanly and applies user's value!
    let chk2_force = checks(cfg.kind, &batch2, &cache, &dirty2, &[]).unwrap();
    let (_, _, rb2) = apply_with_options(&cfg, "", &batch2, chk2_force, true)
        .await
        .unwrap();
    assert_eq!(rb2.unwrap()[0][1].as_display(), "0");
    assert_eq!(
        db.execute_single("SELECT dock_status FROM orders WHERE oid=102")
            .unwrap()
            .rows[0][0]
            .as_display(),
        "0"
    );

    // Deleting a row whose unrelated column changed MUST still be guarded by strict full-row check!
    let del_batch = BatchChangeSet {
        schema: detail.schema.clone(),
        table: detail.table_name.clone(),
        columns: detail.columns.clone(),
        inserts: vec![],
        deletes: vec![vec![("oid".into(), CellValue::Text("101".into()))]],
        updates: vec![],
    };
    let chk_del = checks(cfg.kind, &del_batch, &cache, &[], &[0]).unwrap();
    let del_err = apply(&cfg, "", &del_batch, chk_del).await.unwrap_err();
    assert!(del_err.to_string().contains("并发冲突"), "{del_err}");

    // PostgreSQL bytea normalization matches fetch_table_page
    let pg_cols = vec![
        ColumnInfo {
            name: "id".into(),
            data_type: "bigint".into(),
            nullable: false,
            default_value: None,
            is_primary_key: true,
            is_auto_increment: false,
            comment: String::new(),
        },
        ColumnInfo {
            name: "raw_data".into(),
            data_type: "bytea".into(),
            nullable: true,
            default_value: None,
            is_primary_key: false,
            is_auto_increment: false,
            comment: String::new(),
        },
    ];
    let mut pg_rows = vec![vec![
        CellValue::Text("1".into()),
        CellValue::Text("\\x89504E47".into()),
    ]];
    normalize_driver_rows(DbKind::Postgres, &pg_cols, &mut pg_rows);
    assert_eq!(pg_rows[0][1], CellValue::Bytes("89504e47".into()));

    drop(db);
    std::fs::remove_file(path).unwrap();
}
