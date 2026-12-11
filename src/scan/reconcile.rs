use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 把系统时间转成 Unix 秒。
fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 按通配符判断路径是否命中。
pub fn glob_match(pattern: &str, path: &str) -> bool {
    if !pattern.contains('*') && !pattern.contains('\\') && !path.contains('\\') { return pattern==path; }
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
    if let Some(prefix) = pattern.strip_suffix("/**") {
        if !prefix.contains(['*', '\\']) && !path.contains('\\') {
            return path.strip_prefix(prefix).is_some_and(|tail| tail.starts_with('/'));
        }
    }
    let p: Vec<char> = pattern.replace('\\', "/").chars().collect();
    let s: Vec<char> = path.replace('\\', "/").chars().collect();
    /// glob 的递归匹配核心。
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

/// 按路径读取元数据构造条目。
fn entry_from(path: &Path, parent_mtime: i64) -> Option<Entry> {
    entry_with_metadata(path, parent_mtime, &fs::metadata(path).ok()?)
}

pub(crate) enum EntryRefresh {
    Found(Entry),
    Missing,
    #[cfg(windows)]
    Inaccessible,
}

/// 重新核对单个路径并返回最新条目。
/// # Errors
/// 目录不可读或条目元数据无效时返回错误。
pub(crate) fn refresh_entry(path: &str, extra: bool) -> Result<EntryRefresh> {
    #[cfg(windows)]
    if path.rsplit('/').next().is_some_and(|name| name.starts_with('$')) { return Ok(EntryRefresh::Missing); }
    let path = directory_path(path);
    let cached = fs::symlink_metadata(&path);
    let meta = match cached {
        Ok(meta) if metadata_is_link(&meta) => fs::metadata(&path).unwrap_or(meta),
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error()==Some(267) => return Ok(EntryRefresh::Missing),
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32) => {
            // The parent directory's listing can contain metadata even if opening the child is denied.
            let meta = path.parent().zip(path.file_name()).and_then(|(parent, name)| {
                fs::read_dir(parent).ok()?.flatten()
                    .find(|item| item.file_name() == name)?.metadata().ok()
            });
            let Some(meta) = meta.filter(|meta| !metadata_is_link(meta)) else {
                return Ok(EntryRefresh::Inaccessible);
            };
            meta
        }
        Err(e) => return Err(AppError::new("DISK_INDEX",format!("{}：{e}",path.display()))),
    };
    let parent_mtime = if extra { path.parent().and_then(|p| fs::metadata(p).ok()).and_then(|m|m.modified().ok()).map_or(0,unix_secs) } else { 0 };
    let Some(mut entry) = entry_with_metadata(&path, parent_mtime, &meta) else {
        return Ok(EntryRefresh::Missing);
    };
    if entry.is_dir { entry.size = 0; }
    Ok(EntryRefresh::Found(entry))
}

