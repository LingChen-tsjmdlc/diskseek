#![allow(unused_imports)]
use super::*;
use crate::scan::volume::covered_path;
use crate::scan::volume::in_disk_scope;
use crate::changes::disk_event_changes;
use crate::reconcile::EntryRefresh;
use crate::changes::{self, Change};
use crate::collector::Collector;
use crate::config::{self, Config};
use crate::error::{AppError, Result};
use crate::event::FsEvent;
use crate::index::{self, Entry, Index};
use crate::ipc::{self, Conn, Listen};
use crate::json::{self, Json};
use crate::platform::{self, NativeCollector};
use crate::reconcile;
use crate::regex;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
/// 把一批逐文件核对后的变更写入分卷索引。
/// # Errors
/// 增量写入或发布失败时返回 `DISK_INDEX`。
pub(crate) fn disk_update_records(file:&Path, cfg:&Config, records:&[Change], checkpoint:Option<&index::snapshot::Checkpoint>) -> Result<()> {
    let (puts, removes) = collect_disk_updates(cfg, records)?;
    index::disk::apply(file, puts, removes, checkpoint)
}

pub(super) fn collect_disk_updates(cfg: &Config, records: &[Change]) -> Result<(Vec<Entry>, Vec<String>)> {
    let mut puts=Vec::new();
    let mut removes=Vec::new();
    let mut bytes=0usize;
    let mut directories=std::collections::HashSet::new();
    let mut entries=std::collections::HashSet::new();
    let mut trees=std::collections::HashSet::new();
    let own = index::dir_key(&cfg.disk_index_path);
    let owned=|path:&str| {
        let path = index::dir_key(path);
        path==own || path.strip_prefix(own.as_ref()).is_some_and(|tail|tail.starts_with('/'))
    };
    let mut add_entry=|mut e:Entry| -> Result<()> {
        if !cfg.index_extra_fields { e.parent_mtime=0; }
        bytes += e.path.len()+e.name.len()+std::mem::size_of::<Entry>();
        if bytes>32*1024*1024 { return Err(AppError::new("NEED_FULL_RESCAN","变更批次超过内存上限")); }
        if owned(&e.path) { return Ok(()); }
        puts.push(e); Ok(())
    };
    for change in records {
        if match change {
            Change::Remove(p) | Change::RefreshTree(p) | Change::Upsert(p) | Change::RefreshEntry(p) => {
                owned(p) || !in_disk_scope(p, &cfg.roots)
            }
            Change::Rescan => false,
        } { continue; }
        match change {
            Change::Rescan => return Err(AppError::new("NEED_FULL_RESCAN","监听通知不完整")),
            Change::Remove(path) => removes.push(index::dir_key(path).into_owned()),
            Change::RefreshTree(path) => { trees.insert(index::dir_key(path).into_owned()); }
            Change::RefreshEntry(path) => { entries.insert(index::dir_key(path).into_owned()); }
            Change::Upsert(path) => { directories.insert(index::dir_key(path).into_owned()); }
        }
    }
    let mut missing=Vec::new();
    let historic:std::collections::HashSet<_>=removes.iter().map(String::as_str).collect();
    let renamed_away=|path:&str| -> bool {
        if !historic.contains(path) {return false;}
        std::fs::canonicalize(crate::reconcile::directory_path(path)).is_ok_and(|p|platform::index_path(&p.to_string_lossy())!=path)
    };
    for root in &trees {
        if root.rsplit_once('/').is_some_and(|(parent,_)| covered_path(parent,&trees)) {continue;}
        if crate::reconcile::excluded_path(root,&cfg.excludes) || renamed_away(root) {continue;}
        match crate::reconcile::refresh_entry(root,cfg.index_extra_fields)? {
            EntryRefresh::Found(entry) => {
                let dir=entry.is_dir && !crate::reconcile::is_directory_link(Path::new(root));
                add_entry(entry)?;
                if dir { crate::reconcile::walk_stream(std::slice::from_ref(root),&cfg.excludes,&mut add_entry)?; }
            }
            EntryRefresh::Missing => missing.push(root.clone()),
            #[cfg(windows)]
            EntryRefresh::Inaccessible => {},
        }
    }
    for path in entries {
        if covered_path(&path,&trees) || crate::reconcile::excluded_path(&path,&cfg.excludes) || renamed_away(&path) {continue;}
        match crate::reconcile::refresh_entry(&path, cfg.index_extra_fields)? {
            EntryRefresh::Found(entry) => add_entry(entry)?,
            EntryRefresh::Missing => missing.push(path),
            #[cfg(windows)]
            EntryRefresh::Inaccessible => {},
        }
    }
    removes.extend(missing);
    for dir in directories {
        if !crate::reconcile::excluded_path(&dir,&cfg.excludes) {
            match crate::reconcile::list_dir_stream(&dir,&cfg.excludes,&mut add_entry) {
                Ok(()) => {},
                Err(_) if !crate::reconcile::directory_path(&dir).exists() => {},
                Err(e) => return Err(e),
            }
        }
    }
    Ok((puts, removes))
}

/// 发布某一卷的新一代索引。
/// # Errors
/// 增量写入或发布失败时返回 `DISK_INDEX`。
pub(crate) fn publish_disk(s:&Shared,key:&str,source:&Path,cfg:&Config) -> Result<()> {
    let disk=s.disk.as_ref().unwrap();
    let idx=index::disk::DiskIndex::open(source)?;
    idx.visible_count()?;
    let name=source.parent().and_then(Path::file_name).and_then(|p|p.to_str())
        .ok_or_else(||AppError::new("DISK_INDEX","实验索引代号无效"))?;
    use std::io::Write;
    let path=disk.home.join(format!("active-{key}.tmp"));
    let mut output=std::fs::File::create(&path).map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
    output.write_all(name.as_bytes()).and_then(|_|output.sync_all()).map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
    drop(output);
    std::fs::rename(&path,disk.home.join(format!("active-{key}"))).map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
    disk.generations.write().map_err(|_|AppError::new("DISK_INDEX","发布索引失败"))?.insert(key.into(),source.to_owned());
    disk.refresh_count()?;
    s.snapshot_extra_fields.store(cfg.index_extra_fields && idx.extra,Ordering::Relaxed);
    s.last_reconcile.store(now(),Ordering::Release);
    s.first_index_ready.store(true,Ordering::Release);
    Ok(())
}

