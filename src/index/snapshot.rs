use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"DSKSNAP1";
pub const VERSION: u32 = 2;
const EXTRA_FIELDS: u8 = 1;

fn checksum(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn corrupt(why: &str) -> AppError {
    AppError::new("SNAPSHOT_CORRUPT", why)
}

fn slot(base: &Path, which: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(".");
    os.push(which);
    PathBuf::from(os)
}

fn split_path(path: &str) -> (String, String, String) {
    let (dir, name) = match path.rfind(|c| c == '/' || c == '\\') {
        Some(i) => (path[..i].to_string(), path[i + 1..].to_string()),
        None => (String::new(), path.to_string()),
    };
    let ext = match name.rfind('.') {
        Some(i) if i > 0 => name[i + 1..].to_string(),
        _ => String::new(),
    };
    (name, dir, ext)
}

fn encode(index: &Index, extra_fields: bool) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_le_bytes());
    buf.extend_from_slice(&(index.entries.len() as u64).to_le_bytes());
    buf.push(if extra_fields { EXTRA_FIELDS } else { 0 });
    for e in &index.entries {
        let p = e.path.as_bytes();
        buf.extend_from_slice(&(p.len() as u32).to_le_bytes());
        buf.extend_from_slice(p);
        buf.push(if e.is_dir { 1 } else { 0 });
        buf.extend_from_slice(&e.size.to_le_bytes());
        buf.extend_from_slice(&e.mtime.to_le_bytes());
        if extra_fields { buf.extend_from_slice(&e.parent_mtime.to_le_bytes()); }
    }
    let sum = checksum(&buf);
    buf.extend_from_slice(&sum.to_le_bytes());
    buf
}

fn decode(data: &[u8]) -> Result<(Index, bool)> {
    if data.len() < 28 {
        return Err(corrupt("快照文件太短"));
    }
    let body_end = data.len() - 8;
    if &data[..8] != &MAGIC[..] {
        return Err(corrupt("不是本项目的快照文件"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    let (mut pos, extra_fields) = match version {
        1 => (20, true),
        VERSION if body_end > 20 && data[20] & !EXTRA_FIELDS == 0 => (21, data[20] != 0),
        _ => return Err(corrupt("快照格式版本不兼容，需要全量重建")),
    };
    let stored = u64::from_le_bytes(data[body_end..].try_into().unwrap());
    if checksum(&data[..body_end]) != stored {
        return Err(corrupt("校验和不匹配，快照可能被外部改动"));
    }
    let count = u64::from_le_bytes(data[12..20].try_into().unwrap());
    let fixed = if extra_fields { 25 } else { 17 };
    if count > ((body_end - pos) / (4 + fixed)) as u64 { return Err(corrupt("条目数量超出文件大小")); }
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if pos + 4 > body_end { return Err(corrupt("条目被截断")); }
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if len > (body_end - pos).saturating_sub(fixed) || body_end - pos < fixed {
            return Err(corrupt("条目被截断"));
        }
        let path = String::from_utf8(data[pos..pos + len].to_vec())
            .map_err(|_| corrupt("路径不是有效 UTF-8"))?;
        pos += len;
        let is_dir = data[pos] == 1;
        pos += 1;
        let size = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let mtime = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let parent_mtime = if extra_fields {
            let value = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
            pos += 8;
            value
        } else { 0 };
        let (name, dir, mut ext) = split_path(&path);
        if is_dir { ext.clear(); }
        entries.push(Entry { path, name, dir, is_dir, ext, size, mtime, parent_mtime });
    }
    if pos != body_end { return Err(corrupt("快照末尾有多余数据")); }
    Ok((Index { entries }, extra_fields))
}

pub fn save(base: &Path, index: &Index, extra_fields: bool) -> Result<()> {
    let a = slot(base, "a");
    let b = slot(base, "b");
    let target = match (a.exists(), b.exists()) {
        (false, _) => a,
        (true, false) => b,
        (true, true) => {
            let ta = fs::metadata(&a).and_then(|m| m.modified()).ok();
            let tb = fs::metadata(&b).and_then(|m| m.modified()).ok();
            if ta <= tb { a } else { b }
        }
    };
    let tmp = slot(base, "tmp");
    let data = encode(index, extra_fields);
    let mut f = fs::File::create(&tmp)
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了临时快照：{}", e)))?;
    // 临时文件里同样是整份清单，落盘前就上锁，别留可读窗口。
    crate::data::protect_file(&tmp.to_string_lossy())?;
    f.write_all(&data)
        .map_err(|e| corrupt(&format!("写快照失败：{}", e)))?;
    f.sync_all().map_err(|e| corrupt(&format!("刷盘失败：{}", e)))?;
    drop(f);
    if target.exists() {
        fs::remove_file(&target).map_err(|e| corrupt(&format!("替换旧快照失败：{}", e)))?;
    }
    fs::rename(&tmp, &target).map_err(|e| corrupt(&format!("快照改名失败：{}", e)))?;
    // 快照里有全盘文件名，写到自定义路径时也要逐份上锁。
    crate::data::protect_file(&target.to_string_lossy())?;
    Ok(())
}

fn modified_at(p: &Path) -> SystemTime {
    fs::metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH)
}

pub fn load(base: &Path) -> Result<(Index, i64, bool)> {
    let mut candidates: Vec<_> = Vec::new();
    let mut denied = false;
    for which in ["a", "b"] {
        let p = slot(base, which);
        match fs::metadata(&p) {
            Ok(_) => candidates.push((modified_at(&p), p)),
            // 存在但读不到（权限不足）要和「根本没有」分开报，否则会误导成没建过索引。
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    if candidates.is_empty() {
        return Err(if denied {
            AppError::new("PERMISSION_DENIED", "没有权限读快照，只能本人和系统账户读")
        } else {
            AppError::new("SNAPSHOT_MISSING", "快照文件不存在")
        });
    }
    candidates.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let mut error = corrupt("两份快照都校验失败或被外部改动");
    for (at, p) in candidates {
        match fs::read(&p) {
            Ok(data) => if let Ok((index, extra_fields)) = decode(&data) {
                let seconds = at.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                return Ok((index, seconds, extra_fields));
            },
            Err(e) => error = AppError::new("PERMISSION_DENIED", format!("读不了快照：{}", e)),
        }
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_field_changes_the_actual_snapshot() {
        let index = Index { entries: vec![Entry { path: "C:/demo.txt".into(),
            name: "demo.txt".into(), dir: "C:".into(), is_dir: false, ext: "txt".into(),
            size: 42, mtime: 12, parent_mtime: 34 }] };
        let mut full = encode(&index, true);
        let compact = encode(&index, false);
        assert_eq!(full.len() - compact.len(), 8);
        let (read, extra) = decode(&full).unwrap();
        assert!(extra);
        assert_eq!(read.entries[0].parent_mtime, 34);
        let (read, extra) = decode(&compact).unwrap();
        assert!(!extra);
        assert_eq!(read.entries[0].size, 42);
        full[21] ^= 1;
        assert!(decode(&full).is_err());
    }

    #[test]
    fn old_snapshot_retains_extra_field() {
        let mut old = encode(&Index { entries: Vec::new() }, true);
        old[8..12].copy_from_slice(&1u32.to_le_bytes());
        old.remove(20);
        old.truncate(20);
        old.extend_from_slice(&checksum(&old).to_le_bytes());
        assert!(decode(&old).unwrap().1);
    }
}
