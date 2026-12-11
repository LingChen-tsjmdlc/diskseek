use std::path::Path;
use crate::platform;
use crate::error::{AppError, Result};
use crate::event::FsEvent;
use crate::index::Index;
use crate::json::{self, Json};
use crate::reconcile;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Change {
    Upsert(String),
    RefreshEntry(String),
    RefreshTree(String),
    Remove(String),
    Rescan,
}

/// 返回当前 Unix 秒数。
fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// 取路径的父目录。
fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) if i > 0 => path[..i].to_string(),
        _ => path.to_string(),
    }
}

/// 把原生事件转成变更记录。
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

/// 把变更记录转成 JSON。
fn to_json(seq: u64, c: &Change) -> String {
    let (op, path) = match c {
        Change::Upsert(p) => ("upsert", Some(p.as_str())),
        Change::RefreshEntry(p) => ("refresh_entry", Some(p.as_str())),
        Change::RefreshTree(p) => ("refresh_tree", Some(p.as_str())),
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

/// 从 JSON 还原变更记录。
fn from_json(v: &Json) -> std::result::Result<(u64, Change), String> {
    let seq = v.get("seq").and_then(|x| x.as_i64()).unwrap_or(0).max(0) as u64;
    let op = v.get("op").and_then(|x| x.as_str()).unwrap_or("");
    let path = v.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
    match op {
        "upsert" if !path.is_empty() => Ok((seq, Change::Upsert(path))),
        "refresh_entry" if !path.is_empty() => Ok((seq, Change::RefreshEntry(path))),
        "refresh_tree" if !path.is_empty() => Ok((seq, Change::RefreshTree(path))),
        "remove" if !path.is_empty() => Ok((seq, Change::Remove(path))),
        "rescan" => Ok((seq, Change::Rescan)),
        _ => Err("变更记录里这一行不认识".into()),
    }
}

/// 读取变更流水的最后序号。
pub fn last_seq(path: &str) -> u64 {
    let f = match fs::File::open(path) { Ok(f) => f, Err(_) => return 0 };
    let mut last = 0;
    for line in BufReader::new(f).lines().map_while(std::result::Result::ok) {
        if let Ok(v) = json::parse(&line) {
            if let Ok((seq, _)) = from_json(&v) { last = last.max(seq); }
        }
    }
    last
}

/// 追加一批变更到流水。
/// # Errors
/// 变更流水读写失败或需要全量对账时返回错误。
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

/// 按大小轮转变更流水。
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

/// 读取水位之后的变更。
/// # Errors
/// 变更流水读写失败或需要全量对账时返回错误。
pub fn load_since(path: &str, watermark: u64) -> Result<(Vec<Change>, u64)> {
    let f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), watermark)),
        Err(e) => return Err(AppError::new("PERMISSION_DENIED", format!("读不了变更流水：{e}"))),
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

/// 判断路径是否落在任一子树下。
fn under_tree(path: &str, trees: &std::collections::HashSet<std::borrow::Cow<'_, str>>) -> bool {
    let mut path = path;
    loop {
        if trees.contains(path) { return true; }
        let Some((parent, _)) = path.rsplit_once('/') else { return false; };
        path = parent;
    }
}

#[derive(Default)]
pub(crate) struct Prepared {
    pub removes: Vec<String>,
    pub dirs: Vec<(String, Vec<crate::index::Entry>)>,
    pub trees: Vec<crate::index::Entry>,
}

impl Prepared {
    #[cfg(windows)]
    /// 合并两批准备好的更新。
    pub(crate) fn merge(&mut self, other: Self) {
        self.removes.extend(other.removes);
        self.dirs.extend(other.dirs);
        self.trees.extend(other.trees);
    }

    /// 把变更应用到内存索引并返回是否需要全量对账。
    pub(crate) fn apply(self, index: &mut Index) {
        index.apply_updates(&self.removes, self.dirs, self.trees);
    }
}

/// 把变更应用到内存索引并返回是否需要全量对账。
/// # Errors
/// 变更流水读写失败或需要全量对账时返回错误。
pub fn apply(index: &mut Index, changes: &[Change], excludes: &[String]) -> Result<bool> {
    let (prepared, need_full) = prepare(changes, excludes);
    prepared.apply(index);
    Ok(need_full)
}