/// 把路径与元数据组装成条目。
fn entry_with_metadata(path: &Path, parent_mtime: i64, meta: &fs::Metadata) -> Option<Entry> {
    let path_str = crate::platform::index_path(&path.to_string_lossy());
    let is_dir = meta.is_dir();
    let name = path.file_name()?.to_string_lossy().to_string();
    let mtime = unix_secs(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
    Some(Entry {
        path: path_str,
        name,
        is_dir,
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

/// 全量扫描所有根目录。
pub fn full_scan(roots: &[String], excludes: &[String], mft_first: bool,
                 progress: Option<&crate::progress::Progress>, low_priority: bool)
    -> Result<ScanOutcome>
{
    if let Some(p) = progress {
        p.start("准备扫描");
    }
    full_scan_range(roots, excludes, mft_first, progress, low_priority, 0, 10_000 - crate::progress::WEIGHT_SAVE)
}

/// 全量扫描指定范围的根目录。
pub fn full_scan_range(roots: &[String], excludes: &[String], mft_first: bool,
                       progress: Option<&crate::progress::Progress>,
                       #[cfg_attr(not(windows), allow(unused_variables))] low_priority: bool,
                       start: u64, weight: u64) -> Result<ScanOutcome> {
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
            let base = start + i as u64 * weight / total;
            let end = start + (i as u64 + 1) * weight / total;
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
        index: walk_range(roots, excludes, progress, start, weight)?,
        index_source: "遍历目录树",
        degraded_reason: None,
        degraded_volumes: Vec::new(),
    })
}

/// 遍历目录树并收集条目。
pub fn walk(roots: &[String], excludes: &[String],
            progress: Option<&crate::progress::Progress>) -> Result<Index> {
    walk_range(roots, excludes, progress, 0,
        crate::progress::WEIGHT_READ_MFT + crate::progress::WEIGHT_EXPAND)
}

/// 遍历指定范围的根目录。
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

/// 流式遍历根目录，按目录深度保留迭代器。
/// # Errors
/// 目录不可读或条目元数据无效时返回错误。
pub fn walk_stream(roots: &[String], excludes: &[String], mut put: impl FnMut(Entry) -> Result<()>) -> Result<()> {
    /// 打开一个目录用于遍历。
    fn open(dir: &Path) -> Result<(fs::ReadDir, i64)> {
        let meta = fs::symlink_metadata(dir).map_err(|e| AppError::new("PERMISSION_DENIED", format!("{}：{e}",dir.display())))?;
        if !meta.is_dir() || metadata_is_link(&meta) { return Err(AppError::new("INVALID_ARGUMENT","扫描根不能是目录链接")); }
        fs::read_dir(dir).map(|rd| (rd, unix_secs(meta.modified().unwrap_or(UNIX_EPOCH))))
            .map_err(|e| AppError::new("PERMISSION_DENIED", format!("{}：{e}",dir.display())))
    }
    for root in roots {
        let normalized=crate::platform::index_path(root);
        if excluded_path(&normalized,excludes) {continue;}
        let mut stack = vec![open(&directory_path(root))?];
        while let Some((rd, parent_mtime)) = stack.last_mut() {
            let Some(item) = rd.next() else { stack.pop(); continue; };
            let Ok(item) = item else { continue; };
            let path = item.path();
            let normalized = crate::platform::index_path(&path.to_string_lossy());
            #[cfg(windows)]
            if normalized.rsplit('/').next().is_some_and(|name| name.starts_with('$')) { continue; }
            if excludes.iter().any(|p|glob_match(p,&normalized)) {continue;}
            let Ok(mut meta)=item.metadata() else {continue;};
            let link=metadata_is_link(&meta);
            if link {meta=fs::metadata(&path).unwrap_or(meta);}
            let Some(mut entry)=entry_with_metadata(&path,*parent_mtime,&meta) else {continue;};
            if entry.is_dir {entry.size=0;}
            let descend=entry.is_dir && !link;
            let mtime=entry.mtime;
            put(entry)?;
            if descend && let Ok(next)=fs::read_dir(&path) {
                if stack.len() >= 1024 { return Err(AppError::new("DISK_INDEX", "目录层级超过索引上限")); }
                stack.push((next,mtime));
            }
        }
    }
    Ok(())
}

/// 判断路径是否为目录链接。
pub fn is_directory_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| metadata_is_link(&meta))
}

/// 判断元数据是否为链接。
pub(crate) fn metadata_is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

/// 把索引路径转成系统路径。
pub(crate) fn directory_path(dir: &str) -> PathBuf {
    #[cfg(windows)]
    if dir.len() == 2 && dir.ends_with(':') { return PathBuf::from(format!("{dir}/")); }
    #[cfg(not(windows))]
    if dir.is_empty() { return PathBuf::from("/"); }
    PathBuf::from(dir)
}

