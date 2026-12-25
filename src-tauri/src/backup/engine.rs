use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use log::{info, warn};
use uuid::Uuid;

use crate::db::Database;

use super::apply::apply_change_op;
use super::canonical::blake3_hex;
use super::error::BackupError;
use super::model::{
    encode_changeset, ChangeKind, ChangeOp, ChangesetRow, CheckpointRow, DataType,
    RecordHistoryRow, SnapshotRow,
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

        let baseline_counts = parent
            .as_ref()
            .and_then(|p| self.snapshot_counts_for_seq(serial, p.seq).ok().flatten())
            .unwrap_or_else(|| parse_counts(&initial.counts));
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

    fn snapshot_counts_for_seq(
        &self,
        serial: &str,
        seq: i64,
    ) -> Result<Option<BTreeMap<String, i64>>, BackupError> {
        let snapshots = repo::list_snapshots(&self.db, serial)?;
        Ok(snapshots
            .into_iter()
            .find(|s| s.target_seq == seq)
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

    fn maybe_roll_checkpoint(&self, _serial: &str, _current_seq: i64) -> Result<(), BackupError> {
        Ok(())
    }

    fn cleanup_orphans(&self, _serial: &str) -> Result<usize, BackupError> {
        Ok(0)
    }
}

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
}
