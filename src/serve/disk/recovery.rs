#![allow(unused_imports)]
use super::*;
#[cfg(windows)]
use crate::scan::volume::disk_groups;
use crate::scan::volume::in_disk_scope;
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
fn catch_up_disk(s:&Shared,file:&Path,key:&str,cfg:&Config,mut saved:index::snapshot::Checkpoint,
    base:u64,weight:u64) -> Result<std::path::PathBuf> {
    use platform::usn;
    let mut target=usn::current(key)?;
    let mut file = file.to_owned();
    let start=saved.journals.get(key).map(|p|p.next).unwrap_or(0);
    let dummy=crate::progress::Progress::new();
    let mut pos=saved.journals.remove(key).filter(|_|usn::trackable(&cfg.roots))
        .ok_or_else(||AppError::new("NEED_FULL_RESCAN","没有可用的日志位置"))?;
    loop {
        if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
        let (changes,next)=index::disk::with_directory_lookup(&file,key,|lookup,indexed|
            usn::replay_bounded(key,&cfg.roots,&pos,&dummy,lookup,indexed))??;
        let caught_up=next.next>=target.next;
        if !caught_up && next.next<=pos.next { return Err(AppError::new("NEED_FULL_RESCAN","日志位置无法推进")); }
        let save=next!=pos || index::disk::checkpoint(&file)?.is_none();
        pos=next;
        saved.journals.insert(key.into(),pos.clone());
        s.progress.set_points(base+crate::progress::scaled(pos.next.saturating_sub(start),target.next.saturating_sub(start),weight));
        if save {
            if let Some(next_file) = apply_replay_batch(s, &file, key, cfg, &changes, &saved, base, weight)? {
                file = next_file;
                // The journal may have advanced while the compacted generation was written.
                target = usn::check_retained(key, &pos)?;
                s.progress.set_stage(&format!("追平 {key}:"));
                s.progress.set_points(base + crate::progress::scaled(pos.next.saturating_sub(start), target.next.saturating_sub(start), weight));
            }
        }
        if pos.next >= target.next { return Ok(file); }
    }
}

/// 合并已提交的 SQLite 增量，再重试同一批日志与断点。
#[cfg(windows)]
pub(crate) fn apply_replay_batch(
    s: &Shared, file: &Path, key: &str, cfg: &Config, changes: &[Change],
    checkpoint: &index::snapshot::Checkpoint, base: u64, weight: u64,
) -> Result<Option<std::path::PathBuf>> {
    let worker = s.disk.as_ref().unwrap();
    let _write = worker.writes.lock().map_err(|_| AppError::new("DISK_INDEX", "写入锁不可用"))?;
    match disk_update_records(file, cfg, changes, Some(checkpoint)) {
        Ok(()) => return Ok(None),
        Err(e) if e.code == index::disk::DELTA_LIMIT_CODE => {},
        Err(e) => return Err(e),
    }

    // The collector keeps receiving events while this lock is held. Queries only
    // read the published generation and never take the writer lock.
    let active = worker.active()?.get(key).is_some_and(|path| path == file);
    let label = format!("合并 {key}: 增量");
    let progress = index::disk::RebuildProgress { progress: &s.progress, label: &label, base, weight };
    let report = Some((&progress, s.stop.as_ref()));
    let compacted = index::disk::compact_reported(file, &worker.allocate(), report)?;
    let finished = match disk_update_records(&compacted.file, cfg, changes, Some(checkpoint)) {
        Ok(()) => compacted.file,
        Err(e) if e.code == index::disk::DELTA_LIMIT_CODE => {
            // A single directory removal can exceed the entire overlay budget. Apply
            // it without a row limit to the private copy, then fold it before publishing.
            let (puts, removes) = collect_disk_updates(cfg, changes)?;
            index::disk::apply_unbounded(&compacted.file, puts, removes, checkpoint)?;
            index::disk::compact_reported(&compacted.file, &worker.allocate(), report)?.file
        }
        Err(e) => return Err(e),
    };
    if s.stop.load(Ordering::Acquire) { return Err(AppError::new("DISK_INDEX", "后台已停止")); }
    if active { publish_disk(s, key, &finished, cfg)?; }
    if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
        eprintln!("preview_compact volume={key}");
    }
    Ok(Some(finished))
}

