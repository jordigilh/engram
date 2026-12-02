//! Bounded, whole-line JSONL rotation for gateway-owned logs.
//!
//! The Python gateway's `log_rotation.py` established the contract: one
//! family is capped at 300 MiB and 30 days, whichever binds first, rotation
//! only happens between complete records, and an idle or sparse file is aged
//! by its record timestamps. This module is the Rust production equivalent
//! for `gateway-calls.jsonl`.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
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
            .filter(|value| *value > 0 && *value <= 36_500)
            .unwrap_or(DEFAULT_RETENTION_DAYS);
        Self {
            max_family_bytes,
            retention_days,
        }
    }

    fn retention(&self) -> Duration {
        Duration::try_days(self.retention_days)
            .unwrap_or_else(|| Duration::days(DEFAULT_RETENTION_DAYS))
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
    let value = serde_json::to_value(entry).map_err(io::Error::other)?;
    let entry_time = record_time(&value);
    let line = serde_json::to_string(&value).map_err(io::Error::other)?;
    let payload = format!("{line}\n").into_bytes();
    reject_symlink(path)?;
    reject_symlinked_parents(path)?;
    ensure_directory(path)?;
    let _lock = FamilyLock::acquire(path)?;
    repair_torn_tail(path)?;
    prune_expired(path, policy, now)?;
    make_room(path, policy, now, payload.len() as u64)?;
    append_bytes(path, &payload)?;
    update_min_time(path, entry_time)
}

fn min_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(".{}.min-ts", file_name(path)))
}

fn write_min_time(path: &Path, value: Option<DateTime<Utc>>) -> io::Result<()> {
    let min = min_path(path);
    match value {
        Some(value) => {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&min)?;
            file.write_all(value.to_rfc3339().as_bytes())?;
            let _ = fs::set_permissions(&min, fs::Permissions::from_mode(0o600));
        }
        None => {
            let _ = fs::remove_file(min);
        }
    }
    Ok(())
}

fn scan_min_time(path: &Path) -> io::Result<Option<DateTime<Utc>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut min = None;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&line) {
            if let Some(time) = record_time(&value) {
                min = Some(min.map_or(time, |current: DateTime<Utc>| current.min(time)));
            }
        }
    }
    Ok(min)
}

fn file_min_time(path: &Path) -> io::Result<Option<DateTime<Utc>>> {
    if let Ok(raw) = fs::read_to_string(min_path(path)) {
        if let Ok(parsed) = DateTime::parse_from_rfc3339(raw.trim()) {
            return Ok(Some(parsed.with_timezone(&Utc)));
        }
    }
    let min = scan_min_time(path)?;
    write_min_time(path, min)?;
    Ok(min)
}

fn update_min_time(path: &Path, entry_time: Option<DateTime<Utc>>) -> io::Result<()> {
    let current = file_min_time(path)?;
    let next = match (current, entry_time) {
        (Some(current), Some(entry)) => Some(current.min(entry)),
        (Some(current), None) => Some(current),
        (None, Some(entry)) => Some(entry),
        (None, None) => None,
    };
    write_min_time(path, next)
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    let parent = parent_dir(path);
    if parent.exists() {
        return Ok(());
    }
    // Every newly created ancestor gets private permissions.
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    Ok(())
}

fn reject_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to write symlinked log family {}", path.display()),
        )),
        _ => Ok(()),
    }
}

