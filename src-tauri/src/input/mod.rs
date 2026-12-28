use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::adb;
use crate::db::Database;
use crate::scrcpy::{self, KeyboardMode, ScrcpyManager, ScrcpyStartInfo};

pub const DROIDLINK_IME_ID: &str = "com.droidlink.companion/.ime.DroidLinkIME";
pub const HEARTBEAT_INTERVAL_MS: u64 = 3_000;
pub const LEASE_TTL_MS: u64 = 12_000;
const HEARTBEAT_POLL_MS: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    #[default]
    HostIme,
    PhoneIme,
}

impl InputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            InputMode::HostIme => "host_ime",
            InputMode::PhoneIme => "phone_ime",
        }
    }
}

impl FromStr for InputMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "host_ime" => Ok(InputMode::HostIme),
            "phone_ime" => Ok(InputMode::PhoneIme),
            other => Err(format!("Invalid input mode: {}", other)),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputState {
    pub mode: InputMode,
    pub effective_mode: InputMode,
    pub scrcpy_running: bool,
    pub keyboard_mode: Option<KeyboardMode>,
    pub host_ime_active: bool,
    pub heartbeat_interval_ms: u64,
    pub lease_ttl_ms: u64,
    pub last_error: Option<String>,
}

#[derive(Default)]
struct SessionState {
    keyboard_mode: Option<KeyboardMode>,
    host_active: bool,
    token: Option<String>,
    original_ime: Option<String>,
    heartbeat_stop: Option<Arc<AtomicBool>>,
    heartbeat_thread: Option<thread::JoinHandle<()>>,
    last_error: Option<String>,
}

pub struct InputManager {
    db: Arc<Database>,
    sessions: Mutex<HashMap<String, SessionState>>,
    operation_lock: Mutex<()>,
}

