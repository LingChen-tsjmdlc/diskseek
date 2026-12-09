#![allow(unused_imports)]
use super::*;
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
/// 把变更流水重放到内存索引。
pub(crate) fn replay_into(idx: &mut Index, record_path: &str, seq_before: u64,
               excludes: &[String], roots: &[String]) -> Result<(u64, bool)> {
    let (latest, incomplete) = if record_path.is_empty() {
        (seq_before, false)
    } else {
        let (records, latest) = changes::load_since(record_path, seq_before)?;
        (latest, changes::apply(idx, &records, excludes)?)
    };
    // 扫描要几分钟，换表前重列每个根目录这一层，把扫描期间新建的文件按磁盘现状补回来。
    for root in roots {
        if let Ok(fresh) = crate::reconcile::list_dir(root, excludes) {
            idx.replace_dir(root, fresh);
        }
    }
    Ok((latest, incomplete))
}

/// 把断点写入索引快照。
pub(crate) fn save_checkpoint(s: &Shared, cfg: &Config, idx: &Index, extra: bool,
                   checkpoint: &index::snapshot::Checkpoint) -> Result<()> {
    let mut next = s.next_snapshot_slot.lock().map_err(|_| AppError::new("INTERNAL", "快照写入锁不可用"))?;
    let slot = index::snapshot::save_to(Path::new(&cfg.snapshot_path), idx, extra, checkpoint, *next)?;
    *next = Some(if slot == "a" { "b" } else { "a" });
    Ok(())
}

#[cfg(windows)]
/// 保存运行中断点而不重写整个快照。
/// # Errors
/// 对账或快照保存失败时返回对应错误码。
pub(crate) fn save_live_checkpoint(s: &Shared, cfg: &Config, extra: bool, checkpoint: &index::snapshot::Checkpoint) -> Result<()> {
    let mut next = s.next_snapshot_slot.lock().map_err(|_| AppError::new("INTERNAL", "快照写入锁不可用"))?;
    let bytes = {
        let index = s.index.read().map_err(|_| AppError::new("INTERNAL", "索引读不了"))?;
        index::snapshot::encode_checkpoint(&index, extra, checkpoint)?
    };
    let slot = index::snapshot::save_encoded(Path::new(&cfg.snapshot_path), &bytes, *next)?;
    *next = Some(if slot == "a" { "b" } else { "a" });
    Ok(())
}

