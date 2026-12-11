use super::{disk_update_records, publish_disk, restore_disk};
use crate::changes;
use crate::error::{AppError, Result};
use crate::index::{disk, snapshot::Checkpoint};
use crate::serve::{Shared, now, set_state};
use std::sync::atomic::Ordering;

/// 装载已持久化的 SQLite 索引并流式对账，旧代在候选提交前继续服务。
/// # Errors
/// 无法扫描目录、重放变更或发布新代时返回对应错误。
pub(crate) fn reconcile_disk(s: &Shared, reuse: bool) -> Result<()> {
    let _scan = s.scan_lock.lock().map_err(|_| AppError::new("DISK_INDEX", "对账锁不可用"))?;
    let cfg = s.cfg.read().map_err(|_| AppError::new("DISK_INDEX", "配置读不了"))?.clone();
    let worker = s.disk.as_ref().unwrap();
    worker.reclaim_generations();
    let revision = worker.revisions.load(Ordering::Acquire);
    s.need_rescan.store(false, Ordering::Release);
    s.fresh.store(false, Ordering::Release);
    s.progress.start("对账 SQLite 索引");

    let result = (|| {
        if reuse && !worker.active()?.contains_key("other") {
            restore_disk(s, "other", &cfg, &cfg, 0, 2_000)?;
        }
        set_state(s, if s.first_index_ready.load(Ordering::Acquire) { "catching_up" } else { "building" });
        s.progress.set_stage("流式扫描目录");
        let mut excludes = cfg.excludes.clone();
        for path in [&cfg.disk_index_path, &cfg.state_dir] {
            excludes.push(format!("{path}/**"));
        }
        if let Ok(path) = crate::data::root() {
            excludes.push(format!("{}/**", path.display()));
        }

        // 采集器继续接收事件。候选发布后，排队的事件才会写入当前代。
        let _write = worker.writes.lock().map_err(|_| AppError::new("DISK_INDEX", "写入锁不可用"))?;
        let before = changes::last_seq(&cfg.service_record_path);
        let progress = disk::RebuildProgress { progress: &s.progress, label: "更新索引", base: 2_000, weight: 7_000 };
        let candidate = disk::build_walk_reported(&worker.allocate(), &cfg.roots, &excludes, Some(&progress))?;
        s.progress.set_indeterminate("补齐扫描期间的变更");
        let (records, watermark) = changes::load_since(&cfg.service_record_path, before)?;
        let checkpoint = Checkpoint::for_config(&cfg, watermark);
        disk_update_records(&candidate.file, &cfg, &records, Some(&checkpoint))?;
        if s.stop.load(Ordering::Acquire) {
            return Err(AppError::new("DISK_INDEX", "后台已停止"));
        }
        publish_disk(s, "other", &candidate.file, &cfg)
    })();

    worker.reclaim_generations();
    match result {
        Ok(()) => {
            if let Ok(mut degraded) = s.degraded.write() { *degraded = None; }
            s.last_reconcile.store(now(), Ordering::Release);
            s.completed_reconciles.fetch_add(1, Ordering::Relaxed);
            s.fresh.store(true, Ordering::Release);
            if worker.revisions.load(Ordering::Acquire) != revision {
                s.need_rescan.store(true, Ordering::Release);
            }
            s.progress.finish();
            set_state(s, "ready");
            Ok(())
        }
        Err(error) => {
            if let Ok(mut degraded) = s.degraded.write() { *degraded = Some(error.message.clone()); }
            s.progress.fail();
            set_state(s, if s.first_index_ready.load(Ordering::Acquire) { "ready" } else { "failed" });
            Err(error)
        }
    }
}
