use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use uuid::Uuid;

use super::error::BackupError;

pub const HEADER_RAW: u8 = 0x00;
pub const HEADER_ZSTD: u8 = 0x01;

pub fn safe_serial(serial: &str) -> String {
    let safe: String = serial
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    if safe.is_empty() || safe == "." || safe == ".." {
        "unknown".to_string()
    } else {
        safe
    }
}

pub fn backup_dir(data_path: &Path, serial: &str) -> PathBuf {
    data_path.join("backups").join(safe_serial(serial))
}

pub fn checkpoint_path(data_path: &Path, serial: &str, seq: i64) -> PathBuf {
    backup_dir(data_path, serial).join(format!("cp-{:06}.json.zst", seq))
}

pub fn changeset_path(data_path: &Path, serial: &str, seq: i64) -> PathBuf {
    backup_dir(data_path, serial).join(format!("cs-{:09}.jsonl.zst", seq))
}

pub fn encode_blob(raw: &[u8]) -> Result<Vec<u8>, BackupError> {
    let compressed = zstd::stream::encode_all(raw, 3)?;
    if compressed.len() < raw.len() {
        let mut out = Vec::with_capacity(compressed.len() + 1);
        out.push(HEADER_ZSTD);
        out.extend_from_slice(&compressed);
        Ok(out)
    } else {
        let mut out = Vec::with_capacity(raw.len() + 1);
        out.push(HEADER_RAW);
        out.extend_from_slice(raw);
        Ok(out)
    }
}

pub fn decode_blob(blob: &[u8]) -> Result<Vec<u8>, BackupError> {
    let (header, body) = blob
        .split_first()
        .ok_or_else(|| BackupError::InvalidChangeset("empty blob".into()))?;
    match *header {
        HEADER_RAW => Ok(body.to_vec()),
        HEADER_ZSTD => Ok(zstd::stream::decode_all(body)?),
        other => Err(BackupError::InvalidChangeset(format!("unknown compression header {}", other))),
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), BackupError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("backup"),
        Uuid::new_v4()
    ));
    {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if cfg!(windows) && attempt < 3 {
                    std::thread::sleep(Duration::from_millis(50 * (attempt + 1) as u64));
                    continue;
                }
                break;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.expect("rename error").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn blob_roundtrip_raw_and_zstd() {
        let small = b"a".to_vec();
        let encoded_small = encode_blob(&small).unwrap();
        assert_eq!(encoded_small[0], 0x00);
        assert_eq!(decode_blob(&encoded_small).unwrap(), small);

        let large = "hello backup ".repeat(200).into_bytes();
        let encoded_large = encode_blob(&large).unwrap();
        assert_eq!(encoded_large[0], 0x01);
        assert!(encoded_large.len() < large.len());
        assert_eq!(decode_blob(&encoded_large).unwrap(), large);
    }

    #[test]
    fn atomic_write_replaces_file_without_leaving_temp() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("sub").join("file.bin");
        atomic_write(&path, b"first").unwrap();
        atomic_write(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let files: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn paths_use_safe_serial_and_fixed_names() {
        let base = std::path::Path::new("/data");
        assert_eq!(checkpoint_path(base, "A/B:1", 12), base.join("backups").join("A_B_1").join("cp-000012.json.zst"));
        assert_eq!(changeset_path(base, "ABC", 123), base.join("backups").join("ABC").join("cs-000000123.jsonl.zst"));
    }
}