/// 执行一次全量对账并发布结果。
/// # Errors
/// 对账或快照保存失败时返回对应错误码。
pub(crate) fn do_reconcile(s: &Shared) -> Result<()> {
    #[cfg(windows)]
    if s.disk.is_some() { return reconcile_disk(s, false); }
    let _scan = s.scan_lock.lock().map_err(|_| AppError::new("INTERNAL", "对账锁不可用"))?;
    // Keep strict search stale until an entire repair has been published.
    s.fresh.store(false, Ordering::Release);
    s.need_rescan.store(false, Ordering::Release);
    let cfg = s.cfg.read().map_err(|_| AppError::new("INTERNAL", "配置读不了"))?.clone();
    if !s.first_index_ready.load(Ordering::Acquire) { set_state(s, "building"); }
    let result: Result<()> = (|| {
        let seq_before = {
            let _record = s.record_lock.lock().map_err(|_| AppError::new("INTERNAL", "变更流水锁不可用"))?;
            changes::last_seq(&cfg.service_record_path)
        };
        let mut checkpoint = index::snapshot::Checkpoint::for_config(&cfg, seq_before);
        #[cfg(windows)]
        { checkpoint.journals = platform::usn::capture(&cfg.roots); }
        let t0 = std::time::Instant::now();
        let out = crate::reconcile::full_scan(&cfg.roots, &cfg.excludes, cfg.mft_first,
            Some(&s.progress), cfg.low_priority)?;
        let scan_ms = t0.elapsed().as_millis();
        let mut idx = out.index;
        s.progress.set_stage("补齐扫描期间的变化");
        let t_replay = std::time::Instant::now();
        let (saved_seq, incomplete) = {
            let _record = s.record_lock.lock().map_err(|_| AppError::new("INTERNAL", "变更流水锁不可用"))?;
            replay_into(&mut idx, &cfg.service_record_path, seq_before, &cfg.excludes, &cfg.roots)?
        };
        if incomplete { request_reconcile(s); }
        let replay_ms = t_replay.elapsed().as_millis();
        s.progress.set_stage("写索引快照");
        let t_save = std::time::Instant::now();
        checkpoint.watermark = saved_seq;
        save_checkpoint(s, &cfg, &idx, cfg.index_extra_fields, &checkpoint)?;
        let save_ms = t_save.elapsed().as_millis();
        s.progress.set_stage("发布索引");
        let entries_len = idx.entries.len();
        {
            let _record = s.record_lock.lock().map_err(|_| AppError::new("INTERNAL", "变更流水锁不可用"))?;
            let (records, _) = changes::load_since(&cfg.service_record_path, saved_seq)?;
            if changes::apply(&mut idx, &records, &cfg.excludes)? {
                request_reconcile(s);
            }
            let mut cur = s.index.write().map_err(|_| AppError::new("INTERNAL", "索引写不了"))?;
            *cur = idx;
            s.snapshot_extra_fields.store(cfg.index_extra_fields, Ordering::Relaxed);
        }
        if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
            eprintln!("reconcile_timing_ms entries={entries_len} scan={scan_ms} replay={replay_ms} save_snap={save_ms} total={}", t0.elapsed().as_millis());
        }
        if let Ok(mut g) = s.index_source.write() { *g = out.index_source.into(); }
        if let Ok(mut g) = s.degraded_volumes.write() { *g = out.degraded_volumes; }
        if let Ok(mut g) = s.degraded.write() { *g = out.degraded_reason; }
        s.last_reconcile.store(now(), Ordering::Relaxed);
        // `is_fresh` also checks the pending flag, including gaps reported
        // concurrently with the publication of this completed index.
        s.fresh.store(true, Ordering::Release);
        set_state(s, "ready");
        s.first_index_ready.store(true, Ordering::Release);
        s.completed_reconciles.fetch_add(1, Ordering::Relaxed);
        s.progress.finish();
        Ok(())
    })();
    if let Err(e) = &result {
        s.fresh.store(false, Ordering::Relaxed);
        if let Ok(mut g) = s.degraded.write() { *g = Some(e.message.clone()); }
        s.progress.fail();
        set_state(s, "failed");
    }
    result
}

/// 按停止信号可中断地等待若干秒。
pub(crate) fn wait_secs(s: &Shared, n: u64) -> bool {
    for _ in 0..n.max(1) {
        if s.stop.load(Ordering::Relaxed) { return true; }
        thread::sleep(Duration::from_secs(1));
    }
    false
}

// Windows 的整盘对账可能要几分钟。如果对账期间又丢通知，给机器留出
// 恢复时间，而不是每次写完快照就立即重新扫盘；正常周期仍按配置执行。
#[cfg(windows)]
/// 按连续丢失次数计算对账退避间隔。
pub(crate) fn rescan_delay_secs(interval: u64, consecutive_loss: u32) -> u64 {
    30_u64.saturating_mul(1 << consecutive_loss.min(4)).min(interval.max(1))
}

// 后台对账循环。skip_first 为真表示启动时已发布可查的快照，不再立即做整盘对账。
/// 后台定时对账循环。
pub(crate) fn reconcile_loop(s: Shared, skip_first: bool) {
    if s.cfg.read().map(|c| c.low_priority).unwrap_or(false) {
        s.reconcile_low_priority.store(platform::lower_background_priority(), Ordering::Relaxed);
    }
    let mut first = true;
    #[cfg(windows)]
    let mut consecutive_loss = 0_u32;
    loop {
        if s.stop.load(Ordering::Relaxed) { return; }
        if !(first && skip_first) {
            let _ = do_reconcile(&s);
            #[cfg(windows)]
            {
                consecutive_loss = if s.need_rescan.load(Ordering::Acquire) {
                    consecutive_loss.saturating_add(1)
                } else { 0 };
            }
        }
        first = false;
        let interval = s.cfg.read()
            .map(|c| c.reconcile_interval_secs.max(1))
            .unwrap_or(300);
        #[cfg(windows)]
        let delay = rescan_delay_secs(interval, consecutive_loss);
        #[cfg(not(windows))]
        let delay = 1;
        for waited in 0..interval {
            if s.stop.load(Ordering::Relaxed) { return; }
            if waited >= delay && s.need_rescan.load(Ordering::Acquire) { break; }
            thread::sleep(Duration::from_secs(1));
        }
    }
}


