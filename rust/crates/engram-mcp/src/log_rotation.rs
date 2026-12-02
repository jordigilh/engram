//! Bounded, whole-line JSONL rotation for gateway-owned logs.
//!
//! The Python gateway's `log_rotation.py` established the contract: one
//! family is capped at 300 MiB and 30 days, whichever binds first, rotation
//! only happens between complete records, and an idle or sparse file is aged
//! by its record timestamps. This module is the Rust production equivalent
//! for `gateway-calls.jsonl`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use libc::{flock, LOCK_EX, LOCK_UN};
use serde::Serialize;
use serde_json::Value;

pub const DEFAULT_MAX_FAMILY_BYTES: u64 = 300 * 1024 * 1024;
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
pub const ARCHIVE_TIMESTAMP_FORMAT: &str = "%Y%m%dT%H%M%SZ";

const LOCK_SUFFIX: &str = ".lock";
const COMPACT_SUFFIX: &str = ".compact-tmp";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub max_family_bytes: u64,
    pub retention_days: i64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_family_bytes: DEFAULT_MAX_FAMILY_BYTES,
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

impl RetentionPolicy {
    pub fn from_environment() -> Self {
        let max_family_bytes = std::env::var("ENGRAM_LOG_MAX_BYTES")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_MAX_FAMILY_BYTES);
        let retention_days = std::env::var("ENGRAM_LOG_RETENTION_DAYS")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_RETENTION_DAYS);
        Self {
            max_family_bytes,
            retention_days,
        }
    }

    fn retention(&self) -> Duration {
        Duration::days(self.retention_days)
    }
}

/// Append one complete JSON record under the family's size and age bounds.
///
/// Failures are returned to the caller; the gateway treats logging as
/// best-effort and must never fail the tool call it observes.
pub fn append_jsonl<T: Serialize>(
    path: &Path,
    entry: &T,
    policy: &RetentionPolicy,
    now: DateTime<Utc>,
) -> io::Result<()> {
    let line = serde_json::to_string(entry).map_err(io::Error::other)?;
    let payload = format!("{line}\n").into_bytes();
    ensure_directory(path)?;
    let _lock = FamilyLock::acquire(path)?;
    repair_torn_tail(path)?;
    prune_expired(path, policy, now)?;
    make_room(path, policy, now, payload.len() as u64)?;
    append_bytes(path, &payload)
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let existed = parent.exists();
    fs::create_dir_all(parent)?;
    if !existed {
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn lock_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}{LOCK_SUFFIX}"))
}

struct FamilyLock {
    file: File,
}

impl FamilyLock {
    fn acquire(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(lock_path(path))?;
        // SAFETY: flock is a process-wide advisory lock on a valid fd.
        let result = unsafe { flock(std::os::fd::AsRawFd::as_raw_fd(&file), LOCK_EX) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file })
    }
}

impl Drop for FamilyLock {
    fn drop(&mut self) {
        // SAFETY: unlocking the fd we own; errors are deliberately ignored.
        unsafe {
            flock(std::os::fd::AsRawFd::as_raw_fd(&self.file), LOCK_UN);
        }
    }
}

fn append_bytes(path: &Path, payload: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(payload)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// Drop a partial final line left by a crash before appending again.
fn repair_torn_tail(path: &Path) -> io::Result<()> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::Start(size - 1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    let mut position = size;
    let mut new_size = 0;
    while position > 0 {
        let start = position.saturating_sub(8192);
        file.seek(SeekFrom::Start(start))?;
        let mut chunk = vec![0u8; (position - start) as usize];
        file.read_exact(&mut chunk)?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            new_size = start + index as u64 + 1;
            break;
        }
        position = start;
    }
    file.set_len(new_size)
}

fn prune_expired(path: &Path, policy: &RetentionPolicy, now: DateTime<Utc>) -> io::Result<()> {
    let cutoff = now - policy.retention();
    if let Ok(metadata) = fs::metadata(path) {
        let mtime = metadata
            .modified()
            .ok()
            .map(DateTime::<Utc>::from)
            .unwrap_or(now);
        let oldest = first_record_time(path)?;
        match oldest {
            Some(oldest) if oldest < cutoff => drop_expired_records(path, cutoff)?,
            None if mtime < cutoff => {
                let _ = fs::remove_file(path);
            }
            _ => {}
        }
    }
    for archive in archive_files(path)? {
        match first_record_time(&archive)? {
            Some(oldest) if oldest < cutoff => drop_expired_records(&archive, cutoff)?,
            None if archive_timestamp(&archive, now)? < cutoff => {
                let _ = fs::remove_file(&archive);
            }
            _ => {}
        }
    }
    Ok(())
}

