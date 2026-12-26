use super::*;
use anyhow::{bail, ensure, Result};
use crate::engine::batch_writer::format_sql_literal;
use std::time::Instant;

type Row = Vec<CellValue>;
pub struct Check {
    sql: String,
    expected: Vec<String>,
    readback: Option<String>,
}

// A SELECT with multiple keys has no guaranteed order. Match the complete primary key,
// validate the entire patch, then publish it atomically under the tab cache lock.
pub fn patch_cache(cache: &mut CachedTabData, dirty: &[(usize, usize, CellValue)], rows: Vec<Row>)
    -> Option<Vec<(usize, Row)>> {
    let cols = &cache.detail.columns;
    let keys: Vec<_> = cols.iter().enumerate().filter(|(_, c)| c.is_primary_key)
        .map(|(i, _)| i).collect();
    let identity = |row: &Row| -> Option<String> {
        if row.len() != cols.len() || keys.is_empty() { return None; }
        serde_json::to_string(&keys.iter().map(|&i| &row[i]).collect::<Vec<_>>()).ok()
    };
    let indices: std::collections::BTreeSet<_> = dirty.iter().map(|d| d.0).collect();
    if rows.len() != indices.len() || rows.is_empty() { return None; }
    let mut locations = BTreeMap::new();
    for i in indices {
        let id = identity(cache.rows.get(i)?)?;
        if locations.insert(id, i).is_some() { return None; }
    }
    let mut patch = Vec::with_capacity(rows.len());
    for row in rows {
        let i = locations.remove(&identity(&row)?)?;
        // Also catches trigger-generated changes to the active sort key.
        if cache.rows[i].get(cache.sort_index)? != row.get(cache.sort_index)? { return None; }
        patch.push((i,row));
    }
    for (i, row) in &patch { cache.rows[*i].clone_from(row); }
    Some(patch)
}

// Only copy touched rows. Each locked read checks a bounded group, not one round trip per cell.
pub fn checks(kind: DbKind, batch: &BatchChangeSet, cache: &CachedTabData,
              dirty: &[(usize, usize, CellValue)], deleted: &[usize]) -> Result<Vec<Check>> {
    let cols = &cache.detail.columns;
    let pk_keys: Vec<_> = cols.iter().enumerate().filter(|(_, c)| c.is_primary_key).collect();
    // Fall back cleanly to all columns when a table has no primary key (never emit `WHERE (())`!)
    let keys: Vec<_> = if !pk_keys.is_empty() {
        pk_keys.clone()
    } else {
        cols.iter().enumerate().collect()
    };
    ensure!(!keys.is_empty(), "表缺少列定义，无法校验并发快照");
    let mut indices: std::collections::BTreeSet<_> = dirty.iter().map(|v| v.0).collect();
    indices.extend(deleted.iter().copied());
    let mut original = BTreeMap::new();
    for i in indices {
        let row = cache.rows.get(i).ok_or_else(|| anyhow::anyhow!("原始行缓存缺失，请刷新"))?;
        ensure!(row.len() == cols.len(), "原始记录不完整");
        let id: Vec<_> = keys.iter().map(|(idx,c)| (c.name.clone(),row[*idx].clone())).collect();
        original.insert(serde_json::to_string(&id)?,row);
    }
    let can_patch = !pk_keys.is_empty() && !cache.custom_filter && batch.inserts.is_empty() && batch.deletes.is_empty()
        && !batch.updates.is_empty() && batch.updates.iter().all(|u| {
            pk_keys.iter().all(|(_, c)| !u.changes.contains_key(&c.name))
                && cols.get(cache.sort_index).is_some_and(|c| !u.changes.contains_key(&c.name))
        });
    let mut predicates = Vec::new();
    let mut expected = Vec::new();
    let mut groups = Vec::new();
    let table = format_table_ref(&batch.schema,&batch.table,kind);
    let lock = if matches!(kind,DbKind::Sqlite) { "" } else { " FOR UPDATE" };
    for pk in batch.updates.iter().map(|u| &u.pk_values).chain(batch.deletes.iter()) {
        let row = original.remove(&serde_json::to_string(pk)?)
            .ok_or_else(|| anyhow::anyhow!("原记录标识不匹配或重复，请刷新"))?;
        expected.push(serde_json::to_string(row)?);
        let parts: Vec<_> = keys.iter().map(|(i,c)| {
            let qcol = quote_ident(&c.name, kind);
            if row[*i].is_null() {
                format!("{qcol} IS NULL")
            } else {
                format!("{qcol} = {}", format_sql_literal(&row[*i], Some(c), kind))
            }
        }).collect();
        predicates.push(format!("({})",parts.join(" AND ")));
        if predicates.len() == 128 || original.is_empty() {
            let select = format!("SELECT * FROM {} WHERE ({})", table,predicates.join(" OR "));
            let sql = format!("{select}{lock}");
            let readback = can_patch.then(|| match &cache.filter_sql {
                Some(filter) => format!("{select} AND ({filter})"),
                None => select,
            });
            expected.sort_unstable();
            groups.push(Check { sql, readback, expected: std::mem::take(&mut expected) });
            predicates.clear();
        }
    }
    ensure!(original.is_empty(),"变更与行快照不一致");
    Ok(groups)
}

