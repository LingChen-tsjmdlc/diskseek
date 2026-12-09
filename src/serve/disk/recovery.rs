#![allow(unused_imports)]
use super::*;
use crate::scan::volume::{disk_groups, in_disk_scope};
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
#[cfg(windows)]
/// 按日志位置分批追平某一卷的变更。
pub(crate) fn catch_up_disk(s:&Shared,file:&Path,key:&str,cfg:&Config,mut saved:index::snapshot::Checkpoint,
    base:u64,weight:u64) -> Result<()> {
    use platform::usn;
    let target=usn::current(key)?;
    let disk=s.disk.as_ref().unwrap();
    let start=saved.journals.get(key).map(|p|p.next).unwrap_or(0);
    let end=target.next.max(start);
    let dummy=crate::progress::Progress::new();
    let mut pos=saved.journals.remove(key).filter(|_|usn::trackable(&cfg.roots))
        .ok_or_else(||AppError::new("NEED_FULL_RESCAN","没有可用的日志位置"))?;
    loop {
        if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
        let (changes,next)=index::disk::with_directory_lookup(file,key,|lookup,indexed|
            usn::replay_bounded(key,&cfg.roots,&pos,&dummy,lookup,indexed))??;
        let caught_up=next.next>=target.next;
        if !caught_up && next.next<=pos.next { return Err(AppError::new("NEED_FULL_RESCAN","日志位置无法推进")); }
        let save=next!=pos || index::disk::checkpoint(file)?.is_none();
        pos=next;
        saved.journals.insert(key.into(),pos.clone());
        s.progress.set_points(base+crate::progress::scaled(pos.next.saturating_sub(start),end-start,weight));
        if save {
            let _write=disk.writes.lock().map_err(|_|AppError::new("DISK_INDEX","写入锁不可用"))?;
            disk_update_records(file,cfg,changes,Some(&saved))?;
        }
        if caught_up { return Ok(()); }
    }
}

