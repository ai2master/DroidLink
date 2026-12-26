use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::canonical::sha256_hex_bytes;
use super::error::BackupError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataType {
    Contacts,
    Messages,
    CallLogs,
}

impl DataType {
    pub const ALL: [DataType; 3] = [DataType::Contacts, DataType::Messages, DataType::CallLogs];

    pub fn as_str(self) -> &'static str {
        match self {
            DataType::Contacts => "contacts",
            DataType::Messages => "messages",
            DataType::CallLogs => "call_logs",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "contacts" => Some(DataType::Contacts),
            "messages" => Some(DataType::Messages),
            "call_logs" => Some(DataType::CallLogs),
            _ => None,
        }
    }

    pub fn all() -> [DataType; 3] {
        Self::ALL
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Add,
    Upd,
    Del,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Add => "add",
            ChangeKind::Upd => "upd",
            ChangeKind::Del => "del",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "add" => Some(ChangeKind::Add),
            "upd" => Some(ChangeKind::Upd),
            "del" => Some(ChangeKind::Del),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChangeOp {
    pub data_type: DataType,
    pub natural_key: String,
    pub kind: ChangeKind,
    pub hash: String,
    pub record: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeLine {
    pub t: String,
    pub k: String,
    pub op: String,
    pub h: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub r: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct EncodedChangeset {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub op_counts: BTreeMap<String, usize>,
    pub offsets: Vec<u64>,
}

pub fn encode_changeset(ops: &[ChangeOp]) -> Result<EncodedChangeset, BackupError> {
    let mut bytes = Vec::new();
    let mut offsets = Vec::with_capacity(ops.len());
    let mut op_counts = BTreeMap::new();

    for op in ops {
        if op.kind == ChangeKind::Del && op.record.is_some() {
            return Err(BackupError::InvalidChangeset("del op must not contain r".into()));
        }
        if op.kind != ChangeKind::Del && op.record.is_none() {
            return Err(BackupError::InvalidChangeset("add/upd op requires r".into()));
        }
        offsets.push(bytes.len() as u64);
        let wire = ChangeLine {
            t: op.data_type.as_str().to_string(),
            k: op.natural_key.clone(),
            op: op.kind.as_str().to_string(),
            h: op.hash.clone(),
            r: op.record.clone(),
        };
        serde_json::to_writer(&mut bytes, &wire)?;
        bytes.push(b'\n');
        *op_counts.entry(op.data_type.as_str().to_string()).or_insert(0) += 1;
    }

    let sha256 = sha256_hex_bytes(&bytes);
    Ok(EncodedChangeset { bytes, sha256, op_counts, offsets })
}

pub fn decode_changeset(bytes: &[u8]) -> Result<Vec<ChangeOp>, BackupError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| BackupError::InvalidChangeset(e.to_string()))?;
    let mut ops = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let wire: ChangeLine = serde_json::from_str(line)
            .map_err(|e| BackupError::InvalidChangeset(format!("line {}: {}", line_no + 1, e)))?;
        let data_type = DataType::parse(&wire.t)
            .ok_or_else(|| BackupError::InvalidChangeset(format!("unknown type {}", wire.t)))?;
        let kind = ChangeKind::parse(&wire.op)
            .ok_or_else(|| BackupError::InvalidChangeset(format!("unknown op {}", wire.op)))?;
        if kind == ChangeKind::Del && wire.r.is_some() {
            return Err(BackupError::InvalidChangeset("del op has r".into()));
        }
        if kind != ChangeKind::Del && wire.r.is_none() {
            return Err(BackupError::InvalidChangeset("add/upd op requires r".into()));
        }
        ops.push(ChangeOp {
            data_type,
            natural_key: wire.k,
            kind,
            hash: wire.h,
            record: wire.r,
        });
    }
    Ok(ops)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRow {
    pub id: String,
    pub device_serial: String,
    pub seq: i64,
    pub path: String,
    pub merkle_root: String,
    pub counts: String,
    pub trigger: String,
    pub size_bytes: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesetRow {
    pub id: String,
    pub device_serial: String,
    pub seq: i64,
    pub parent_seq: i64,
    pub path: String,
    pub op_counts: String,
    pub sha256: String,
    pub chain_hash: String,
    pub origin: String,
    pub size_bytes: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotRow {
    pub id: String,
    pub device_serial: String,
    pub checkpoint_id: String,
    pub target_seq: i64,
    pub chain_hash: String,
    pub counts: String,
    pub trigger: String,
    pub pinned: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordHistoryRow {
    pub device_serial: String,
    pub data_type: String,
    pub natural_key: String,
    pub seq: i64,
    pub op: String,
    pub content_hash: String,
    pub changeset_id: String,
    pub record_offset: Option<i64>,
    pub created_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn changeset_jsonl_roundtrip_and_offsets() {
        let ops = vec![
            ChangeOp {
                data_type: DataType::Contacts,
                natural_key: "123".into(),
                kind: ChangeKind::Add,
                hash: "h1".into(),
                record: Some(json!({"deviceId": "1", "displayName": "Alice"})),
            },
            ChangeOp {
                data_type: DataType::Messages,
                natural_key: "k2".into(),
                kind: ChangeKind::Del,
                hash: "h2".into(),
                record: None,
            },
        ];
        let encoded = encode_changeset(&ops).unwrap();
        assert_eq!(encoded.op_counts.get("contacts"), Some(&1));
        assert_eq!(encoded.op_counts.get("messages"), Some(&1));
        assert_eq!(encoded.sha256.len(), 64);
        assert_eq!(encoded.offsets.len(), 2);

        let decoded = decode_changeset(&encoded.bytes).unwrap();
        assert_eq!(decoded, ops);
        let first_line = std::str::from_utf8(&encoded.bytes[encoded.offsets[0] as usize..])
            .unwrap()
            .lines()
            .next()
            .unwrap();
        assert!(first_line.starts_with(r#"{"t":"contacts""#));
        assert!(first_line.contains(r#""op":"add""#));
    }

    #[test]
    fn decode_rejects_add_without_record() {
        let line = br#"{"t":"contacts","k":"k","op":"add","h":"h"}"#;
        assert!(decode_changeset(line).is_err());
    }

    #[test]
    fn data_type_all_lists_all_variants() {
        assert_eq!(DataType::all(), DataType::ALL);
    }

    #[test]
    fn del_with_record_is_rejected() {
        let ops = vec![ChangeOp {
            data_type: DataType::Contacts,
            natural_key: "k".into(),
            kind: ChangeKind::Del,
            hash: "h".into(),
            record: Some(json!({"x": 1})),
        }];
        assert!(encode_changeset(&ops).is_err());
    }
}