impl InputManager {
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            sessions: Mutex::new(HashMap::new()),
            operation_lock: Mutex::new(()),
        }
    }

    fn mode_key(serial: &str) -> String {
        format!("input_mode:{}", serial)
    }

    fn original_key(serial: &str) -> String {
        format!("ime_original:{}", serial)
    }

    fn load_mode(&self, serial: &str) -> Result<InputMode, String> {
        let raw = self
            .db
            .get_setting(&Self::mode_key(serial))
            .map_err(|e| format!("Failed to read input mode: {}", e))?;
        Ok(raw
            .as_deref()
            .and_then(|v| InputMode::from_str(v).ok())
            .unwrap_or_default())
    }

    fn save_mode(&self, serial: &str, mode: InputMode) -> Result<(), String> {
        self.db
            .set_setting(&Self::mode_key(serial), mode.as_str())
            .map_err(|e| format!("Failed to save input mode: {}", e))
    }

    fn load_saved_original(&self, serial: &str) -> Option<String> {
        self.db
            .get_setting(&Self::original_key(serial))
            .ok()
            .flatten()
            .and_then(|v| normalize_original_ime(&v))
    }

    fn build_state(&self, serial: &str, mode: InputMode) -> InputState {
        let sessions = self.sessions.lock();
        let session = sessions.get(serial);
        let keyboard_mode = session.and_then(|s| s.keyboard_mode);
        let host_ime_active = session.is_some_and(|s| s.host_active);
        let last_error = session.and_then(|s| s.last_error.clone());
        drop(sessions);

        let effective_mode = match mode {
            InputMode::HostIme => InputMode::HostIme,
            InputMode::PhoneIme if keyboard_mode == Some(KeyboardMode::Sdk) => InputMode::HostIme,
            InputMode::PhoneIme => InputMode::PhoneIme,
        };

        InputState {
            mode,
            effective_mode,
            scrcpy_running: keyboard_mode.is_some(),
            keyboard_mode,
            host_ime_active,
            heartbeat_interval_ms: HEARTBEAT_INTERVAL_MS,
            lease_ttl_ms: LEASE_TTL_MS,
            last_error,
        }
    }

    pub fn get_state(&self, serial: &str) -> Result<InputState, String> {
        let _operation = self.operation_lock.lock();
        let mode = self.load_mode(serial)?;
        Ok(self.build_state(serial, mode))
    }

    pub fn set_mode(&self, serial: &str, mode: InputMode) -> Result<InputState, String> {
        let _operation = self.operation_lock.lock();
        let previous_mode = self.load_mode(serial)?;
        let (keyboard_mode, host_active) = {
            let sessions = self.sessions.lock();
            match sessions.get(serial) {
                Some(session) => (session.keyboard_mode, session.host_active),
                None => (None, false),
            }
        };

        if mode == InputMode::PhoneIme && keyboard_mode == Some(KeyboardMode::Sdk) {
            return Err(
                "Phone input method is unavailable because scrcpy fell back to SDK keyboard injection"
                    .to_string(),
            );
        }

        let running = keyboard_mode.is_some();
        if running && mode == InputMode::HostIme && !host_active {
            if let Err(err) = self.activate_host(serial) {
                self.set_last_error(serial, Some(err.clone()));
                return Err(err);
            }
        }

        if mode == InputMode::PhoneIme && host_active {
            if let Err(err) = self.deactivate_host(serial) {
                self.set_last_error(serial, Some(err.clone()));
                return Err(err);
            }
        }

        self.save_mode(serial, mode)?;

        if previous_mode != mode && !running {
            log::info!(
                "Input mode for {} saved as {} (scrcpy not running)",
                serial,
                mode.as_str()
            );
        }

        Ok(self.build_state(serial, mode))
    }

    pub fn on_scrcpy_started(
        &self,
        serial: &str,
        info: ScrcpyStartInfo,
    ) -> Result<InputState, String> {
        let _operation = self.operation_lock.lock();
        {
            let mut sessions = self.sessions.lock();
            let session = sessions.entry(serial.to_string()).or_default();
            session.keyboard_mode = info.keyboard_mode;
            session.last_error = None;
        }

        let Some(keyboard_mode) = info.keyboard_mode else {
            return Ok(self.build_state(serial, self.load_mode(serial)?));
        };

        let mode = self.load_mode(serial)?;
        let needs_host_ime = mode == InputMode::HostIme || keyboard_mode == KeyboardMode::Sdk;
        if needs_host_ime {
            if let Err(err) = self.activate_host(serial) {
                self.set_last_error(serial, Some(err.clone()));
                return Err(err);
            }
        }

        Ok(self.build_state(serial, mode))
    }

    pub fn on_scrcpy_stopped(&self, serial: &str) -> Result<InputState, String> {
        let _operation = self.operation_lock.lock();
        let host_active = {
            let mut sessions = self.sessions.lock();
            let session = sessions.entry(serial.to_string()).or_default();
            session.keyboard_mode = None;
            session.host_active
        };

        let result = if host_active {
            self.deactivate_host(serial).map(|_| ())
        } else {
            let mut sessions = self.sessions.lock();
            if let Some(session) = sessions.get_mut(serial) {
                session.last_error = None;
            }
            Ok(())
        };

        if let Err(ref err) = result {
            self.set_last_error(serial, Some(err.clone()));
        }
        let mode = self.load_mode(serial)?;
        let state = self.build_state(serial, mode);
        result.map(|_| state)
    }

    /// Stop renewing the phone lease without issuing ADB commands. The Android
    /// watchdog is responsible for restoring the IME after USB disappears.
    pub fn on_device_disconnected(&self, serial: &str) {
        let _operation = self.operation_lock.lock();
        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.get_mut(serial) {
            stop_heartbeat(session);
            session.keyboard_mode = None;
            session.host_active = false;
            session.token = None;
            session.original_ime = None;
            session.last_error = None;
            log::info!(
                "Input lease heartbeat stopped for disconnected device {}",
                serial
            );
        }
    }

    pub fn open_hard_keyboard_settings(serial: &str) -> Result<(), String> {
        adb::shell(
            serial,
            "am start -a android.settings.HARD_KEYBOARD_SETTINGS 2>/dev/null",
        )
        .map(|_| ())
        .map_err(|e| format!("Failed to open hard keyboard settings: {}", e))
    }

    fn set_last_error(&self, serial: &str, error: Option<String>) {
        let mut sessions = self.sessions.lock();
        let session = sessions.entry(serial.to_string()).or_default();
        session.last_error = error;
    }

    fn activate_host(&self, serial: &str) -> Result<(), String> {
        {
            let sessions = self.sessions.lock();
            if sessions.get(serial).is_some_and(|s| s.host_active) {
                return Ok(());
            }
        }

        let token = uuid::Uuid::new_v4().to_string();
        let current = ScrcpyManager::get_current_ime(serial)
            .ok()
            .and_then(|v| normalize_original_ime(&v));
        let saved = self.load_saved_original(serial);
        let enabled_original = pick_alternative_ime(serial, None).ok();
        let original = current
            .or(saved)
            .or(enabled_original)
            .filter(|ime| normalize_original_ime(ime).is_some());

        if let Some(ref ime) = original {
            if let Err(err) = self
                .db
                .set_setting(&Self::original_key(serial), ime)
            {
                log::warn!(
                    "Failed to persist original IME for {} before activation: {}",
                    serial,
                    err
                );
            }
        }

        let prepare_cmd = build_prepare_command(original.as_deref(), &token);
        adb::shell(serial, &prepare_cmd)
            .map_err(|e| format!("Failed to prepare device IME lease: {}", e))?;

        let enabled = match ScrcpyManager::list_device_imes(serial) {
            Ok(enabled) => enabled,
            Err(err) => {
                let _ = send_lease_clear(serial, &token);
                return Err(format!("Failed to list enabled IMEs: {}", err));
            }
        };
        if enabled.iter().all(|ime| ime != DROIDLINK_IME_ID) {
            adb::shell(serial, &format!("ime enable {}", DROIDLINK_IME_ID)).map_err(|err| {
                let _ = send_lease_clear(serial, &token);
                format!("Failed to enable DroidLink IME: {}", err)
            })?;
        }

        if let Err(err) = ScrcpyManager::switch_ime(serial, DROIDLINK_IME_ID) {
            let _ = send_lease_clear(serial, &token);
            return Err(format!("Failed to switch to DroidLink IME: {}", err));
        }

        let active = match ScrcpyManager::get_current_ime(serial) {
            Ok(active) => active,
            Err(err) => {
                let _ = send_lease_clear(serial, &token);
                let _ = restore_device_ime(serial, original.as_deref());
                return Err(format!("Failed to verify active IME: {}", err));
            }
        };
        if active != DROIDLINK_IME_ID {
            let _ = send_lease_clear(serial, &token);
            if active.contains("com.droidlink") {
                let _ = restore_device_ime(serial, original.as_deref());
            }
            return Err(format!(
                "DroidLink IME did not become active (current: {})",
                active
            ));
        }

        let mut sessions = self.sessions.lock();
        let session = sessions.entry(serial.to_string()).or_default();
        stop_heartbeat(session);
        session.host_active = true;
        session.token = Some(token.clone());
        session.original_ime = original;
        session.last_error = None;
        start_heartbeat(session, serial, token);

        log::info!("Host IME input activated for {}", serial);
        Ok(())
    }

    fn deactivate_host(&self, serial: &str) -> Result<(), String> {
        let (token, original, was_active) = {
            let mut sessions = self.sessions.lock();
            let Some(session) = sessions.get_mut(serial) else {
                return Ok(());
            };
            if !session.host_active {
                return Ok(());
            }
            stop_heartbeat(session);
            (session.token.clone(), session.original_ime.clone(), session.host_active)
        };
        if !was_active {
            return Ok(());
        }

        let saved = original.or_else(|| self.load_saved_original(serial));
        let target = match restore_device_ime(serial, saved.as_deref()) {
            Ok(target) => target,
            Err(err) => {
                self.restore_heartbeat_after_failure(serial, token.as_deref());
                return Err(err);
            }
        };

        if let Some(ref token) = token {
            if let Err(err) = send_lease_clear(serial, token) {
                self.set_last_error(serial, Some(err.clone()));
                return Err(err);
            }
        }

        if let Err(err) = self.db.set_setting(&Self::original_key(serial), "") {
            log::warn!("Failed to clear saved original IME for {}: {}", serial, err);
        }

        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.get_mut(serial) {
            session.host_active = false;
            session.token = None;
            session.original_ime = None;
            session.last_error = None;
        }

        log::info!("Restored device IME to {} for {}", target, serial);
        Ok(())
    }

    fn restore_heartbeat_after_failure(&self, serial: &str, token: Option<&str>) {
        let Some(token) = token else { return; };
        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.get_mut(serial) {
            if session.host_active {
                start_heartbeat(session, serial, token.to_string());
            }
        }
    }
}

