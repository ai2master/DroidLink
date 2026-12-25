use rusqlite::{params, OptionalExtension, Transaction};
use serde_json::Value;

use crate::db::{DbError, DbResult};

use super::model::{ChangeKind, ChangeOp, DataType};

fn req_str<'a>(record: &'a Value, key: &str) -> DbResult<&'a str> {
    record
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| DbError::InvalidData(format!("missing string field {}", key)))
}

fn req_i64(record: &Value, key: &str) -> DbResult<i64> {
    record
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| DbError::InvalidData(format!("missing integer field {}", key)))
}

fn json_string_or_array_string(record: &Value, key: &str) -> DbResult<String> {
    match record.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Array(_)) => Ok(serde_json::to_string(&record[key]).unwrap_or_else(|_| "[]".into())),
        None => Ok("[]".into()),
        Some(_) => Err(DbError::InvalidData(format!("invalid field {}", key))),
    }
}

pub fn apply_change_op(tx: &Transaction<'_>, serial: &str, op: &ChangeOp) -> DbResult<()> {
    match op.data_type {
        DataType::Contacts => apply_contact(tx, serial, op),
        DataType::Messages => apply_message(tx, serial, op),
        DataType::CallLogs => apply_call_log(tx, serial, op),
    }
}

fn apply_contact(tx: &Transaction<'_>, serial: &str, op: &ChangeOp) -> DbResult<()> {
    if op.kind == ChangeKind::Del {
        tx.execute(
            "DELETE FROM contacts WHERE device_serial=?1 AND natural_key=?2",
            params![serial, op.natural_key],
        )?;
        return Ok(());
    }
    let record = op.record.as_ref().ok_or_else(|| DbError::InvalidData("missing contact record".into()))?;
    let device_id = req_str(record, "deviceId")?;
    let display_name = req_str(record, "displayName").unwrap_or("");
    let phones = json_string_or_array_string(record, "phoneNumbers")?;
    let emails = json_string_or_array_string(record, "emails")?;
    let organization = req_str(record, "organization").unwrap_or("");
    let photo_uri = req_str(record, "photoUri").unwrap_or("");
    let raw_data = req_str(record, "rawData").unwrap_or("{}");

    let existing_id: Option<String> = tx
        .query_row(
            "SELECT contact_id FROM contacts WHERE device_serial=?1 AND natural_key=?2 LIMIT 1",
            params![serial, op.natural_key],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old_id) = existing_id {
        if old_id != device_id {
            let new_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM contacts WHERE device_serial=?1 AND contact_id=?2)",
                params![serial, device_id],
                |r| r.get(0),
            )?;
            if new_exists {
                tx.execute(
                    "DELETE FROM contacts WHERE device_serial=?1 AND contact_id=?2",
                    params![serial, old_id],
                )?;
            } else {
                tx.execute(
                    "UPDATE contacts SET contact_id=?3 WHERE device_serial=?1 AND contact_id=?2",
                    params![serial, old_id, device_id],
                )?;
            }
        }
    }

    tx.execute(
        "INSERT INTO contacts (device_serial, contact_id, display_name, phone_numbers, emails, organization, photo_uri, raw_data, hash, natural_key, last_synced, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,datetime('now'),datetime('now'))
         ON CONFLICT(device_serial, contact_id) DO UPDATE SET
           display_name=excluded.display_name, phone_numbers=excluded.phone_numbers,
           emails=excluded.emails, organization=excluded.organization,
           photo_uri=excluded.photo_uri, raw_data=excluded.raw_data, hash=excluded.hash,
           natural_key=excluded.natural_key, last_synced=datetime('now'), updated_at=datetime('now')",
        params![serial, device_id, display_name, phones, emails, organization, photo_uri, raw_data, op.hash, op.natural_key],
    )?;
    Ok(())
}

fn apply_message(tx: &Transaction<'_>, serial: &str, op: &ChangeOp) -> DbResult<()> {
    if op.kind == ChangeKind::Del {
        tx.execute(
            "DELETE FROM messages WHERE device_serial=?1 AND natural_key=?2",
            params![serial, op.natural_key],
        )?;
        return Ok(());
    }
    let record = op.record.as_ref().ok_or_else(|| DbError::InvalidData("missing message record".into()))?;
    let device_id = req_str(record, "deviceId")?;
    let thread_id = req_str(record, "threadId").unwrap_or("");
    let address = req_str(record, "address").unwrap_or("");
    let contact_name = req_str(record, "contactName").unwrap_or("");
    let body = req_str(record, "body").unwrap_or("");
    let date = req_str(record, "date").unwrap_or("0");
    let date_sent = req_str(record, "dateSent").unwrap_or("0");
    let msg_type = req_i64(record, "type").unwrap_or(0) as i32;
    let read = req_i64(record, "read").unwrap_or(0) as i32;

    let existing_id: Option<String> = tx
        .query_row(
            "SELECT message_id FROM messages WHERE device_serial=?1 AND natural_key=?2 LIMIT 1",
            params![serial, op.natural_key],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old_id) = existing_id {
        if old_id != device_id {
            let new_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE device_serial=?1 AND message_id=?2)",
                params![serial, device_id],
                |r| r.get(0),
            )?;
            if new_exists {
                tx.execute(
                    "DELETE FROM messages WHERE device_serial=?1 AND message_id=?2",
                    params![serial, old_id],
                )?;
            } else {
                tx.execute(
                    "UPDATE messages SET message_id=?3 WHERE device_serial=?1 AND message_id=?2",
                    params![serial, old_id, device_id],
                )?;
            }
        }
    }

    tx.execute(
        "INSERT INTO messages (device_serial, message_id, thread_id, address, contact_name, body, date, date_sent, msg_type, read, hash, natural_key, last_synced)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,datetime('now'))
         ON CONFLICT(device_serial, message_id) DO UPDATE SET
           thread_id=excluded.thread_id, address=excluded.address,
           contact_name=excluded.contact_name, body=excluded.body,
           date=excluded.date, date_sent=excluded.date_sent,
           msg_type=excluded.msg_type, read=excluded.read,
           hash=excluded.hash, natural_key=excluded.natural_key, last_synced=datetime('now')",
        params![serial, device_id, thread_id, address, contact_name, body, date, date_sent, msg_type, read, op.hash, op.natural_key],
    )?;
    Ok(())
}

