//! Durable readiness derived from complete verified originals. Applied history
//! is unlimited; only records still lacking applied predecessors share a budget.
use p2panda_core::Header;
use sqlx::{Row, SqliteConnection, SqlitePool, sqlite::SqliteRow};

use crate::{
    management_auth::{ManagementExtension, NetworkAnchor, decode_complete},
    management_record::{MAX_PAGE_BYTES, MAX_PAGE_RECORDS},
    management_store::StoreError,
};

pub(crate) async fn initialize(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    initialize_in(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn initialize_in(db: &mut SqliteConnection) -> Result<(), StoreError> {
    for statement in [
        "CREATE INDEX IF NOT EXISTS management_rejected
            ON management_records(id) WHERE rejected_reason IS NOT NULL",
        "CREATE TABLE IF NOT EXISTS management_requirements (
            record BLOB NOT NULL, dependency BLOB NOT NULL,
            PRIMARY KEY(record, dependency))",
        "CREATE INDEX IF NOT EXISTS management_requirements_dependency
            ON management_requirements(dependency,record)",
        "CREATE TABLE IF NOT EXISTS management_waiting (
            record BLOB PRIMARY KEY, arrival INTEGER NOT NULL,
            missing INTEGER NOT NULL, bytes INTEGER NOT NULL)",
        "CREATE INDEX IF NOT EXISTS management_waiting_ready
            ON management_waiting(arrival) WHERE missing=0",
        "CREATE TABLE IF NOT EXISTS management_pending_budget (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            records INTEGER NOT NULL, bytes INTEGER NOT NULL)",
        "INSERT OR IGNORE INTO management_pending_budget VALUES(1,0,0)",
    ] {
        sqlx::query(statement).execute(&mut *db).await?;
    }
    Ok(())
}

/// Index only unmet dependencies. A dependency becomes satisfied only in the
/// same transaction that commits its Groups view, never when merely saved.
async fn enqueue(
    db: &mut SqliteConnection,
    header: &Header<ManagementExtension>,
    arrival: i64,
    bytes: i64,
) -> Result<i64, StoreError> {
    let id = header.hash();
    let mut missing = 0i64;
    for dependency in header
        .extensions
        .group
        .dependencies
        .iter()
        .chain(header.backlink.iter())
    {
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO management_requirements(record,dependency)
             SELECT ?,? WHERE NOT EXISTS(SELECT 1 FROM management_records
                 WHERE id=? AND applied_order IS NOT NULL)",
        )
        .bind(id.as_bytes().as_slice())
        .bind(dependency.as_bytes().as_slice())
        .bind(dependency.as_bytes().as_slice())
        .execute(&mut *db)
        .await?;
        missing += inserted.rows_affected() as i64;
    }
    sqlx::query("INSERT INTO management_waiting(record,arrival,missing,bytes) VALUES(?,?,?,?)")
        .bind(id.as_bytes().as_slice())
        .bind(arrival)
        .bind(missing)
        .bind(bytes)
        .execute(db)
        .await?;
    Ok(missing)
}