fn normalize_original_ime(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"');
    if value.is_empty()
        || value == "null"
        || value == DROIDLINK_IME_ID
        || value.contains("com.droidlink")
        || !scrcpy::is_valid_ime_id(value)
    {
        return None;
    }
    Some(value.to_string())
}

fn pick_alternative_ime(serial: &str, saved: Option<&str>) -> Result<String, String> {
    let enabled = ScrcpyManager::list_device_imes(serial)
        .map_err(|e| format!("Failed to list enabled IMEs: {}", e))?;
    let candidates: Vec<String> = enabled
        .into_iter()
        .filter_map(|ime| normalize_original_ime(&ime))
        .collect();

    if let Some(saved) = saved
        .and_then(normalize_original_ime)
        .filter(|saved| candidates.iter().any(|ime| ime == saved))
    {
        return Ok(saved);
    }

    candidates
        .into_iter()
        .next()
        .ok_or_else(|| "No alternative enabled input method is available on the phone".to_string())
}

fn restore_device_ime(serial: &str, saved: Option<&str>) -> Result<String, String> {
    let target = pick_alternative_ime(serial, saved)?;
    ScrcpyManager::switch_ime(serial, &target)
        .map_err(|e| format!("Failed to switch back to {}: {}", target, e))?;
    let active = ScrcpyManager::get_current_ime(serial)
        .map_err(|e| format!("Failed to verify restored IME: {}", e))?;
    if active != target {
        return Err(format!(
            "IME restore was not confirmed (expected {}, current {})",
            target, active
        ));
    }
    Ok(target)
}

