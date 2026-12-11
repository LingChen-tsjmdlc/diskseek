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
#[derive(Clone)]
pub struct Shared {
    pub index: Arc<RwLock<Index>>,
    pub cfg: Arc<RwLock<Config>>,
    pub fresh: Arc<AtomicBool>,
    pub state: Arc<RwLock<String>>,
    pub last_reconcile: Arc<AtomicI64>,
    pub(crate) startup_snapshot_at: Arc<AtomicI64>,
    pub stop: Arc<AtomicBool>,
    pub collector_mode: Arc<RwLock<String>>,
    pub degraded: Arc<RwLock<Option<String>>>,
    pub index_source: Arc<RwLock<String>>,
    pub need_rescan: Arc<AtomicBool>,
    pub progress: Arc<crate::progress::Progress>,
    pub degraded_volumes: Arc<RwLock<Vec<String>>>,
    pub(crate) first_index_ready: Arc<AtomicBool>,
    pub(crate) scan_lock: Arc<Mutex<()>>,
    pub(crate) next_snapshot_slot: Arc<Mutex<Option<&'static str>>>,
    pub(crate) reconcile_low_priority: Arc<AtomicBool>,
    pub(crate) collector_low_priority: Arc<AtomicBool>,
    pub(crate) startup_quick_check_roots: Arc<AtomicU64>,
    pub(crate) snapshot_extra_fields: Arc<AtomicBool>,
    pub(crate) event_overflows: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) completed_reconciles: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) record_lock: Arc<Mutex<()>>,
    pub(crate) disk: Option<Arc<DiskWorker>>,
}

pub(crate) struct DiskWorker {
    pub(crate) home: std::path::PathBuf,
    pub(crate) generations: RwLock<std::collections::BTreeMap<String, std::path::PathBuf>>,
    pub(crate) writes: Mutex<()>,
    pub(crate) queries: Mutex<()>,
    #[cfg(windows)]
    pub(crate) foreground_queries: std::sync::atomic::AtomicUsize,
    pub(crate) total: AtomicU64,
    pub(crate) revisions: AtomicU64,
    _lock: std::fs::File,
}

impl DiskWorker {
    /// 持有索引目录的独占锁，直到最后一个工作线程退出。
    pub(crate) fn new(home: std::path::PathBuf, lock: std::fs::File) -> Self {
        Self {
            home,
            generations: Default::default(),
            writes: Default::default(),
            queries: Default::default(),
            #[cfg(windows)]
            foreground_queries: Default::default(),
            total: Default::default(),
            revisions: Default::default(),
            _lock: lock,
        }
    }

    #[cfg(windows)]
    pub(crate) fn start_query(&self) -> impl Drop + '_ {
        struct Active<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for Active<'_> {
            fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Release); }
        }
        self.foreground_queries.fetch_add(1, Ordering::Release);
        Active(&self.foreground_queries)
    }

    /// 生成一个新的索引代号目录。
    pub(crate) fn allocate(&self) -> std::path::PathBuf {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        self.home.join(format!("generation-{}-{}-{}", now(), std::process::id(), NONCE.fetch_add(1,Ordering::Relaxed)))
    }
    /// 返回当前各卷的活跃索引文件。
    /// # Errors
    /// 索引代号或写入锁不可用时返回 `DISK_INDEX`。
    pub(crate) fn active(&self) -> Result<std::collections::BTreeMap<String, std::path::PathBuf>> {
        self.generations.read().map(|p| p.clone()).map_err(|_| AppError::new("DISK_INDEX","磁盘索引不可用"))
    }
    /// 按各分卷真实可见数刷新对象总数。
    pub(crate) fn refresh_count(&self) -> Result<()> {
        let active = self.generations.read()
            .map_err(|_| AppError::new("DISK_INDEX", "磁盘索引不可用"))?;
        let mut count = 0;
        for path in active.values() {
            count += index::disk::DiskIndex::open(path)?.visible_count()?;
        }
        self.total.store(count, Ordering::Relaxed);
        Ok(())
    }
}

/// 返回当前 Unix 秒数。
pub(crate) fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// 更新服务状态文本。
pub(crate) fn set_state(s: &Shared, v: &str) {
    if let Ok(mut g) = s.state.write() { *g = v.to_string(); }
}

// 对账开始时记下流水位置；换表前把这段时间里的变化补回新索引，避免刚进索引的文件被冲掉。
/// 标记需要对账并取消追平标记。
pub(crate) fn request_reconcile(s: &Shared) {
    if let Some(disk)=&s.disk {disk.revisions.fetch_add(1,Ordering::AcqRel);}
    s.need_rescan.store(true, Ordering::Release);
    s.fresh.store(false, Ordering::Release);
}

/// 判断索引是否追平且无需对账。
pub(crate) fn is_fresh(s: &Shared) -> bool {
    s.fresh.load(Ordering::Acquire) && !s.need_rescan.load(Ordering::Acquire)
}