/// Existing databases can hold originals from before the readiness index. Verify
/// each pending original once on open and rebuild the derived rows atomically.
/// Page by arrival so a previously uncapped database need not fit in RAM.
pub(crate) async fn restore(pool: &SqlitePool, anchor: NetworkAnchor) -> Result<(), StoreError> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM management_requirements")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM management_waiting")
        .execute(&mut *tx)
        .await?;
    let mut cursor = 0i64;
    loop {
        let rows = sqlx::query(
            "SELECT arrival,id,header,body FROM management_records
             WHERE arrival>? AND applied_order IS NULL AND rejected_reason IS NULL
             ORDER BY arrival LIMIT 64",
        )
        .bind(cursor)
        .fetch_all(&mut *tx)
        .await?;
        if rows.is_empty() {
            break;
        }
        let page = tokio::task::spawn_blocking(move || {
            let mut page = Vec::with_capacity(rows.len());
            for row in rows {
                let bytes: Vec<u8> = row.try_get("header")?;
                let body: Option<Vec<u8>> = row.try_get("body")?;
                let header = decode_complete(&bytes, body.as_deref(), anchor)?;
                let id: Vec<u8> = row.try_get("id")?;
                if id != header.hash().as_bytes() {
                    return Err(StoreError::Corrupt(
                        "pending record id differs from signed header",
                    ));
                }
                let arrival: i64 = row.try_get("arrival")?;
                let size = (bytes.len() + body.as_ref().map_or(0, Vec::len)) as i64;
                page.push((arrival, header, size));
            }
            Ok(page)
        })
        .await
        .map_err(|_| StoreError::Corrupt("pending verification worker stopped"))??;
        for (arrival, header, size) in page {
            cursor = arrival;
            enqueue(&mut tx, &header, cursor, size).await?;
        }
    }
    quarantine_dependents(&mut tx).await?;
    // Old held originals can exceed today's limit. Preserve them and permit a
    // ready predecessor; only further blocked growth must respect the budget.
    sqlx::query(
        "UPDATE management_pending_budget SET
         records=(SELECT count(*) FROM management_waiting WHERE missing>0),
         bytes=(SELECT coalesce(sum(bytes),0) FROM management_waiting WHERE missing>0)
         WHERE singleton=1",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn insert(
    db: &mut SqliteConnection,
    header: &Header<ManagementExtension>,
    bytes: &[u8],
    body: Option<&[u8]>,
) -> Result<bool, StoreError> {
    let id = header.hash();
    let inserted =
        sqlx::query("INSERT OR IGNORE INTO management_records(id,header,body) VALUES(?,?,?)")
            .bind(id.as_bytes().as_slice())
            .bind(bytes)
            .bind(body)
            .execute(&mut *db)
            .await?;
    if inserted.rows_affected() == 0 {
        return Ok(false);
    }
    let size = (bytes.len() + body.map_or(0, <[u8]>::len)) as i64;
    let missing = enqueue(db, header, inserted.last_insert_rowid(), size).await?;
    let rejected_predecessor: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM management_requirements d
         JOIN management_records r ON r.id=d.dependency
         WHERE d.record=? AND r.rejected_reason IS NOT NULL)",
    )
    .bind(id.as_bytes().as_slice())
    .fetch_one(&mut *db)
    .await?;
    if rejected_predecessor != 0 {
        quarantine_dependents(db).await?;
    } else if missing > 0 {
        let charged = sqlx::query(
            "UPDATE management_pending_budget SET records=records+1,bytes=bytes+?
             WHERE singleton=1 AND records<? AND bytes+?<=?",
        )
        .bind(size)
        .bind(MAX_PAGE_RECORDS as i64)
        .bind(size)
        .bind(MAX_PAGE_BYTES as i64)
        .execute(db)
        .await?;
        if charged.rows_affected() != 1 {
            return Err(StoreError::PendingBudget);
        }
    }
    Ok(true)
}

pub(crate) async fn next(pool: &SqlitePool) -> Result<Option<SqliteRow>, StoreError> {
    Ok(sqlx::query(
        "SELECT r.id,r.header,r.body FROM management_waiting w
         JOIN management_records r ON r.id=w.record
         WHERE w.missing=0 ORDER BY w.arrival LIMIT 1",
    )
    .fetch_optional(pool)
    .await?)
}