fn drop_expired_records(path: &Path, cutoff: DateTime<Utc>) -> io::Result<()> {
    let temporary = compact_path(path);
    let _ = fs::remove_file(&temporary);
    let mut output = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    let mut kept = false;
    let mut input = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = read_line(&mut input, &mut line)?;
        if read == 0 {
            break;
        }
        let expired = match serde_json::from_slice::<Value>(&line) {
            Ok(value) => record_time(&value).is_some_and(|time| time < cutoff),
            Err(_) => false,
        };
        if expired {
            continue;
        }
        output.write_all(&line)?;
        if !line.ends_with(b"\n") {
            output.write_all(b"\n")?;
        }
        kept = true;
    }
    if kept {
        fs::rename(&temporary, path)?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    } else {
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_file(path);
    }
    Ok(())
}

fn read_line(input: &mut File, output: &mut Vec<u8>) -> io::Result<usize> {
    let mut byte = [0u8; 1];
    let mut read = 0;
    while input.read(&mut byte)? == 1 {
        output.push(byte[0]);
        read += 1;
        if byte[0] == b'\n' {
            break;
        }
    }
    Ok(read)
}

fn make_room(
    path: &Path,
    policy: &RetentionPolicy,
    now: DateTime<Utc>,
    incoming: u64,
) -> io::Result<()> {
    let active_ceiling = (policy.max_family_bytes / 2).max(1);
    loop {
        let active_size = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        if active_size > 0 && active_size + incoming > active_ceiling && rotate(path, now)? {
            continue;
        }
        if family_size(path)? + incoming <= policy.max_family_bytes {
            return Ok(());
        }
        let mut archives = archive_files(path)?;
        archives.sort_by_key(|archive| archive_sort_key(archive, path));
        if archives.is_empty() {
            return Ok(());
        }
        let mut removed = false;
        for archive in archives {
            if fs::remove_file(&archive).is_ok() {
                removed = true;
                break;
            }
        }
        if !removed {
            return Ok(());
        }
    }
}

fn rotate(path: &Path, now: DateTime<Utc>) -> io::Result<bool> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) if metadata.len() > 0 => metadata,
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let _ = metadata;
    let archive = next_archive_path(path, now)?;
    match fs::rename(path, &archive) {
        Ok(()) => {
            let _ = fs::set_permissions(&archive, fs::Permissions::from_mode(0o600));
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn next_archive_path(path: &Path, now: DateTime<Utc>) -> io::Result<PathBuf> {
    let stamp = now.format(ARCHIVE_TIMESTAMP_FORMAT).to_string();
    let prefix = format!("{}.{stamp}", file_name(path));
    let generations = archive_files(path)?
        .into_iter()
        .filter_map(|archive| parse_generation(&file_name(&archive), &prefix))
        .collect::<Vec<_>>();
    let generation = generations
        .into_iter()
        .max()
        .map(|value| value + 1)
        .unwrap_or(0);
    let name = if generation == 0 {
        format!("{}.{stamp}", file_name(path))
    } else {
        format!("{}.{stamp}-{generation}", file_name(path))
    };
    Ok(path.with_file_name(name))
}

fn parse_generation(name: &str, prefix: &str) -> Option<u32> {
    if name == prefix {
        return Some(0);
    }
    name.strip_prefix(prefix)?.strip_prefix('-')?.parse().ok()
}

fn archive_sort_key(archive: &Path, base: &Path) -> (String, u32, String) {
    let base_name = file_name(base);
    let name = file_name(archive);
    let suffix = name
        .strip_prefix(&format!("{base_name}."))
        .unwrap_or(name.as_str());
    if suffix.len() != 16 && !suffix.contains('T') {
        return (String::new(), 0, name);
    }
    let (stamp, generation) = match suffix.split_once('-') {
        Some((stamp, generation)) => (stamp, generation.parse().unwrap_or(0)),
        None => (suffix, 0),
    };
    (stamp.to_string(), generation, name)
}

fn archive_files(path: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(parent) = path.parent() else {
        return Ok(Vec::new());
    };
    if !parent.exists() {
        return Ok(Vec::new());
    }
    let prefix = format!("{}.", file_name(path));
    let mut archives = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(suffix) = name.strip_prefix(&prefix) {
            if is_archive_suffix(suffix) && entry.path().is_file() {
                archives.push(entry.path());
            }
        }
    }
    Ok(archives)
}

fn is_archive_suffix(suffix: &str) -> bool {
    let (stamp, generation) = match suffix.split_once('-') {
        Some((stamp, generation)) => (stamp, Some(generation)),
        None => (suffix, None),
    };
    if stamp.len() != 16 || !stamp.ends_with('Z') || !stamp.contains('T') {
        return false;
    }
    if let Some(generation) = generation {
        if generation.is_empty() || !generation.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
    }
    true
}

fn family_size(path: &Path) -> io::Result<u64> {
    let mut total = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    for archive in archive_files(path)? {
        total += fs::metadata(archive).map(|meta| meta.len()).unwrap_or(0);
    }
    Ok(total)
}

fn archive_timestamp(path: &Path, now: DateTime<Utc>) -> io::Result<DateTime<Utc>> {
    let name = file_name(path);
    let suffix = name
        .rsplit_once('.')
        .map(|(_, suffix)| suffix.to_string())
        .unwrap_or_default();
    let stamp = suffix
        .split_once('-')
        .map(|(stamp, _)| stamp)
        .unwrap_or(&suffix);
    if let Ok(parsed) = NaiveDateTime::parse_from_str(stamp, ARCHIVE_TIMESTAMP_FORMAT) {
        return Ok(Utc.from_utc_datetime(&parsed));
    }
    Ok(fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map(DateTime::<Utc>::from)
        .unwrap_or(now))
}

fn first_record_time(path: &Path) -> io::Result<Option<DateTime<Utc>>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut buffer = [0u8; 8192];
    let read = file.read(&mut buffer)?;
    let text = String::from_utf8_lossy(&buffer[..read]);
    let Some(first) = text.lines().find(|line| !line.trim().is_empty()) else {
        return Ok(None);
    };
    match serde_json::from_str::<Value>(first) {
        Ok(value) => Ok(record_time(&value)),
        Err(_) => Ok(None),
    }
}

