use crate::error::{AppError, Result};
use crate::event::FsEvent;
use crate::index::Index;
use crate::json::{self, Json};
use crate::reconcile;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Upsert(String),
    Remove(String),
    Rescan,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) if i > 0 => path[..i].to_string(),
        _ => path.to_string(),
    }
}

pub fn from_event(ev: &FsEvent) -> Vec<Change> {
    let normalized = |p: &std::path::PathBuf| p.to_string_lossy().replace('\\', "/");
    match ev {
        FsEvent::Dirty(p) => vec![Change::Upsert(normalized(p))],
        FsEvent::Created(p) | FsEvent::Modified(p) => {
            vec![Change::Upsert(parent_of(&normalized(p)))]
        }
        FsEvent::Renamed { from, to } => {
            let old = parent_of(&normalized(from));
            let new = parent_of(&normalized(to));
            if old == new { vec![Change::Upsert(new)] } else { vec![Change::Upsert(old), Change::Upsert(new)] }
        }
        FsEvent::Deleted(p) => vec![Change::Remove(normalized(p))],
        FsEvent::NeedFullRescan => vec![Change::Rescan],
    }
}

fn to_json(seq: u64, c: &Change) -> String {
    let (op, path) = match c {
        Change::Upsert(p) => ("upsert", Some(p.as_str())),
        Change::Remove(p) => ("remove", Some(p.as_str())),
        Change::Rescan => ("rescan", None),
    };
    let mut fields = vec![
        ("seq".to_string(), Json::U(seq)),
        ("at".to_string(), Json::I(now())),
        ("op".to_string(), Json::S(op.into())),
    ];
    if let Some(p) = path {
        fields.push(("path".to_string(), Json::S(p.into())));
    }
    Json::O(fields).text()
}

fn from_json(v: &Json) -> std::result::Result<(u64, Change), String> {
    let seq = v.get("seq").and_then(|x| x.as_i64()).unwrap_or(0).max(0) as u64;
    let op = v.get("op").and_then(|x| x.as_str()).unwrap_or("");
    let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
    match op {
        "upsert" if !path.is_empty() => Ok((seq, Change::Upsert(path))),
        "remove" if !path.is_empty() => Ok((seq, Change::Remove(path))),
        "rescan" => Ok((seq, Change::Rescan)),
        _ => Err("变更记录里这一行不认识".into()),
    }
}

pub fn last_seq(path: &str) -> u64 {
    let f = match fs::File::open(path) { Ok(f) => f, Err(_) => return 0 };
    let mut last = 0;
    for line in BufReader::new(f).lines().map_while(std::result::Result::ok) {
        if let Ok(v) = json::parse(&line) {
            if let Ok((seq, _)) = from_json(&v) { last = seq; }
        }
    }
    last
}

pub fn append(path: &str, records: &[Change]) -> Result<u64> {
    if records.is_empty() {
        return Ok(last_seq(path));
    }
    if fs::metadata(path).map(|m| m.len()).unwrap_or(0) > MAX_BYTES {
        rotate(path)?;
    }
    let mut seq = last_seq(path);
    let existed = fs::metadata(path).is_ok();
    let mut f = OpenOptions::new().create(true).append(true).open(path)
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了变更记录：{}", e)))?;
    let mut batch = Vec::new();
    for c in records {
        seq += 1;
        writeln!(batch, "{}", to_json(seq, c)).unwrap();
    }
    f.write_all(&batch)
        .map_err(|e| AppError::new("INTERNAL", format!("追加变更记录失败：{}", e)))?;
    f.flush().map_err(|e| AppError::new("INTERNAL", format!("刷变更记录失败：{}", e)))?;
    drop(f);
    // 新文件才设权限，高频追加时不重复设。
    if !existed { crate::data::protect_file(path)?; }
    Ok(seq)
}

fn rotate(path: &str) -> Result<()> {
    let seq = last_seq(path);
    // 轮转仍以「需要全量重建」开头，但保留最近一段记录，避免抹掉对账期间刚写入的变化。
    let keep: Vec<String> = fs::File::open(path)
        .map(|f| BufReader::new(f).lines()
            .map_while(std::result::Result::ok)
            .filter(|l| !l.trim().is_empty())
            .collect())
        .unwrap_or_default();
    let tail: Vec<&String> = keep.iter().rev().take(512).rev().collect();
    let mut f = fs::File::create(path)
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("轮转变更记录失败：{}", e)))?;
    writeln!(f, "{}", to_json(seq + 1, &Change::Rescan))
        .map_err(|e| AppError::new("INTERNAL", format!("轮转写入失败：{}", e)))?;
    for line in tail {
        writeln!(f, "{}", line)
            .map_err(|e| AppError::new("INTERNAL", format!("轮转写入失败：{}", e)))?;
    }
    drop(f);
    // 轮转是整份重建，权限跟着重建一次。
    crate::data::protect_file(path)?;
    Ok(())
}

pub fn load_since(path: &str, watermark: u64) -> Result<(Vec<Change>, u64)> {
    let f = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Ok((Vec::new(), watermark)),
    };
    let mut out = Vec::new();
    let mut latest = watermark;
    for (i, line) in BufReader::new(f).lines().enumerate() {
        let line = line.map_err(|e| AppError::new("INTERNAL", format!("读变更记录失败：{}", e)))?;
        if line.trim().is_empty() { continue; }
        let v = json::parse(&line).map_err(|e| {
            AppError::new("SNAPSHOT_CORRUPT", format!("变更记录第 {} 行坏了：{}", i + 1, e))
        })?;
        let (seq, change) = from_json(&v).map_err(|e| {
            AppError::new("SNAPSHOT_CORRUPT", format!("变更记录第 {} 行：{}", i + 1, e))
        })?;
        if seq > watermark {
            out.push(change);
            latest = seq.max(latest);
        }
    }
    Ok((out, latest))
}

