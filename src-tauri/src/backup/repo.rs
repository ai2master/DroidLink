use rusqlite::{params, Connection, OptionalExtension};

use crate::db::{Database, DbResult};

use super::model::{ChangesetRow, CheckpointRow, RecordHistoryRow, SnapshotRow};

pub fn last_changeset(db: &Database, serial: &str) -> DbResult<Option<ChangesetRow>> {
    let conn = db.conn();
    Ok(conn
        .query_row(
            "SELECT id, device_serial, seq, parent_seq, path, op_counts, sha256, chain_hash, origin, size_bytes, created_at
             FROM backup_changesets WHERE device_serial=?1 ORDER BY seq DESC LIMIT 1",
            params![serial],
            map_changeset,
        )
        .optional()?)
}

pub fn get_changeset_by_seq(
    conn: &Connection,
    serial: &str,
    seq: i64,
) -> DbResult<Option<ChangesetRow>> {
    Ok(conn
        .query_row(
            "SELECT id, device_serial, seq, parent_seq, path, op_counts, sha256, chain_hash, origin, size_bytes, created_at
             FROM backup_changesets WHERE device_serial=?1 AND seq=?2",
            params![serial, seq],
            map_changeset,
        )
        .optional()?)
}

pub fn list_changesets_between(
    conn: &Connection,
    serial: &str,
    after_seq: i64,
    through_seq: i64,
) -> DbResult<Vec<ChangesetRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, device_serial, seq, parent_seq, path, op_counts, sha256, chain_hash, origin, size_bytes, created_at
         FROM backup_changesets WHERE device_serial=?1 AND seq > ?2 AND seq <= ?3 ORDER BY seq ASC",
    )?;
    let rows = stmt
        .query_map(params![serial, after_seq, through_seq], map_changeset)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn map_changeset(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChangesetRow> {
    Ok(ChangesetRow {
        id: row.get(0)?,
        device_serial: row.get(1)?,
        seq: row.get(2)?,
        parent_seq: row.get(3)?,
        path: row.get(4)?,
        op_counts: row.get(5)?,
        sha256: row.get(6)?,
        chain_hash: row.get(7)?,
        origin: row.get(8)?,
        size_bytes: row.get(9)?,
        created_at: row.get(10)?,
    })
}

pub fn insert_changeset(conn: &Connection, row: &ChangesetRow) -> DbResult<()> {
    conn.execute(
        "INSERT INTO backup_changesets (id, device_serial, seq, parent_seq, path, op_counts, sha256, chain_hash, origin, size_bytes, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            row.id,
            row.device_serial,
            row.seq,
            row.parent_seq,
            row.path,
            row.op_counts,
            row.sha256,
            row.chain_hash,
            row.origin,
            row.size_bytes,
            row.created_at
        ],
    )?;
    Ok(())
}

fn map_checkpoint(row: &rusqlite::Row<'_>) -> rusqlite::Result<CheckpointRow> {
    Ok(CheckpointRow {
        id: row.get(0)?,
        device_serial: row.get(1)?,
        seq: row.get(2)?,
        path: row.get(3)?,
        merkle_root: row.get(4)?,
        counts: row.get(5)?,
        trigger: row.get(6)?,
        size_bytes: row.get(7)?,
        created_at: row.get(8)?,
    })
}

pub fn initial_checkpoint(db: &Database, serial: &str) -> DbResult<Option<CheckpointRow>> {
    let conn = db.conn();
    Ok(conn
        .query_row(
            "SELECT id, device_serial, seq, path, merkle_root, counts, trigger, size_bytes, created_at
             FROM backup_checkpoints WHERE device_serial=?1 AND seq=0 LIMIT 1",
            params![serial],
            map_checkpoint,
        )
        .optional()?)
}

pub fn latest_checkpoint(db: &Database, serial: &str) -> DbResult<Option<CheckpointRow>> {
    let conn = db.conn();
    Ok(conn
        .query_row(
            "SELECT id, device_serial, seq, path, merkle_root, counts, trigger, size_bytes, created_at
             FROM backup_checkpoints WHERE device_serial=?1 ORDER BY seq DESC LIMIT 1",
            params![serial],
            map_checkpoint,
        )
        .optional()?)
}