/// 把一批原生事件应用到内存索引。
pub(crate) fn apply_events(s: &Shared, events: Vec<FsEvent>) {
    let (excludes, roots) = s.cfg.read()
        .map(|c| (c.excludes.clone(), c.roots.clone()))
        .unwrap_or_default();
    let mut need_full = false;
    let mut deletes = Vec::new();
    let mut pending: std::collections::HashMap<String, Vec<Entry>> = std::collections::HashMap::new();
    for ev in events {
        let dirty_dirs: Vec<String> = match ev {
            FsEvent::Dirty(p) => vec![p.to_string_lossy().replace('\\', "/")],
            FsEvent::Created(p) | FsEvent::Modified(p) => {
                vec![parent_of(&p.to_string_lossy().replace('\\', "/"))]
            }
            FsEvent::Renamed { from, to } => {
                let old = parent_of(&from.to_string_lossy().replace('\\', "/"));
                let new = parent_of(&to.to_string_lossy().replace('\\', "/"));
                if old == new { vec![new] } else { vec![old, new] }
            }
            FsEvent::Deleted(p) => {
                let d = p.to_string_lossy().replace('\\', "/");
                deletes.push(index::dir_key(&d).into_owned());
                vec![parent_of(&d)]
            }
            FsEvent::NeedFullRescan => {
                s.event_overflows.fetch_add(1, Ordering::Relaxed);
                request_reconcile(s);
                if need_full { Vec::new() } else { need_full = true; roots.clone() }
            }
        };
        for dir in dirty_dirs {
            if crate::reconcile::excluded_path(&dir, &excludes) { continue; }
            if pending.contains_key(&dir) { continue; }
            match crate::reconcile::list_dir(&dir, &excludes) {
                Ok(fresh) => { pending.insert(dir, fresh); }
                Err(_) if !Path::new(&dir).exists() => {},
                Err(_) => need_full = true,
            }
        }
    }
    if !pending.is_empty() || !deletes.is_empty() {
        if let Ok(mut idx) = s.index.write() {
            idx.apply_updates(&deletes, pending.into_iter().collect(), Vec::new());
        }
    }
    if need_full { request_reconcile(s); }
}

/// 把事件写入变更流水并更新统计。
pub(crate) fn record_events(s: &Shared, events: &[FsEvent]) {
    let mut seen = std::collections::HashSet::new();
    let records: Vec<Change> = events.iter()
        .flat_map(changes::from_event)
        .filter(|c| seen.insert(c.clone()))
        .collect();
    if records.is_empty() { return; }
    let path = s.cfg.read().map(|c| c.service_record_path.clone()).unwrap_or_default();
    if path.is_empty() { return; }
    if let Ok(_record) = s.record_lock.lock() {
        if changes::append(&path, &records).is_err() {
            request_reconcile(s);
        }
    }
}

/// 轮询采集器并应用变更。
pub(crate) fn collect_loop(s: Shared, roots: Vec<String>, excludes: Vec<String>,
                mut primary: Option<Box<dyn NativeCollector>>) {
    if s.cfg.read().map(|c| c.low_priority).unwrap_or(false) {
        s.collector_low_priority.store(platform::lower_background_priority(), Ordering::Relaxed);
    }
    let mut fallback = Collector::new(roots, excludes);
    loop {
        if s.stop.load(Ordering::Relaxed) { return; }
        if let Some(c) = primary.as_mut() {
            match c.poll() {
                Ok(events) if !events.is_empty() => {
                    record_events(&s, &events);
                    apply_events(&s, events);
                }
                Ok(_) => {}
                Err(_) => request_reconcile(&s),
            }
            if let Some(reason) = c.degraded_reason() {
                if let Ok(mut g) = s.degraded.write() { *g = Some(reason); }
                if let Ok(mut g) = s.collector_mode.write() { *g = "目录快检（原生监听中断）".into(); }
                request_reconcile(&s);
                primary = None;
            }
            for _ in 0..5 {
                if s.stop.load(Ordering::Relaxed) { return; }
                thread::sleep(Duration::from_millis(40));
            }
        } else {
            match fallback.poll() {
                Ok(events) if !events.is_empty() => {
                    record_events(&s, &events);
                    apply_events(&s, events);
                }
                Ok(_) => {}
                Err(_) => request_reconcile(&s),
            }
            let interval = s.cfg.read()
                .map(|c| c.poll_interval_secs.max(1))
                .unwrap_or(2);
            if wait_secs(&s, interval) { return; }
        }
    }
}