#[cfg(windows)]
fn repair_existing_disk(
    s: &Shared, worker: &DiskWorker, old: &Path, key: &str, part: &Config, excludes: &[String],
    baseline: &index::snapshot::Checkpoint, progress: &index::disk::RebuildProgress<'_>,
) -> Result<std::path::PathBuf> {
    let timing = std::env::var_os("DISKSEEK_SCAN_TIMING").is_some();
    let scan_started = timing.then(std::time::Instant::now);
    let foreground = part.low_priority.then_some(&worker.foreground_queries);
    let scan = index::disk::scan_mft_for_repair(
        &worker.allocate(), &part.roots, excludes, progress, &s.stop, foreground, old, key, &baseline.journals[key],
    )?;
    if let Some(started) = scan_started {
        eprintln!("mft_repair_scan volume={key} ms={}", started.elapsed().as_millis());
    }
    s.progress.set_indeterminate(&format!("核对 {key}: · 比较现有 SQLite 索引"));
    let compare_started = timing.then(std::time::Instant::now);
    let result = {
        let _write = worker.writes.lock().map_err(|_| AppError::new("DISK_INDEX", "写入锁不可用"))?;
        platform::usn::check_retained(key, &baseline.journals[key])?;
        index::disk::apply_mft_diff(old, &scan, baseline, part.index_extra_fields, || {
            if s.stop.load(Ordering::Acquire) { return Err(AppError::new("DISK_INDEX", "后台已停止")); }
            platform::usn::check_retained(key, &baseline.journals[key]).map(|_| ())
        })
    };
    match result {
        Ok(changed) => {
            if part.index_extra_fields { s.snapshot_extra_fields.store(true, Ordering::Relaxed); }
            if let Some(started) = compare_started {
                eprintln!("mft_repair_compare volume={key} ms={}", started.elapsed().as_millis());
                eprintln!("preview_mft_diff volume={key} changed={changed}");
            }
            Ok(old.to_owned())
        }
        Err(e) if e.code == index::disk::DELTA_LIMIT_CODE => {
            s.progress.set_indeterminate(&format!("合并 {key}: · 写入 MFT 差异"));
            Ok(index::disk::fold_mft_scan(old, &scan, &worker.allocate(), part.index_extra_fields)?.file)
        }
        Err(e) => Err(e),
    }
}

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
    disk.reclaim_generations();
    let revision=disk.revisions.load(Ordering::Acquire);
    s.need_rescan.store(false, Ordering::Release);
    s.fresh.store(false, Ordering::Release);
    s.progress.start("准备磁盘索引");
    s.progress.set_indeterminate("读取分卷索引");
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
                if !paths.contains_key(key) {
                    let restored = restore_disk(s, key, &cfg, part, base, span * 8 / 10);
                    disk.reclaim_generations();
                    restored?;
                }
                s.progress.set_points(base+span*8/10);
            }
            if s.first_index_ready.load(Ordering::Acquire) {
                set_state(s, "catching_up");
            }
        }
        let paths=disk.active()?;
        for (key, file) in &paths {
            let legacy_names = file.with_file_name("names.bin");
            if legacy_names.is_file() {
                s.progress.set_indeterminate(&format!("迁移 {key}: 文件名索引"));
                let result = (|| {
                    let _write = disk.writes.lock().map_err(|_| AppError::new("DISK_INDEX", "写入锁不可用"))?;
                    index::disk::upgrade_names(file, &s.progress)
                })();
                // 已打开旧数据库的查询仍可能需要旧文件。新查询会直接读取 SQLite。
                if result.is_ok() && let Ok(_query) = disk.queries.lock() {
                    let _ = std::fs::remove_file(legacy_names);
                }
            }
        }
        for (idx,(key,part)) in groups.into_iter().enumerate() {
            let (base,span)=span_of(idx as u64);
            if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
            let file=paths.get(&key).cloned();
            let mut previous_volume = None;
            let attempt=(|| {
                let file=file.as_deref().ok_or_else(||AppError::new("NEED_FULL_RESCAN","没有卷索引"))?;
                let saved=index::disk::checkpoint(file)?.ok_or_else(||AppError::new("NEED_FULL_RESCAN","没有卷日志位置"))?;
                if key=="other" {return Err(AppError::new("NEED_FULL_RESCAN","没有 NTFS 日志"));}
                if !saved.matches(&part) {return Err(AppError::new("NEED_FULL_RESCAN","卷扫描范围已变更"));}
                previous_volume = saved.journals.get(&key).map(|position| position.volume_id.clone());
                if s.progress.active(){s.progress.set_stage(&format!("追平 {key}:"));}
                catch_up_disk(s,file,&key,&part,saved,base+span*8/10,span*2/10)
            })();
            if let Err(e)=attempt {
                if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some(){eprintln!("preview_recover volume={key}: {}",e.message);}
                if previous_volume.is_none() || matches!(e.code, "NEED_FULL_RESCAN" | "PERMISSION_DENIED") {
                    recovery.push((key,part,previous_volume,base,span));
                } else {
                    unavailable.push(format!("{key}: {}", e.message));
                }
            }
        }
        disk.reclaim_generations();
        if !recovery.is_empty(){
            s.fresh.store(false,Ordering::Release);
            if !s.progress.active(){s.progress.start("恢复卷索引");}
            set_state(s,"catching_up");
        }
        for (key,part,previous_volume,base,span) in recovery {
            if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
            let old = disk.active()?.remove(&key);
            s.progress.set_points(base);
            if let Ok(mut volumes)=s.degraded_volumes.write(){*volumes=vec![key.clone()];}
            let result=(|| {
                let baseline=index::snapshot::Checkpoint {journals:platform::usn::capture(&part.roots),..index::snapshot::Checkpoint::for_config(&part,0)};
                let mut excludes=part.excludes.clone();
                let home=platform::usn::disk_path(&part.disk_index_path);
                excludes.push(format!("{home}/**"));
                if let Ok(home)=crate::data::root(){excludes.push(format!("{}/**",platform::usn::disk_path(&home.to_string_lossy())));}
                let current_position = baseline.journals.get(&key);
                let can_replay = current_position.is_some();
                let use_mft = part.mft_first && can_replay
                    && part.roots.iter().any(|root| root.trim_end_matches(['/', '\\']).len() == 2);
                let comparable = old.as_deref().filter(|_| use_mft && current_position
                    .is_some_and(|current| previous_volume.as_deref() == Some(current.volume_id.as_str())));
                let label = if comparable.is_some() { format!("核对 {key}:") } else { format!("重建 {key}:") };
                s.progress.set_stage(&label);
                let progress = index::disk::RebuildProgress {
                    progress: &s.progress, label: &label, base, weight: span * 8 / 10,
                };
                let file = if let Some(old) = comparable {
                    repair_existing_disk(s, disk, old, &key, &part, &excludes, &baseline, &progress)?
                } else if use_mft {
                    index::disk::build_mft_reported(&disk.allocate(), &part.roots, &excludes, Some(&progress))
                        .or_else(|_| index::disk::build_walk_reported(&disk.allocate(), &part.roots, &excludes, Some(&progress)))?.file
                } else {
                    index::disk::build_walk_reported(&disk.allocate(), &part.roots, &excludes, Some(&progress))?.file
                };
                s.progress.set_stage(&format!("{label} · 补齐扫描期间的变更"));
                s.progress.set_points(base+span*8/10);
                let replay_started = (comparable.is_some() && std::env::var_os("DISKSEEK_SCAN_TIMING").is_some())
                    .then(std::time::Instant::now);
                let caught=if !can_replay {
                    index::disk::apply(&file,std::iter::empty(),std::iter::empty(),Some(&baseline))?;
                    Err(AppError::new("NEED_FULL_RESCAN","没有可用于校验扫描期间变更的日志"))
                } else {catch_up_disk(s,&file,&key,&part,baseline,base+span*8/10,span*2/10)};
                if let Some(started) = replay_started {
                    eprintln!("mft_repair_replay volume={key} ms={} ok={}", started.elapsed().as_millis(), caught.is_ok());
                }
                let _write=disk.writes.lock().map_err(|_|AppError::new("DISK_INDEX","写入锁不可用"))?;
                if s.stop.load(Ordering::Acquire) {return Err(AppError::new("DISK_INDEX","后台已停止"));}
                // 标准用户和非 NTFS 卷仍可发布完整目录扫描，状态保留降级原因。
                let latest = caught.as_deref().unwrap_or(&file);
                if (old.is_none() || caught.is_ok() || !can_replay)
                    && disk.active()?.get(&key).is_none_or(|active| active != latest)
                {
                    publish_disk(s,&key,latest,&part)?;
                }
                if caught.is_ok(){s.completed_reconciles.fetch_add(1,Ordering::Relaxed);}
                caught.map(|_| ())
            })();
            disk.reclaim_generations();
            if let Err(e) = result {
                if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
                    eprintln!("preview_rebuild_failed volume={key}: {}", e.message);
                }
                unavailable.push(format!("{key}: {}", e.message));
            }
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
            set_state(s, if s.first_index_ready.load(Ordering::Acquire) { "ready" } else { "failed" });
            s.fresh.store(fresh,Ordering::Release);
            if fresh { s.progress.finish(); } else { s.progress.fail(); }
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