// 与全量遍历一样：排除一个目录时，不再读取它下面的内容。
/// 判断路径是否命中排除规则。
pub fn excluded_path(path: &str, excludes: &[String]) -> bool {
    let mut current = path;
    loop {
        if excludes.iter().any(|pattern| glob_match(pattern, current)) { return true; }
        let Some(i) = current.rfind('/') else { return false; };
        if i == 0 { return false; }
        current = &current[..i];
    }
}

/// 重新扫描一棵子树。
/// # Errors
/// 目录不可读或条目元数据无效时返回错误。
pub fn refresh_tree(root: &str, excludes: &[String]) -> std::io::Result<Vec<Entry>> {
    use std::io::ErrorKind::NotFound;
    let mut stack = vec![directory_path(root)];
    let mut found = Vec::new();
    while let Some(dir) = stack.pop() {
        let meta = match fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(e) if e.kind() == NotFound => continue,
            Err(e) => return Err(e),
        };
        if !meta.is_dir() || is_directory_link(&dir) { continue; }
        let mtime = unix_secs(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == NotFound => continue,
            Err(e) => return Err(e),
        };
        for item in rd {
            let item = item?;
            let path = item.path();
            let text = path.to_string_lossy().replace('\\', "/");
            if excludes.iter().any(|p| glob_match(p, &text)) { continue; }
            let meta = match item.metadata() {
                Ok(m) => m,
                Err(e) if e.kind() == NotFound => continue,
                Err(e) => return Err(e),
            };
            if meta.is_dir() { stack.push(path.clone()); }
            if let Some(e) = entry_with_metadata(&path, mtime, &meta) { found.push(e); }
        }
    }
    Ok(found)
}

/// 列出单个目录的条目。
/// # Errors
/// 目录不可读或条目元数据无效时返回错误。
pub fn list_dir(dir: &str, excludes: &[String]) -> std::result::Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    list_dir_stream(dir, excludes, |entry| { entries.push(entry); Ok(()) }).map_err(|e|e.message)?;
    Ok(entries)
}

/// 流式列出单个目录。
/// # Errors
/// 目录不可读或条目元数据无效时返回错误。
pub(crate) fn list_dir_stream(dir: &str, excludes: &[String], mut put: impl FnMut(Entry)->Result<()>) -> Result<()> {
    let p = directory_path(dir);
    let p = p.as_path();
    let parent_mtime = unix_secs(
        fs::metadata(p)
            .map_err(|e| AppError::new("PERMISSION_DENIED",format!("列不了 {}：{}", dir, e)))?
            .modified()
            .unwrap_or(SystemTime::UNIX_EPOCH),
    );
    let rd = fs::read_dir(p).map_err(|e| AppError::new("PERMISSION_DENIED",format!("列不了 {}：{}", dir, e)))?;
    for item in rd.flatten() {
        let path = item.path();
        let path_str = path.to_string_lossy().replace('\\', "/");
        if excludes.iter().any(|p| glob_match(p, &path_str)) { continue; }
        #[cfg(windows)]
        let entry = match item.metadata() {
            // FindFirst/FindNext 已带普通文件属性，避免为每个子项重复打开路径。
            Ok(meta) if !metadata_is_link(&meta) => entry_with_metadata(&path, parent_mtime, &meta),
            _ => entry_from(&path, parent_mtime),
        };
        #[cfg(not(windows))]
        let entry = entry_from(&path, parent_mtime);
        if let Some(e) = entry { put(e)?; }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证排除规则只命中后代。
    fn exclusion_matches_descendants_not_the_component_itself() {
        assert!(glob_match("**/.git/**", "C:/src/.git/index"));
        assert!(glob_match("**/node_modules/**", "C:\\src\\node_modules\\lib.js"));
        assert!(!glob_match("**/.git/**", "C:/src/.git"));
        assert!(!glob_match("**/.git/**", ".git/index"));
        assert!(glob_match("**/a*/**", "C:/alpha/x.txt"));
    }
}