pub fn watermark_path(state_dir: &str) -> String {
    format!("{}/watermark", state_dir.trim_end_matches('/'))
}

pub fn read_watermark(state_dir: &str) -> u64 {
    fs::read_to_string(watermark_path(state_dir))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn write_watermark(state_dir: &str, seq: u64) -> Result<()> {
    let path = watermark_path(state_dir);
    fs::write(&path, seq.to_string())
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了水位：{}", e)))?;
    crate::data::protect_file(&path)
}

pub fn apply(index: &mut Index, changes: &[Change], excludes: &[String]) -> Result<bool> {
    let mut need_full = false;
    // 重放可能上千条，按目录去重后一次归并，避免每条都遍历整份索引。
    let mut updates: std::collections::HashMap<String, Vec<crate::index::Entry>> =
        std::collections::HashMap::new();
    for c in changes {
        match c {
            Change::Upsert(dir) => {
                if updates.contains_key(dir) || excludes.iter().any(|p| reconcile::glob_match(p, dir)) { continue; }
                match reconcile::list_dir(dir, excludes) {
                    Ok(fresh) => { updates.insert(dir.clone(), fresh); }
                    Err(_) if !std::path::Path::new(dir).exists() => {},
                    Err(_) => need_full = true,
                }
            }
            Change::Remove(path) => index.remove_prefix(path),
            Change::Rescan => need_full = true,
        }
    }
    if !updates.is_empty() {
        let all: Vec<(String, Vec<crate::index::Entry>)> = updates.into_iter().collect();
        index.replace_dirs(all);
    }
    Ok(need_full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Entry;

    fn entry(path: &str) -> Entry {
        let p = path.replace('\\', "/");
        let (dir, name) = match p.rfind('/') {
            Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
            None => (String::new(), p.clone()),
        };
        Entry {
            path: p, name, dir, is_dir: false, ext: "txt".into(),
            size: 1, mtime: 1, parent_mtime: 1,
        }
    }

    #[test]
    fn rotate_keeps_recent_records() {
        let dir = std::env::temp_dir().join(format!("diskseek-rotate-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("changes.log");
        let _ = fs::remove_file(&path);
        let p = path.to_string_lossy().to_string();
        for i in 0..600 {
            let _ = append(&p, &[Change::Upsert(format!("/d{}", i))]);
        }
        let before = fs::read_to_string(&path).unwrap().lines().count();
        let seq = last_seq(&p);
        rotate(&p).unwrap();
        let (records, _) = load_since(&p, seq - 100).unwrap();
        assert!(records.iter().any(|c| matches!(c, Change::Rescan)));
        assert!(records.len() > 1, "轮转后应保留最近一段记录，实际只有 {}", records.len());
        assert!(before >= 600);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rescan_flag_propagates() {
        let mut idx = Index { entries: vec![entry("/d/a.txt")] };
        assert!(apply(&mut idx, &[Change::Rescan], &[]).unwrap());
        assert_eq!(idx.entries.len(), 1);
    }

    #[test]
    fn remove_deletes_prefix() {
        let mut idx = Index { entries: vec![entry("/d/sub/a.txt"), entry("/d/b.txt")] };
        assert!(!apply(&mut idx, &[Change::Remove("/d/sub".into())], &[]).unwrap());
        assert_eq!(idx.entries.len(), 1);
        assert_eq!(idx.entries[0].name, "b.txt");
    }

    #[test]
    fn append_load_watermark_roundtrip() {
        let dir = std::env::temp_dir().join(format!("diskseek-changes-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("records.log");
        let state = dir.join("state");
        let _ = fs::create_dir_all(&state);
        let path = path.to_string_lossy().to_string();
        let state = state.to_string_lossy().to_string();
        let _ = fs::remove_file(&path);

        assert_eq!(last_seq(&path), 0);
        let seq = append(&path, &[
            Change::Upsert("/d".into()),
            Change::Remove("/d/a.txt".into()),
            Change::Rescan,
        ]).unwrap();
        assert_eq!(seq, 3);
        assert_eq!(last_seq(&path), 3);

        let (all, latest) = load_since(&path, 0).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(latest, 3);
        assert_eq!(all[1], Change::Remove("/d/a.txt".into()));

        write_watermark(&state, 2).unwrap();
        assert_eq!(read_watermark(&state), 2);
        let (rest, _) = load_since(&path, read_watermark(&state)).unwrap();
        assert_eq!(rest, vec![Change::Rescan]);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(watermark_path(&state));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn event_to_change() {
        assert_eq!(
            from_event(&FsEvent::Created(std::path::PathBuf::from("/d/new.txt"))),
            vec![Change::Upsert("/d".into())]
        );
        assert_eq!(
            from_event(&FsEvent::NeedFullRescan),
            vec![Change::Rescan]
        );
        assert_eq!(
            from_event(&FsEvent::Dirty(std::path::PathBuf::from("/d/sub"))),
            vec![Change::Upsert("/d/sub".into())]
        );
        assert_eq!(
            from_event(&FsEvent::Renamed {
                from: std::path::PathBuf::from("/d/a.txt"),
                to: std::path::PathBuf::from("/d/sub/a.txt"),
            }),
            vec![Change::Upsert("/d".into()), Change::Upsert("/d/sub".into())]
        );
    }
}