fn apply_call_log(tx: &Transaction<'_>, serial: &str, op: &ChangeOp) -> DbResult<()> {
    if op.kind == ChangeKind::Del {
        tx.execute(
            "DELETE FROM call_logs WHERE device_serial=?1 AND natural_key=?2",
            params![serial, op.natural_key],
        )?;
        return Ok(());
    }
    let record = op.record.as_ref().ok_or_else(|| DbError::InvalidData("missing call log record".into()))?;
    let device_id = req_str(record, "deviceId")?;
    let number = req_str(record, "number").unwrap_or("");
    let contact_name = req_str(record, "contactName").unwrap_or("");
    let call_type = req_i64(record, "type").unwrap_or(0) as i32;
    let date = req_str(record, "date").unwrap_or("0");
    let duration = req_i64(record, "duration").unwrap_or(0);

    let existing_id: Option<String> = tx
        .query_row(
            "SELECT call_id FROM call_logs WHERE device_serial=?1 AND natural_key=?2 LIMIT 1",
            params![serial, op.natural_key],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old_id) = existing_id {
        if old_id != device_id {
            let new_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM call_logs WHERE device_serial=?1 AND call_id=?2)",
                params![serial, device_id],
                |r| r.get(0),
            )?;
            if new_exists {
                tx.execute(
                    "DELETE FROM call_logs WHERE device_serial=?1 AND call_id=?2",
                    params![serial, old_id],
                )?;
            } else {
                tx.execute(
                    "UPDATE call_logs SET call_id=?3 WHERE device_serial=?1 AND call_id=?2",
                    params![serial, old_id, device_id],
                )?;
            }
        }
    }

    tx.execute(
        "INSERT INTO call_logs (device_serial, call_id, number, contact_name, call_type, date, duration, hash, natural_key, last_synced)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,datetime('now'))
         ON CONFLICT(device_serial, call_id) DO UPDATE SET
           number=excluded.number, contact_name=excluded.contact_name,
           call_type=excluded.call_type, date=excluded.date,
           duration=excluded.duration, hash=excluded.hash,
           natural_key=excluded.natural_key, last_synced=datetime('now')",
        params![serial, device_id, number, contact_name, call_type, date, duration, op.hash, op.natural_key],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::canonical::record_hash;
    use crate::backup::model::{ChangeKind, ChangeOp, DataType};

    #[test]
    fn apply_add_upd_del_and_natural_key_migration() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::db::Database::new(tmp.path()).unwrap();

        let record1 = serde_json::json!({
            "deviceId": "10",
            "displayName": "Alice",
            "phoneNumbers": ["+86 138-0000-0000"],
            "emails": [],
            "organization": "",
            "photoUri": "",
            "rawData": "{}"
        });
        let add = ChangeOp {
            data_type: DataType::Contacts,
            natural_key: "+8613800000000".into(),
            kind: ChangeKind::Add,
            hash: record_hash(&record1),
            record: Some(record1),
        };
        db.transaction(|tx| apply_change_op(tx, "DEV1", &add)).unwrap();
        assert_eq!(db.get_contacts("DEV1").unwrap().len(), 1);

        let record_updated = serde_json::json!({
            "deviceId": "11",
            "displayName": "Alice New",
            "phoneNumbers": ["+86 138-0000-0000"],
            "emails": [],
            "organization": "",
            "photoUri": "",
            "rawData": "{}"
        });
        let upd = ChangeOp {
            data_type: DataType::Contacts,
            natural_key: "+8613800000000".into(),
            kind: ChangeKind::Upd,
            hash: record_hash(&record_updated),
            record: Some(record_updated),
        };
        db.transaction(|tx| apply_change_op(tx, "DEV1", &upd)).unwrap();
        let rows = db.get_contacts("DEV1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].contact_id, "11");
        assert_eq!(rows[0].display_name, "Alice New");

        let del = ChangeOp {
            data_type: DataType::Contacts,
            natural_key: "+8613800000000".into(),
            kind: ChangeKind::Del,
            hash: "old".into(),
            record: None,
        };
        db.transaction(|tx| apply_change_op(tx, "DEV1", &del)).unwrap();
        assert!(db.get_contacts("DEV1").unwrap().is_empty());
    }

    #[test]
    fn transaction_rolls_back_all_ops_on_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::db::Database::new(tmp.path()).unwrap();
        let bad = ChangeOp {
            data_type: DataType::Contacts,
            natural_key: "k".into(),
            kind: ChangeKind::Add,
            hash: "h".into(),
            record: Some(serde_json::json!({"deviceId": "1"})),
        };
        let res = db.transaction(|tx| {
            apply_change_op(tx, "DEV1", &bad)?;
            Err::<(), _>(crate::db::DbError::InvalidData("forced".into()))
        });
        assert!(res.is_err());
        assert!(db.get_contacts("DEV1").unwrap().is_empty());
    }
}
