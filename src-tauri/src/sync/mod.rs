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

    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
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
                    let mut all_ok = true;

                    for data_type in &["contacts", "messages", "call_logs"] {
                        if !running_clone.load(Ordering::Relaxed) {
                            break;
                        }

                        let result = match *data_type {
                            "contacts" => engine.sync_contacts_blocking(&serial, has_companion),
                            "messages" => engine.sync_messages_blocking(&serial, has_companion),
                            "call_logs" => engine.sync_call_logs_blocking(&serial, has_companion),
                            _ => continue,
                        };

                        if let Err(e) = result {
                            all_ok = false;
                            error!("Sync error for {} on {}: {}", data_type, serial, e);
                        }
                    }

                    if all_ok {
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
        let event_tx = self.event_tx.clone();
        let sync_locks = self.sync_locks.clone();
        let data_type = data_type.map(|s| s.to_string());
        let has_companion = Self::check_companion(&serial);

        std::thread::spawn(move || {
            let engine = SyncEngine {
                db,
                active_syncs: Arc::new(Mutex::new(HashMap::new())),
                sync_locks,
                event_tx,
                change_cursors: Arc::new(Mutex::new(HashMap::new())),
            };

            match data_type.as_deref() {
                Some("contacts") => { let _ = engine.sync_contacts_blocking(&serial, has_companion); }
                Some("messages") => { let _ = engine.sync_messages_blocking(&serial, has_companion); }
                Some("call_logs") => { let _ = engine.sync_call_logs_blocking(&serial, has_companion); }
                None => {
                    let _ = engine.sync_contacts_blocking(&serial, has_companion);
                    let _ = engine.sync_messages_blocking(&serial, has_companion);
                    let _ = engine.sync_call_logs_blocking(&serial, has_companion);
                }
                Some(unknown) => {
                    // 安全: 仅接受白名单中的 data_type / Security: only accept whitelisted data_type
                    warn!("Rejected unknown data type (whitelist: contacts, messages, call_logs): {}", unknown);
                }
            }
        });
    }

    fn sync_contacts_blocking(&self, serial: &str, has_companion: bool) -> Result<u64> {
        if !self.data_type_enabled("contacts") {
            info!("contacts sync disabled by settings for {}", serial);
            return Ok(0);
        }
        let lock = self.sync_lock(serial, "contacts");
        let _guard = lock.lock();
        let _ = self.db.update_sync_state(serial, "contacts", "syncing", 0, None);
        self.send_event(SyncEvent::Started {
            serial: serial.to_string(),
            data_type: "contacts".to_string(),
        });

        let result = self.sync_contacts_impl(serial, has_companion);

        match result {
            Ok(count) => {
                let _ = self.db.update_sync_state(serial, "contacts", "completed", count as i64, None);
                self.send_event(SyncEvent::Completed {
                    serial: serial.to_string(),
                    data_type: "contacts".to_string(),
                    items_synced: count,
                });
                Ok(count)
            }
            Err(e) => {
                let _ = self.db.update_sync_state(serial, "contacts", "error", 0, Some(&e.to_string()));
                self.send_event(SyncEvent::Error {
                    serial: serial.to_string(),
                    data_type: "contacts".to_string(),
                    message: e.to_string(),
                });
                Err(e)
            }
        }
    }

    fn sync_contacts_impl(&self, serial: &str, has_companion: bool) -> Result<u64> {
        // Try companion dump (adb broadcast + adb pull), fall back to content provider
        let contacts = if has_companion {
            match Self::fetch_contacts_via_companion_adb(serial) {
                Ok(contacts) => contacts,
                Err(e) => {
                    debug!("Companion ADB dump failed ({}), falling back to content provider", e);
                    Self::fetch_contacts_via_content(serial)?
                }
            }
        } else {
            Self::fetch_contacts_via_content(serial)?
        };

        let total = contacts.len() as u64;
        let mut synced = 0u64;

        let existing_contacts = self.db.get_contacts(serial)
            .map_err(|e| SyncError::Database(e.to_string()))?;

        let mut existing_map: HashMap<String, ContactRecord> = existing_contacts
            .into_iter()
            .map(|c| (c.contact_id.clone(), c))
            .collect();

        if contacts.is_empty() && !existing_map.is_empty() {
            return Err(SyncError::IncompleteSnapshot(
                "contacts query returned no rows; local contacts were preserved".to_string(),
            ));
        }
        let existing_count = existing_map.len();

        for (idx, contact_with_hash) in contacts.iter().enumerate() {
            let needs_update = if let Some(existing) = existing_map.get(&contact_with_hash.id) {
                let existing_hash = Self::compute_contact_hash(existing);
                existing_hash != contact_with_hash.hash
            } else {
                true
            };

            if needs_update {
                let phone_json = serde_json::to_string(&contact_with_hash.phone_numbers)
                    .unwrap_or_default();
                let email_json = serde_json::to_string(&contact_with_hash.emails)
                    .unwrap_or_default();

                self.db.upsert_contact(
                    serial,
                    &contact_with_hash.id,
                    &contact_with_hash.display_name,
                    &phone_json,
                    &email_json,
                    contact_with_hash.organization.as_deref().unwrap_or(""),
                    contact_with_hash.photo_uri.as_deref().unwrap_or(""),
                    "{}",
                    &contact_with_hash.hash,
                ).map_err(|e| SyncError::Database(e.to_string()))?;
                synced += 1;
            }

            existing_map.remove(&contact_with_hash.id);

            if (idx + 1) % 10 == 0 || idx + 1 == contacts.len() {
                self.send_event(SyncEvent::Progress {
                    serial: serial.to_string(),
                    data_type: "contacts".to_string(),
                    current: (idx + 1) as u64,
                    total,
                });
            }
        }

        Self::validate_deletion_count("contacts", existing_map.len(), existing_count)?;
        for (contact_id, _) in existing_map {
            self.db.delete_contact(serial, &contact_id)
                .map_err(|e| SyncError::Database(e.to_string()))?;
        }

        info!("Synced {} contacts for device {}", synced, serial);
        Ok(synced)
    }

    fn sync_messages_blocking(&self, serial: &str, has_companion: bool) -> Result<u64> {
        if !self.data_type_enabled("messages") {
            info!("messages sync disabled by settings for {}", serial);
            return Ok(0);
        }
        let lock = self.sync_lock(serial, "messages");
        let _guard = lock.lock();
        let _ = self.db.update_sync_state(serial, "messages", "syncing", 0, None);
        self.send_event(SyncEvent::Started {
            serial: serial.to_string(),
            data_type: "messages".to_string(),
        });

        let result = self.sync_messages_impl(serial, has_companion);

        match result {
            Ok(count) => {
                let _ = self.db.update_sync_state(serial, "messages", "completed", count as i64, None);
                self.send_event(SyncEvent::Completed {
                    serial: serial.to_string(),
                    data_type: "messages".to_string(),
                    items_synced: count,
                });
                Ok(count)
            }
            Err(e) => {
                let _ = self.db.update_sync_state(serial, "messages", "error", 0, Some(&e.to_string()));
                self.send_event(SyncEvent::Error {
                    serial: serial.to_string(),
                    data_type: "messages".to_string(),
                    message: e.to_string(),
                });
                Err(e)
            }
        }
    }

    fn sync_messages_impl(&self, serial: &str, has_companion: bool) -> Result<u64> {
        let messages = if has_companion {
            match Self::fetch_messages_via_companion_adb(serial) {
                Ok(messages) => messages,
                Err(e) => {
                    debug!("Companion ADB dump failed ({}), falling back to content provider", e);
                    Self::fetch_messages_via_content(serial)?
                }
            }
        } else {
            Self::fetch_messages_via_content(serial)?
        };

        let total = messages.len() as u64;
        let mut synced = 0u64;

        let existing_messages = self.db.get_messages(serial, None)
            .map_err(|e| SyncError::Database(e.to_string()))?;

        let mut existing_map: HashMap<String, MessageRecord> = existing_messages
            .into_iter()
            .map(|m| (m.message_id.clone(), m))
            .collect();

        if messages.is_empty() && !existing_map.is_empty() {
            return Err(SyncError::IncompleteSnapshot(
                "messages query returned no rows; local messages were preserved".to_string(),
            ));
        }
        let existing_count = existing_map.len();

        for (idx, msg_with_hash) in messages.iter().enumerate() {
            let needs_update = if let Some(existing) = existing_map.get(&msg_with_hash.id) {
                let existing_hash = Self::compute_message_hash(existing);
                existing_hash != msg_with_hash.hash
            } else {
                true
            };

            if needs_update {
                self.db.upsert_message(
                    serial,
                    &msg_with_hash.id,
                    &msg_with_hash.thread_id,
                    &msg_with_hash.address,
                    "",
                    &msg_with_hash.body,
                    &msg_with_hash.date.to_string(),
                    &msg_with_hash.date_sent.to_string(),
                    msg_with_hash.type_,
                    if msg_with_hash.read { 1 } else { 0 },
                    &msg_with_hash.hash,
                ).map_err(|e| SyncError::Database(e.to_string()))?;
                synced += 1;
            }

            existing_map.remove(&msg_with_hash.id);

            if (idx + 1) % 50 == 0 || idx + 1 == messages.len() {
                self.send_event(SyncEvent::Progress {
                    serial: serial.to_string(),
                    data_type: "messages".to_string(),
                    current: (idx + 1) as u64,
                    total,
                });
            }
        }

        Self::validate_deletion_count("messages", existing_map.len(), existing_count)?;
        for (msg_id, _) in existing_map {
            self.db.delete_message(serial, &msg_id)
                .map_err(|e| SyncError::Database(e.to_string()))?;
        }

        info!("Synced {} messages for device {}", synced, serial);
        Ok(synced)
    }

    fn sync_call_logs_blocking(&self, serial: &str, has_companion: bool) -> Result<u64> {
        if !self.data_type_enabled("call_logs") {
            info!("call_logs sync disabled by settings for {}", serial);
            return Ok(0);
        }
        let lock = self.sync_lock(serial, "call_logs");
        let _guard = lock.lock();
        let _ = self.db.update_sync_state(serial, "call_logs", "syncing", 0, None);
        self.send_event(SyncEvent::Started {
            serial: serial.to_string(),
            data_type: "call_logs".to_string(),
        });

        let result = self.sync_call_logs_impl(serial, has_companion);

        match result {
            Ok(count) => {
                let _ = self.db.update_sync_state(serial, "call_logs", "completed", count as i64, None);
                self.send_event(SyncEvent::Completed {
                    serial: serial.to_string(),
                    data_type: "call_logs".to_string(),
                    items_synced: count,
                });
                Ok(count)
            }
            Err(e) => {
                let _ = self.db.update_sync_state(serial, "call_logs", "error", 0, Some(&e.to_string()));
                self.send_event(SyncEvent::Error {
                    serial: serial.to_string(),
                    data_type: "call_logs".to_string(),
                    message: e.to_string(),
                });
                Err(e)
            }
        }
    }

    fn sync_call_logs_impl(&self, serial: &str, has_companion: bool) -> Result<u64> {
        let call_logs = if has_companion {
            match Self::fetch_call_logs_via_companion_adb(serial) {
                Ok(logs) => logs,
                Err(e) => {
                    debug!("Companion ADB dump failed ({}), falling back to content provider", e);
                    Self::fetch_call_logs_via_content(serial)?
                }
            }
        } else {
            Self::fetch_call_logs_via_content(serial)?
        };

        let total = call_logs.len() as u64;
        let mut synced = 0u64;

        let existing_logs = self.db.get_call_logs(serial)
            .map_err(|e| SyncError::Database(e.to_string()))?;

        let mut existing_map: HashMap<String, CallLogRecord> = existing_logs
            .into_iter()
            .map(|c| (c.call_id.clone(), c))
            .collect();

        if call_logs.is_empty() && !existing_map.is_empty() {
            return Err(SyncError::IncompleteSnapshot(
                "call log query returned no rows; local call logs were preserved".to_string(),
            ));
        }
        let existing_count = existing_map.len();

        for (idx, log_with_hash) in call_logs.iter().enumerate() {
            let needs_update = if let Some(existing) = existing_map.get(&log_with_hash.id) {
                let existing_hash = Self::compute_call_log_hash(existing);
                existing_hash != log_with_hash.hash
            } else {
                true
            };

            if needs_update {
                self.db.upsert_call_log(
                    serial,
                    &log_with_hash.id,
                    &log_with_hash.number,
                    log_with_hash.cached_name.as_deref().unwrap_or(""),
                    log_with_hash.type_,
                    &log_with_hash.date.to_string(),
                    log_with_hash.duration,
                    &log_with_hash.hash,
                ).map_err(|e| SyncError::Database(e.to_string()))?;
                synced += 1;
            }

            existing_map.remove(&log_with_hash.id);

            if (idx + 1) % 50 == 0 || idx + 1 == call_logs.len() {
                self.send_event(SyncEvent::Progress {
                    serial: serial.to_string(),
                    data_type: "call_logs".to_string(),
                    current: (idx + 1) as u64,
                    total,
                });
            }
        }

        Self::validate_deletion_count("call_logs", existing_map.len(), existing_count)?;
        for (log_id, _) in existing_map {
            self.db.delete_call_log(serial, &log_id)
                .map_err(|e| SyncError::Database(e.to_string()))?;
        }

        info!("Synced {} call logs for device {}", synced, serial);
        Ok(synced)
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

                    let hash = Self::compute_contact_hash_raw(
                        id,
                        display_name,
                        &phone_numbers,
                        &emails,
                        organization.as_deref().unwrap_or(""),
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

                    let hash = Self::compute_message_hash_raw(
                        id,
                        thread_id,
                        address,
                        body,
                        date,
                        date_sent,
                        type_,
                        read,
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

                    let hash = Self::compute_call_log_hash_raw(
                        id, number,
                        cached_name.as_deref(), type_,
                        date, duration,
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

    // ========== Hash Computation ==========

    fn md5_hex(input: &str) -> String {
        format!("{:x}", md5::compute(input.as_bytes()))
    }

    fn compute_contact_hash(contact: &ContactRecord) -> String {
        let phone_numbers: Vec<String> = serde_json::from_str(&contact.phone_numbers).unwrap_or_default();
        let emails: Vec<String> = serde_json::from_str(&contact.emails).unwrap_or_default();
        Self::compute_contact_hash_raw(
            &contact.contact_id,
            &contact.display_name,
            &phone_numbers,
            &emails,
            &contact.organization,
        )
    }

    fn compute_contact_hash_raw(
        id: &str,
        display_name: &str,
        phone_numbers: &[String],
        emails: &[String],
        organization: &str,
    ) -> String {
        Self::md5_hex(&format!(
            "{}|{}|{}|{}|{}",
            id,
            display_name,
            phone_numbers.join(","),
            emails.join(","),
            organization
        ))
    }

    fn compute_message_hash(message: &MessageRecord) -> String {
        let date: i64 = message.date.parse().unwrap_or(0);
        let date_sent: i64 = message.date_sent.parse().unwrap_or(0);
        let read = message.read != 0;
        Self::compute_message_hash_raw(
            &message.message_id,
            &message.thread_id,
            &message.address,
            &message.body,
            date,
            date_sent,
            message.msg_type,
            read,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_message_hash_raw(
        id: &str,
        thread_id: &str,
        address: &str,
        body: &str,
        date: i64,
        date_sent: i64,
        type_: i32,
        read: bool,
    ) -> String {
        Self::md5_hex(&format!(
            "{}|{}|{}|{}|{}|{}|{}|{}",
            id, thread_id, address, body, date, date_sent, type_, read
        ))
    }

    fn compute_call_log_hash(log: &CallLogRecord) -> String {
        let date: i64 = log.date.parse().unwrap_or(0);
        let cached_name = if log.contact_name.is_empty() {
            None
        } else {
            Some(log.contact_name.as_str())
        };
        Self::compute_call_log_hash_raw(
            &log.call_id,
            &log.number,
            cached_name,
            log.call_type,
            date,
            log.duration,
        )
    }

    fn compute_call_log_hash_raw(
        id: &str,
        number: &str,
        cached_name: Option<&str>,
        type_: i32,
        date: i64,
        duration: i64,
    ) -> String {
        Self::md5_hex(&format!(
            "{}|{}|{}|{}|{}|{}",
            id,
            number,
            cached_name.unwrap_or("null"),
            type_,
            date,
            duration
        ))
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
    fn test_compute_hash_deterministic() {
        let hash1 = SyncEngine::compute_contact_hash_raw("123", "张三", &["1234567890".to_string()], &["test@example.com".to_string()], "DroidLink");
        let hash2 = SyncEngine::compute_contact_hash_raw("123", "张三", &["1234567890".to_string()], &["test@example.com".to_string()], "DroidLink");
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_compute_hash_different_data() {
        let hash1 = SyncEngine::compute_contact_hash_raw("123", "张三", &["1234567890".to_string()], &[], "");
        let hash2 = SyncEngine::compute_contact_hash_raw("123", "李四", &["1234567890".to_string()], &[], "");
        assert_ne!(hash1, hash2);
    }
}