#[cfg(windows)]
/// 从已有代号或旧快照恢复某一卷索引。
/// # Errors
/// 日志追平失败或需要整卷重建时返回 `NEED_FULL_RESCAN`。
pub(crate) fn restore_disk(s:&Shared,key:&str,all:&Config,part:&Config,base:u64,weight:u64)->Result<Option<std::path::PathBuf>> {
    let disk=s.disk.as_ref().unwrap();
    let marker=std::fs::read_to_string(disk.home.join(format!("active-{key}"))).ok();
    let reusable=marker.filter(|name|name.starts_with("generation-") && name.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-'))
        .map(|name|disk.home.join(name).join("index.sqlite"))
        .filter(|file|index::disk::checkpoint(file).ok().flatten().is_some_and(|p|p.matches(part)));
    let file=if reusable.is_some() {reusable} else {
        let mut slots=["a","b"].map(|k|index::snapshot::slot(Path::new(&all.snapshot_path),k));
        slots.sort_by_key(|f|std::cmp::Reverse(std::fs::metadata(f).and_then(|m|m.modified()).ok()));
        let mut found=None;
        for slot in slots.into_iter().filter(|p|p.is_file()) {
            s.progress.set_stage(&format!("导入 {key}: 快照"));
            let result=index::disk::import_filtered(&slot,&disk.allocate(),|path|in_disk_scope(path,&part.roots),|saved| {
                if !saved.matches(all) && !saved.matches(part) {return None;}
                let mut converted=index::snapshot::Checkpoint::for_config(part,0);
                if let Some(pos)=saved.journals.get(key){converted.journals.insert(key.into(),pos.clone());}
                Some(converted)
            },Some((&s.progress,base,weight)));
            if let Ok(import)=result && index::disk::checkpoint(&import.file)?.is_some() {found=Some(import.file);break;}
        }
        found
    };
    if let Some(file)=&file {
        let _write=disk.writes.lock().map_err(|_|AppError::new("DISK_INDEX","写入锁不可用"))?;
        publish_disk(s,key,file,part)?;
    }
    Ok(file)
}

#[cfg(windows)]
/// 按卷恢复、追平或在必要时重建索引。
/// # Errors
/// 日志追平失败或需要整卷重建时返回 `NEED_FULL_RESCAN`。
pub(crate) fn reconcile_disk(s:&Shared, reuse:bool) -> Result<()> {
    let _scan=s.scan_lock.lock().map_err(|_|AppError::new("DISK_INDEX","对账锁不可用"))?;
    let cfg=s.cfg.read().map_err(|_|AppError::new("DISK_INDEX","配置读不了"))?.clone();
    let disk=s.disk.as_ref().unwrap();
    let revision=disk.revisions.load(Ordering::Acquire);
    let was_dirty=s.need_rescan.swap(false,Ordering::AcqRel);
    let was_fresh=s.fresh.load(Ordering::Acquire);
    if reuse || was_dirty || !was_fresh {s.progress.start("准备磁盘索引");}
    let result:Result<bool>=(|| {
        let groups=disk_groups(&cfg);
        // 每卷占一段万分点：导入八成、日志追平两成，重建时复用整段。
        let count=groups.len().max(1) as u64;
        let span_of=|idx:u64| { let base=idx*10000/count; let end=(idx+1)*10000/count; (base,end-base) };
        let mut recovery=Vec::new();
        let mut unavailable=Vec::new();
        if reuse {
            let paths=disk.active()?;
            for (idx,(key,part)) in groups.iter().enumerate() {
                if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
                let (base,span)=span_of(idx as u64);
                if !paths.contains_key(key) {restore_disk(s,key,&cfg,part,base,span*8/10)?;}
                s.progress.set_points(base+span*8/10);
            }
        }
        let paths=disk.active()?;
        for (idx,(key,part)) in groups.into_iter().enumerate() {
            let (base,span)=span_of(idx as u64);
            if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
            let file=paths.get(&key).cloned();
            let attempt=(|| {
                let file=file.as_deref().ok_or_else(||AppError::new("NEED_FULL_RESCAN","没有卷索引"))?;
                let saved=index::disk::checkpoint(file)?.ok_or_else(||AppError::new("NEED_FULL_RESCAN","没有卷日志位置"))?;
                if key=="other" {return Err(AppError::new("NEED_FULL_RESCAN","没有 NTFS 日志"));}
                if !saved.matches(&part) {return Err(AppError::new("NEED_FULL_RESCAN","卷扫描范围已变更"));}
                if s.progress.active(){s.progress.set_stage(&format!("追平 {key}:"));}
                catch_up_disk(s,file,&key,&part,saved,base+span*8/10,span*2/10)
            })();
            if let Err(e)=attempt {
                if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some(){eprintln!("preview_recover volume={key}: {}",e.message);}
                recovery.push((key,part,file,base,span));
            }
        }
        if !recovery.is_empty(){
            s.fresh.store(false,Ordering::Release);
            if !s.progress.active(){s.progress.start("恢复卷索引");}
            set_state(s,"catching_up");
        }
        for (key,part,old,base,span) in recovery {
            if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
            s.progress.set_stage(&format!("重建 {key}: 索引"));
            s.progress.set_points(base);
            if let Ok(mut volumes)=s.degraded_volumes.write(){*volumes=vec![key.clone()];}
            let result=(|| {
                let baseline=index::snapshot::Checkpoint {journals:platform::usn::capture(&part.roots),..index::snapshot::Checkpoint::for_config(&part,0)};
                let mut excludes=part.excludes.clone();
                let home=platform::usn::disk_path(&part.state_dir);
                excludes.push(format!("{home}/**"));
                if let Ok(home)=crate::data::root(){excludes.push(format!("{}/**",platform::usn::disk_path(&home.to_string_lossy())));}
                let out=index::disk::build_walk(&disk.allocate(),&part.roots,&excludes)?;
                s.progress.set_points(base+span*8/10);
                let caught=if key=="other" {
                    index::disk::apply(&out.file,std::iter::empty(),std::iter::empty(),Some(&baseline))?;
                    Err(AppError::new("NEED_FULL_RESCAN","没有可用于校验扫描期间变更的日志"))
                } else {catch_up_disk(s,&out.file,&key,&part,baseline,base+span*8/10,span*2/10)};
                let _write=disk.writes.lock().map_err(|_|AppError::new("DISK_INDEX","写入锁不可用"))?;
                if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
                if old.is_none() || caught.is_ok() {publish_disk(s,&key,&out.file,&part)?;}
                if caught.is_ok(){s.completed_reconciles.fetch_add(1,Ordering::Relaxed);}
                caught
            })();
            if let Err(e)=result {unavailable.push(format!("{key}: {}",e.message));}
        }
        disk.refresh_count()?;
        if let Ok(mut volumes)=s.degraded_volumes.write(){*volumes=unavailable.clone();}
        if unavailable.is_empty(){s.last_reconcile.store(now(),Ordering::Release);}
        if let Ok(mut note)=s.degraded.write(){*note=(!unavailable.is_empty()).then(||unavailable.join("；"));}
        Ok(unavailable.is_empty())
    })();
    match result {
        Ok(fresh) => {
            if let Ok(mut d)=s.degraded.write() { *d=(!fresh).then(||"缺少完整的磁盘变更日志，结果可能尚未追平".into()); }
            set_state(s,"ready");
            s.fresh.store(fresh,Ordering::Release);
            s.progress.finish();
            if disk.revisions.load(Ordering::Acquire)!=revision {s.need_rescan.store(true,Ordering::Release);}
            Ok(())
        }
        Err(e) => {
            s.fresh.store(false,Ordering::Release);
            if let Ok(mut d)=s.degraded.write() { *d=Some(e.message.clone()); }
            set_state(s,if s.first_index_ready.load(Ordering::Acquire) {"ready"}else{"failed"});
            s.progress.fail();
            Err(e)
        }
    }
}