/// Application retires its own queue entry.
pub(crate) async fn retire(db: &mut SqliteConnection, id: &[u8]) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE management_pending_budget SET
         records=records-(SELECT count(*) FROM management_waiting WHERE record=? AND missing>0),
         bytes=bytes-(SELECT coalesce(sum(bytes),0) FROM management_waiting WHERE record=? AND missing>0)
         WHERE singleton=1",
    ).bind(id).bind(id).execute(&mut *db).await?;
    sqlx::query("DELETE FROM management_requirements WHERE record=?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM management_waiting WHERE record=?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Maximum number of terminally rejected management record tombstones kept in
/// `management_records` to block immediate replays without allowing unbounded
/// SQLite growth. Applied records and active pending records are never pruned.
pub(crate) const MAX_REJECTED_MANAGEMENT_TOMBSTONES: i64 = 2048;

/// A terminally rejected predecessor cannot satisfy any waiting descendant.
/// Record the whole affected chain, scrub rejected payloads, bound tombstones,
/// and release its budget in the same transaction.
pub(crate) async fn quarantine_dependents(db: &mut SqliteConnection) -> Result<(), StoreError> {
    sqlx::query(
        "WITH RECURSIVE rejected(id) AS (
            SELECT id FROM management_records WHERE rejected_reason IS NOT NULL
            UNION
            SELECT d.record FROM management_requirements d JOIN rejected r ON d.dependency=r.id
         )
         UPDATE management_records SET rejected_reason='rejected predecessor', header=X'', body=NULL
         WHERE applied_order IS NULL AND rejected_reason IS NULL AND id IN (SELECT id FROM rejected)",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE management_records SET header=X'', body=NULL
         WHERE applied_order IS NULL AND rejected_reason IS NOT NULL
           AND (length(header)>0 OR body IS NOT NULL)",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query("DELETE FROM management_requirements WHERE record IN (SELECT id FROM management_records WHERE rejected_reason IS NOT NULL)")
        .execute(&mut *db).await?;
    sqlx::query("DELETE FROM management_waiting WHERE record IN (SELECT id FROM management_records WHERE rejected_reason IS NOT NULL)")
        .execute(&mut *db).await?;
    sqlx::query(
        "DELETE FROM management_records
         WHERE applied_order IS NULL
           AND rejected_reason IS NOT NULL
           AND arrival NOT IN (
               SELECT arrival FROM management_records
               WHERE applied_order IS NULL AND rejected_reason IS NOT NULL
               ORDER BY arrival DESC
               LIMIT ?
           )",
    )
    .bind(MAX_REJECTED_MANAGEMENT_TOMBSTONES)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE management_pending_budget SET
         records=(SELECT count(*) FROM management_waiting WHERE missing>0),
         bytes=(SELECT coalesce(sum(bytes),0) FROM management_waiting WHERE missing>0)
         WHERE singleton=1",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) async fn applied(db: &mut SqliteConnection, id: &[u8]) -> Result<(), StoreError> {
    retire(db, id).await?;
    // Only rows referenced by this predecessor's reverse edge can change. Those
    // losing their last unmet requirement leave the blocked budget immediately.
    sqlx::query(
        "UPDATE management_pending_budget SET
         records=records-(SELECT count(*) FROM management_requirements d
            JOIN management_waiting w ON w.record=d.record WHERE d.dependency=? AND w.missing=1),
         bytes=bytes-(SELECT coalesce(sum(w.bytes),0) FROM management_requirements d
            JOIN management_waiting w ON w.record=d.record WHERE d.dependency=? AND w.missing=1)
         WHERE singleton=1",
    )
    .bind(id)
    .bind(id)
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE management_waiting SET missing=missing-1 WHERE record IN
         (SELECT record FROM management_requirements WHERE dependency=?)",
    )
    .bind(id)
    .execute(&mut *db)
    .await?;
    sqlx::query("DELETE FROM management_requirements WHERE dependency=?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn terminal_rejection_cascades_and_releases_budget() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE management_records(
                arrival INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT UNIQUE NOT NULL,
                header BLOB NOT NULL DEFAULT X'',
                body BLOB,
                applied_order INTEGER,
                rejected_reason TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        initialize(&pool).await.unwrap();
        let mut db = pool.acquire().await.unwrap();
        quarantine_dependents(&mut db).await.unwrap();
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM management_records INDEXED BY management_rejected
             WHERE rejected_reason IS NOT NULL",
        )
        .fetch_all(&mut *db)
        .await
        .unwrap();
        assert!(ids.is_empty());
        drop(db);
        sqlx::query(
            "INSERT INTO management_records (id,header,body,applied_order,rejected_reason) VALUES
             ('a',X'aa',X'bb',NULL,'invalid'),
             ('b',X'cc',X'dd',NULL,NULL),
             ('c',X'ee',X'ff',NULL,NULL),
             ('other',X'11',X'22',NULL,NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO management_requirements VALUES ('b','a'),('c','b'),('other','missing')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO management_waiting VALUES ('b',1,1,10),('c',2,1,20),('other',3,1,30)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        quarantine_dependents(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        let rejected: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM management_records WHERE rejected_reason IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let leaked_payloads: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM management_records
             WHERE rejected_reason IS NOT NULL AND (length(header) > 0 OR body IS NOT NULL)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let budget: (i64, i64) =
            sqlx::query_as("SELECT records,bytes FROM management_pending_budget")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rejected, 3);
        assert_eq!(leaked_payloads, 0);
        assert_eq!(budget, (1, 30));
        sqlx::query(
            "INSERT INTO management_records (id,header,body,applied_order,rejected_reason)
             VALUES ('late',X'99',X'88',NULL,NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO management_requirements VALUES ('late','c')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO management_waiting VALUES ('late',4,1,40)")
            .execute(&pool)
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        quarantine_dependents(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        let reason: Option<String> =
            sqlx::query_scalar("SELECT rejected_reason FROM management_records WHERE id='late'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("rejected predecessor"));
        let late_payload: (Vec<u8>, Option<Vec<u8>>) =
            sqlx::query_as("SELECT header,body FROM management_records WHERE id='late'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(late_payload.0.is_empty());
        assert!(late_payload.1.is_none());
        let budget: (i64, i64) =
            sqlx::query_as("SELECT records,bytes FROM management_pending_budget")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(budget, (1, 30));
    }

    #[tokio::test]
    async fn quarantine_dependents_scrubs_payload_and_bounds_rejected_tombstones() {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE management_records(
                arrival INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT UNIQUE NOT NULL,
                header BLOB NOT NULL DEFAULT X'',
                body BLOB,
                applied_order INTEGER,
                rejected_reason TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        initialize(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO management_records (id,header,body,applied_order,rejected_reason)
             VALUES ('applied-1',X'0102',X'0304',1,NULL),
                    ('pending-1',X'0506',X'0708',NULL,NULL)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        for i in 0..(MAX_REJECTED_MANAGEMENT_TOMBSTONES + 50) {
            sqlx::query(
                "INSERT INTO management_records (id,header,body,applied_order,rejected_reason)
                 VALUES (?,X'dead',X'beef',NULL,'invalid')",
            )
            .bind(format!("rej-{i}"))
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        quarantine_dependents(&mut tx).await.unwrap();
        tx.commit().await.unwrap();

        let rejected_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM management_records WHERE rejected_reason IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rejected_count, MAX_REJECTED_MANAGEMENT_TOMBSTONES);
        let applied_payload: (Vec<u8>, Option<Vec<u8>>) =
            sqlx::query_as("SELECT header,body FROM management_records WHERE id='applied-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(applied_payload.0, vec![0x01, 0x02]);
        assert_eq!(applied_payload.1, Some(vec![0x03, 0x04]));
        let pending_payload: (Vec<u8>, Option<Vec<u8>>) =
            sqlx::query_as("SELECT header,body FROM management_records WHERE id='pending-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending_payload.0, vec![0x05, 0x06]);
        assert_eq!(pending_payload.1, Some(vec![0x07, 0x08]));
    }
}
