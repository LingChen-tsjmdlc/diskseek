use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"DSKSNAP1";
const VERSION: u32 = 1;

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

fn encode(index: &Index) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_le_bytes());
    buf.extend_from_slice(&(index.entries.len() as u64).to_le_bytes());
    for e in &index.entries {
        let p = e.path.as_bytes();
        buf.extend_from_slice(&(p.len() as u32).to_le_bytes());
        buf.extend_from_slice(p);
        buf.push(if e.is_dir { 1 } else { 0 });
        buf.extend_from_slice(&e.size.to_le_bytes());
        buf.extend_from_slice(&e.mtime.to_le_bytes());
        buf.extend_from_slice(&e.parent_mtime.to_le_bytes());
    }
    let sum = checksum(&buf);
    buf.extend_from_slice(&sum.to_le_bytes());
    buf
}

fn decode(data: &[u8]) -> Result<Index> {
    if data.len() < 28 {
        return Err(corrupt("快照文件太短"));
    }
    let body_end = data.len() - 8;
    if &data[..8] != &MAGIC[..] {
        return Err(corrupt("不是本项目的快照文件"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != VERSION {
        return Err(corrupt("快照格式版本不兼容，需要全量重建"));
    }
    let stored = u64::from_le_bytes(data[body_end..].try_into().unwrap());
    if checksum(&data[..body_end]) != stored {
        return Err(corrupt("校验和不匹配，快照可能被外部改动"));
    }
    let count = u64::from_le_bytes(data[12..20].try_into().unwrap());
    let mut pos = 20;
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if pos + 4 > body_end { return Err(corrupt("条目被截断")); }
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + len + 25 > body_end { return Err(corrupt("条目被截断")); }
        let path = String::from_utf8(data[pos..pos + len].to_vec())
            .map_err(|_| corrupt("路径不是有效 UTF-8"))?;
        pos += len;
        let is_dir = data[pos] == 1;
        pos += 1;
        let size = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let mtime = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let parent_mtime = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let (name, dir, ext) = split_path(&path);
        entries.push(Entry { path, name, dir, is_dir, ext, size, mtime, parent_mtime });
    }
    Ok(Index { entries })
}

pub fn save(base: &Path, index: &Index) -> Result<()> {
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
    let data = encode(index);
    let mut f = fs::File::create(&tmp)
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了临时快照：{}", e)))?;
    f.write_all(&data)
        .map_err(|e| corrupt(&format!("写快照失败：{}", e)))?;
    f.sync_all().map_err(|e| corrupt(&format!("刷盘失败：{}", e)))?;
    drop(f);
    if target.exists() {
        fs::remove_file(&target).map_err(|e| corrupt(&format!("替换旧快照失败：{}", e)))?;
    }
    fs::rename(&tmp, &target).map_err(|e| corrupt(&format!("快照改名失败：{}", e)))?;
    Ok(())
}

fn modified_secs(p: &Path) -> i64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn load(base: &Path) -> Result<(Index, i64)> {
    let mut found: Option<(Index, i64)> = None;
    let mut saw_file = false;
    for which in ["a", "b"] {
        let p = slot(base, which);
        if !p.exists() { continue; }
        saw_file = true;
        let data = fs::read(&p)
            .map_err(|e| AppError::new("PERMISSION_DENIED", format!("读不了快照：{}", e)))?;
        if let Ok(index) = decode(&data) {
            let at = modified_secs(&p);
            let replace = match &found {
                Some((_, prev)) => *prev < at,
                None => true,
            };
            if replace { found = Some((index, at)); }
        }
    }
    found.ok_or_else(|| if saw_file {
        corrupt("两份快照都校验失败或被外部改动")
    } else {
        AppError::new("SNAPSHOT_MISSING", "快照文件不存在")
    })
}