fn reject_symlinked_parents(path: &Path) -> io::Result<()> {
    let mut current = path.parent();
    while let Some(directory) = current {
        if let Ok(metadata) = fs::symlink_metadata(directory) {
            if metadata.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to write through symlinked log directory {}",
                        directory.display()
                    ),
                ));
            }
        }
        current = directory.parent();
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
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(payload)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// Drop a partial final line left by a crash before appending again.
fn repair_torn_tail(path: &Path) -> io::Result<()> {
    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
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
    let cutoff = now.checked_sub_signed(policy.retention()).unwrap_or(now);
    if let Ok(metadata) = fs::metadata(path) {
        let mtime = metadata
            .modified()
            .ok()
            .map(DateTime::<Utc>::from)
            .unwrap_or(now);
        let oldest = file_min_time(path)?;
        match oldest {
            Some(oldest) if oldest < cutoff => drop_expired_records(path, cutoff)?,
            None if mtime < cutoff => {
                let _ = fs::remove_file(path);
                write_min_time(path, None)?;
            }
            _ => {}
        }
    }
    for archive in archive_files(path)? {
        match file_min_time(&archive)? {
            Some(oldest) if oldest < cutoff => drop_expired_records(&archive, cutoff)?,
            None if archive_timestamp(&archive, now)? < cutoff => {
                let _ = fs::remove_file(&archive);
                write_min_time(&archive, None)?;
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
    let mut min_kept: Option<DateTime<Utc>> = None;
    let input = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let entry_time = serde_json::from_slice::<Value>(&line)
            .ok()
            .and_then(|value| record_time(&value));
        if entry_time.is_some_and(|time| time < cutoff) {
            continue;
        }
        if let Some(time) = entry_time {
            min_kept = Some(min_kept.map_or(time, |current: DateTime<Utc>| current.min(time)));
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
        write_min_time(path, min_kept)?;
    } else {
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_file(path);
        write_min_time(path, None)?;
    }
    Ok(())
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
                let _ = fs::remove_file(min_path(&archive));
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
            let active_min = min_path(path);
            if active_min.exists() {
                let _ = fs::rename(&active_min, min_path(&archive));
            } else if let Ok(min) = scan_min_time(&archive) {
                let _ = write_min_time(&archive, min);
            }
            let _ = fs::remove_file(min_path(path));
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
    let parent = parent_dir(path);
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

#[cfg(test)]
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
            // `std::env::temp_dir()` is `/var/...` on macOS, where /var is a
            // symlink; canonicalize so the strict parent-symlink guard does
            // not reject the test sandbox itself.
            Self(fs::canonicalize(&path).expect("canonical temp dir"))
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
    fn expiry_finds_old_records_behind_a_fresh_first_record() {
        let dir = TempDir::new("out-of-order");
        let path = dir.path("gateway-calls.jsonl");
        let start = now();
        fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n",
                json!({"ts": (start - Duration::days(1)).to_rfc3339(), "n": 0}),
                json!({"ts": (start - Duration::days(45)).to_rfc3339(), "n": 1}),
                json!({"ts": (start - Duration::days(2)).to_rfc3339(), "n": 2})
            ),
        )
        .unwrap();
        append_jsonl(
            &path,
            &json!({"ts": start.to_rfc3339(), "n": 3}),
            &RetentionPolicy::default(),
            start,
        )
        .expect("append");
        let values: Vec<Value> = records(&path)
            .into_iter()
            .map(|value| value["n"].clone())
            .collect();
        assert_eq!(values, vec![json!(0), json!(2), json!(3)]);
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
    fn nested_directories_are_created_private() {
        let dir = TempDir::new("nested");
        let path = dir.path("a/b/gateway-calls.jsonl");
        append_jsonl(&path, &json!({"n": 1}), &RetentionPolicy::default(), now()).expect("append");
        assert_eq!(
            fs::metadata(dir.path("a")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(dir.path("a/b")).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn relative_path_without_a_parent_uses_the_current_directory() {
        assert_eq!(parent_dir(Path::new("gateway-calls.jsonl")), Path::new("."));
        assert!(ensure_directory(Path::new("gateway-calls.jsonl")).is_ok());
    }

    #[test]
    fn symlinked_active_file_is_refused() {
        let dir = TempDir::new("symlink");
        let target = dir.path("target.jsonl");
        let link = dir.path("gateway-calls.jsonl");
        fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let error = append_jsonl(&link, &json!({"n": 1}), &RetentionPolicy::default(), now())
            .expect_err("symlink must be refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&target).unwrap(), "");
    }

    #[test]
    fn symlinked_parent_directory_is_refused() {
        let dir = TempDir::new("symlink-parent");
        let target = dir.path("target");
        fs::create_dir_all(&target).unwrap();
        let target_file = target.join("gateway-calls.jsonl");
        fs::write(&target_file, "").unwrap();
        let link = dir.path("logs");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let error = append_jsonl(
            &link.join("gateway-calls.jsonl"),
            &json!({"n": 1}),
            &RetentionPolicy::default(),
            now(),
        )
        .expect_err("symlinked parent must be refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&target_file).unwrap(), "");
    }

    #[test]
    fn retention_policy_reads_environment_overrides_and_defaults() {
        let _guard = crate::ENV_TEST_LOCK.lock().unwrap();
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