fn record_time(value: &Value) -> Option<DateTime<Utc>> {
    for key in ["ts", "timestamp", "date"] {
        let Some(raw) = value.get(key).and_then(Value::as_str) else {
            continue;
        };
        if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
            return Some(parsed.with_timezone(&Utc));
        }
        if let Ok(parsed) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
            return Some(Utc.from_utc_datetime(&parsed));
        }
        if let Ok(parsed) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
            return parsed
                .and_hms_opt(0, 0, 0)
                .map(|parsed| Utc.from_utc_datetime(&parsed));
        }
    }
    None
}

fn compact_path(path: &Path) -> PathBuf {
    path.with_file_name(format!("{}{COMPACT_SUFFIX}", file_name(path)))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// RFC3339 UTC timestamp with an explicit `Z`, used by gateway records.
pub fn timestamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use std::thread;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("engram-log-rotation-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn records(path: &Path) -> Vec<Value> {
        let mut files = archive_files(path).expect("archives");
        files.sort_by_key(|archive| archive_sort_key(archive, path));
        if path.exists() {
            files.push(path.to_path_buf());
        }
        let mut output = Vec::new();
        for file in files {
            let text = fs::read_to_string(file).expect("read");
            for line in text.lines().filter(|line| !line.is_empty()) {
                output.push(serde_json::from_str(line).expect("json"));
            }
        }
        output
    }

    #[test]
    fn appends_private_file_and_complete_record() {
        let dir = TempDir::new("append");
        let path = dir.path("logs/gateway-calls.jsonl");
        append_jsonl(&path, &json!({"n": 1}), &RetentionPolicy::default(), now()).expect("append");
        assert_eq!(records(&path), vec![json!({"n": 1})]);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn rotation_keeps_every_whole_record_within_cap() {
        let dir = TempDir::new("rotate");
        let path = dir.path("gateway-calls.jsonl");
        let policy = RetentionPolicy {
            max_family_bytes: 600,
            retention_days: 30,
        };
        let start = now();
        let mut expected = Vec::new();
        for index in 0..400 {
            let entry = json!({"ts": (start + Duration::minutes(index)).to_rfc3339(), "n": index});
            expected.push(entry.clone());
            append_jsonl(&path, &entry, &policy, start + Duration::minutes(index)).expect("append");
        }
        let family = {
            let mut files = archive_files(&path).expect("archives");
            files.push(path.clone());
            files
        };
        assert!(family.len() > 1);
        let total: u64 = family
            .iter()
            .map(|file| fs::metadata(file).unwrap().len())
            .sum();
        assert!(total <= policy.max_family_bytes);
        let retained = records(&path);
        assert_eq!(retained, expected[expected.len() - retained.len()..]);
    }

    #[test]
    fn sparse_records_age_out_of_the_active_file() {
        let dir = TempDir::new("sparse");
        let path = dir.path("gateway-calls.jsonl");
        let start = now();
        fs::write(
            &path,
            format!(
                "{}\n{}\n",
                json!({"ts": (start - Duration::days(45)).to_rfc3339(), "n": 0}),
                json!({"ts": (start - Duration::days(2)).to_rfc3339(), "n": 1})
            ),
        )
        .unwrap();
        append_jsonl(
            &path,
            &json!({"ts": start.to_rfc3339(), "n": 2}),
            &RetentionPolicy::default(),
            start,
        )
        .expect("append");
        let values: Vec<Value> = records(&path)
            .into_iter()
            .map(|value| value["n"].clone())
            .collect();
        assert_eq!(values, vec![json!(1), json!(2)]);
    }

    #[test]
    fn archive_spanning_cutoff_keeps_fresh_records() {
        let dir = TempDir::new("archive-span");
        let path = dir.path("gateway-calls.jsonl");
        let start = now();
        let archive = dir.path("gateway-calls.jsonl.20251201T000000Z");
        fs::write(
            &archive,
            format!(
                "{}\n{}\n",
                json!({"ts": (start - Duration::days(45)).to_rfc3339(), "n": 0}),
                json!({"ts": (start - Duration::days(2)).to_rfc3339(), "n": 1})
            ),
        )
        .unwrap();
        append_jsonl(
            &path,
            &json!({"ts": start.to_rfc3339(), "n": 2}),
            &RetentionPolicy::default(),
            start,
        )
        .expect("append");
        let archived: Vec<Value> = records(&archive)
            .into_iter()
            .map(|value| value["n"].clone())
            .collect();
        assert_eq!(archived, vec![json!(1)]);
    }

    #[test]
    fn torn_tail_is_repaired_before_append() {
        let dir = TempDir::new("torn");
        let path = dir.path("gateway-calls.jsonl");
        fs::write(&path, "{\"n\":1}\n{\"n\":2,\"partial\":").unwrap();
        append_jsonl(&path, &json!({"n": 3}), &RetentionPolicy::default(), now()).expect("append");
        assert_eq!(records(&path), vec![json!({"n": 1}), json!({"n": 3})]);
    }

    #[test]
    fn generations_are_monotonic_for_one_timestamp() {
        let dir = TempDir::new("generation");
        let path = dir.path("gateway-calls.jsonl");
        fs::write(dir.path("gateway-calls.jsonl.20260101T000000Z-2"), "").unwrap();
        let next = next_archive_path(&path, now()).expect("next");
        assert_eq!(file_name(&next), "gateway-calls.jsonl.20260101T000000Z-3");
    }

    #[test]
    fn oversized_record_is_written_whole_then_pruned_on_next_append() {
        let dir = TempDir::new("oversized");
        let path = dir.path("gateway-calls.jsonl");
        let policy = RetentionPolicy {
            max_family_bytes: 20,
            retention_days: 3650,
        };
        append_jsonl(&path, &json!({"payload": "x".repeat(200)}), &policy, now()).expect("append");
        assert!(fs::metadata(&path).unwrap().len() > 20);
        append_jsonl(&path, &json!({"n": 2}), &policy, now()).expect("append");
        assert_eq!(records(&path), vec![json!({"n": 2})]);
    }

    #[test]
    fn concurrent_appends_keep_every_line_whole() {
        let dir = TempDir::new("concurrent");
        let path = dir.path("gateway-calls.jsonl");
        let policy = RetentionPolicy {
            max_family_bytes: 10_000,
            retention_days: 30,
        };
        let path = Arc::new(path);
        let mut handles = Vec::new();
        for worker in 0..4 {
            let path = Arc::clone(&path);
            handles.push(thread::spawn(move || {
                for index in 0..25 {
                    append_jsonl(
                        &path,
                        &json!({"worker": worker, "n": index, "pad": "x".repeat(40)}),
                        &policy,
                        now(),
                    )
                    .expect("append");
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let values = records(&path);
        assert_eq!(values.len(), 100);
    }

    #[test]
    fn timestamp_has_explicit_utc_offset() {
        assert_eq!(timestamp(now()), "2026-01-01T00:00:00Z");
    }

    #[test]
    fn record_time_accepts_rfc3339_naive_and_date_only() {
        assert_eq!(
            record_time(&json!({"ts": "2026-01-01T00:00:00Z"})),
            Some(now())
        );
        assert_eq!(
            record_time(&json!({"timestamp": "2026-01-01T00:00:00"})),
            Some(now())
        );
        assert_eq!(record_time(&json!({"date": "2026-01-01"})), Some(now()));
        assert_eq!(record_time(&json!({"ts": "garbage"})), None);
        assert_eq!(record_time(&json!({})), None);
    }

    #[test]
    fn first_record_time_handles_missing_malformed_and_blank_files() {
        let dir = TempDir::new("first-time");
        let path = dir.path("gateway-calls.jsonl");
        assert_eq!(first_record_time(&path).unwrap(), None);
        fs::write(&path, "\nnot-json\n").unwrap();
        assert_eq!(first_record_time(&path).unwrap(), None);
        fs::write(&path, format!("\n{}\n", json!({"ts": now().to_rfc3339()}))).unwrap();
        assert_eq!(first_record_time(&path).unwrap(), Some(now()));
    }

    #[test]
    fn old_files_without_timestamps_and_old_archives_are_removed() {
        let dir = TempDir::new("old-untyped");
        let path = dir.path("gateway-calls.jsonl");
        let archive = dir.path("gateway-calls.jsonl.20200101T000000Z");
        fs::write(&path, "no timestamp\n").unwrap();
        fs::write(&archive, "no timestamp\n").unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        drop(file);

        prune_expired(&path, &RetentionPolicy::default(), now()).expect("prune");

        assert!(!path.exists());
        assert!(!archive.exists());
    }

    #[test]
    fn all_expired_records_remove_the_active_file() {
        let dir = TempDir::new("all-expired");
        let path = dir.path("gateway-calls.jsonl");
        fs::write(
            &path,
            format!(
                "{}\n",
                json!({"ts": (now() - Duration::days(45)).to_rfc3339()})
            ),
        )
        .unwrap();
        prune_expired(&path, &RetentionPolicy::default(), now()).expect("prune");
        assert!(!path.exists());
    }

    #[test]
    fn archive_scan_ignores_siblings_and_missing_directories() {
        let dir = TempDir::new("archive-scan");
        let path = dir.path("gateway-calls.jsonl");
        fs::write(dir.path("gateway-calls.jsonl.notes"), "keep").unwrap();
        assert_eq!(archive_files(&path).unwrap(), Vec::<PathBuf>::new());
        assert!(archive_files(&dir.path("missing/gateway-calls.jsonl"))
            .unwrap()
            .is_empty());
        assert!(!is_archive_suffix("notes"));
        assert!(!is_archive_suffix("20260101T000000Z-not-a-number"));
    }

    #[test]
    fn rotate_handles_missing_and_empty_active_file() {
        let dir = TempDir::new("rotate-empty");
        let path = dir.path("gateway-calls.jsonl");
        assert!(!rotate(&path, now()).expect("missing"));
        fs::write(&path, "").unwrap();
        assert!(!rotate(&path, now()).expect("empty"));
    }

    #[test]
    fn retention_policy_reads_environment_overrides_and_defaults() {
        let previous_max = std::env::var_os("ENGRAM_LOG_MAX_BYTES");
        let previous_days = std::env::var_os("ENGRAM_LOG_RETENTION_DAYS");
        std::env::set_var("ENGRAM_LOG_MAX_BYTES", "1234");
        std::env::set_var("ENGRAM_LOG_RETENTION_DAYS", "7");
        let policy = RetentionPolicy::from_environment();
        assert_eq!(policy.max_family_bytes, 1234);
        assert_eq!(policy.retention_days, 7);
        match previous_max {
            Some(value) => std::env::set_var("ENGRAM_LOG_MAX_BYTES", value),
            None => std::env::remove_var("ENGRAM_LOG_MAX_BYTES"),
        }
        match previous_days {
            Some(value) => std::env::set_var("ENGRAM_LOG_RETENTION_DAYS", value),
            None => std::env::remove_var("ENGRAM_LOG_RETENTION_DAYS"),
        }
    }
}