#[cfg(test)]
#[cfg(windows)]
/// 在 Windows 上按日志追平扫描期间的变更。
pub(crate) fn catch_up_windows(cfg: &Config, progress: &crate::progress::Progress, mut initial: Index,
                    saved: &index::snapshot::Checkpoint) -> (crate::reconcile::ScanOutcome, index::snapshot::Checkpoint, bool) {
    let (mut out, checkpoint, complete, update) = prepare_windows_catchup(cfg, progress, saved);
    update.apply(&mut initial);
    out.index = initial;
    (out, checkpoint, complete)
}

#[cfg(windows)]
/// 准备 Windows 日志追平所需的检查点。
pub(crate) fn prepare_windows_catchup(cfg: &Config, progress: &crate::progress::Progress,
                          saved: &index::snapshot::Checkpoint)
    -> (crate::reconcile::ScanOutcome, index::snapshot::Checkpoint, bool, changes::Prepared) {
    use platform::usn;
    let groups = usn::group_roots(&cfg.roots);
    let mut combined = changes::Prepared::default();
    // Windows 启动靠卷日志补变更，不依赖实时监听流水。
    let mut checkpoint = index::snapshot::Checkpoint::for_config(cfg, 0);
    let mut outcome = crate::reconcile::ScanOutcome { index: Index { entries: Vec::new() },
        index_source: "快照 + 分卷增量重放", degraded_volumes: Vec::new(), degraded_reason: None };
    let count = groups.len() as u64;
    let usable = 10_000 - crate::progress::WEIGHT_SAVE;
    let mut reasons = Vec::new();
    let mut complete = true;
    for (i, (drive, roots)) in groups.into_iter().enumerate() {
        let base = i as u64 * usable / count;
        let end = (i as u64 + 1) * usable / count;
        let label = drive.as_deref().map(|d| format!("{d}:")).unwrap_or_else(|| "非本地盘符目录".into());
        let replayed = (|| {
            let disk = drive.as_deref().ok_or_else(|| AppError::new("NEED_FULL_RESCAN", "没有本地盘符"))?;
            let previous = saved.journals.get(disk)
                .ok_or_else(|| AppError::new("NEED_FULL_RESCAN", "没有这个卷的日志位置"))?;
            if !usn::trackable(&roots) {
                return Err(AppError::new("NEED_FULL_RESCAN", "索引根目录找不到，或实际位置与配置不同"));
            }
            progress.set_stage(&format!("回放 {label} 的变更"));
            let replay_weight = (end - base) / 5;
            let started = std::time::Instant::now();
            let (records, pos) = usn::replay(disk, &roots, previous, progress, base, replay_weight)?;
            let replay_ms = started.elapsed().as_millis();
            let apply = std::time::Instant::now();
            progress.set_points(base + replay_weight);
            progress.set_stage(&format!("应用 {label} 的变更"));
            let (prepared, incomplete) = changes::prepare(&records, &cfg.excludes);
            if incomplete { return Err(AppError::new("NEED_FULL_RESCAN", "无法应用全部变更")); }
            if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
                eprintln!("volume_startup_timing_ms drive={disk} mode=replay records={} replay={replay_ms} prepare={}", records.len(), apply.elapsed().as_millis());
            }
            Ok((pos, prepared))
        })();
        match replayed {
            Ok((pos, prepared)) => {
                checkpoint.journals.insert(drive.clone().unwrap(), pos);
                combined.merge(prepared);
            }
            Err(e) => {
                outcome.index_source = "快照 + 分卷增量重放 / 局部重建";
                progress.set_stage(&format!("重扫 {label} 配置的目录"));
                let scan_base = progress.points().clamp(base, end);
                let baseline = drive.as_deref().filter(|_| usn::trackable(&roots)).and_then(|d| usn::current(d).ok());
                outcome.degraded_volumes.push(label.clone());
                // 清掉这个扫描范围的旧子树，其他卷的条目不动。
                combined.removes.extend(roots.iter().map(|r| index::dir_key(r).into_owned()));
                match crate::reconcile::full_scan_range(&roots, &cfg.excludes, cfg.mft_first, Some(progress),
                    cfg.low_priority, scan_base, end - scan_base) {
                    Ok(scan) => {
                        combined.trees.extend(scan.index.entries);
                        if let (Some(drive), Some(pos)) = (drive, baseline) { checkpoint.journals.insert(drive, pos); }
                        if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
                            eprintln!("volume_startup drive={label} mode=rescan reason={}", e.message);
                        }
                        reasons.push(format!("{label} 本次重扫：{}", e.message));
                        if let Some(reason) = scan.degraded_reason { reasons.push(reason); }
                    }
                    Err(error) => {
                        complete = false;
                        reasons.push(format!("{label} 暂不可用：{}", error.message));
                        // 不发布不可读取范围的旧条目。
                    }
                }
            }
        }
        progress.set_points(end);
    }
    if !reasons.is_empty() { outcome.degraded_reason = Some(reasons.join("；")); }
    (outcome, checkpoint, complete, combined)
}

