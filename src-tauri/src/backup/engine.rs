use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use log::{info, warn};
use uuid::Uuid;

use crate::db::Database;

use super::apply::apply_change_op;
use super::canonical::{blake3_hex, sha256_hex_bytes};
use super::error::BackupError;
use super::model::{
    decode_changeset, encode_changeset, ChangeKind, ChangeOp, ChangesetRow, CheckpointRow,
    DataType, RecordHistoryRow, SnapshotRow,
};
use super::{payload, repo, storage};

pub struct BackupEngine {
    db: Arc<Database>,
    data_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CommitResult {
    pub seq: i64,
    pub changeset_id: String,
    pub snapshot_id: String,
    pub chain_hash: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyReport {
    pub snapshot_id: String,
    pub target_seq: i64,
    pub ok: bool,
    pub record_count: u64,
    pub chain_hash: String,
}

impl BackupEngine {
    pub fn new(db: Arc<Database>, data_path: &Path) -> Self {
        Self {
            db,
            data_path: data_path.to_path_buf(),
        }
    }

    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    pub fn commit_sync(
        &self,
        serial: &str,
        ops: Vec<ChangeOp>,
        origin: &str,
    ) -> Result<Option<CommitResult>, BackupError> {
        if ops.is_empty() {
            return Ok(None);
        }
        let _ = self.cleanup_orphans(serial);
        let initial = self.ensure_initial_checkpoint(serial)?;
        let parent = repo::last_changeset(&self.db, serial)?;
        let seq = parent.as_ref().map(|p| p.seq + 1).unwrap_or(1);
        let parent_seq = parent.as_ref().map(|p| p.seq).unwrap_or(0);
        let prev_chain = parent
            .as_ref()
            .map(|p| p.chain_hash.clone())
            .unwrap_or_else(|| initial.merkle_root.clone());

        let encoded = encode_changeset(&ops)?;
        let cs_path = storage::changeset_path(&self.data_path, serial, seq);
        let blob = storage::encode_blob(&encoded.bytes)?;
        storage::atomic_write(&cs_path, &blob)?;

        let chain_hash = blake3_hex(format!("{}{}", prev_chain, encoded.sha256).as_bytes());
        let changeset_id = Uuid::new_v4().to_string();
        let snapshot_id = Uuid::new_v4().to_string();
        let created_at = Utc::now().to_rfc3339();
        let op_counts_json = serde_json::to_string(&encoded.op_counts)?;

        let baseline_counts = match parent.as_ref() {
            Some(p) => self
                .snapshot_counts_for_seq(serial, p.seq)?
                .unwrap_or_else(|| parse_counts(&initial.counts)),
            None => parse_counts(&initial.counts),
        };
        let snapshot_counts = adjust_counts(baseline_counts, &ops);
        let snapshot_counts_json = serde_json::to_string(&snapshot_counts)?;

        let checkpoint_id = repo::latest_checkpoint(&self.db, serial)?
            .map(|c| c.id)
            .unwrap_or_else(|| initial.id.clone());

        let history: Vec<RecordHistoryRow> = ops
            .iter()
            .enumerate()
            .map(|(i, op)| RecordHistoryRow {
                device_serial: serial.to_string(),
                data_type: op.data_type.as_str().to_string(),
                natural_key: op.natural_key.clone(),
                seq,
                op: op.kind.as_str().to_string(),
                content_hash: op.hash.clone(),
                changeset_id: changeset_id.clone(),
                record_offset: Some(encoded.offsets[i] as i64),
                created_at: created_at.clone(),
            })
            .collect();

        let changeset_row = ChangesetRow {
            id: changeset_id.clone(),
            device_serial: serial.to_string(),
            seq,
            parent_seq,
            path: cs_path.to_string_lossy().to_string(),
            op_counts: op_counts_json,
            sha256: encoded.sha256.clone(),
            chain_hash: chain_hash.clone(),
            origin: origin.to_string(),
            size_bytes: blob.len() as i64,
            created_at: created_at.clone(),
        };
        let snapshot_trigger = match origin {
            "manual" => "manual",
            "pre_restore" => "pre_restore",
            _ => "auto",
        };
        let snapshot_row = SnapshotRow {
            id: snapshot_id.clone(),
            device_serial: serial.to_string(),
            checkpoint_id,
            target_seq: seq,
            chain_hash: chain_hash.clone(),
            counts: snapshot_counts_json,
            trigger: snapshot_trigger.to_string(),
            pinned: origin == "pre_restore",
            created_at: created_at.clone(),
        };

        let tx_result = self.db.transaction(|tx| {
            for op in &ops {
                apply_change_op(tx, serial, op)?;
            }
            repo::insert_changeset(tx, &changeset_row)?;
            repo::insert_snapshot(tx, &snapshot_row)?;
            repo::insert_history_batch(tx, &history)?;
            Ok(())
        });

        if let Err(e) = tx_result {
            let _ = std::fs::remove_file(&cs_path);
            return Err(BackupError::from(e));
        }

        if let Err(e) = self.maybe_roll_checkpoint(serial, seq) {
            warn!("Rolling checkpoint skipped for {}: {}", serial, e);
        }
        info!(
            "Committed backup changeset {} seq={} for {}",
            changeset_id, seq, serial
        );
        Ok(Some(CommitResult {
            seq,
            changeset_id,
            snapshot_id,
            chain_hash,
        }))
    }

    pub fn ensure_initial_checkpoint(&self, serial: &str) -> Result<CheckpointRow, BackupError> {
        if let Some(existing) = repo::initial_checkpoint(&self.db, serial)? {
            return Ok(existing);
        }
        let ops = self.checkpoint_ops_from_db(serial)?;
        self.write_checkpoint(serial, 0, &ops, "auto")
    }

    pub fn list_snapshots(&self, serial: &str) -> Result<Vec<SnapshotRow>, BackupError> {
        Ok(repo::list_snapshots(&self.db, serial)?)
    }

    pub fn get_snapshot(&self, snapshot_id: &str) -> Result<SnapshotRow, BackupError> {
        repo::get_snapshot(&self.db, snapshot_id)?
            .ok_or_else(|| BackupError::NotFound(format!("snapshot {}", snapshot_id)))
    }

    pub fn replay_to_seq(
        &self,
        serial: &str,
        target_seq: i64,
    ) -> Result<Vec<ChangeOp>, BackupError> {
        if target_seq == 0 {
            let initial = repo::initial_checkpoint(&self.db, serial)?
                .ok_or_else(|| BackupError::NotFound(format!("initial checkpoint for {}", serial)))?;
            return self.verify_checkpoint(&initial);
        }

        let checkpoints = repo::list_checkpoints(&self.db, serial)?;
        let checkpoint = checkpoints
            .into_iter()
            .find(|c| c.seq <= target_seq)
            .ok_or_else(|| {
                BackupError::NotFound(format!(
                    "no checkpoint <= {} for {}",
                    target_seq, serial
                ))
            })?;
        let checkpoint_ops = self.verify_checkpoint(&checkpoint)?;

        let mut state: BTreeMap<(String, String), ChangeOp> = BTreeMap::new();
        for op in checkpoint_ops {
            let key = (op.data_type.as_str().to_string(), op.natural_key.clone());
            state.insert(
                key,
                ChangeOp {
                    kind: ChangeKind::Add,
                    ..op
                },
            );
        }

        let changesets = {
            let conn = self.db.conn();
            repo::list_changesets_between(&conn, serial, checkpoint.seq, target_seq)?
        };
        for row in &changesets {
            let ops = self.read_verified_changeset(row)?;
            for op in ops {
                let key = (op.data_type.as_str().to_string(), op.natural_key.clone());
                match op.kind {
                    ChangeKind::Add | ChangeKind::Upd => {
                        state.insert(key, op);
                    }
                    ChangeKind::Del => {
                        state.remove(&key);
                    }
                }
            }
        }

        let mut ops: Vec<ChangeOp> = state
            .into_values()
            .map(|op| ChangeOp {
                kind: ChangeKind::Add,
                ..op
            })
            .collect();
        ops.sort_by(|a, b| {
            (a.data_type.as_str(), &a.natural_key).cmp(&(b.data_type.as_str(), &b.natural_key))
        });
        Ok(ops)
    }

    pub fn materialize_snapshot(&self, snapshot_id: &str) -> Result<Vec<ChangeOp>, BackupError> {
        let snap = self.get_snapshot(snapshot_id)?;
        self.replay_to_seq(&snap.device_serial, snap.target_seq)
    }

    pub fn verify_snapshot(&self, snapshot_id: &str) -> Result<VerifyReport, BackupError> {
        let snap = self.get_snapshot(snapshot_id)?;
        let initial = repo::initial_checkpoint(&self.db, &snap.device_serial)?.ok_or_else(|| {
            BackupError::Integrity(format!(
                "missing initial checkpoint for {}",
                snap.device_serial
            ))
        })?;
        self.verify_checkpoint(&initial)?;

        let mut prev_chain = initial.merkle_root.clone();
        let changesets = {
            let conn = self.db.conn();
            repo::list_changesets_between(&conn, &snap.device_serial, 0, snap.target_seq)?
        };
        for row in &changesets {
            self.read_verified_changeset(row)?;
            let expected_chain =
                blake3_hex(format!("{}{}", prev_chain, row.sha256).as_bytes());
            if row.chain_hash != expected_chain {
                return Err(BackupError::Integrity(format!(
                    "changeset {} chain hash mismatch",
                    row.id
                )));
            }
            prev_chain = expected_chain;
        }
        if prev_chain != snap.chain_hash {
            return Err(BackupError::Integrity(format!(
                "snapshot {} chain hash mismatch",
                snap.id
            )));
        }

        let checkpoints = repo::list_checkpoints(&self.db, &snap.device_serial)?;
        let nearest = checkpoints
            .into_iter()
            .find(|c| c.seq <= snap.target_seq)
            .ok_or_else(|| {
                BackupError::Integrity(format!(
                    "no checkpoint <= {} for {}",
                    snap.target_seq, snap.device_serial
                ))
            })?;
        self.verify_checkpoint(&nearest)?;

        let ops = self.materialize_snapshot(&snap.id)?;
        Ok(VerifyReport {
            snapshot_id: snap.id,
            target_seq: snap.target_seq,
            ok: true,
            record_count: ops.len() as u64,
            chain_hash: snap.chain_hash,
        })
    }

    fn read_checkpoint(&self, checkpoint: &CheckpointRow) -> Result<Vec<ChangeOp>, BackupError> {
        let blob = std::fs::read(&checkpoint.path)?;
        let raw = storage::decode_blob(&blob)?;
        let value: serde_json::Value = serde_json::from_slice(&raw)?;
        let records = value
            .get("records")
            .and_then(|v| v.as_array())
            .ok_or_else(|| BackupError::Integrity("checkpoint missing records".into()))?;
        let mut ops = Vec::with_capacity(records.len());
        for rec in records {
            let dt = DataType::parse(rec.get("t").and_then(|v| v.as_str()).unwrap_or(""))
                .ok_or_else(|| BackupError::Integrity("invalid checkpoint type".into()))?;
            let key = rec
                .get("k")
                .and_then(|v| v.as_str())
                .ok_or_else(|| BackupError::Integrity("checkpoint missing k".into()))?
                .to_string();
            let hash = rec
                .get("h")
                .and_then(|v| v.as_str())
                .ok_or_else(|| BackupError::Integrity("checkpoint missing h".into()))?
                .to_string();
            let record = match rec.get("r") {
                Some(value) if !value.is_null() => value.clone(),
                _ => {
                    return Err(BackupError::Integrity(format!(
                        "checkpoint missing record for {} {}",
                        dt.as_str(),
                        key
                    )))
                }
            };
            ops.push(ChangeOp {
                data_type: dt,
                natural_key: key,
                kind: ChangeKind::Add,
                hash,
                record: Some(record),
            });
        }
        Ok(ops)
    }

    fn verify_checkpoint(&self, checkpoint: &CheckpointRow) -> Result<Vec<ChangeOp>, BackupError> {
        let ops = self.read_checkpoint(checkpoint)?;
        for op in &ops {
            let record = op.record.as_ref().ok_or_else(|| {
                BackupError::Integrity(format!(
                    "checkpoint {} missing record for {} {}",
                    checkpoint.id,
                    op.data_type.as_str(),
                    op.natural_key
                ))
            })?;
            let expected = super::canonical::record_hash(record);
            if expected != op.hash {
                return Err(BackupError::Integrity(format!(
                    "checkpoint {} record hash mismatch for {} {}",
                    checkpoint.id,
                    op.data_type.as_str(),
                    op.natural_key
                )));
            }
        }
        let root = merkle_root(&ops);
        if root != checkpoint.merkle_root {
            return Err(BackupError::Integrity(format!(
                "checkpoint {} merkle root mismatch",
                checkpoint.id
            )));
        }
        Ok(ops)
    }

    fn read_verified_changeset(
        &self,
        row: &ChangesetRow,
    ) -> Result<Vec<ChangeOp>, BackupError> {
        let blob = std::fs::read(&row.path)?;
        let raw = storage::decode_blob(&blob)?;
        let actual = sha256_hex_bytes(&raw);
        if actual != row.sha256 {
            return Err(BackupError::Integrity(format!(
                "changeset {} sha256 mismatch",
                row.id
            )));
        }
        let ops = decode_changeset(&raw)?;
        for op in &ops {
            if op.kind == ChangeKind::Del {
                if op.record.is_some() {
                    return Err(BackupError::Integrity(format!(
                        "changeset {} del op has record",
                        row.id
                    )));
                }
                continue;
            }
            let record = op.record.as_ref().ok_or_else(|| {
                BackupError::Integrity(format!(
                    "changeset {} missing record for {} {}",
                    row.id,
                    op.data_type.as_str(),
                    op.natural_key
                ))
            })?;
            let expected = super::canonical::record_hash(record);
            if expected != op.hash {
                return Err(BackupError::Integrity(format!(
                    "changeset {} record hash mismatch for {} {}",
                    row.id,
                    op.data_type.as_str(),
                    op.natural_key
                )));
            }
        }
        Ok(ops)
    }

    fn snapshot_counts_for_seq(
        &self,
        serial: &str,
        seq: i64,
    ) -> Result<Option<BTreeMap<String, i64>>, BackupError> {
        Ok(repo::get_snapshot_by_seq(&self.db, serial, seq)?
            .map(|s| parse_counts(&s.counts)))
    }

    fn checkpoint_ops_from_db(&self, serial: &str) -> Result<Vec<ChangeOp>, BackupError> {
        use super::canonical::record_hash;

        let mut ops = Vec::new();
        for c in self.db.get_contacts(serial)? {
            let record = payload::contact_payload_from_record(&c);
            ops.push(ChangeOp {
                data_type: DataType::Contacts,
                natural_key: c.natural_key.clone(),
                kind: ChangeKind::Add,
                hash: record_hash(&record),
                record: Some(record),
            });
        }
        for m in self.db.get_messages(serial, None)? {
            let record = payload::message_payload_from_record(&m);
            ops.push(ChangeOp {
                data_type: DataType::Messages,
                natural_key: m.natural_key.clone(),
                kind: ChangeKind::Add,
                hash: record_hash(&record),
                record: Some(record),
            });
        }
        for l in self.db.get_call_logs(serial)? {
            let record = payload::call_log_payload_from_record(&l);
            ops.push(ChangeOp {
                data_type: DataType::CallLogs,
                natural_key: l.natural_key.clone(),
                kind: ChangeKind::Add,
                hash: record_hash(&record),
                record: Some(record),
            });
        }
        ops.sort_by(|a, b| {
            (a.data_type.as_str(), &a.natural_key).cmp(&(b.data_type.as_str(), &b.natural_key))
        });
        Ok(ops)
    }

    fn write_checkpoint(
        &self,
        serial: &str,
        seq: i64,
        ops: &[ChangeOp],
        trigger: &str,
    ) -> Result<CheckpointRow, BackupError> {
        let mut sorted = ops.to_vec();
        sorted.sort_by(|a, b| {
            (a.data_type.as_str(), &a.natural_key).cmp(&(b.data_type.as_str(), &b.natural_key))
        });
        let records: Vec<serde_json::Value> = sorted
            .iter()
            .map(|op| {
                serde_json::json!({
                    "t": op.data_type.as_str(), "k": op.natural_key, "h": op.hash, "r": op.record
                })
            })
            .collect();
        let raw =
            serde_json::to_vec(&serde_json::json!({ "seq": seq, "records": records }))?;
        let blob = storage::encode_blob(&raw)?;
        let path = storage::checkpoint_path(&self.data_path, serial, seq);
        storage::atomic_write(&path, &blob)?;
        let row = CheckpointRow {
            id: Uuid::new_v4().to_string(),
            device_serial: serial.to_string(),
            seq,
            path: path.to_string_lossy().to_string(),
            merkle_root: merkle_root(&sorted),
            counts: serde_json::to_string(&counts_for_ops(&sorted))?,
            trigger: trigger.to_string(),
            size_bytes: blob.len() as i64,
            created_at: Utc::now().to_rfc3339(),
        };
        self.db.transaction(|tx| repo::insert_checkpoint(tx, &row))?;
        Ok(row)
    }

    pub fn maybe_roll_checkpoint(&self, serial: &str, current_seq: i64) -> Result<(), BackupError> {
        if current_seq <= 0 || !self.checkpoint_due(serial, current_seq)? {
            return Ok(());
        }
        let dir = storage::backup_dir(&self.data_path, serial);
        let free = fs2::available_space(&dir)?;
        if free < MIN_FREE_BYTES {
            warn!(
                "Skipping rolling checkpoint for {}: free space {} below {}",
                serial, free, MIN_FREE_BYTES
            );
            return Ok(());
        }
        let ops = self.checkpoint_ops_from_db(serial)?;
        let checkpoint = self.write_checkpoint(serial, current_seq, &ops, "auto")?;
        info!(
            "Created rolling checkpoint {} seq={} for {}",
            checkpoint.id, current_seq, serial
        );
        self.prune_rolling_checkpoints(serial)?;
        Ok(())
    }

    pub fn checkpoint_due(&self, serial: &str, current_seq: i64) -> Result<bool, BackupError> {
        let latest = repo::latest_checkpoint(&self.db, serial)?;
        let Some(latest) = latest else { return Ok(false) };
        if current_seq - latest.seq >= ROLLING_CHECKPOINT_CHANGESETS {
            return Ok(true);
        }
        let created = chrono::DateTime::parse_from_rfc3339(&latest.created_at)
            .map_err(|e| BackupError::Integrity(e.to_string()))?;
        let age = Utc::now().signed_duration_since(created.with_timezone(&Utc));
        Ok(age.num_seconds() >= ROLLING_CHECKPOINT_MAX_AGE_SECS)
    }

    fn prune_rolling_checkpoints(&self, serial: &str) -> Result<(), BackupError> {
        let checkpoints = repo::list_checkpoints(&self.db, serial)?;
        let mut kept_rolling = 0usize;
        let mut delete_rows = Vec::new();
        for cp in checkpoints {
            if cp.seq == 0 || cp.trigger == "pre_restore" {
                continue;
            }
            if cp.trigger == "auto" && kept_rolling < KEEP_ROLLING_CHECKPOINTS {
                kept_rolling += 1;
                continue;
            }
            delete_rows.push(cp);
        }
        if delete_rows.is_empty() {
            return Ok(());
        }
        self.db.transaction(|tx| {
            for cp in &delete_rows {
                repo::delete_checkpoint(tx, &cp.id)?;
            }
            Ok(())
        })?;
        for cp in delete_rows {
            let _ = std::fs::remove_file(&cp.path);
        }
        Ok(())
    }

    pub fn cleanup_orphans(&self, serial: &str) -> Result<usize, BackupError> {
        let dir = storage::backup_dir(&self.data_path, serial);
        if !dir.exists() {
            return Ok(0);
        }
        let conn = self.db.conn();
        let mut referenced = std::collections::HashSet::new();
        for table in ["backup_changesets", "backup_checkpoints"] {
            let sql = format!("SELECT path FROM {} WHERE device_serial=?1", table);
            let mut stmt = conn
                .prepare(&sql)
                .map_err(crate::db::DbError::from)?;
            let rows = stmt
                .query_map(rusqlite::params![serial], |r| r.get::<_, String>(0))
                .map_err(crate::db::DbError::from)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(crate::db::DbError::from)?;
            referenced.extend(rows);
        }
        drop(conn);

        let mut removed = 0;
        for entry in std::fs::read_dir(&dir)?.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let is_backup_file = name.starts_with("cs-") || name.starts_with("cp-");
            let is_temp = name.contains(".tmp-");
            if is_temp
                || (is_backup_file
                    && !referenced.contains(&path.to_string_lossy().to_string()))
            {
                std::fs::remove_file(&path)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

const ROLLING_CHECKPOINT_CHANGESETS: i64 = 200;
const ROLLING_CHECKPOINT_MAX_AGE_SECS: i64 = 24 * 60 * 60;
const KEEP_ROLLING_CHECKPOINTS: usize = 3;
const MIN_FREE_BYTES: u64 = 50 * 1024 * 1024;

fn parse_counts(raw: &str) -> BTreeMap<String, i64> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn adjust_counts(
    mut counts: BTreeMap<String, i64>,
    ops: &[ChangeOp],
) -> BTreeMap<String, i64> {
    for op in ops {
        let entry = counts
            .entry(op.data_type.as_str().to_string())
            .or_insert(0);
        match op.kind {
            ChangeKind::Add => *entry += 1,
            ChangeKind::Del => *entry -= 1,
            ChangeKind::Upd => {}
        }
    }
    counts
}

fn counts_for_ops(ops: &[ChangeOp]) -> BTreeMap<String, i64> {
    let mut counts = BTreeMap::new();
    for op in ops {
        *counts.entry(op.data_type.as_str().to_string()).or_insert(0) += 1;
    }
    counts
}

fn merkle_root(ops: &[ChangeOp]) -> String {
    let mut lines: Vec<String> = ops
        .iter()
        .map(|op| {
            format!(
                "{}|{}|{}",
                op.data_type.as_str(),
                op.natural_key,
                op.hash
            )
        })
        .collect();
    lines.sort();
    blake3_hex(lines.join("\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::canonical::record_hash;
    use crate::backup::model::{ChangeKind, ChangeOp, DataType};
    use crate::db::Database;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn contact_op(id: &str, name: &str, kind: ChangeKind) -> ChangeOp {
        let key = "+8613800000000".to_string();
        let record = if kind == ChangeKind::Del {
            None
        } else {
            Some(json!({
                "deviceId": id, "displayName": name,
                "phoneNumbers": ["+86 138-0000-0000"], "emails": [],
                "organization": "", "photoUri": "", "rawData": "{}"
            }))
        };
        let hash = record.as_ref().map(record_hash).unwrap_or_else(|| "old".into());
        ChangeOp { data_type: DataType::Contacts, natural_key: key, kind, hash, record }
    }

    #[test]
    fn commit_writes_changeset_snapshot_history_and_chain() {
        let tmp = TempDir::new().unwrap();
        let db = Arc::new(Database::new(tmp.path()).unwrap());
        let engine = BackupEngine::new(db.clone(), tmp.path());

        let r1 = engine.commit_sync("DEV1", vec![contact_op("1", "Alice", ChangeKind::Add)], "sync").unwrap().unwrap();
        assert_eq!(r1.seq, 1);
        assert_eq!(db.get_contacts("DEV1").unwrap().len(), 1);

        let cs_path = crate::backup::storage::changeset_path(tmp.path(), "DEV1", 1);
        assert!(cs_path.exists());
        let blob = std::fs::read(&cs_path).unwrap();
        let raw = crate::backup::storage::decode_blob(&blob).unwrap();
        let ops = crate::backup::model::decode_changeset(&raw).unwrap();
        assert_eq!(ops.len(), 1);

        let r2 = engine.commit_sync("DEV1", vec![contact_op("2", "Alice B", ChangeKind::Upd)], "sync").unwrap().unwrap();
        assert_eq!(r2.seq, 2);
        assert_ne!(r2.chain_hash, r1.chain_hash);

        let snapshots = engine.list_snapshots("DEV1").unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].target_seq, 1);
        assert_eq!(snapshots[1].target_seq, 2);

        let history = crate::backup::repo::list_history(&db, "DEV1", "contacts", "+8613800000000").unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].record_offset, Some(0));
    }

    #[test]
    fn empty_commit_creates_no_changeset_or_snapshot() {
        let tmp = TempDir::new().unwrap();
        let db = Arc::new(Database::new(tmp.path()).unwrap());
        let engine = BackupEngine::new(db.clone(), tmp.path());
        assert!(engine.commit_sync("DEV1", vec![], "sync").unwrap().is_none());
        assert!(engine.list_snapshots("DEV1").unwrap().is_empty());
    }

    #[test]
    fn replay_materializes_every_snapshot_and_verify_succeeds() {
        let tmp = TempDir::new().unwrap();
        let db = Arc::new(Database::new(tmp.path()).unwrap());
        let engine = BackupEngine::new(db.clone(), tmp.path());

        let r1 = engine.commit_sync("DEV1", vec![contact_op("1", "Alice", ChangeKind::Add)], "sync").unwrap().unwrap();
        let r2 = engine.commit_sync("DEV1", vec![contact_op("2", "Alice B", ChangeKind::Upd)], "sync").unwrap().unwrap();
        let r3 = engine.commit_sync("DEV1", vec![contact_op("2", "Alice B", ChangeKind::Del)], "sync").unwrap().unwrap();

        let s1 = engine.materialize_snapshot(&r1.snapshot_id).unwrap();
        assert_eq!(s1.len(), 1);
        assert_eq!(s1[0].record.as_ref().unwrap()["displayName"], "Alice");

        let s2 = engine.materialize_snapshot(&r2.snapshot_id).unwrap();
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].record.as_ref().unwrap()["displayName"], "Alice B");

        let s3 = engine.materialize_snapshot(&r3.snapshot_id).unwrap();
        assert!(s3.is_empty());

        for id in [&r1.snapshot_id, &r2.snapshot_id, &r3.snapshot_id] {
            let report = engine.verify_snapshot(id).unwrap();
            assert!(report.ok);
        }
    }

    #[test]
    fn verify_detects_tampered_record_body() {
        let tmp = TempDir::new().unwrap();
        let db = Arc::new(Database::new(tmp.path()).unwrap());
        let engine = BackupEngine::new(db.clone(), tmp.path());
        let r = engine.commit_sync("DEV1", vec![contact_op("1", "Alice", ChangeKind::Add)], "sync").unwrap().unwrap();

        let cs_path = crate::backup::storage::changeset_path(tmp.path(), "DEV1", 1);
        let blob = std::fs::read(&cs_path).unwrap();
        let mut raw = crate::backup::storage::decode_blob(&blob).unwrap();
        let text = String::from_utf8(raw.clone()).unwrap().replace("Alice", "Mallory");
        raw = text.into_bytes();
        std::fs::write(&cs_path, crate::backup::storage::encode_blob(&raw).unwrap()).unwrap();

        assert!(engine.verify_snapshot(&r.snapshot_id).is_err());
    }

    #[test]
    fn cleanup_removes_orphan_and_temp_files_but_keeps_referenced() {
        let tmp = TempDir::new().unwrap();
        let db = Arc::new(Database::new(tmp.path()).unwrap());
        let engine = BackupEngine::new(db.clone(), tmp.path());
        let r = engine
            .commit_sync("DEV1", vec![contact_op("1", "Alice", ChangeKind::Add)], "sync")
            .unwrap()
            .unwrap();

        let dir = crate::backup::storage::backup_dir(tmp.path(), "DEV1");
        let orphan = dir.join("cs-000000999.jsonl.zst");
        let temp = dir.join("junk.tmp-123");
        std::fs::write(&orphan, b"orphan").unwrap();
        std::fs::write(&temp, b"temp").unwrap();

        let removed = engine.cleanup_orphans("DEV1").unwrap();
        assert_eq!(removed, 2);
        assert!(!orphan.exists());
        assert!(!temp.exists());
        assert!(crate::backup::storage::changeset_path(tmp.path(), "DEV1", 1).exists());
        assert!(engine.get_snapshot(&r.snapshot_id).is_ok());
    }

    #[test]
    fn rolling_checkpoint_policy_is_testable() {
        let tmp = TempDir::new().unwrap();
        let db = Arc::new(Database::new(tmp.path()).unwrap());
        let engine = BackupEngine::new(db.clone(), tmp.path());
        engine.ensure_initial_checkpoint("DEV1").unwrap();
        assert!(!engine.checkpoint_due("DEV1", 199).unwrap());
        assert!(engine.checkpoint_due("DEV1", 200).unwrap());
    }

    fn engine_with_seeded_snapshot(tmp: &TempDir) -> (Arc<Database>, BackupEngine, CommitResult) {
        let db = Arc::new(Database::new(tmp.path()).unwrap());
        db.upsert_contact("DEV1", "1", "Alice", "[]", "[]", "", "", "{}", "h1")
            .unwrap();
        let engine = BackupEngine::new(db.clone(), tmp.path());
        let r = engine
            .commit_sync(
                "DEV1",
                vec![contact_op("2", "Bob", ChangeKind::Add)],
                "sync",
            )
            .unwrap()
            .unwrap();
        (db, engine, r)
    }

    fn rewrite_checkpoint(path: &std::path::Path, edit: impl FnOnce(&mut serde_json::Value)) {
        let blob = std::fs::read(path).unwrap();
        let raw = crate::backup::storage::decode_blob(&blob).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        edit(&mut value);
        let new_raw = serde_json::to_vec(&value).unwrap();
        let new_blob = crate::backup::storage::encode_blob(&new_raw).unwrap();
        std::fs::write(path, new_blob).unwrap();
    }

    #[test]
    fn verify_rejects_checkpoint_record_missing_or_null() {
        for mode in ["missing", "null"] {
            let tmp = TempDir::new().unwrap();
            let (db, engine, r) = engine_with_seeded_snapshot(&tmp);
            let cp = crate::backup::repo::initial_checkpoint(&db, "DEV1")
                .unwrap()
                .unwrap();
            rewrite_checkpoint(std::path::Path::new(&cp.path), |value| {
                let rec = value["records"]
                    .as_array_mut()
                    .unwrap()
                    .first_mut()
                    .unwrap();
                if mode == "missing" {
                    let _ = rec.as_object_mut().unwrap().remove("r");
                } else {
                    rec["r"] = json!(null);
                }
            });
            let err = engine.verify_snapshot(&r.snapshot_id).unwrap_err();
            assert!(
                err.to_string().contains("checkpoint missing record"),
                "mode {}: {}",
                mode,
                err
            );
        }
    }

    #[test]
    fn verify_rejects_checkpoint_merkle_mismatch() {
        let tmp = TempDir::new().unwrap();
        let (db, engine, r) = engine_with_seeded_snapshot(&tmp);
        db.transaction(|tx| {
            let _ = tx.execute(
                "UPDATE backup_checkpoints SET merkle_root=?1 WHERE device_serial=?2 AND seq=0",
                rusqlite::params!["tampered", "DEV1"],
            )?;
            Ok(())
        })
        .unwrap();
        let err = engine.verify_snapshot(&r.snapshot_id).unwrap_err();
        assert!(
            err.to_string().contains("merkle root mismatch"),
            "{}",
            err
        );
    }

    #[test]
    fn verify_rejects_changeset_chain_hash_mismatch() {
        let tmp = TempDir::new().unwrap();
        let (db, engine, r) = engine_with_seeded_snapshot(&tmp);
        db.transaction(|tx| {
            let _ = tx.execute(
                "UPDATE backup_changesets SET chain_hash=?1 WHERE device_serial=?2 AND seq=1",
                rusqlite::params!["tampered", "DEV1"],
            )?;
            Ok(())
        })
        .unwrap();
        let err = engine.verify_snapshot(&r.snapshot_id).unwrap_err();
        assert!(
            err.to_string().contains("chain hash mismatch"),
            "{}",
            err
        );
    }

    #[test]
    fn verify_rejects_snapshot_chain_hash_mismatch() {
        let tmp = TempDir::new().unwrap();
        let (db, engine, r) = engine_with_seeded_snapshot(&tmp);
        db.transaction(|tx| {
            let _ = tx.execute(
                "UPDATE backup_snapshots SET chain_hash=?1 WHERE id=?2",
                rusqlite::params!["tampered", &r.snapshot_id],
            )?;
            Ok(())
        })
        .unwrap();
        let err = engine.verify_snapshot(&r.snapshot_id).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("snapshot") && msg.contains("chain hash mismatch"),
            "{}",
            msg
        );
    }
}