fn compare(check: &Check, rows: &[Row]) -> Result<()> {
    let mut actual = rows.iter().map(serde_json::to_string).collect::<Result<Vec<_>,_>>()?;
    actual.sort_unstable();
    ensure!(actual == check.expected, "并发冲突：记录已被其他会话修改或删除。未提交本批次，请保留修改内容并刷新核对");
    Ok(())
}

enum Session {
    Local(SqliteConn),
    Pg(PgSession),
    My(MySqlSession),
}
impl Session {
    async fn run(&mut self, sql: &str) -> Result<QueryResultSet> {
        match self {
            Self::Local(c) => c.execute_single(sql),
            Self::Pg(c) => c.execute_single(sql).await,
            Self::My(c) => c.execute_single(sql).await,
        }
    }
}

// A dedicated connection prevents pooled editor commands from entering our transaction.
pub async fn apply(cfg: &ConnectionConfig, db: &str, batch: &BatchChangeSet, checks: Vec<Check>)
    -> Result<(CompiledBatchPlan,u128,Option<Vec<Row>>)> {
    let plan = compile_batch_plan(cfg.kind,batch,DEFAULT_BATCH_CHUNK_SIZE)?;
    let start = Instant::now();
    let (mut session,begin) = match cfg.kind {
        DbKind::Sqlite => (Session::Local(SqliteConn::open(&cfg.file_path)?),"BEGIN IMMEDIATE"),
        DbKind::Postgres => (Session::Pg(PgSession::connect(cfg,Some(db)).await?),"BEGIN"),
        DbKind::MySql => (Session::My(MySqlSession::connect(cfg,Some(db)).await?),"START TRANSACTION"),
        _ => bail!("不支持此驱动"),
    };
    if matches!(cfg.kind, DbKind::MySql) {
        let sql = format!("SELECT ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME={}",
            format_sql_literal(&CellValue::Text(batch.table.clone()),None,cfg.kind));
        let meta = session.run(&sql).await?;
        ensure!(meta.rows.first().and_then(|r|r.first()).is_some_and(|v|v.as_display().eq_ignore_ascii_case("InnoDB")),
            "批量保存需要 InnoDB 事务表");
    }
    session.run(begin).await?;
    let mut readback = None;
    let result: Result<()> = async {
        for check in &checks {
            let current = session.run(&check.sql).await?;
            compare(&check,&current.rows)?;
        }
        for sql in &plan.statements { session.run(sql).await?; }
        // Read server-normalized values and trigger results inside the same transaction.
        // Never expose these rows until COMMIT succeeds.
        if !checks.is_empty() && checks.iter().all(|c| c.readback.is_some()) {
            let mut rows = Vec::with_capacity(batch.updates.len());
            for query in checks.iter().filter_map(|c| c.readback.as_deref()) {
                rows.extend(session.run(query).await?.rows);
            }
            readback = Some(rows);
        }
        Ok(())
    }.await;
    if let Err(err) = result {
        session.run("ROLLBACK").await.map_err(|e| anyhow::anyhow!("{}；回滚未确认：{}",err,e))?;
        return Err(err);
    }
    session.run("COMMIT").await.map_err(|e| anyhow::anyhow!("提交结果未确认，请核对数据库后再操作：{}",e))?;
    Ok((plan,start.elapsed().as_millis(),readback))
}

#[cfg(test)]
#[path = "guarded_tests.rs"]
mod tests;
