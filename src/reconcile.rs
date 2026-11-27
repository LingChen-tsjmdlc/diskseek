use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use std::fs;
use std::path::PathBuf;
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

pub fn walk(roots: &[String], excludes: &[String]) -> Result<Index> {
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
    while let Some((dir, parent_mtime)) = stack.pop() {
        let rd = match fs::read_dir(&dir) { Ok(x) => x, Err(_) => continue };
        for item in rd.flatten() {
            let path = item.path();
            let path_str = path.to_string_lossy().replace('\\', "/");
            if excludes.iter().any(|p| glob_match(p, &path_str)) { continue; }
            let meta = match fs::metadata(&path) { Ok(m) => m, Err(_) => continue };
            let is_dir = meta.is_dir();
            let name = item.file_name().to_string_lossy().to_string();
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
            entries.push(Entry {
                path: path_str,
                name,
                dir: dir_str,
                is_dir,
                ext,
                size: meta.len(),
                mtime,
                parent_mtime,
            });
            if is_dir { stack.push((path, mtime)); }
        }
    }
    let mut index = Index { entries };
    index.sort();
    Ok(index)
}
