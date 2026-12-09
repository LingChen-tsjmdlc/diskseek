use crate::event::FsEvent;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// 给出当前采集时间。
fn stamp(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// 规范化采集到的路径。
fn normalize(p: &str) -> String {
    p.replace('\\', "/")
}

/// 读取各根目录的修改时间。
/// # Errors
/// 根目录状态读取失败时返回错误。
pub fn dir_mtimes(roots: &[String], excludes: &[String]) -> Result<HashMap<String, i64>, String> {
    let mut out = HashMap::new();
    let mut stack: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
    while let Some(dir) = stack.pop() {
        let dir_str = normalize(&dir.to_string_lossy());
        if excludes.iter().any(|p| crate::reconcile::glob_match(p, &dir_str)) {
            continue;
        }
        let meta = match fs::metadata(&dir) { Ok(m) => m, Err(_) => continue };
        out.insert(dir_str, stamp(meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        let rd = match fs::read_dir(&dir) { Ok(x) => x, Err(_) => continue };
        for item in rd.flatten() {
            let path = item.path();
            if item.file_type().is_ok_and(|t| t.is_dir()) && !crate::reconcile::is_directory_link(&path) {
                stack.push(path);
            }
        }
    }
    Ok(out)
}

pub struct Collector {
    roots: Vec<String>,
    excludes: Vec<String>,
    known: HashMap<String, i64>,
    initialized: bool,
    pub max_events: usize,
}

impl Collector {
    /// 创建快速检查采集器。
    pub fn new(roots: Vec<String>, excludes: Vec<String>) -> Self {
        Self {
            roots,
            excludes,
            known: HashMap::new(),
            initialized: false,
            max_events: 1000,
        }
    }

    /// 按目录修改时间产出变更记录。
    /// # Errors
    /// 根目录状态读取失败时返回错误。
    pub fn poll(&mut self) -> Result<Vec<FsEvent>, String> {
        let current = dir_mtimes(&self.roots, &self.excludes)?;
        if !self.initialized {
            self.known = current;
            self.initialized = true;
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        for (path, mtime) in &current {
            match self.known.get(path) {
                None => events.push(FsEvent::Dirty(PathBuf::from(path))),
                Some(&old) if old != *mtime => events.push(FsEvent::Dirty(PathBuf::from(path))),
                _ => {}
            }
        }
        for path in self.known.keys() {
            if !current.contains_key(path) {
                events.push(FsEvent::Deleted(PathBuf::from(path)));
            }
        }
        self.known = current;
        if events.len() > self.max_events {
            return Ok(vec![FsEvent::NeedFullRescan]);
        }
        Ok(events)
    }
}