fn build_prepare_command(original_ime: Option<&str>, token: &str) -> String {
    let mut cmd = format!(
        "am broadcast -n com.droidlink.companion/.ime.ImeLeaseReceiver -a com.droidlink.IME_PREPARE --es token '{}' --el ttlMs {}",
        token, LEASE_TTL_MS
    );
    if let Some(ime) = original_ime.filter(|v| normalize_original_ime(v).is_some()) {
        cmd.push_str(&format!(" --es originalIme '{}'", ime));
    }
    cmd.push_str(" 2>/dev/null");
    cmd
}

fn build_heartbeat_command(token: &str) -> String {
    format!(
        "am broadcast -n com.droidlink.companion/.ime.ImeLeaseReceiver -a com.droidlink.IME_HEARTBEAT --es token '{}' --el ttlMs {} 2>/dev/null",
        token, LEASE_TTL_MS
    )
}

fn send_lease_clear(serial: &str, token: &str) -> Result<(), String> {
    let cmd = format!(
        "am broadcast -n com.droidlink.companion/.ime.ImeLeaseReceiver -a com.droidlink.IME_CLEAR --es token '{}' 2>/dev/null",
        token
    );
    adb::shell(serial, &cmd)
        .map(|_| ())
        .map_err(|e| format!("Failed to clear device IME lease: {}", e))
}

fn stop_heartbeat(session: &mut SessionState) {
    if let Some(stop) = session.heartbeat_stop.take() {
        stop.store(true, Ordering::SeqCst);
    }
    session.heartbeat_thread = None;
}

fn start_heartbeat(session: &mut SessionState, serial: &str, token: String) {
    stop_heartbeat(session);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = stop.clone();
    let serial = serial.to_string();
    let handle = thread::spawn(move || {
        let ticks_per_interval = HEARTBEAT_INTERVAL_MS / HEARTBEAT_POLL_MS;
        loop {
            for _ in 0..ticks_per_interval {
                if stop_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(HEARTBEAT_POLL_MS));
            }
            if stop_for_thread.load(Ordering::SeqCst) {
                return;
            }
            let cmd = build_heartbeat_command(&token);
            if let Err(err) = adb::shell_fast(&serial, &cmd) {
                log::warn!("IME lease heartbeat failed for {}: {}", serial, err);
            }
        }
    });
    session.heartbeat_stop = Some(stop);
    session.heartbeat_thread = Some(handle);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_input_modes() {
        assert_eq!("host_ime".parse::<InputMode>().unwrap(), InputMode::HostIme);
        assert_eq!("phone_ime".parse::<InputMode>().unwrap(), InputMode::PhoneIme);
        assert!("droidlink_ime".parse::<InputMode>().is_err());
    }

    #[test]
    fn accepts_only_non_droidlink_valid_ime_ids() {
        assert_eq!(
            normalize_original_ime("\"com.example/.ime.Keyboard\""),
            Some("com.example/.ime.Keyboard".to_string())
        );
        assert_eq!(normalize_original_ime(DROIDLINK_IME_ID), None);
        assert_eq!(normalize_original_ime("null"), None);
        assert_eq!(normalize_original_ime("com.example/Keyboard;reboot"), None);
    }

    #[test]
    fn prepare_command_omits_invalid_original_ime() {
        let with_original = build_prepare_command(Some("com.example/.ime.Keyboard"), "token-1");
        assert!(with_original.contains(
            "-n com.droidlink.companion/.ime.ImeLeaseReceiver -a com.droidlink.IME_PREPARE"
        ));
        assert!(with_original.contains("--es originalIme 'com.example/.ime.Keyboard'"));
        assert!(with_original.contains("--el ttlMs 12000"));

        let without_original = build_prepare_command(Some("com.example/bad;id"), "token-1");
        assert!(!without_original.contains("originalIme"));
    }
}
