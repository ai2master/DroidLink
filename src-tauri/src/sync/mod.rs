use crate::adb;
use crate::db::{Database, ContactRecord, MessageRecord, CallLogRecord};
use crossbeam_channel::Sender;
use log::{debug, error, info, warn};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

const POLL_INTERVAL_SECS: u64 = 5;
const COMPANION_PENDING: &str = "__DROIDLINK_PENDING__";
// A full scan also catches deletions, which change cursors cannot detect.
const FORCE_FULL_SYNC_SECS: u64 = 300;
const TEMP_DIR: &str = "/data/local/tmp";

#[derive(Error, Debug)]
pub enum SyncError {
    #[error("ADB error: {0}")]
    Adb(String),

    #[error("Database error: {0}")]
    Database(String),

    #[error("Parse error: {0}")]
    Parse(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Device not connected: {0}")]
    DeviceNotConnected(String),

    #[error("Sync already running for device: {0}")]
    SyncAlreadyRunning(String),

    #[error("Refusing to delete local data from an incomplete snapshot: {0}")]
    IncompleteSnapshot(String),
}

pub type Result<T> = std::result::Result<T, SyncError>;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncEvent {
    Started {
        serial: String,
        data_type: String
    },
    Progress {
        serial: String,
        data_type: String,
        current: u64,
        total: u64
    },
    Completed {
        serial: String,
        data_type: String,
        items_synced: u64
    },
    Error {
        serial: String,
        data_type: String,
        message: String
    },
}

#[derive(Debug)]
struct SyncHandle {
    running: Arc<AtomicBool>,
}

pub struct SyncEngine {
    db: Arc<Database>,
    backup: Arc<crate::backup::engine::BackupEngine>,
    active_syncs: Arc<Mutex<HashMap<String, SyncHandle>>>,
    sync_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    event_tx: Arc<Mutex<Option<Sender<SyncEvent>>>>,
    change_cursors: Arc<Mutex<HashMap<String, i64>>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContactWithHash {
    id: String,
    display_name: String,
    phone_numbers: Vec<String>,
    emails: Vec<String>,
    #[serde(default)]
    organization: Option<String>,
    #[serde(default)]
    photo_uri: Option<String>,
    #[allow(dead_code)]
    hash: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageWithHash {
    id: String,
    thread_id: String,
    address: String,
    body: String,
    date: i64,
    date_sent: i64,
    #[serde(rename = "type")]
    type_: i32,
    read: bool,
    #[allow(dead_code)]
    hash: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallLogWithHash {
    id: String,
    number: String,
    #[serde(default)]
    cached_name: Option<String>,
    #[serde(rename = "type")]
    type_: i32,
    date: i64,
    duration: i64,
    #[allow(dead_code)]
    hash: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeSummary {
    contacts: u64,
    messages: u64,
    call_logs: u64,
}

impl SyncEngine {
    fn device_now_millis(serial: &str) -> i64 {
        if let Ok(raw) = adb::shell(serial, "date +%s%3N") {
            if let Ok(ms) = raw.trim().parse::<i64>() {
                return ms;
            }
        }
        if let Ok(raw) = adb::shell(serial, "date +%s") {
            if let Ok(seconds) = raw.trim().parse::<i64>() {
                return (seconds * 1000).saturating_sub(1000);
            }
        }
        chrono::Utc::now().timestamp_millis()
    }

    pub fn new(db: Arc<Database>, backup: Arc<crate::backup::engine::BackupEngine>) -> Self {
        Self {
            db,
            backup,
            active_syncs: Arc::new(Mutex::new(HashMap::new())),
            sync_locks: Arc::new(Mutex::new(HashMap::new())),
            event_tx: Arc::new(Mutex::new(None)),
            change_cursors: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn sync_lock(&self, serial: &str, data_type: &str) -> Arc<Mutex<()>> {
        let key = format!("{}:{}", serial, data_type);
        let mut locks = self.sync_locks.lock();
        locks.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    fn data_type_enabled(&self, data_type: &str) -> bool {
        let key = match data_type {
            "contacts" => "sync_contacts",
            "messages" => "sync_messages",
            "call_logs" => "sync_call_logs",
            _ => return false,
        };
        self.db.get_setting(key).ok().flatten().map(|v| v != "false").unwrap_or(true)
    }

    fn validate_deletion_count(data_type: &str, deletions: usize, existing: usize) -> Result<()> {
        if deletions == 0 || existing == 0 {
            return Ok(());
        }
        let max_allowed = (existing / 4).max(5);
        if deletions > max_allowed {
            return Err(SyncError::IncompleteSnapshot(format!(
                "{} query would delete {}/{} local rows; preserved local data",
                data_type, deletions, existing
            )));
        }
        Ok(())
    }

    pub fn set_event_sender(&self, tx: Sender<SyncEvent>) {
        *self.event_tx.lock() = Some(tx);
    }

    fn send_event(&self, event: SyncEvent) {
        if let Some(tx) = self.event_tx.lock().as_ref() {
            let _ = tx.send(event);
        }
    }

    /// Check if companion app is installed (pure ADB, no TCP)
    fn check_companion(serial: &str) -> bool {
        match adb::shell(serial, "pm list packages com.droidlink.companion 2>/dev/null") {
            Ok(output) => output.contains("com.droidlink.companion"),
            Err(_) => false,
        }
    }

    pub fn start_sync(&self, serial: &str) {
        let mut active = self.active_syncs.lock();

        if active.contains_key(serial) {
            return;
        }

        let running = Arc::new(AtomicBool::new(true));
        let running_clone = running.clone();
        let serial_owned = serial.to_string();
        let serial_for_insert = serial_owned.clone();
        let db = self.db.clone();
        let backup = self.backup.clone();
        let event_tx = self.event_tx.clone();
        let sync_locks = self.sync_locks.clone();

        std::thread::spawn(move || {
            let serial = serial_owned;
            info!("Starting auto-sync for device: {} (pure ADB)", serial);

            let has_companion = Self::check_companion(&serial);
            if has_companion {
                info!("Companion app detected for {}", serial);
            } else {
                info!("No companion app for {}, using content provider fallback", serial);
            }

            let engine = SyncEngine {
                db: db.clone(),
                backup: backup.clone(),
                active_syncs: Arc::new(Mutex::new(HashMap::new())),
                sync_locks: sync_locks.clone(),
                event_tx: event_tx.clone(),
                change_cursors: Arc::new(Mutex::new(HashMap::new())),
            };

            let mut last_full_sync = Instant::now();

            while running_clone.load(Ordering::Relaxed) {
                // A periodic full scan catches deletions and provider rows whose
                // timestamps did not change; change cursors only see additions.
                let periodic_sync = last_full_sync.elapsed()
                    >= Duration::from_secs(FORCE_FULL_SYNC_SECS);
                let should_sync = periodic_sync || if has_companion {
                    engine.check_changes_via_adb(&serial).unwrap_or(true)
                } else {
                    true // Always sync periodically without companion
                };

                if should_sync {
                    if periodic_sync {
                        info!("Running periodic full sync for {}", serial);
                    }
                    let sync_started = Self::device_now_millis(&serial);
                    let result = engine.run_sync_cycle(
                        &serial,
                        &crate::backup::model::DataType::ALL,
                        has_companion,
                    );
                    if let Err(e) = result {
                        error!("Sync error on {}: {}", serial, e);
                    } else {
                        engine.change_cursors.lock().insert(serial.clone(), sync_started);
                    }
                    if periodic_sync {
                        last_full_sync = Instant::now();
                    }
                }

                // Wait before next poll
                for _ in 0..(POLL_INTERVAL_SECS * 10) {
                    if !running_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }

            info!("Stopped auto-sync for device: {}", serial);
        });

        active.insert(
            serial_for_insert,
            SyncHandle { running },
        );
    }

    pub fn stop_sync(&self, serial: &str) {
        let mut active = self.active_syncs.lock();
        if let Some(handle) = active.remove(serial) {
            handle.running.store(false, Ordering::Relaxed);
        }
    }

    pub fn stop_all(&self) {
        let serials: Vec<String> = self.active_syncs.lock().keys().cloned().collect();
        for serial in serials {
            self.stop_sync(&serial);
        }
    }

    pub fn trigger_sync(&self, serial: &str, data_type: Option<&str>) {
        let serial = serial.to_string();
        let db = self.db.clone();
        let backup = self.backup.clone();
        let event_tx = self.event_tx.clone();
        let sync_locks = self.sync_locks.clone();
        let data_type = data_type.map(|s| s.to_string());
        let has_companion = Self::check_companion(&serial);

        std::thread::spawn(move || {
            let engine = SyncEngine {
                db,
                backup,
                active_syncs: Arc::new(Mutex::new(HashMap::new())),
                sync_locks,
                event_tx,
                change_cursors: Arc::new(Mutex::new(HashMap::new())),
            };

            match data_type.as_deref() {
                Some("contacts") => {
                    let _ = engine.run_sync_cycle(
                        &serial,
                        &[crate::backup::model::DataType::Contacts],
                        has_companion,
                    );
                }
                Some("messages") => {
                    let _ = engine.run_sync_cycle(
                        &serial,
                        &[crate::backup::model::DataType::Messages],
                        has_companion,
                    );
                }
                Some("call_logs") => {
                    let _ = engine.run_sync_cycle(
                        &serial,
                        &[crate::backup::model::DataType::CallLogs],
                        has_companion,
                    );
                }
                None => {
                    let _ = engine.run_sync_cycle(
                        &serial,
                        &crate::backup::model::DataType::ALL,
                        has_companion,
                    );
                }
                Some(unknown) => {
                    // 安全: 仅接受白名单中的 data_type / Security: only accept whitelisted data_type
                    warn!("Rejected unknown data type (whitelist: contacts, messages, call_logs): {}", unknown);
                }
            }
        });
    }

    fn run_sync_cycle(
        &self,
        serial: &str,
        types: &[crate::backup::model::DataType],
        has_companion: bool,
    ) -> Result<()> {
        let lock = self.sync_lock(serial, "cycle");
        let _guard = lock.lock();

        let enabled: Vec<_> = types
            .iter()
            .copied()
            .filter(|t| self.data_type_enabled(t.as_str()))
            .collect();
        if enabled.is_empty() {
            return Ok(());
        }

        let (all_ops, per_type_counts) =
            match self.collect_sync_ops(serial, &enabled, has_companion) {
                Ok(collected) => collected,
                Err(e) => {
                    self.mark_cycle_error(serial, &enabled, &e.to_string());
                    return Err(e);
                }
            };

        match self.backup.commit_sync(serial, all_ops, "sync") {
            Ok(_) => {
                for dt in &enabled {
                    let count = per_type_counts.get(dt).copied().unwrap_or(0);
                    let _ = self
                        .db
                        .update_sync_state(serial, dt.as_str(), "completed", count as i64, None);
                    self.send_event(SyncEvent::Completed {
                        serial: serial.to_string(),
                        data_type: dt.as_str().to_string(),
                        items_synced: count,
                    });
                }
                Ok(())
            }
            Err(e) => {
                let msg = e.to_string();
                self.mark_cycle_error(serial, &enabled, &msg);
                Err(SyncError::Database(msg))
            }
        }
    }

    fn collect_sync_ops(
        &self,
        serial: &str,
        enabled: &[crate::backup::model::DataType],
        has_companion: bool,
    ) -> Result<(
        Vec<crate::backup::model::ChangeOp>,
        HashMap<crate::backup::model::DataType, u64>,
    )> {
        let mut all_ops = Vec::new();
        let mut per_type_counts = HashMap::new();

        for dt in enabled {
            self.send_event(SyncEvent::Started {
                serial: serial.to_string(),
                data_type: dt.as_str().to_string(),
            });
            let _ = self.db.update_sync_state(serial, dt.as_str(), "syncing", 0, None);
            let ops = match dt {
                crate::backup::model::DataType::Contacts => {
                    let contacts = self.fetch_contacts(serial, has_companion)?;
                    self.ensure_fetched_snapshot_has_rows(serial, *dt, contacts.len())?;
                    Self::build_contacts_ops(&self.db, serial, &contacts)?
                }
                crate::backup::model::DataType::Messages => {
                    let messages = self.fetch_messages(serial, has_companion)?;
                    self.ensure_fetched_snapshot_has_rows(serial, *dt, messages.len())?;
                    Self::build_messages_ops(&self.db, serial, &messages)?
                }
                crate::backup::model::DataType::CallLogs => {
                    let logs = self.fetch_call_logs(serial, has_companion)?;
                    self.ensure_fetched_snapshot_has_rows(serial, *dt, logs.len())?;
                    Self::build_call_logs_ops(&self.db, serial, &logs)?
                }
            };
            let count = ops.len() as u64;
            self.send_event(SyncEvent::Progress {
                serial: serial.to_string(),
                data_type: dt.as_str().to_string(),
                current: count,
                total: count,
            });
            per_type_counts.insert(*dt, count);
            all_ops.extend(ops);
        }

        Ok((all_ops, per_type_counts))
    }

    fn ensure_fetched_snapshot_has_rows(
        &self,
        serial: &str,
        data_type: crate::backup::model::DataType,
        fetched: usize,
    ) -> Result<()> {
        if fetched > 0 {
            return Ok(());
        }
        let (existing, message) = match data_type {
            crate::backup::model::DataType::Contacts => (
                self.db
                    .get_contacts(serial)
                    .map_err(|e| SyncError::Database(e.to_string()))?
                    .len(),
                "contacts query returned no rows; local contacts were preserved",
            ),
            crate::backup::model::DataType::Messages => (
                self.db
                    .get_messages(serial, None)
                    .map_err(|e| SyncError::Database(e.to_string()))?
                    .len(),
                "messages query returned no rows; local messages were preserved",
            ),
            crate::backup::model::DataType::CallLogs => (
                self.db
                    .get_call_logs(serial)
                    .map_err(|e| SyncError::Database(e.to_string()))?
                    .len(),
                "call log query returned no rows; local call logs were preserved",
            ),
        };
        if existing > 0 {
            return Err(SyncError::IncompleteSnapshot(message.to_string()));
        }
        Ok(())
    }

    fn mark_cycle_error(
        &self,
        serial: &str,
        enabled: &[crate::backup::model::DataType],
        message: &str,
    ) {
        for dt in enabled {
            let _ = self
                .db
                .update_sync_state(serial, dt.as_str(), "error", 0, Some(message));
            self.send_event(SyncEvent::Error {
                serial: serial.to_string(),
                data_type: dt.as_str().to_string(),
                message: message.to_string(),
            });
        }
    }

    fn fetch_contacts(&self, serial: &str, has_companion: bool) -> Result<Vec<ContactWithHash>> {
        if has_companion {
            match Self::fetch_contacts_via_companion_adb(serial) {
                Ok(items) => Ok(items),
                Err(e) => {
                    debug!("Companion ADB dump failed ({}), falling back to content provider", e);
                    Self::fetch_contacts_via_content(serial)
                }
            }
        } else {
            Self::fetch_contacts_via_content(serial)
        }
    }

    fn fetch_messages(&self, serial: &str, has_companion: bool) -> Result<Vec<MessageWithHash>> {
        if has_companion {
            match Self::fetch_messages_via_companion_adb(serial) {
                Ok(items) => Ok(items),
                Err(e) => {
                    debug!("Companion ADB dump failed ({}), falling back to content provider", e);
                    Self::fetch_messages_via_content(serial)
                }
            }
        } else {
            Self::fetch_messages_via_content(serial)
        }
    }

    fn fetch_call_logs(&self, serial: &str, has_companion: bool) -> Result<Vec<CallLogWithHash>> {
        if has_companion {
            match Self::fetch_call_logs_via_companion_adb(serial) {
                Ok(items) => Ok(items),
                Err(e) => {
                    debug!("Companion ADB dump failed ({}), falling back to content provider", e);
                    Self::fetch_call_logs_via_content(serial)
                }
            }
        } else {
            Self::fetch_call_logs_via_content(serial)
        }
    }

    fn build_contacts_ops(
        db: &Database,
        serial: &str,
        contacts: &[ContactWithHash],
    ) -> Result<Vec<crate::backup::model::ChangeOp>> {
        use crate::backup::canonical::record_hash;
        use crate::backup::model::{ChangeKind, ChangeOp, DataType};
        use crate::backup::natural_key::contact_natural_key;
        use crate::backup::payload;

        let existing = db
            .get_contacts(serial)
            .map_err(|e| SyncError::Database(e.to_string()))?;
        let existing_by_id: HashMap<String, ContactRecord> = existing
            .iter()
            .cloned()
            .map(|c| (c.contact_id.clone(), c))
            .collect();
        let existing_by_key: HashMap<String, ContactRecord> = existing
            .iter()
            .cloned()
            .map(|c| (c.natural_key.clone(), c))
            .collect();
        let mut matched_keys = std::collections::HashSet::new();
        let mut ops = Vec::new();

        for fetched in contacts {
            let phone_json = serde_json::to_string(&fetched.phone_numbers).unwrap_or_default();
            let key = contact_natural_key(&fetched.display_name, &phone_json);
            let record = payload::contact_payload(
                &fetched.id,
                &fetched.display_name,
                &fetched.phone_numbers,
                &fetched.emails,
                fetched.organization.as_deref().unwrap_or(""),
                fetched.photo_uri.as_deref().unwrap_or(""),
                "{}",
            );
            let hash = record_hash(&record);
            let prior = existing_by_id
                .get(&fetched.id)
                .or_else(|| existing_by_key.get(&key));
            let mut rekey_old = None;
            let kind = match prior {
                None => ChangeKind::Add,
                Some(row) => {
                    let prior_hash = record_hash(&payload::contact_payload_from_record(row));
                    if row.contact_id != fetched.id || prior_hash != hash {
                        matched_keys.insert(row.natural_key.clone());
                        if row.natural_key != key {
                            rekey_old = Some((row.natural_key.clone(), prior_hash));
                            ChangeKind::Add
                        } else {
                            ChangeKind::Upd
                        }
                    } else {
                        matched_keys.insert(key.clone());
                        continue;
                    }
                }
            };
            matched_keys.insert(key.clone());
            ops.push(ChangeOp {
                data_type: DataType::Contacts,
                natural_key: key,
                kind,
                hash,
                record: Some(record),
            });
            if let Some((old_key, old_hash)) = rekey_old {
                ops.push(ChangeOp {
                    data_type: DataType::Contacts,
                    natural_key: old_key,
                    kind: ChangeKind::Del,
                    hash: old_hash,
                    record: None,
                });
            }
        }

        let deleted: Vec<&ContactRecord> = existing
            .iter()
            .filter(|row| !matched_keys.contains(&row.natural_key))
            .collect();
        Self::validate_deletion_count("contacts", deleted.len(), existing.len())?;
        for row in deleted {
            let record = payload::contact_payload_from_record(row);
            ops.push(ChangeOp {
                data_type: DataType::Contacts,
                natural_key: row.natural_key.clone(),
                kind: ChangeKind::Del,
                hash: record_hash(&record),
                record: None,
            });
        }
        Ok(ops)
    }

    fn build_messages_ops(
        db: &Database,
        serial: &str,
        messages: &[MessageWithHash],
    ) -> Result<Vec<crate::backup::model::ChangeOp>> {
        use crate::backup::canonical::record_hash;
        use crate::backup::model::{ChangeKind, ChangeOp, DataType};
        use crate::backup::natural_key::message_natural_key;
        use crate::backup::payload;

        let existing = db
            .get_messages(serial, None)
            .map_err(|e| SyncError::Database(e.to_string()))?;
        let existing_by_id: HashMap<String, MessageRecord> = existing
            .iter()
            .cloned()
            .map(|m| (m.message_id.clone(), m))
            .collect();
        let existing_by_key: HashMap<String, MessageRecord> = existing
            .iter()
            .cloned()
            .map(|m| (m.natural_key.clone(), m))
            .collect();
        let mut matched_keys = std::collections::HashSet::new();
        let mut ops = Vec::new();

        for msg in messages {
            let date = msg.date.to_string();
            let date_sent = msg.date_sent.to_string();
            let key = message_natural_key(&msg.address, &date, &date_sent, msg.type_, &msg.body);
            let record = payload::message_payload(
                &msg.id,
                &msg.thread_id,
                &msg.address,
                "",
                &msg.body,
                &date,
                &date_sent,
                msg.type_,
                if msg.read { 1 } else { 0 },
            );
            let hash = record_hash(&record);
            let prior = existing_by_id
                .get(&msg.id)
                .or_else(|| existing_by_key.get(&key));
            let mut rekey_old = None;
            let kind = match prior {
                None => ChangeKind::Add,
                Some(row) => {
                    let prior_hash = record_hash(&payload::message_payload_from_record(row));
                    if row.message_id != msg.id || prior_hash != hash {
                        matched_keys.insert(row.natural_key.clone());
                        if row.natural_key != key {
                            rekey_old = Some((row.natural_key.clone(), prior_hash));
                            ChangeKind::Add
                        } else {
                            ChangeKind::Upd
                        }
                    } else {
                        matched_keys.insert(key.clone());
                        continue;
                    }
                }
            };
            matched_keys.insert(key.clone());
            ops.push(ChangeOp {
                data_type: DataType::Messages,
                natural_key: key,
                kind,
                hash,
                record: Some(record),
            });
            if let Some((old_key, old_hash)) = rekey_old {
                ops.push(ChangeOp {
                    data_type: DataType::Messages,
                    natural_key: old_key,
                    kind: ChangeKind::Del,
                    hash: old_hash,
                    record: None,
                });
            }
        }

        let deleted: Vec<&MessageRecord> = existing
            .iter()
            .filter(|row| !matched_keys.contains(&row.natural_key))
            .collect();
        Self::validate_deletion_count("messages", deleted.len(), existing.len())?;
        for row in deleted {
            let record = payload::message_payload_from_record(row);
            ops.push(ChangeOp {
                data_type: DataType::Messages,
                natural_key: row.natural_key.clone(),
                kind: ChangeKind::Del,
                hash: record_hash(&record),
                record: None,
            });
        }
        Ok(ops)
    }

    fn build_call_logs_ops(
        db: &Database,
        serial: &str,
        call_logs: &[CallLogWithHash],
    ) -> Result<Vec<crate::backup::model::ChangeOp>> {
        use crate::backup::canonical::record_hash;
        use crate::backup::model::{ChangeKind, ChangeOp, DataType};
        use crate::backup::natural_key::call_log_natural_key;
        use crate::backup::payload;

        let existing = db
            .get_call_logs(serial)
            .map_err(|e| SyncError::Database(e.to_string()))?;
        let existing_by_id: HashMap<String, CallLogRecord> = existing
            .iter()
            .cloned()
            .map(|l| (l.call_id.clone(), l))
            .collect();
        let existing_by_key: HashMap<String, CallLogRecord> = existing
            .iter()
            .cloned()
            .map(|l| (l.natural_key.clone(), l))
            .collect();
        let mut matched_keys = std::collections::HashSet::new();
        let mut ops = Vec::new();

        for log in call_logs {
            let date = log.date.to_string();
            let key = call_log_natural_key(&log.number, &date, log.duration, log.type_);
            let record = payload::call_log_payload(
                &log.id,
                &log.number,
                log.cached_name.as_deref().unwrap_or(""),
                log.type_,
                &date,
                log.duration,
            );
            let hash = record_hash(&record);
            let prior = existing_by_id
                .get(&log.id)
                .or_else(|| existing_by_key.get(&key));
            let mut rekey_old = None;
            let kind = match prior {
                None => ChangeKind::Add,
                Some(row) => {
                    let prior_hash = record_hash(&payload::call_log_payload_from_record(row));
                    if row.call_id != log.id || prior_hash != hash {
                        matched_keys.insert(row.natural_key.clone());
                        if row.natural_key != key {
                            rekey_old = Some((row.natural_key.clone(), prior_hash));
                            ChangeKind::Add
                        } else {
                            ChangeKind::Upd
                        }
                    } else {
                        matched_keys.insert(key.clone());
                        continue;
                    }
                }
            };
            matched_keys.insert(key.clone());
            ops.push(ChangeOp {
                data_type: DataType::CallLogs,
                natural_key: key,
                kind,
                hash,
                record: Some(record),
            });
            if let Some((old_key, old_hash)) = rekey_old {
                ops.push(ChangeOp {
                    data_type: DataType::CallLogs,
                    natural_key: old_key,
                    kind: ChangeKind::Del,
                    hash: old_hash,
                    record: None,
                });
            }
        }

        let deleted: Vec<&CallLogRecord> = existing
            .iter()
            .filter(|row| !matched_keys.contains(&row.natural_key))
            .collect();
        Self::validate_deletion_count("call_logs", deleted.len(), existing.len())?;
        for row in deleted {
            let record = payload::call_log_payload_from_record(row);
            ops.push(ChangeOp {
                data_type: DataType::CallLogs,
                natural_key: row.natural_key.clone(),
                kind: ChangeKind::Del,
                hash: record_hash(&record),
                record: None,
            });
        }
        Ok(ops)
    }

    // ========== Companion App via Pure ADB ==========
    // Pattern: adb broadcast -> companion writes JSON to temp file -> adb pull

    fn check_changes_via_adb(&self, serial: &str) -> Result<bool> {
        let since = self.change_cursors.lock().get(serial).copied().unwrap_or(0);
        let device_path = format!("{}/{}", TEMP_DIR, ".droidlink_changes.json");

        // The companion runs as an app UID and cannot create files in
        // /data/local/tmp. The shell pre-creates the file with world write access.
        adb::shell(serial, &format!(
            "echo -n '{}' > '{}' && chmod 666 '{}'",
            COMPANION_PENDING, device_path, device_path
        )).map_err(|e| SyncError::Adb(e.to_string()))?;

        let cmd = format!(
            "am broadcast -a com.droidlink.EXPORT_CHANGES \
             --es output_path '{}' \
             --el since {} \
             -n com.droidlink.companion/.data.DataExportReceiver 2>/dev/null",
            device_path, since
        );
        let _ = adb::shell(serial, &cmd).map_err(|e| SyncError::Adb(e.to_string()))?;

        let content = match Self::wait_for_companion_output(serial, &device_path) {
            Ok(content) => content,
            Err(e) => {
                debug!("Change query timed out: {}", e);
                return Ok(true);
            }
        };
        let _ = adb::shell(serial, &format!("rm -f '{}' 2>/dev/null", device_path));

        match serde_json::from_str::<ChangeSummary>(content.trim()) {
            Ok(changes) => Ok(changes.contacts > 0 || changes.messages > 0 || changes.call_logs > 0),
            Err(_) => Ok(true),
        }
    }

    fn wait_for_companion_output(serial: &str, device_path: &str) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let content = adb::shell(serial, &format!("cat '{}' 2>/dev/null", device_path))
                .map_err(|e| SyncError::Adb(e.to_string()))?;
            let trimmed = content.trim();
            if !trimmed.is_empty()
                && trimmed != COMPANION_PENDING
                && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
            {
                return Ok(content);
            }
            if Instant::now() >= deadline {
                return Err(SyncError::Adb(format!(
                    "Timed out waiting for companion output at {}", device_path
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn fetch_via_companion_adb(serial: &str, action: &str, data_type: &str) -> Result<String> {
        let device_path = format!("{}/.droidlink_{}.json", TEMP_DIR, data_type);
        adb::shell(serial, &format!(
            "echo -n '{}' > '{}' && chmod 666 '{}'",
            COMPANION_PENDING, device_path, device_path
        )).map_err(|e| SyncError::Adb(e.to_string()))?;

        let cmd = format!(
            "am broadcast -a {} \
             --es output_path '{}' \
             -n com.droidlink.companion/.data.DataExportReceiver 2>/dev/null",
            action, device_path
        );
        adb::shell(serial, &cmd).map_err(|e| SyncError::Adb(e.to_string()))?;

        let _content = Self::wait_for_companion_output(serial, &device_path)?;

        // Pull via adb (pure USB) to a unique local file.
        let temp_dir = std::env::temp_dir();
        let local_path = temp_dir.join(format!(
            ".droidlink_{}_{}.json", data_type, Uuid::new_v4()
        ));
        adb::pull(serial, &device_path, local_path.to_string_lossy().as_ref())
            .map_err(|e| SyncError::Adb(e.to_string()))?;

        let content = std::fs::read_to_string(&local_path)?;

        let _ = std::fs::remove_file(&local_path);
        let _ = adb::shell(serial, &format!("rm -f '{}' 2>/dev/null", device_path));

        Ok(content)
    }

    fn fetch_contacts_via_companion_adb(serial: &str) -> Result<Vec<ContactWithHash>> {
        let content = Self::fetch_via_companion_adb(serial, "com.droidlink.EXPORT_CONTACTS", "contacts")?;
        serde_json::from_str(&content).map_err(|e| SyncError::Parse(e.to_string()))
    }

    fn fetch_messages_via_companion_adb(serial: &str) -> Result<Vec<MessageWithHash>> {
        let content = Self::fetch_via_companion_adb(serial, "com.droidlink.EXPORT_MESSAGES", "messages")?;
        serde_json::from_str(&content).map_err(|e| SyncError::Parse(e.to_string()))
    }

    fn fetch_call_logs_via_companion_adb(serial: &str) -> Result<Vec<CallLogWithHash>> {
        let content = Self::fetch_via_companion_adb(serial, "com.droidlink.EXPORT_CALLLOGS", "calllogs")?;
        serde_json::from_str(&content).map_err(|e| SyncError::Parse(e.to_string()))
    }

    // ========== Content Provider Fallback (pure ADB) ==========

    fn content_query_snapshot(serial: &str, query: &str) -> Result<String> {
        const END_MARKER: &str = "__DROIDLINK_SNAPSHOT_END__";
        let output = adb::shell(serial, &format!("{} && echo {}", query, END_MARKER))
            .map_err(|e| SyncError::Adb(e.to_string()))?;
        if !output.contains(END_MARKER) {
            return Err(SyncError::IncompleteSnapshot(
                "content query did not complete".to_string(),
            ));
        }
        Ok(output)
    }

    fn fetch_contacts_via_content(serial: &str) -> Result<Vec<ContactWithHash>> {
        let output = Self::content_query_snapshot(
            serial,
            "content query --uri content://com.android.contacts/contacts --projection _id:display_name:has_phone_number",
        )?;

        let mut contacts = Vec::new();

        for line in output.lines() {
            if let Some(contact_data) = Self::parse_content_row(line) {
                if let Some(id) = contact_data.get("_id") {
                    let display_name = contact_data.get("display_name")
                        .map(String::as_str)
                        .unwrap_or("未命名");
                    let phone_numbers = Self::fetch_phone_numbers(serial, id)?;
                    let emails = Self::fetch_emails(serial, id)?;
                    let organization = Self::fetch_organization(serial, id)?;

                    let hash = crate::backup::canonical::record_hash(
                        &crate::backup::payload::contact_payload(
                            id,
                            display_name,
                            &phone_numbers,
                            &emails,
                            organization.as_deref().unwrap_or(""),
                            "",
                            "{}",
                        ),
                    );

                    contacts.push(ContactWithHash {
                        id: id.clone(),
                        display_name: display_name.to_string(),
                        phone_numbers,
                        emails,
                        organization,
                        photo_uri: None,
                        hash,
                    });
                }
            }
        }

        Ok(contacts)
    }

    fn fetch_organization(serial: &str, contact_id: &str) -> Result<Option<String>> {
        if !contact_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(SyncError::Parse(format!("Invalid contact_id: {}", contact_id)));
        }
        let output = Self::content_query_snapshot(
            serial,
            &format!(
                "content query --uri content://com.android.contacts/data --projection data4 --where \"contact_id={} AND mimetype='vnd.android.cursor.item/organization'\"",
                contact_id
            ),
        )?;

        let mut organization = None;
        for line in output.lines() {
            if let Some(row) = Self::parse_content_row(line) {
                if let Some(company) = row.get("data4") {
                    organization = Some(company.clone());
                }
            }
        }
        Ok(organization)
    }

    fn fetch_phone_numbers(serial: &str, contact_id: &str) -> Result<Vec<String>> {
        // 验证 contact_id 为纯数字，防止 shell 注入
        // Validate contact_id is numeric to prevent shell injection
        if !contact_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(SyncError::Parse(format!("Invalid contact_id: {}", contact_id)));
        }
        let output = Self::content_query_snapshot(
            serial,
            &format!(
                "content query --uri content://com.android.contacts/data --projection data1 --where \"contact_id={} AND mimetype='vnd.android.cursor.item/phone_v2'\"",
                contact_id
            ),
        )?;

        let mut numbers = Vec::new();
        for line in output.lines() {
            if let Some(row) = Self::parse_content_row(line) {
                if let Some(number) = row.get("data1") {
                    numbers.push(number.clone());
                }
            }
        }

        Ok(numbers)
    }

    fn fetch_emails(serial: &str, contact_id: &str) -> Result<Vec<String>> {
        // 验证 contact_id 为纯数字，防止 shell 注入
        // Validate contact_id is numeric to prevent shell injection
        if !contact_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(SyncError::Parse(format!("Invalid contact_id: {}", contact_id)));
        }
        let output = Self::content_query_snapshot(
            serial,
            &format!(
                "content query --uri content://com.android.contacts/data --projection data1 --where \"contact_id={} AND mimetype='vnd.android.cursor.item/email_v2'\"",
                contact_id
            ),
        )?;

        let mut emails = Vec::new();
        for line in output.lines() {
            if let Some(row) = Self::parse_content_row(line) {
                if let Some(email) = row.get("data1") {
                    emails.push(email.clone());
                }
            }
        }

        Ok(emails)
    }

    fn fetch_messages_via_content(serial: &str) -> Result<Vec<MessageWithHash>> {
        let output = Self::content_query_snapshot(
            serial,
            "content query --uri content://sms --projection _id:thread_id:address:body:date:date_sent:type:read --sort \"date DESC\"",
        )?;

        let mut messages = Vec::new();

        for line in output.lines() {
            if let Some(row) = Self::parse_content_row(line) {
                if let Some(id) = row.get("_id") {
                    let thread_id = row.get("thread_id").map(String::as_str).unwrap_or("0");
                    let address = row.get("address").map(String::as_str).unwrap_or("");
                    let body = row.get("body").map(String::as_str).unwrap_or("");
                    let date = row.get("date").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                    let date_sent = row.get("date_sent").and_then(|s| s.parse().ok()).unwrap_or(0);
                    let type_ = row.get("type").and_then(|s| s.parse().ok()).unwrap_or(0);
                    let read = row.get("read").map(|s| s == "1").unwrap_or(false);

                    let date_str = date.to_string();
                    let date_sent_str = date_sent.to_string();
                    let hash = crate::backup::canonical::record_hash(
                        &crate::backup::payload::message_payload(
                            id,
                            thread_id,
                            address,
                            "",
                            body,
                            &date_str,
                            &date_sent_str,
                            type_,
                            if read { 1 } else { 0 },
                        ),
                    );

                    messages.push(MessageWithHash {
                        id: id.clone(),
                        thread_id: thread_id.to_string(),
                        address: address.to_string(),
                        body: body.to_string(),
                        date,
                        date_sent,
                        type_,
                        read,
                        hash,
                    });
                }
            }
        }

        Ok(messages)
    }

    fn fetch_call_logs_via_content(serial: &str) -> Result<Vec<CallLogWithHash>> {
        let output = Self::content_query_snapshot(
            serial,
            "content query --uri content://call_log/calls --projection _id:number:cached_name:type:date:duration --sort \"date DESC\"",
        )?;

        let mut call_logs = Vec::new();

        for line in output.lines() {
            if let Some(row) = Self::parse_content_row(line) {
                if let Some(id) = row.get("_id") {
                    let number = row.get("number").map(String::as_str).unwrap_or("");
                    let cached_name = row.get("cached_name")
                        .cloned()
                        .filter(|name| !name.is_empty());
                    let type_ = row.get("type").and_then(|s| s.parse().ok()).unwrap_or(0);
                    let date = row.get("date").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                    let duration = row.get("duration").and_then(|s| s.parse().ok()).unwrap_or(0);

                    let date_str = date.to_string();
                    let hash = crate::backup::canonical::record_hash(
                        &crate::backup::payload::call_log_payload(
                            id,
                            number,
                            cached_name.as_deref().unwrap_or(""),
                            type_,
                            &date_str,
                            duration,
                        ),
                    );

                    call_logs.push(CallLogWithHash {
                        id: id.clone(),
                        number: number.to_string(),
                        cached_name,
                        type_,
                        date,
                        duration,
                        hash,
                    });
                }
            }
        }

        Ok(call_logs)
    }

    fn parse_content_row(line: &str) -> Option<HashMap<String, String>> {
        // Parse format: "Row: 0 _id=1, display_name=张三, has_phone_number=1"
        // adb shell content query 输出: "Row: N" 后跟 key=value 对
        if !line.starts_with("Row: ") {
            return None;
        }

        // 跳过 "Row: " 前缀, 然后跳过行号 (第一个空格之前的数字)
        // Skip "Row: " prefix, then skip the row number (digits before first space)
        let after_prefix = &line[5..]; // skip "Row: "
        let pos = after_prefix.find(' ')?;
        let fields_str = after_prefix[pos + 1..].trim();
        let mut map = HashMap::new();

        for field in fields_str.split(", ") {
            if let Some((key, value)) = field.split_once('=') {
                if value != "NULL" {
                    map.insert(key.to_string(), value.to_string());
                }
            }
        }

        if map.is_empty() { None } else { Some(map) }
    }
}

impl Drop for SyncEngine {
    fn drop(&mut self) {
        let serials: Vec<String> = self.active_syncs.lock().keys().cloned().collect();
        for serial in serials {
            if let Some(handle) = self.active_syncs.lock().remove(&serial) {
                handle.running.store(false, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_content_row() {
        let line = "Row: 0 _id=1, display_name=张三, has_phone_number=1";
        let row = SyncEngine::parse_content_row(line).unwrap();
        assert_eq!(row.get("_id").unwrap(), "1");
        assert_eq!(row.get("display_name").unwrap(), "张三");
        assert_eq!(row.get("has_phone_number").unwrap(), "1");
    }

    #[test]
    fn test_parse_content_row_with_null() {
        let line = "Row: 0 _id=1, display_name=NULL, has_phone_number=1";
        let row = SyncEngine::parse_content_row(line).unwrap();
        assert_eq!(row.get("_id").unwrap(), "1");
        assert!(row.get("display_name").is_none());
    }

    #[test]
    fn build_contact_ops_detects_add_update_delete_and_natural_key_migration() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = std::sync::Arc::new(crate::db::Database::new(tmp.path()).unwrap());
        let backup = std::sync::Arc::new(crate::backup::engine::BackupEngine::new(
            db.clone(),
            tmp.path(),
        ));

        let fetched = vec![ContactWithHash {
            id: "10".into(),
            display_name: "Alice".into(),
            phone_numbers: vec!["+86 138-0000-0000".into()],
            emails: vec![],
            organization: None,
            photo_uri: None,
            hash: "ignored".into(),
        }];
        let ops = SyncEngine::build_contacts_ops(&db, "DEV1", &fetched).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Add);
        backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();

        // Same natural key with a new device _id (simulating restore assigning new id)
        let fetched_new_id = vec![ContactWithHash {
            id: "11".into(),
            ..fetched[0].clone()
        }];
        let ops = SyncEngine::build_contacts_ops(&db, "DEV1", &fetched_new_id).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Upd);
        backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();
        let rows = db.get_contacts("DEV1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].contact_id, "11");

        let ops = SyncEngine::build_contacts_ops(&db, "DEV1", &[]).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Del);
    }

    #[test]
    fn build_message_ops_detects_add_update_delete() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::db::Database::new(tmp.path()).unwrap();
        let msg = MessageWithHash {
            id: "20".into(),
            thread_id: "t1".into(),
            address: "13800000000".into(),
            body: "hello".into(),
            date: 1000,
            date_sent: 900,
            type_: 1,
            read: true,
            hash: "ignored".into(),
        };
        let ops = SyncEngine::build_messages_ops(&db, "DEV1", &[msg.clone()]).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Add);
        db.transaction(|tx| {
            for op in &ops {
                crate::backup::apply::apply_change_op(tx, "DEV1", op)?;
            }
            Ok(())
        })
        .unwrap();

        let mut updated = msg.clone();
        updated.body = "changed".into();
        let ops = SyncEngine::build_messages_ops(&db, "DEV1", &[updated]).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Add);
        assert_eq!(ops[1].kind, crate::backup::model::ChangeKind::Del);
        db.transaction(|tx| {
            for op in &ops {
                crate::backup::apply::apply_change_op(tx, "DEV1", op)?;
            }
            Ok(())
        })
        .unwrap();

        let ops = SyncEngine::build_messages_ops(&db, "DEV1", &[]).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Del);
    }

    #[test]
    fn build_call_log_ops_detects_add_update_delete() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::db::Database::new(tmp.path()).unwrap();
        let log = CallLogWithHash {
            id: "30".into(),
            number: "13800000000".into(),
            cached_name: Some("Alice".into()),
            type_: 1,
            date: 1000,
            duration: 5,
            hash: "ignored".into(),
        };
        let ops = SyncEngine::build_call_logs_ops(&db, "DEV1", &[log.clone()]).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Add);
        db.transaction(|tx| {
            for op in &ops {
                crate::backup::apply::apply_change_op(tx, "DEV1", op)?;
            }
            Ok(())
        })
        .unwrap();

        let mut updated = log.clone();
        updated.duration = 9;
        let ops = SyncEngine::build_call_logs_ops(&db, "DEV1", &[updated]).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Add);
        assert_eq!(ops[1].kind, crate::backup::model::ChangeKind::Del);
        db.transaction(|tx| {
            for op in &ops {
                crate::backup::apply::apply_change_op(tx, "DEV1", op)?;
            }
            Ok(())
        })
        .unwrap();

        let ops = SyncEngine::build_call_logs_ops(&db, "DEV1", &[]).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].kind, crate::backup::model::ChangeKind::Del);
    }

    #[test]
    fn contact_rekey_replays_to_live_db_and_history() {
        use crate::backup::model::ChangeKind;
        use crate::backup::payload;

        let tmp = tempfile::TempDir::new().unwrap();
        let db = std::sync::Arc::new(crate::db::Database::new(tmp.path()).unwrap());
        let backup = std::sync::Arc::new(crate::backup::engine::BackupEngine::new(
            db.clone(),
            tmp.path(),
        ));
        let fetched = vec![ContactWithHash {
            id: "10".into(),
            display_name: "Alice".into(),
            phone_numbers: vec!["+86 138-0000-0000".into()],
            emails: vec![],
            organization: None,
            photo_uri: None,
            hash: "ignored".into(),
        }];
        let ops = SyncEngine::build_contacts_ops(&db, "DEV1", &fetched).unwrap();
        let r1 = backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();

        let rekeyed = vec![ContactWithHash {
            phone_numbers: vec!["+86 139-0000-0000".into()],
            ..fetched[0].clone()
        }];
        let old_key = crate::backup::natural_key::contact_natural_key(
            &fetched[0].display_name,
            &serde_json::to_string(&fetched[0].phone_numbers).unwrap(),
        );
        let new_key = crate::backup::natural_key::contact_natural_key(
            &rekeyed[0].display_name,
            &serde_json::to_string(&rekeyed[0].phone_numbers).unwrap(),
        );
        assert_ne!(old_key, new_key);
        let ops = SyncEngine::build_contacts_ops(&db, "DEV1", &rekeyed).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(ops
            .iter()
            .any(|op| op.natural_key == old_key && op.kind == ChangeKind::Del));
        let r2 = backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();

        let live = db.get_contacts("DEV1").unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].natural_key, new_key);
        let materialized = backup.materialize_snapshot(&r2.snapshot_id).unwrap();
        assert_eq!(materialized.len(), 1);
        assert_eq!(materialized[0].natural_key, new_key);
        let expected = payload::contact_payload_from_record(&live[0]);
        assert_eq!(materialized[0].record.as_ref(), Some(&expected));
        let snap = backup.get_snapshot(&r2.snapshot_id).unwrap();
        let counts: std::collections::BTreeMap<String, i64> =
            serde_json::from_str(&snap.counts).unwrap();
        assert_eq!(counts.get("contacts"), Some(&1));
        let old_history =
            crate::backup::repo::list_history(&db, "DEV1", "contacts", &old_key).unwrap();
        assert_eq!(old_history.last().unwrap().seq, r2.seq);
        assert_eq!(old_history.last().unwrap().op, "del");
        assert!(backup.verify_snapshot(&r2.snapshot_id).unwrap().ok);
        let first = backup.materialize_snapshot(&r1.snapshot_id).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].natural_key, old_key);
    }

    #[test]
    fn message_rekey_replays_to_live_db_and_history() {
        use crate::backup::model::ChangeKind;
        use crate::backup::payload;

        let tmp = tempfile::TempDir::new().unwrap();
        let db = std::sync::Arc::new(crate::db::Database::new(tmp.path()).unwrap());
        let backup = std::sync::Arc::new(crate::backup::engine::BackupEngine::new(
            db.clone(),
            tmp.path(),
        ));
        let msg = MessageWithHash {
            id: "20".into(),
            thread_id: "t1".into(),
            address: "13800000000".into(),
            body: "hello".into(),
            date: 1000,
            date_sent: 900,
            type_: 1,
            read: true,
            hash: "ignored".into(),
        };
        let old_key = crate::backup::natural_key::message_natural_key(
            &msg.address,
            &msg.date.to_string(),
            &msg.date_sent.to_string(),
            msg.type_,
            &msg.body,
        );
        let ops = SyncEngine::build_messages_ops(&db, "DEV1", &[msg.clone()]).unwrap();
        backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();

        let mut updated = msg.clone();
        updated.body = "changed".into();
        let new_key = crate::backup::natural_key::message_natural_key(
            &updated.address,
            &updated.date.to_string(),
            &updated.date_sent.to_string(),
            updated.type_,
            &updated.body,
        );
        assert_ne!(old_key, new_key);
        let ops = SyncEngine::build_messages_ops(&db, "DEV1", &[updated]).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(ops
            .iter()
            .any(|op| op.natural_key == old_key && op.kind == ChangeKind::Del));
        let r2 = backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();

        let live = db.get_messages("DEV1", None).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].natural_key, new_key);
        let materialized = backup.materialize_snapshot(&r2.snapshot_id).unwrap();
        assert_eq!(materialized.len(), 1);
        assert_eq!(materialized[0].natural_key, new_key);
        let expected = payload::message_payload_from_record(&live[0]);
        assert_eq!(materialized[0].record.as_ref(), Some(&expected));
        let snap = backup.get_snapshot(&r2.snapshot_id).unwrap();
        let counts: std::collections::BTreeMap<String, i64> =
            serde_json::from_str(&snap.counts).unwrap();
        assert_eq!(counts.get("messages"), Some(&1));
        let old_history =
            crate::backup::repo::list_history(&db, "DEV1", "messages", &old_key).unwrap();
        assert_eq!(old_history.last().unwrap().seq, r2.seq);
        assert_eq!(old_history.last().unwrap().op, "del");
        assert!(backup.verify_snapshot(&r2.snapshot_id).unwrap().ok);
    }

    #[test]
    fn call_log_rekey_replays_to_live_db_and_history() {
        use crate::backup::model::ChangeKind;
        use crate::backup::payload;

        let tmp = tempfile::TempDir::new().unwrap();
        let db = std::sync::Arc::new(crate::db::Database::new(tmp.path()).unwrap());
        let backup = std::sync::Arc::new(crate::backup::engine::BackupEngine::new(
            db.clone(),
            tmp.path(),
        ));
        let log = CallLogWithHash {
            id: "30".into(),
            number: "13800000000".into(),
            cached_name: Some("Alice".into()),
            type_: 1,
            date: 1000,
            duration: 5,
            hash: "ignored".into(),
        };
        let old_key = crate::backup::natural_key::call_log_natural_key(
            &log.number,
            &log.date.to_string(),
            log.duration,
            log.type_,
        );
        let ops = SyncEngine::build_call_logs_ops(&db, "DEV1", &[log.clone()]).unwrap();
        backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();

        let mut updated = log.clone();
        updated.duration = 9;
        let new_key = crate::backup::natural_key::call_log_natural_key(
            &updated.number,
            &updated.date.to_string(),
            updated.duration,
            updated.type_,
        );
        assert_ne!(old_key, new_key);
        let ops = SyncEngine::build_call_logs_ops(&db, "DEV1", &[updated]).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(ops
            .iter()
            .any(|op| op.natural_key == old_key && op.kind == ChangeKind::Del));
        let r2 = backup.commit_sync("DEV1", ops, "sync").unwrap().unwrap();

        let live = db.get_call_logs("DEV1").unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].natural_key, new_key);
        let materialized = backup.materialize_snapshot(&r2.snapshot_id).unwrap();
        assert_eq!(materialized.len(), 1);
        assert_eq!(materialized[0].natural_key, new_key);
        let expected = payload::call_log_payload_from_record(&live[0]);
        assert_eq!(materialized[0].record.as_ref(), Some(&expected));
        let snap = backup.get_snapshot(&r2.snapshot_id).unwrap();
        let counts: std::collections::BTreeMap<String, i64> =
            serde_json::from_str(&snap.counts).unwrap();
        assert_eq!(counts.get("call_logs"), Some(&1));
        let old_history =
            crate::backup::repo::list_history(&db, "DEV1", "call_logs", &old_key).unwrap();
        assert_eq!(old_history.last().unwrap().seq, r2.seq);
        assert_eq!(old_history.last().unwrap().op, "del");
        assert!(backup.verify_snapshot(&r2.snapshot_id).unwrap().ok);
    }
}