pub fn list_checkpoints(db: &Database, serial: &str) -> DbResult<Vec<CheckpointRow>> {
    let conn = db.conn();
    let mut stmt = conn.prepare(
        "SELECT id, device_serial, seq, path, merkle_root, counts, trigger, size_bytes, created_at
         FROM backup_checkpoints WHERE device_serial=?1 ORDER BY seq DESC",
    )?;
    let rows = stmt
        .query_map(params![serial], map_checkpoint)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn insert_checkpoint(conn: &Connection, row: &CheckpointRow) -> DbResult<()> {
    conn.execute(
        "INSERT INTO backup_checkpoints (id, device_serial, seq, path, merkle_root, counts, trigger, size_bytes, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            row.id,
            row.device_serial,
            row.seq,
            row.path,
            row.merkle_root,
            row.counts,
            row.trigger,
            row.size_bytes,
            row.created_at
        ],
    )?;
    Ok(())
}

fn map_snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRow> {
    Ok(SnapshotRow {
        id: row.get(0)?,
        device_serial: row.get(1)?,
        checkpoint_id: row.get(2)?,
        target_seq: row.get(3)?,
        chain_hash: row.get(4)?,
        counts: row.get(5)?,
        trigger: row.get(6)?,
        pinned: row.get::<_, i64>(7)? != 0,
        created_at: row.get(8)?,
    })
}

pub fn insert_snapshot(conn: &Connection, row: &SnapshotRow) -> DbResult<()> {
    conn.execute(
        "INSERT INTO backup_snapshots (id, device_serial, checkpoint_id, target_seq, chain_hash, counts, trigger, pinned, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            row.id,
            row.device_serial,
            row.checkpoint_id,
            row.target_seq,
            row.chain_hash,
            row.counts,
            row.trigger,
            row.pinned as i64,
            row.created_at
        ],
    )?;
    Ok(())
}

pub fn list_snapshots(db: &Database, serial: &str) -> DbResult<Vec<SnapshotRow>> {
    let conn = db.conn();
    let mut stmt = conn.prepare(
        "SELECT id, device_serial, checkpoint_id, target_seq, chain_hash, counts, trigger, pinned, created_at
         FROM backup_snapshots WHERE device_serial=?1 ORDER BY target_seq ASC",
    )?;
    let rows = stmt
        .query_map(params![serial], map_snapshot)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn get_snapshot(db: &Database, snapshot_id: &str) -> DbResult<Option<SnapshotRow>> {
    let conn = db.conn();
    Ok(conn
        .query_row(
            "SELECT id, device_serial, checkpoint_id, target_seq, chain_hash, counts, trigger, pinned, created_at
             FROM backup_snapshots WHERE id=?1",
            params![snapshot_id],
            map_snapshot,
        )
        .optional()?)
}

pub fn get_snapshot_by_seq(
    db: &Database,
    serial: &str,
    target_seq: i64,
) -> DbResult<Option<SnapshotRow>> {
    let conn = db.conn();
    Ok(conn
        .query_row(
            "SELECT id, device_serial, checkpoint_id, target_seq, chain_hash, counts, trigger, pinned, created_at
             FROM backup_snapshots WHERE device_serial=?1 AND target_seq=?2 LIMIT 1",
            params![serial, target_seq],
            map_snapshot,
        )
        .optional()?)
}

pub fn insert_history_batch(conn: &Connection, rows: &[RecordHistoryRow]) -> DbResult<()> {
    for row in rows {
        conn.execute(
            "INSERT INTO record_history (device_serial, data_type, natural_key, seq, op, content_hash, changeset_id, record_offset, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                row.device_serial,
                row.data_type,
                row.natural_key,
                row.seq,
                row.op,
                row.content_hash,
                row.changeset_id,
                row.record_offset,
                row.created_at
            ],
        )?;
    }
    Ok(())
}

pub fn list_history(
    db: &Database,
    serial: &str,
    data_type: &str,
    natural_key: &str,
) -> DbResult<Vec<RecordHistoryRow>> {
    let conn = db.conn();
    let mut stmt = conn.prepare(
        "SELECT device_serial, data_type, natural_key, seq, op, content_hash, changeset_id, record_offset, created_at
         FROM record_history WHERE device_serial=?1 AND data_type=?2 AND natural_key=?3 ORDER BY seq ASC",
    )?;
    let rows = stmt
        .query_map(params![serial, data_type, natural_key], |row| {
            Ok(RecordHistoryRow {
                device_serial: row.get(0)?,
                data_type: row.get(1)?,
                natural_key: row.get(2)?,
                seq: row.get(3)?,
                op: row.get(4)?,
                content_hash: row.get(5)?,
                changeset_id: row.get(6)?,
                record_offset: row.get(7)?,
                created_at: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn delete_checkpoint(conn: &Connection, id: &str) -> DbResult<()> {
    conn.execute("DELETE FROM backup_checkpoints WHERE id=?1", params![id])?;
    Ok(())
}