#[cfg(windows)]
/// 启动时装载快照、初始化监听并追平变更。
pub(crate) fn load_startup(s: Shared, cfg: Config) {
    #[cfg(windows)]
    if s.disk.is_some() { return load_disk(s,cfg); }
    let started = std::time::Instant::now();
    let Ok(startup_lock) = s.scan_lock.lock() else { return; };
    s.progress.start("初始化变更监听");
    let primary = cfg.native_collector.then(|| platform::create(&cfg));
    #[allow(unused_mut)]
    let (mut collector, collector_note, mode) = match primary {
        Some(Ok(c)) => match c.degraded_reason() {
            Some(note) => (None, Some(note), "目录快检（原生监听未就绪）"),
            None => { let name = c.name(); (Some(c), None, name) }
        },
        Some(Err(e)) => (None, Some(e.message), "目录快检（原生监听未就绪）"),
        None => (None, None, "目录快检（配置关闭原生监听）"),
    };
    if let Ok(mut current) = s.collector_mode.write() { *current = mode.into(); }
    s.progress.set_stage("读取索引快照");
    #[allow(unused_mut)]
    let mut caught_up = false;
    #[allow(unused_mut)]
    let mut skip_first_reconcile = false;
    #[allow(unused_mut)]
    let mut collector_started = false;
    if let Ok(loaded) = index::snapshot::load_with_checkpoint(Path::new(&cfg.snapshot_path)) {
        if let Ok(mut next) = s.next_snapshot_slot.lock() { *next = Some(loaded.next_slot()); }
        if let Some(saved) = loaded.checkpoint.filter(|c| c.matches(&cfg)) {
            s.snapshot_extra_fields.store(loaded.extra_fields, Ordering::Relaxed);
            s.last_reconcile.store(loaded.at, Ordering::Relaxed);
            #[cfg(windows)]
            {
                let Ok(mut cur) = s.index.write() else { return; };
                *cur = loaded.index;
                s.startup_snapshot_at.store(loaded.at, Ordering::Relaxed);
                drop(cur);
                set_state(&s, "catching_up");
                s.first_index_ready.store(true, Ordering::Release);
                let timing = std::env::var_os("DISKSEEK_SCAN_TIMING").is_some();
                if timing { eprintln!("startup_searchable_ms={}", started.elapsed().as_millis()); }

                let (out, checkpoint, complete, mut update) = prepare_windows_catchup(&cfg, &s.progress, &saved);
                if complete { update.dirs.extend(startup_root_updates(&s, &cfg)); }
                // 监听先于日志重放启动。发布前接上已排队的实时事件，溢出时绝不宣称已追平。
                let mut complete = complete;
                if let Some(watcher) = collector.as_mut() {
                    match watcher.poll() {
                        Ok(events) => {
                            let overflow = events.iter().any(|e| matches!(e, FsEvent::NeedFullRescan));
                            if overflow { s.event_overflows.fetch_add(1, Ordering::Relaxed); }
                            if complete {
                                let records: Vec<_> = events.iter().flat_map(changes::from_event).collect();
                                // 排队通知可能早于 USN 状态；从磁盘读取目录现状，而不是重放旧数据。
                                let current: Vec<_> = records.into_iter().filter(|c| match c {
                                    Change::Remove(path) => !Path::new(path).exists(),
                                    _ => true,
                                }).collect();
                                let (events, incomplete) = changes::prepare(&current, &cfg.excludes);
                                update.merge(events);
                                if incomplete { complete = false; request_reconcile(&s); }
                            }
                        }
                        Err(_) => { complete = false; request_reconcile(&s); }
                    }
                }
                s.progress.set_stage("合并索引变更");
                let Ok(mut cur) = s.index.write() else { return; };
                update.apply(&mut cur);
                s.startup_snapshot_at.store(0, Ordering::Relaxed);
                if complete { s.last_reconcile.store(now(), Ordering::Relaxed); }
                s.fresh.store(complete, Ordering::Release);
                drop(cur);

                if let Ok(mut source) = s.index_source.write() { *source = out.index_source.into(); }
                if let Ok(mut volumes) = s.degraded_volumes.write() { *volumes = out.degraded_volumes; }
                if let Ok(mut reason) = s.degraded.write() { *reason = out.degraded_reason; }
                set_state(&s, "ready");
                caught_up = complete;
                skip_first_reconcile = true;
                if complete {
                    if timing { eprintln!("startup_fresh_ms={}", started.elapsed().as_millis()); }
                    let worker = s.clone();
                    let (roots, excludes) = (cfg.roots.clone(), cfg.excludes.clone());
                    let live = collector.take();
                    thread::spawn(move || collect_loop(worker, roots, excludes, live));
                    collector_started = true;
                    s.progress.set_stage("后台保存快照");
                    // 编码仅持共享读锁，刷盘时连读锁也不占用。
                    let saved = save_live_checkpoint(&s, &cfg, loaded.extra_fields, &checkpoint);
                    match saved {
                        Ok(()) => s.progress.finish(),
                        Err(e) => {
                            if let Ok(mut reason) = s.degraded.write() {
                                let note = reason.get_or_insert_with(String::new);
                                if !note.is_empty() { note.push_str("；"); }
                                note.push_str(&e.message);
                            }
                            s.progress.fail();
                        }
                    }
                } else { s.progress.fail(); }
            }
            #[cfg(not(windows))]
            {
                let mut idx = loaded.index;
                if let Ok((records, _)) = changes::load_since(&cfg.service_record_path, saved.watermark) {
                    let _ = changes::apply(&mut idx, &records, &cfg.excludes);
                }
                idx.replace_dirs(startup_root_updates(&s, &cfg));
                if let Ok(mut cur) = s.index.write() { *cur = idx; }
                set_state(&s, "ready");
                s.first_index_ready.store(true, Ordering::Release);
            }
        }
    }
    if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
        eprintln!("startup_timing_ms caught_up={caught_up} total={}", started.elapsed().as_millis());
    }
    if let Some(note) = collector_note {
        if let Ok(mut reason) = s.degraded.write() {
            *reason = Some(match reason.take() { Some(old) => format!("{old}；{note}"), None => note });
        }
    }
    drop(startup_lock);
    let bg = s.clone();
    thread::spawn(move || reconcile_loop(bg, skip_first_reconcile));
    if !collector_started {
        thread::spawn(move || collect_loop(s, cfg.roots, cfg.excludes, collector));
    }
}

/// 启动时快速检查各根目录的当前内容。
pub(crate) fn startup_root_updates(s: &Shared, cfg: &Config) -> Vec<(String, Vec<Entry>)> {
    if !cfg.quick_check_on_start { return Vec::new(); }
    let updates: Vec<_> = cfg.roots.iter().filter_map(|root| {
        crate::reconcile::list_dir(root, &cfg.excludes).ok().map(|fresh| (root.clone(), fresh))
    }).collect();
    s.startup_quick_check_roots.store(updates.len() as u64, Ordering::Relaxed);
    updates
}

