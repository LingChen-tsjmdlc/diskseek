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
    if let Some(component) = pattern.strip_prefix("**/").and_then(|p| p.strip_suffix("/**")) {
        if !component.is_empty() && !component.contains(['/', '\\', '*']) {
            let mut parts = path.split(['/', '\\']).peekable();
            parts.next();
            while let Some(part) = parts.next() {
                if part == component && parts.peek().is_some() { return true; }
            }
            return false;
        }
    }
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
    pub index_source: &'static str,
    pub degraded_reason: Option<String>,
    pub degraded_volumes: Vec<String>,
}

pub fn full_scan(roots: &[String], excludes: &[String], mft_first: bool,
                 progress: Option<&crate::progress::Progress>, low_priority: bool)
    -> Result<ScanOutcome>
{
    if let Some(p) = progress {
        p.start("准备扫描");
    }
    const SCAN_POINTS: u64 = 10_000 - crate::progress::WEIGHT_SAVE;
    #[cfg(windows)]
    if mft_first && !roots.is_empty() {
        use crate::platform::mft;
        let mut groups = std::collections::BTreeMap::<Option<String>, Vec<String>>::new();
        for root in roots {
            groups.entry(mft::volume_of(root)).or_default().push(root.clone());
        }
        let total = groups.len() as u64;
        let mut entries = Vec::new();
        let mut degraded_volumes = Vec::new();
        let mut reasons = Vec::new();
        let mut used_mft = false;
        for (i, (volume, paths)) in groups.into_iter().enumerate() {
            let base = i as u64 * SCAN_POINTS / total;
            let end = (i as u64 + 1) * SCAN_POINTS / total;
            let label = volume.as_ref().map(|v| format!("{v}:"))
                .unwrap_or_else(|| paths.join(", "));
            let result = match volume {
                Some(_) => mft::scan(&paths, excludes, progress, base, end - base, low_priority),
                None => Err(AppError::new("INVALID_ARGUMENT", "根目录不在本地盘符下")),
            };
            let idx = match result {
                Ok(idx) => { used_mft = true; idx }
                Err(e) => {
                    reasons.push(format!("{label}：{}", e.message));
                    degraded_volumes.push(label.clone());
                    if let Some(p) = progress { p.set_stage(&format!("遍历目录树（降级：{label}）")); }
                    let at = progress.map_or(base, |p| p.points().clamp(base, end));
                    walk_range(&paths, excludes, progress, at, end - at)?
                }
            };
            entries.extend(idx.entries);
        }
        let mut index = Index { entries };
        if total > 1 { index.sort(); }
        let index_source = match (used_mft, reasons.is_empty()) {
            (true, true) => "主文件表（顺序读总表）",
            (true, false) => "主文件表 + 遍历目录树（部分降级）",
            _ => "遍历目录树（降级）",
        };
        return Ok(ScanOutcome { index, index_source, degraded_volumes,
            degraded_reason: (!reasons.is_empty()).then(|| reasons.join("；")) });
    }
    let _ = mft_first;
    if let Some(p) = progress { p.set_stage("遍历目录树"); }
    Ok(ScanOutcome {
        index: walk(roots, excludes, progress)?,
        index_source: "遍历目录树",
        degraded_reason: None,
        degraded_volumes: Vec::new(),
    })
}

pub fn walk(roots: &[String], excludes: &[String],
            progress: Option<&crate::progress::Progress>) -> Result<Index> {
    walk_range(roots, excludes, progress, 0,
        crate::progress::WEIGHT_READ_MFT + crate::progress::WEIGHT_EXPAND)
}

fn walk_range(roots: &[String], excludes: &[String],
              progress: Option<&crate::progress::Progress>, base: u64, weight: u64) -> Result<Index> {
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
                if is_dir && !is_directory_link(&path) { stack.push((path, mtime)); }
            }
        }
        processed += 1;
        if let Some(p) = progress {
            // 遍历式无法预知总量，分母用「已走完 + 当前待走」，是当下真实可见的工作量。
            let known = processed + stack.len() as u64;
            let points = crate::progress::scaled(processed, known, weight);
            last_points = last_points.max(points);
            p.set_points(base + last_points);
        }
    }
    let mut index = Index { entries };
    index.sort();
    if let Some(p) = progress {
        p.set_points(base + weight);
    }
    Ok(index)
}

pub fn is_directory_link(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return false; };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

pub fn list_dir(dir: &str, excludes: &[String]) -> std::result::Result<Vec<Entry>, String> {
    #[cfg(windows)]
    let drive_root;
    #[cfg(windows)]
    let dir = if dir.len() == 2 && dir.ends_with(':') {
        drive_root = format!("{dir}/");
        &drive_root
    } else { dir };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusion_matches_descendants_not_the_component_itself() {
        assert!(glob_match("**/.git/**", "C:/src/.git/index"));
        assert!(glob_match("**/node_modules/**", "C:\\src\\node_modules\\lib.js"));
        assert!(!glob_match("**/.git/**", "C:/src/.git"));
        assert!(!glob_match("**/.git/**", ".git/index"));
        assert!(glob_match("**/a*/**", "C:/alpha/x.txt"));
    }
}
