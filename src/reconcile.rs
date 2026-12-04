use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn glob_match(pattern: &str, path: &str) -> bool {
    let p: Vec<char> = pattern.replace('\\', "/").chars().collect();
    let s: Vec<char> = path.replace('\\', "/").chars().collect();
    fn m(p: &[char], s: &[char]) -> bool {
        if p.is_empty() { return s.is_empty(); }
        if p.len() >= 2 && p[0] == '*' && p[1] == '*' {
            let rest = &p[2..];
            for i in 0..=s.len() {
                if m(rest, &s[i..]) { return true; }
            }
            return false;
        }
        if p[0] == '*' {
            let rest = &p[1..];
            for i in 0..=s.len() {
                if i > 0 && s[i - 1] == '/' { break; }
                if m(rest, &s[i..]) { return true; }
            }
            return false;
        }
        if !s.is_empty() && p[0] == s[0] {
            return m(&p[1..], &s[1..]);
        }
        false
    }
    m(&p, &s)
}

fn entry_from(path: &Path, parent_mtime: i64) -> Option<Entry> {
    let meta = fs::metadata(path).ok()?;
    let path_str = path.to_string_lossy().replace('\\', "/");
    let is_dir = meta.is_dir();
    let name = path.file_name()?.to_string_lossy().to_string();
    let dir_str = match path_str.rfind('/') {
        Some(i) => path_str[..i].to_string(),
        None => String::new(),
    };
    let ext = if is_dir {
        String::new()
    } else {
        path.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default()
    };
    let mtime = unix_secs(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
    Some(Entry {
        path: path_str,
        name,
        dir: dir_str,
        is_dir,
        ext,
        size: meta.len(),
        mtime,
        parent_mtime,
    })
}

// 首次扫描与全量对账共用的入口：优先顺序读磁盘那张总表，拿不到才退化成遍历目录树。
// 第二项是降级原因，第三项是没能用主路径的卷。
pub struct ScanOutcome {
    pub index: Index,
    pub degraded_reason: Option<String>,
    pub degraded_volumes: Vec<String>,
}

pub fn full_scan(roots: &[String], excludes: &[String], mft_first: bool,
                 progress: Option<&crate::progress::Progress>)
    -> Result<ScanOutcome>
{
    if let Some(p) = progress {
        p.start("准备扫描");
    }
    #[cfg(windows)]
    if mft_first {
        match crate::platform::mft::scan(roots, excludes, progress) {
            Ok(idx) => return Ok(ScanOutcome {
                index: idx, degraded_reason: None, degraded_volumes: Vec::new(),
            }),
            Err(e) => {
                // 主路径失败就明确记录哪些卷退化了，不静默当成功。
                if let Some(p) = progress { p.start("遍历目录树（降级）"); }
                let idx = walk(roots, excludes, progress)?;
                return Ok(ScanOutcome {
                    index: idx,
                    degraded_reason: Some(e.message),
                    degraded_volumes: volumes_of(roots),
                });
            }
        }
    }
    if let Some(p) = progress { p.start("遍历目录树"); }
    Ok(ScanOutcome {
        index: walk(roots, excludes, progress)?,
        degraded_reason: None,
        degraded_volumes: Vec::new(),
    })
}

fn volumes_of(roots: &[String]) -> Vec<String> {
    let mut out: Vec<String> = roots.iter()
        .map(|r| {
            let n = r.replace('\\', "/");
            if n.len() >= 2 && n.as_bytes()[1] == b':' {
                n[..2].to_string()
            } else {
                n
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn walk(roots: &[String], excludes: &[String],
            progress: Option<&crate::progress::Progress>) -> Result<Index> {
    if roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "没给要索引的根目录"));
    }
    let mut stack: Vec<(PathBuf, i64)> = Vec::new();
    for r in roots {
        let p = PathBuf::from(r);
        let meta = fs::metadata(&p).map_err(|e| {
            AppError::new("PERMISSION_DENIED", format!("打不开 {}：{}", r, e))
        })?;
        stack.push((p, unix_secs(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH))));
    }
    let mut entries = Vec::new();
    let mut processed: u64 = 0;
    let mut last_points: u64 = 0;
    while let Some((dir, parent_mtime)) = stack.pop() {
        let rd = match fs::read_dir(&dir) { Ok(x) => x, Err(_) => continue };
        for item in rd.flatten() {
            let path = item.path();
            let path_str = path.to_string_lossy().replace('\\', "/");
            if excludes.iter().any(|p| glob_match(p, &path_str)) { continue; }
            if let Some(e) = entry_from(&path, parent_mtime) {
                let is_dir = e.is_dir;
                let mtime = e.mtime;
                entries.push(e);
                if is_dir { stack.push((path, mtime)); }
            }
        }
        processed += 1;
        if let Some(p) = progress {
            // 遍历式无法预知总量，分母用「已走完 + 当前待走」，是当下真实可见的工作量。
            let known = processed + stack.len() as u64;
            let points = crate::progress::scaled(processed, known, 9500);
            if points > last_points { last_points = points; }
            p.set_points(last_points.min(9500));
        }
    }
    let mut index = Index { entries };
    index.sort();
    if let Some(p) = progress {
        p.set_points(9500);
        p.set_stage("写索引快照");
    }
    Ok(index)
}

pub fn list_dir(dir: &str, excludes: &[String]) -> std::result::Result<Vec<Entry>, String> {
    let p = Path::new(dir);
    let parent_mtime = unix_secs(
        fs::metadata(p)
            .map_err(|e| format!("列不了 {}：{}", dir, e))?
            .modified()
            .unwrap_or(SystemTime::UNIX_EPOCH),
    );
    let rd = fs::read_dir(p).map_err(|e| format!("列不了 {}：{}", dir, e))?;
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let path = item.path();
        let path_str = path.to_string_lossy().replace('\\', "/");
        if excludes.iter().any(|p| glob_match(p, &path_str)) { continue; }
        if let Some(e) = entry_from(&path, parent_mtime) {
            entries.push(e);
        }
    }
    Ok(entries)
}