/// 把变更批量归并为删除、目录更新与子树扫描。
pub(crate) fn prepare(changes: &[Change], excludes: &[String]) -> (Prepared, bool) {
    let mut need_full = false;
    // 重放可能上千条，删除和目录更新都批量归并，避免每条都遍历整份索引。
    let mut updates = std::collections::HashMap::new();
    let trees: std::collections::HashSet<_> = changes.iter().filter_map(|c| {
        if let Change::RefreshTree(path) = c { Some(crate::index::dir_key(path)) } else { None }
    }).collect();
    let mut removes = Vec::new();
    let mut scanned = Vec::new();
    for root in &trees {
        if root.rsplit_once('/').is_some_and(|(parent, _)| under_tree(parent, &trees)) { continue; }
        removes.push(root.to_string());
        if reconcile::excluded_path(root, excludes) { continue; }
        match reconcile::refresh_tree(root, excludes) {
            Ok(entries) => scanned.extend(entries),
            Err(e) => {
                if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
                    eprintln!("refresh_tree_failed path={root:?} error={e}");
                }
                need_full = true;
            }
        }
    }
    for c in changes {
        match c {
            Change::Upsert(path) | Change::RefreshEntry(path) => {
                let dir = if matches!(c, Change::RefreshEntry(_)) {
                    std::borrow::Cow::Owned(crate::index::dir_key(&parent_of(path)).into_owned())
                } else { crate::index::dir_key(path) };
                if updates.contains_key(&dir) || under_tree(&dir, &trees) || reconcile::excluded_path(&dir, excludes) { continue; }
                match reconcile::list_dir(&dir, excludes) {
                    Ok(fresh) => { updates.insert(dir, fresh); }
                    Err(_) if matches!(std::fs::metadata(reconcile::directory_path(&dir)), Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound) => {},
                    Err(e) => {
                        if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
                            eprintln!("refresh_dir_failed path={dir:?} error={e}");
                        }
                        need_full = true;
                    }
                }
            }
            Change::Remove(path) => removes.push(crate::index::dir_key(path).into_owned()),
            Change::RefreshTree(_) => {},
            Change::Rescan => need_full = true,
        }
    }
    (Prepared { removes, dirs: updates.into_iter().map(|(dir, entries)| (dir.into_owned(), entries)).collect(),
        trees: scanned }, need_full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Entry;

    /// 构造测试用条目。
    fn entry(path: &str) -> Entry {
        let p = path.replace('\\', "/");
        let name = p.rsplit('/').next().unwrap_or("").to_owned();
        Entry {
            path: p, name, is_dir: false,
            size: 1, mtime: 1, parent_mtime: 1,
        }
    }

    #[test]
    /// 验证轮转保留最近记录。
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
    /// 验证重扫标记会向上传递。
    fn rescan_flag_propagates() {
        let mut idx = Index { entries: vec![entry("/d/a.txt")] };
        assert!(apply(&mut idx, &[Change::Rescan], &[]).unwrap());
        assert_eq!(idx.entries.len(), 1);
    }

    #[test]
    /// 验证删除会连带子树。
    fn remove_deletes_prefix() {
        let mut idx = Index { entries: vec![entry("/d/sub/a.txt"), entry("/d/b.txt")] };
        assert!(!apply(&mut idx, &[Change::Remove("/d/sub".into())], &[]).unwrap());
        assert_eq!(idx.entries.len(), 1);
        assert_eq!(idx.entries[0].name, "b.txt");
    }

    #[test]
    /// 验证刷新移动子树会替换旧前缀。
    fn refresh_moved_tree_replaces_old_prefix_and_reads_unchanged_children() {
        let base = std::env::temp_dir().join(format!("diskseek-moved-tree-{}", std::process::id()));
        let old = base.join("old");
        let new = base.join("new");
        fs::create_dir_all(old.join("nest")).unwrap();
        fs::create_dir_all(old.join("skip")).unwrap();
        fs::write(old.join("nest/unchanged.txt"), b"x").unwrap();
        fs::write(old.join("skip/ignored.txt"), b"x").unwrap();
        let text = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
        let mut idx = reconcile::walk(&[text(&base)], &[], None).unwrap();
        fs::rename(&old, &new).unwrap();
        let changes = [Change::Remove(text(&old)), Change::Upsert(text(&base)),
            Change::RefreshTree(text(&new)), Change::RefreshTree(text(&new.join("nest")))];
        assert!(!apply(&mut idx, &changes, &[format!("{}/skip/**", text(&new))]).unwrap());
        assert!(idx.entries.iter().any(|e| e.name == "new"));
        assert_eq!(idx.entries.iter().filter(|e| e.name == "unchanged.txt").count(), 1);
        assert!(!idx.entries.iter().any(|e| e.name == "ignored.txt" || e.path.starts_with(&text(&old))));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    /// 验证水位之后可正确重放。
    fn append_and_load_after_watermark() {
        let dir = std::env::temp_dir().join(format!("diskseek-changes-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("records.log");
        let path = path.to_string_lossy().to_string();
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

        let (rest, _) = load_since(&path, 2).unwrap();
        assert_eq!(rest, vec![Change::Rescan]);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    /// 验证事件转变更。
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

/// 把原生事件转成逐文件核对的磁盘索引变更。
// 磁盘索引按文件核对，不再整目录替换，避免大目录反复重扫。
pub(crate) fn disk_event_changes(events:&[FsEvent]) -> Vec<Change> {
    events.iter().flat_map(|event| {
        let norm=|p:&Path| platform::index_path(&p.to_string_lossy());
        match event {
            FsEvent::Renamed {from,to} => {
                let (from,to)=(norm(from),norm(to));
                let mut out=vec![Change::Remove(from.clone()),Change::RefreshEntry(from),Change::RefreshEntry(to.clone())];
                if crate::scan::reconcile::directory_path(&to).is_dir() { out.push(Change::RefreshTree(to)); }
                out
            }
            FsEvent::Created(path) => {
                let path=norm(path);
                let mut out=vec![Change::RefreshEntry(path.clone())];
                if crate::scan::reconcile::directory_path(&path).is_dir() { out.push(Change::RefreshTree(path)); }
                out
            }
            FsEvent::Modified(path) => vec![Change::RefreshEntry(norm(path))],
            FsEvent::Deleted(path) => {
                let path=norm(path);
                vec![Change::Remove(path.clone()),Change::RefreshEntry(path)]
            }
            _ => from_event(event),
        }
    }).collect()
}
