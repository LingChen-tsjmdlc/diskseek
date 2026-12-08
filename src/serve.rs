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
    startup_snapshot_at: Arc<AtomicI64>,
    pub stop: Arc<AtomicBool>,
    pub collector_mode: Arc<RwLock<String>>,
    pub degraded: Arc<RwLock<Option<String>>>,
    pub index_source: Arc<RwLock<String>>,
    pub need_rescan: Arc<AtomicBool>,
    pub progress: Arc<crate::progress::Progress>,
    pub degraded_volumes: Arc<RwLock<Vec<String>>>,
    first_index_ready: Arc<AtomicBool>,
    scan_lock: Arc<Mutex<()>>,
    next_snapshot_slot: Arc<Mutex<Option<&'static str>>>,
    reconcile_low_priority: Arc<AtomicBool>,
    collector_low_priority: Arc<AtomicBool>,
    startup_quick_check_roots: Arc<AtomicU64>,
    snapshot_extra_fields: Arc<AtomicBool>,
    event_overflows: Arc<std::sync::atomic::AtomicU64>,
    completed_reconciles: Arc<std::sync::atomic::AtomicU64>,
    record_lock: Arc<Mutex<()>>,
    #[cfg(windows)]
    disk: Option<Arc<DiskWorker>>,
}

#[cfg(windows)]
struct DiskWorker {
    home: std::path::PathBuf,
    generations: RwLock<std::collections::BTreeMap<String, std::path::PathBuf>>,
    writes: Mutex<()>,
    queries: Mutex<()>,
    total: AtomicU64,
    revisions: AtomicU64,
}

#[cfg(windows)]
impl DiskWorker {
    fn allocate(&self) -> std::path::PathBuf {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        self.home.join(format!("generation-{}-{}-{}", now(), std::process::id(), NONCE.fetch_add(1,Ordering::Relaxed)))
    }
    fn active(&self) -> Result<std::collections::BTreeMap<String, std::path::PathBuf>> {
        self.generations.read().map(|p| p.clone()).map_err(|_| AppError::new("DISK_INDEX","磁盘索引不可用"))
    }
    fn refresh_count(&self) -> Result<()> {
        let mut count=0;
        for path in self.active()?.values() {count+=index::disk::DiskIndex::open(path)?.visible_count()?;}
        self.total.store(count,Ordering::Relaxed);
        Ok(())
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn set_state(s: &Shared, v: &str) {
    if let Ok(mut g) = s.state.write() { *g = v.to_string(); }
}

// 对账开始时记下流水位置；换表前把这段时间里的变化补回新索引，避免刚进索引的文件被冲掉。
// 返回追平到的序号以及是否还有无法补齐的变化。
fn replay_into(idx: &mut Index, record_path: &str, seq_before: u64,
               excludes: &[String], roots: &[String]) -> Result<(u64, bool)> {
    let (latest, incomplete) = if record_path.is_empty() {
        (seq_before, false)
    } else {
        let (records, latest) = changes::load_since(record_path, seq_before)?;
        (latest, changes::apply(idx, &records, excludes)?)
    };
    // 扫描要几分钟，换表前重列每个根目录这一层，把扫描期间新建的文件按磁盘现状补回来。
    for root in roots {
        if let Ok(fresh) = reconcile::list_dir(root, excludes) {
            idx.replace_dir(root, fresh);
        }
    }
    Ok((latest, incomplete))
}

fn save_checkpoint(s: &Shared, cfg: &Config, idx: &Index, extra: bool,
                   checkpoint: &index::snapshot::Checkpoint) -> Result<()> {
    let mut next = s.next_snapshot_slot.lock().map_err(|_| AppError::new("INTERNAL", "快照写入锁不可用"))?;
    let slot = index::snapshot::save_to(Path::new(&cfg.snapshot_path), idx, extra, checkpoint, *next)?;
    *next = Some(if slot == "a" { "b" } else { "a" });
    Ok(())
}

#[cfg(windows)]
fn save_live_checkpoint(s: &Shared, cfg: &Config, extra: bool, checkpoint: &index::snapshot::Checkpoint) -> Result<()> {
    let mut next = s.next_snapshot_slot.lock().map_err(|_| AppError::new("INTERNAL", "快照写入锁不可用"))?;
    let bytes = {
        let index = s.index.read().map_err(|_| AppError::new("INTERNAL", "索引读不了"))?;
        index::snapshot::encode_checkpoint(&index, extra, checkpoint)?
    };
    let slot = index::snapshot::save_encoded(Path::new(&cfg.snapshot_path), &bytes, *next)?;
    *next = Some(if slot == "a" { "b" } else { "a" });
    Ok(())
}

fn do_reconcile(s: &Shared) -> Result<()> {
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
        let out = reconcile::full_scan(&cfg.roots, &cfg.excludes, cfg.mft_first,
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

fn wait_secs(s: &Shared, n: u64) -> bool {
    for _ in 0..n.max(1) {
        if s.stop.load(Ordering::Relaxed) { return true; }
        thread::sleep(Duration::from_secs(1));
    }
    false
}

// Windows 的整盘对账可能要几分钟。如果对账期间又丢通知，给机器留出
// 恢复时间，而不是每次写完快照就立即重新扫盘；正常周期仍按配置执行。
#[cfg(windows)]
fn rescan_delay_secs(interval: u64, consecutive_loss: u32) -> u64 {
    30_u64.saturating_mul(1 << consecutive_loss.min(4)).min(interval.max(1))
}

// 后台对账循环。skip_first 为真表示启动时已发布可查的快照，不再立即做整盘对账。
fn reconcile_loop(s: Shared, skip_first: bool) {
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


fn request_reconcile(s: &Shared) {
    #[cfg(windows)]
    if let Some(disk)=&s.disk {disk.revisions.fetch_add(1,Ordering::AcqRel);}
    s.need_rescan.store(true, Ordering::Release);
    s.fresh.store(false, Ordering::Release);
}

fn is_fresh(s: &Shared) -> bool {
    s.fresh.load(Ordering::Acquire) && !s.need_rescan.load(Ordering::Acquire)
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) if i > 0 => path[..i].to_string(),
        _ => path.to_string(),
    }
}

fn apply_events(s: &Shared, events: Vec<FsEvent>) {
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
            if reconcile::excluded_path(&dir, &excludes) { continue; }
            if pending.contains_key(&dir) { continue; }
            match reconcile::list_dir(&dir, &excludes) {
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

fn record_events(s: &Shared, events: &[FsEvent]) {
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

fn collect_loop(s: Shared, roots: Vec<String>, excludes: Vec<String>,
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

fn ok_reply(id: Option<i64>, extra: Vec<(&str, Json)>) -> String {
    let mut fields: Vec<(String, Json)> = vec![
        ("ok".into(), Json::B(true)),
        ("v".into(), Json::U(1)),
    ];
    if let Some(n) = id { fields.push(("id".into(), Json::I(n))); }
    for (k, v) in extra { fields.push((k.into(), v)); }
    Json::O(fields).text()
}

fn err_reply(id: Option<i64>, code: &str, message: &str) -> String {
    let mut fields: Vec<(String, Json)> = vec![
        ("ok".into(), Json::B(false)),
        ("v".into(), Json::U(1)),
        ("error".into(), Json::O(vec![
            ("code".into(), Json::S(code.into())),
            ("message".into(), Json::S(message.into())),
        ])),
    ];
    if let Some(n) = id { fields.push(("id".into(), Json::I(n))); }
    Json::O(fields).text()
}

fn overridden_json(cfg: &Config) -> Json {
    Json::A(cfg.overridden.iter().map(|x| Json::S(x.clone())).collect())
}

fn config_json(cfg: &Config) -> Json {
    Json::O(vec![
        ("roots".into(), Json::A(cfg.roots.iter().map(|x| Json::S(x.clone())).collect())),
        ("excludes".into(), Json::A(cfg.excludes.iter().map(|x| Json::S(x.clone())).collect())),
        ("snapshot".into(), Json::S(cfg.snapshot_path.clone())),
        ("socket".into(), Json::S(cfg.socket_path.clone())),
        ("service_record".into(), Json::S(cfg.service_record_path.clone())),
        ("state".into(), Json::S(cfg.state_dir.clone())),
        ("reconcile_interval_secs".into(), Json::U(cfg.reconcile_interval_secs)),
        ("poll_interval_secs".into(), Json::U(cfg.poll_interval_secs)),
        ("low_priority".into(), Json::B(cfg.low_priority)),
        ("quick_check_on_start".into(), Json::B(cfg.quick_check_on_start)),
        ("index_extra_fields".into(), Json::B(cfg.index_extra_fields)),
        ("macos_file_events".into(), Json::B(cfg.macos_file_events)),
        ("native_collector".into(), Json::B(cfg.native_collector)),
        ("mft_first".into(), Json::B(cfg.mft_first)),
        ("request_elevation".into(), Json::B(cfg.request_elevation)),
        ("default_limit".into(), Json::U(cfg.default_limit as u64)),
        ("case_sensitive".into(), Json::B(cfg.case_sensitive)),
        ("progress".into(), Json::B(cfg.progress)),
        ("max_batch".into(), Json::U(cfg.max_batch as u64)),
        ("config_path".into(), Json::S(cfg.config_path.clone())),
        ("config_source".into(), Json::S(cfg.config_source.clone())),
        ("overridden".into(), overridden_json(cfg)),
    ])
}

fn search_reply(req: &Json, id: Option<i64>, s: &Shared) -> String {
    let text = req.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let browse = req.get("op").and_then(Json::as_str) == Some("browse");
    let kind = match req.get("kind") {
        None => None,
        Some(Json::S(kind)) if kind == "file" => Some(false),
        Some(Json::S(kind)) if kind == "folder" => Some(true),
        _ => return err_reply(id, "INVALID_ARGUMENT", "kind 应为 file 或 folder"),
    };
    if !browse && text.is_empty() {
        return err_reply(id, "INVALID_ARGUMENT", "text 不能为空");
    }
    if !s.first_index_ready.load(Ordering::Acquire) {
        if s.state.read().is_ok_and(|state| state.as_str() == "failed") {
            return err_reply(id, "INDEX_BUILD_FAILED", "首次建索引失败，请查看状态中的原因");
        }
        return err_reply(id, "INDEX_BUILDING", "索引还在建，稍后再查");
    }
    let regex_mode = !browse && req.get("regex").and_then(Json::as_bool).unwrap_or(false);
    let (limit, case_sensitive, max_batch, extra_fields) = match s.cfg.read() {
        Ok(c) => (
            req.get("limit").and_then(|v| v.as_i64())
                .map(|n| n.max(0) as usize).unwrap_or(c.default_limit),
            req.get("case_sensitive").and_then(|v| v.as_bool())
                .unwrap_or(c.case_sensitive),
            c.max_batch,
            c.index_extra_fields,
        ),
        Err(_) => return err_reply(id, "INTERNAL", "配置读不了"),
    };
    let cursor = req.get("cursor").and_then(|v| v.as_str());
    let pattern = if case_sensitive { text.to_string() } else { text.to_lowercase() };
    let compiled = if regex_mode {
        match regex::compile(&pattern) {
            Ok(re) => Some(re),
            Err(e) => return err_reply(id, "INVALID_ARGUMENT", &e),
        }
    } else {
        None
    };
    let require_fresh = match req.get("require_fresh") {
        None => false,
        Some(Json::B(value)) => *value,
        Some(_) => return err_reply(id, "INVALID_ARGUMENT", "require_fresh 必须是布尔值"),
    };
    #[cfg(windows)]
    if let Some(disk) = &s.disk {
        let fresh = is_fresh(s);
        if require_fresh && !fresh { return err_reply(id,"INDEX_NOT_FRESH","索引尚未追平，请稍后重试"); }
        let page = (|| {
            // At most one search cache per worker. Do not hold generation or write locks during scans.
            let _query = disk.queries.lock().map_err(|_| AppError::new("DISK_INDEX","读取锁不可用"))?;
            let files = disk.active()?;
            if files.is_empty() { return Err(AppError::new("INDEX_BUILDING","索引还在建，稍后再查")); }
            let q=index::disk::Query { text: if browse { "" } else { text }, limit:limit.min(max_batch), cursor, case_sensitive, regex:regex_mode, folder:kind };
            index::disk::search_shards(files.values().map(|p|p.as_path()),&q)
                .map(|(page,at,extra)| (page,at,extra && extra_fields))
        })();
        return match page {
            Ok((page,at,extra_fields)) => {
                let fresh = fresh && is_fresh(s);
                if require_fresh && !fresh { return err_reply(id,"INDEX_NOT_FRESH","索引尚未追平，请稍后重试"); }
                let mut fields = vec![("fresh",Json::B(fresh)),("total",Json::U(page.total)),
                    ("items",Json::A(page.rows.iter().map(|e| index::entry_json(e,extra_fields)).collect()))];
                if !fresh { fields.push(("snapshot_at",Json::I(at))); }
                if let Some(cursor)=page.cursor { fields.push(("cursor",Json::S(cursor))); }
                ok_reply(id,fields)
            }
            Err(e) => err_reply(id,e.code,&e.message),
        };
    }
    let (total, items, next, fresh, snapshot_at) = match s.index.read() {
        Ok(idx) => {
            let fresh = is_fresh(s);
            let snapshot_at = s.startup_snapshot_at.load(Ordering::Relaxed);
            if require_fresh && !fresh {
                return err_reply(id, "INDEX_NOT_FRESH", "索引尚未追平，请稍后重试");
            }
            let (total, page, next) = if browse && kind.is_none() {
                idx.browse(limit, cursor, max_batch)
            } else {
                let literal = Index::literal_matcher(text, case_sensitive);
                idx.search_entries(|entry| {
                    if kind.is_some_and(|folder| folder != entry.is_dir) { return false; }
                    if browse { return true; }
                    match &compiled {
                        Some(re) if case_sensitive => re.is_match(&entry.name),
                        Some(re) => re.is_match(&entry.name.to_lowercase()),
                        None => literal(&entry.name),
                    }
                }, limit, cursor, max_batch)
            };
            let extra_fields = extra_fields && s.snapshot_extra_fields.load(Ordering::Relaxed);
            let items: Vec<Json> = page.iter().map(|e| index::entry_json(*e, extra_fields)).collect();
            (total, items, next, fresh, snapshot_at)
        }
        Err(_) => return err_reply(id, "INTERNAL", "索引读不了"),
    };
    let mut extra: Vec<(&str, Json)> = vec![
        ("fresh", Json::B(fresh)),
        ("total", Json::U(total as u64)),
        ("items", Json::A(items)),
    ];
    if snapshot_at != 0 { extra.push(("snapshot_at", Json::I(snapshot_at))); }
    let cursor_value;
    if let Some(c) = next {
        cursor_value = c;
        extra.push(("cursor", Json::S(cursor_value)));
    }
    ok_reply(id, extra)
}

#[cfg(test)]
mod reconcile_tests {
    use super::*;
    use crate::index::Entry;

    fn entry(path: &str) -> Entry {
        Entry {
            path: path.into(), name: path.rsplit('/').next().unwrap().into(),
            is_dir: false, size: 1, mtime: 1, parent_mtime: 1,
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "需要管理员权限、真实主目录和另一块 NTFS 卷上的隔离目录"]
    fn real_home_and_second_volume_restart() {
        let home = std::env::var("USERPROFILE").unwrap();
        let probe = std::env::var("DISKSEEK_TEST_SECOND_VOLUME").unwrap();
        let probe = Path::new(&probe);
        assert!(probe.is_absolute() && !probe.exists());
        std::fs::create_dir(probe).unwrap();
        let probe_root = platform::usn::disk_path(&probe.to_string_lossy());
        let home = platform::usn::disk_path(&home);
        let c = platform::mft::volume_of(&home).unwrap();
        let d = platform::mft::volume_of(&probe_root).unwrap();
        assert_ne!(c, d);
        let cfg = Config { roots: vec![home, probe_root], low_priority: false, ..Config::default() };
        let progress = crate::progress::Progress::new();
        let f = |name: &str| probe.join(name);
        std::fs::write(f("before_ds_multivol.txt"), b"old").unwrap();
        let data_dir = probe.with_extension("data");
        assert!(!data_dir.exists());
        std::fs::create_dir(&data_dir).unwrap();
        let base = data_dir.join("index.snap");
        let mut saved = index::snapshot::Checkpoint::for_config(&cfg, 0);
        saved.journals = platform::usn::capture(&cfg.roots);
        assert_eq!(saved.journals.len(), 2);
        let started = std::time::Instant::now();
        let scanned = reconcile::full_scan(&cfg.roots, &cfg.excludes, cfg.mft_first, Some(&progress), cfg.low_priority).unwrap();
        let scanned_count = scanned.index.entries.len();
        index::snapshot::save(&base, &scanned.index, false, &saved).unwrap();
        drop(scanned);
        eprintln!("benchmark initial entries={scanned_count} total_ms={}", started.elapsed().as_millis());
        std::fs::remove_file(f("before_ds_multivol.txt")).unwrap();
        std::fs::write(f("after_ds_multivol.txt"), b"new").unwrap();
        let started = std::time::Instant::now();
        let loaded = index::snapshot::load_with_checkpoint(&base).unwrap();
        let next_slot = loaded.next_slot();
        let (out, saved, complete) = catch_up_windows(&cfg, &progress, loaded.index, &loaded.checkpoint.unwrap());
        assert!(complete);
        assert!(out.degraded_volumes.is_empty(), "{:?}", out.degraded_reason);
        assert!(out.index.entries.iter().any(|e| e.name == "after_ds_multivol.txt"));
        assert!(!out.index.entries.iter().any(|e| e.name == "before_ds_multivol.txt"));
        index::snapshot::save_to(&base, &out.index, false, &saved, Some(next_slot)).unwrap();
        drop(out);
        eprintln!("benchmark both_volumes_replayed total_ms={}", started.elapsed().as_millis());
        let started = std::time::Instant::now();
        let loaded = index::snapshot::load_with_checkpoint(&base).unwrap();
        let mut saved = loaded.checkpoint.unwrap();
        saved.journals.get_mut(&d).unwrap().journal_id ^= 1;
        std::fs::rename(f("after_ds_multivol.txt"), f("rescan_ds_multivol.txt")).unwrap();
        let (out, saved, complete) = catch_up_windows(&cfg, &progress, loaded.index, &saved);
        assert!(complete);
        assert_eq!(out.degraded_volumes, [format!("{d}:")], "{:?}", out.degraded_reason);
        assert_eq!(saved.journals.len(), 2);
        assert!(out.index.entries.iter().any(|e| e.name == "rescan_ds_multivol.txt"));
        assert!(!out.index.entries.iter().any(|e| e.name == "after_ds_multivol.txt"));
        eprintln!("benchmark second_volume_rescan total_ms={}", started.elapsed().as_millis());
        std::fs::remove_file(f("rescan_ds_multivol.txt")).unwrap();
        std::fs::remove_dir(probe).unwrap();
        let loaded = index::snapshot::load_with_checkpoint(&base).unwrap();
        let (out, saved, complete) = catch_up_windows(&cfg, &progress, loaded.index, &loaded.checkpoint.unwrap());
        assert!(!complete);
        assert_eq!(out.degraded_volumes, [format!("{d}:")]);
        assert!(saved.journals.contains_key(&c) && !saved.journals.contains_key(&d));
        assert!(out.index.entries.iter().any(|e| platform::mft::volume_of(&e.path).as_ref() == Some(&c)));
        assert!(!out.index.entries.iter().any(|e| platform::mft::volume_of(&e.path).as_ref() == Some(&d)));
        drop(out);
        let cfg = Config { snapshot_path: base.to_string_lossy().into_owned(), native_collector: false, ..cfg };
        let shared = test_shared("building", false, Vec::new());
        *shared.cfg.write().unwrap() = cfg.clone();
        shared.stop.store(true, Ordering::Relaxed);
        load_startup(shared.clone(), cfg);
        let status = json::parse(&status_reply(None, &shared)).unwrap();
        assert_eq!(status.get("state").and_then(Json::as_str), Some("degraded"));
        assert_eq!(status.get("fresh").and_then(Json::as_bool), Some(false));
        assert!(status.get("file_count").and_then(Json::as_i64).unwrap() > 0);
        for name in ["index.snap.a", "index.snap.b"] { std::fs::remove_file(data_dir.join(name)).unwrap(); }
        std::fs::remove_dir(data_dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "使用专门的三盘快照副本和发布版二进制，不启动用户服务"]
    fn measure_full_disk_startup_over_ipc() {
        let config_path = std::env::var("DISKSEEK_FULL_STARTUP_CONFIG").unwrap();
        let exe = std::env::var("DISKSEEK_FULL_STARTUP_EXE").unwrap();
        let cfg = config::load(Some(&config_path)).unwrap();
        assert_eq!(cfg.roots, ["C:/", "D:/", "E:/"]);
        let fixture = std::path::PathBuf::from(std::env::var("DISKSEEK_FULL_STARTUP_FIXTURES").unwrap());
        let added = format!("diskseek-startup-added-{}.txt", std::process::id());
        let added_path = fixture.join(&added);
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&added_path).unwrap();
        std::io::Write::write_all(&mut file, b"live startup probe").unwrap();
        drop(file);
        let shared = test_shared("building", false, Vec::new());
        *shared.cfg.write().unwrap() = cfg.clone();
        let worker = shared.clone();
        let address = cfg.socket_path.clone();
        let (ready, wait_ready) = std::sync::mpsc::channel();
        let pipe = thread::spawn(move || {
            let mut listener = ipc::server(&address).unwrap();
            ready.send(()).unwrap();
            while !worker.stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok(conn) => { let s = worker.clone(); thread::spawn(move || handle_conn(conn, s)); }
                    Err(_) => thread::yield_now(),
                }
            }
        });
        wait_ready.recv().unwrap();
        let started = std::time::Instant::now();
        let loader = shared.clone();
        let load_cfg = cfg.clone();
        let loader = thread::spawn(move || load_startup(loader, load_cfg));
        let query = |strict, text: &str| {
            let mut args = vec!["search", "--config", &config_path, "--text", text, "--limit", "1", "--no-elevate"];
            if strict { args.push("--require-fresh"); }
            let response = std::process::Command::new(&exe).args(args).output().unwrap();
            let bytes = if response.status.success() { response.stdout } else { response.stderr };
            json::parse(String::from_utf8(bytes).unwrap().trim()).unwrap()
        };
        let deadline = started + Duration::from_secs(200);
        let mut first = None;
        let mut fresh = None;
        let mut strict_refused = false;
        loop {
            let reply = if first.is_some() { query(true, &added) } else { query(false, "dsfullcde_after_20261207") };
            match reply.get("fresh").and_then(Json::as_bool) {
                Some(false) => {
                    assert!(reply.get("snapshot_at").is_some());
                    assert_eq!(reply.get("total").and_then(Json::as_i64), Some(1));
                    first.get_or_insert(started.elapsed().as_millis());
                }
                Some(true) => {
                    assert_eq!(reply.get("total").and_then(Json::as_i64), Some(1));
                    fresh = Some(started.elapsed().as_millis());
                    break;
                }
                None => {
                    let code = reply.get("error").and_then(|e| e.get("code")).and_then(Json::as_str);
                    if code == Some("INDEX_NOT_FRESH") { strict_refused = true; }
                    assert!(matches!(code, Some("INDEX_BUILDING" | "INDEX_NOT_FRESH")), "{}", reply.text());
                }
            }
            if std::time::Instant::now() >= deadline { break; }
            thread::sleep(Duration::from_millis(35));
        }
        loader.join().unwrap();
        let status = json::parse(&status_reply(None, &shared)).unwrap();
        eprintln!("full_startup_cli first_ms={first:?} fresh_ms={fresh:?} strict_refused={strict_refused} entries={:?} volumes={}",
            status.get("file_count").and_then(Json::as_i64), status.get("degraded_volumes").unwrap().text());
        remote_shutdown(&cfg).unwrap();
        pipe.join().unwrap();
        std::fs::remove_file(&added_path).unwrap();
        assert!(first.is_some() && fresh.is_some(), "{}", status.text());
    }

    #[test]
    fn replay_into_restores_changes_made_during_scan() {
        let dir = std::env::temp_dir().join(format!("diskseek-replay-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let record = dir.join("changes.log");
        let _ = std::fs::remove_file(&record);
        let p = record.to_string_lossy().to_string();
        let before = changes::append(&p, &[Change::Upsert("/old".into())]).unwrap();
        let mut idx = Index { entries: vec![entry("/old/a.txt")] };
        let seq = changes::append(&p, &[Change::Remove("/old/a.txt".into())]).unwrap();
        let (latest, incomplete) = replay_into(&mut idx, &p, before, &[], &[]).unwrap();
        assert_eq!(latest, seq);
        assert!(!incomplete);
        assert!(idx.entries.is_empty());
        let overflow_seq = changes::append(&p, &[Change::Rescan]).unwrap();
        assert_eq!(replay_into(&mut idx, &p, latest, &[], &[]).unwrap(), (overflow_seq, true));
        let _ = std::fs::remove_file(&record);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_shared(state: &str, fresh: bool, entries: Vec<Entry>) -> Shared {
        Shared {
            index: Arc::new(RwLock::new(Index { entries })),
            cfg: Arc::new(RwLock::new(Config::default())),
            fresh: Arc::new(AtomicBool::new(fresh)),
            state: Arc::new(RwLock::new(state.into())),
            last_reconcile: Arc::new(AtomicI64::new(0)),
            startup_snapshot_at: Arc::new(AtomicI64::new(0)),
            stop: Arc::new(AtomicBool::new(false)),
            collector_mode: Arc::new(RwLock::new("测试中".into())),
            degraded: Arc::new(RwLock::new(None)),
            index_source: Arc::new(RwLock::new("主文件表（顺序读总表）".into())),
            need_rescan: Arc::new(AtomicBool::new(false)),
            progress: crate::progress::Progress::new(),
            degraded_volumes: Arc::new(RwLock::new(vec!["D:".into()])),
            first_index_ready: Arc::new(AtomicBool::new(state == "ready")),
            scan_lock: Arc::new(Mutex::new(())),
            next_snapshot_slot: Arc::new(Mutex::new(None)),
            reconcile_low_priority: Arc::new(AtomicBool::new(false)),
            collector_low_priority: Arc::new(AtomicBool::new(false)),
            startup_quick_check_roots: Arc::new(AtomicU64::new(0)),
            snapshot_extra_fields: Arc::new(AtomicBool::new(false)),
            event_overflows: Default::default(), completed_reconciles: Default::default(),
            record_lock: Default::default(),
            #[cfg(windows)]
            disk: None,
        }
    }

    #[test]
    fn index_building_is_reported_even_if_quick_check_found_entries() {
        let s = test_shared("building", false, vec![entry("/d/a.txt")]);
        let reply = json::parse(&search_reply(&json::parse(r#"{"op":"search","text":"x"}"#).unwrap(),
            None, &s)).unwrap();
        assert_eq!(reply.get("error").and_then(|e| e.get("code"))
            .and_then(|c| c.as_str()), Some("INDEX_BUILDING"));
        let ready = test_shared("ready", true, vec![entry("/d/a.txt")]);
        let ok = json::parse(&search_reply(&json::parse(r#"{"op":"search","text":"a"}"#).unwrap(),
            None, &ready)).unwrap();
        assert_eq!(ok.get("ok").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn browse_pages_the_existing_index_without_changing_empty_search() {
        let s = test_shared("ready", true, vec![entry("C:/first"), entry("D:/next"), entry("E:/last")]);
        let call = |req| json::parse(&process(req, &s).0).unwrap();
        let first = call(r#"{"op":"browse","limit":2}"#);
        assert_eq!(first.get("total").and_then(Json::as_i64), Some(3));
        assert_eq!(first.get("cursor").and_then(Json::as_str), Some("D:/next"));
        assert!(first.text().contains("C:/first") && !first.text().contains("E:/last"));
        let next = call(r#"{"op":"browse","limit":2,"cursor":"D:/next"}"#);
        assert!(next.text().contains("E:/last") && !next.text().contains("D:/next"));
        assert_eq!(next.get("total").and_then(Json::as_i64), Some(3));
        assert!(next.get("cursor").is_none());
        let invalid = call(r#"{"op":"search","text":""}"#);
        assert_eq!(invalid.get("error").and_then(|v| v.get("code")).and_then(Json::as_str), Some("INVALID_ARGUMENT"));
        request_reconcile(&s);
        assert_eq!(call(r#"{"op":"browse"}"#).get("fresh").and_then(Json::as_bool), Some(false));
    }

    #[test]
    fn kind_filter_applies_before_counting_and_paging() {
        let mut folder = entry("D:/sample-folder");
        folder.is_dir = true;
        let s = test_shared("ready", true, vec![entry("C:/sample.txt"), folder, entry("E:/sample.txt")]);
        let call = |req| json::parse(&process(req, &s).0).unwrap();
        let folders = call(r#"{"op":"browse","kind":"folder"}"#);
        assert_eq!(folders.get("total").and_then(Json::as_i64), Some(1));
        assert!(folders.text().contains("D:/sample-folder"));
        let files = call(r#"{"op":"search","text":"sample","kind":"file","limit":1}"#);
        assert_eq!(files.get("total").and_then(Json::as_i64), Some(2));
        assert_eq!(files.get("cursor").and_then(Json::as_str), Some("C:/sample.txt"));
        assert!(!files.text().contains("D:/sample-folder"));
    }

    #[test]
    fn startup_snapshot_is_searchable_but_strict_search_waits() {
        let s = test_shared("catching_up", false, vec![entry("/d/old.txt")]);
        s.first_index_ready.store(true, Ordering::Release);
        s.startup_snapshot_at.store(123, Ordering::Relaxed);
        let query = |req| json::parse(&search_reply(&json::parse(req).unwrap(), None, &s)).unwrap();
        let stale = query(r#"{"text":".txt"}"#);
        assert_eq!(stale.get("fresh").and_then(Json::as_bool), Some(false));
        assert_eq!(stale.get("snapshot_at").and_then(Json::as_i64), Some(123));
        let strict = r#"{"text":".txt","require_fresh":true}"#;
        let waiting = query(strict);
        assert_eq!(waiting.get("error").and_then(|e| e.get("code")).and_then(Json::as_str), Some("INDEX_NOT_FRESH"));
        {
            let mut idx = s.index.write().unwrap();
            idx.entries = vec![entry("/d/new.txt")];
            s.startup_snapshot_at.store(0, Ordering::Relaxed);
            s.fresh.store(true, Ordering::Release);
        }
        let current = query(strict);
        assert_eq!(current.get("fresh").and_then(Json::as_bool), Some(true));
        assert!(current.get("snapshot_at").is_none());
        assert!(current.text().contains("new.txt") && !current.text().contains("old.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn redundant_recovery_scans_back_off_without_delaying_regular_reconcile() {
        assert_eq!((0..7).map(|n| rescan_delay_secs(300, n)).collect::<Vec<_>>(),
            vec![30, 60, 120, 240, 300, 300, 300]);
        assert_eq!(rescan_delay_secs(15, 3), 15);
    }

    #[cfg(windows)]
    #[test]
    fn complete_event_burst_updates_search_without_scheduling_rescan() {
        let root = std::env::temp_dir().join(format!("diskseek-burst-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let removed = root.join("removed.txt");
        let added = root.join("burst-searchable.txt");
        std::fs::write(&added, b"new").unwrap();
        let old_path = index::dir_key(&removed.to_string_lossy()).into_owned();
        let s = test_shared("ready", true, vec![entry(&old_path)]);
        let mut events: Vec<_> = (0..3000).map(|_| FsEvent::Modified(added.clone())).collect();
        events.push(FsEvent::Deleted(removed));
        apply_events(&s, events);
        let response = search_reply(&json::parse(r#"{"text":"burst-searchable","require_fresh":true}"#).unwrap(), None, &s);
        assert!(response.contains("burst-searchable.txt"), "{response}");
        assert!(!s.index.read().unwrap().entries.iter().any(|e| e.name == "removed.txt"));
        assert!(is_fresh(&s));
        assert_eq!(s.event_overflows.load(Ordering::Relaxed), 0);
        std::fs::remove_file(added).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn overflow_is_visible_and_requests_reconcile() {
        let s = test_shared("ready", true, Vec::new());
        apply_events(&s, vec![FsEvent::NeedFullRescan]);
        let reply = json::parse(&status_reply(None, &s)).unwrap();
        assert_eq!(reply.get("event_overflows").and_then(Json::as_i64), Some(1));
        assert_eq!(reply.get("rescan_pending").and_then(Json::as_bool), Some(true));
        assert_eq!(reply.get("fresh").and_then(Json::as_bool), Some(false));
    }

    #[test]
    fn progress_and_degraded_volumes_are_real_in_status() {
        let s = test_shared("ready", false, Vec::new());
        s.progress.start("展开目录树");
        s.progress.add(3742);
        let reply = json::parse(&status_reply(None, &s)).unwrap();
        assert_eq!(reply.get("reconcile_progress").and_then(|v| v.as_f64()), Some(37.42));
        assert_eq!(reply.get("progress_stage").and_then(|v| v.as_str()), Some("展开目录树"));
        assert_eq!(reply.get("progress_active").and_then(|v| v.as_bool()), Some(true));
        let vols = reply.get("degraded_volumes").unwrap();
        match vols { Json::A(items) => assert_eq!(items.len(), 1), _ => panic!("应是数组") }
    }
}

fn status_reply(id: Option<i64>, s: &Shared) -> String {
    #[cfg(windows)]
    let elevated = platform::elevation::is_elevated();
    #[cfg(not(windows))]
    let elevated = true;
    let degraded = s.degraded.read().ok().and_then(|g| g.clone());
    let collector_mode = s.collector_mode.read().map(|g| g.clone())
        .unwrap_or_else(|_| "未知".into());
    let base_state = s.state.read().map(|g| g.clone()).unwrap_or_else(|_| "failed".into());
    let state = if base_state == "ready" && degraded.is_some() { "degraded".into() }
        else { base_state };
    let (file_count, config_path, config_source, overridden, poll_interval) =
        match (s.index.read(), s.cfg.read()) {
            (Ok(idx), Ok(cfg)) => (
                idx.entries.len() as u64,
                cfg.config_path.clone(),
                cfg.config_source.clone(),
                overridden_json(&cfg),
                cfg.poll_interval_secs,
            ),
            _ => return err_reply(id, "INTERNAL", "状态读不了"),
        };
    #[cfg(windows)]
    let file_count = s.disk.as_ref().map_or(file_count, |d| d.total.load(Ordering::Relaxed));
    ok_reply(id, vec![
        ("state", Json::S(state)),
        ("file_count", Json::U(if s.first_index_ready.load(Ordering::Acquire) { file_count } else { 0 })),
        ("fresh", Json::B(is_fresh(s))),
        ("last_reconcile_at", Json::I(s.last_reconcile.load(Ordering::Relaxed))),
        ("reconcile_progress", Json::F(s.progress.percent())),
        ("progress_stage", Json::S(s.progress.stage())),
        ("progress_active", Json::B(s.progress.active())),
        ("progress_elapsed_secs", Json::U(s.progress.elapsed_secs())),
        ("poll_interval_secs", Json::U(poll_interval)),
        ("elevated", Json::B(elevated)),
        ("index_source", Json::S(s.index_source.read().map(|g| g.clone())
            .unwrap_or_else(|_| "未知".into()))),
        ("collector_mode", Json::S(collector_mode)),
        ("degraded_reason", degraded.map(Json::S).unwrap_or(Json::Null)),
        ("config_path", Json::S(config_path)),
        ("config_source", Json::S(config_source)),
        ("overridden", overridden),
        ("degraded_volumes", Json::A(s.degraded_volumes.read()
            .map(|g| g.iter().map(|v| Json::S(v.clone())).collect())
            .unwrap_or_default())),
        ("reconcile_low_priority", Json::B(s.reconcile_low_priority.load(Ordering::Relaxed))),
        ("collector_low_priority", Json::B(s.collector_low_priority.load(Ordering::Relaxed))),
        ("startup_quick_check_roots", Json::U(s.startup_quick_check_roots.load(Ordering::Relaxed))),
        ("snapshot_extra_fields", Json::B(s.snapshot_extra_fields.load(Ordering::Relaxed))),
        ("event_overflows", Json::U(s.event_overflows.load(Ordering::Relaxed))),
        ("completed_reconciles", Json::U(s.completed_reconciles.load(Ordering::Relaxed))),
        ("rescan_pending", Json::B(s.need_rescan.load(Ordering::Relaxed))),
        ("snapshot_format_version", Json::U(index::snapshot::VERSION as u64)),
        ("browse_and_kind_filter", Json::B(true)),
    ])
}

fn reload_reply(id: Option<i64>, s: &Shared) -> String {
    let path = match s.cfg.read() {
        Ok(c) => c.config_path.clone(),
        Err(_) => return err_reply(id, "INTERNAL", "配置读不了"),
    };
    match config::load(Some(&path)) {
        Ok(new) => {
            match s.cfg.write() {
                Ok(mut g) => *g = new,
                Err(_) => return err_reply(id, "INTERNAL", "配置写不了"),
            }
            ok_reply(id, vec![("reloaded", Json::B(true))])
        }
        Err(e) => err_reply(id, e.code, &e.message),
    }
}

fn process(line: &str, s: &Shared) -> (String, bool) {
    let req = match json::parse(line) {
        Ok(v) => v,
        Err(e) => return (err_reply(None, "INVALID_ARGUMENT", &e), false),
    };
    let id = req.get("id").and_then(|v| v.as_i64());
    let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
    match op {
        "search" | "browse" => (search_reply(&req, id, s), false),
        "status" => (status_reply(id, s), false),
        "rescan" => {
            let reply = match do_reconcile(s) {
                Ok(()) => ok_reply(id, vec![("rescanned", Json::B(true))]),
                Err(e) => err_reply(id, e.code, &e.message),
            };
            (reply, false)
        }
        "shutdown" => (ok_reply(id, vec![("stopped", Json::B(true))]), true),
        "config" => {
            let cfg_json = match s.cfg.read() {
                Ok(c) => config_json(&c),
                Err(_) => return (err_reply(id, "INTERNAL", "配置读不了"), false),
            };
            (ok_reply(id, vec![("config", cfg_json)]), false)
        }
        "reload" => {
            #[cfg(windows)]
            if s.disk.is_some() {
                return (err_reply(id,"INVALID_ARGUMENT","磁盘索引预览必须重新启动并传入实验配置"),false);
            }
            (reload_reply(id, s), false)
        },
        _ => (err_reply(id, "UNKNOWN_OP", "不认识的请求动作"), false),
    }
}

fn handle_conn(mut conn: Box<dyn Conn>, s: Shared) {
    loop {
        match conn.read_line() {
            Ok(Some(line)) if !line.trim().is_empty() => {
                let (reply, stop) = process(&line, &s);
                if conn.write_line(&reply).is_err() { return; }
                if stop {
                    s.stop.store(true, Ordering::Relaxed);
                    return;
                }
            }
            Ok(Some(_)) => continue,
            _ => return,
        }
    }
}

#[cfg(windows)]
#[cfg(test)]
fn catch_up_windows(cfg: &Config, progress: &crate::progress::Progress, mut initial: Index,
                    saved: &index::snapshot::Checkpoint) -> (reconcile::ScanOutcome, index::snapshot::Checkpoint, bool) {
    let (mut out, checkpoint, complete, update) = prepare_windows_catchup(cfg, progress, saved);
    update.apply(&mut initial);
    out.index = initial;
    (out, checkpoint, complete)
}

#[cfg(windows)]
fn prepare_windows_catchup(cfg: &Config, progress: &crate::progress::Progress,
                          saved: &index::snapshot::Checkpoint)
    -> (reconcile::ScanOutcome, index::snapshot::Checkpoint, bool, changes::Prepared) {
    use platform::usn;
    let groups = usn::group_roots(&cfg.roots);
    let mut combined = changes::Prepared::default();
    // Windows 启动靠卷日志补变更，不依赖实时监听流水。
    let mut checkpoint = index::snapshot::Checkpoint::for_config(cfg, 0);
    let mut outcome = reconcile::ScanOutcome { index: Index { entries: Vec::new() },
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
                match reconcile::full_scan_range(&roots, &cfg.excludes, cfg.mft_first, Some(progress),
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
fn catch_up_disk(s:&Shared,file:&Path,key:&str,cfg:&Config,mut saved:index::snapshot::Checkpoint,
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
fn disk_event_changes(events:&[FsEvent]) -> Vec<Change> {
    events.iter().flat_map(|event| {
        let norm=|p:&Path| platform::usn::disk_path(&p.to_string_lossy());
        match event {
            FsEvent::Renamed {from,to} => {
                let (from,to)=(norm(from),norm(to));
                let mut out=vec![Change::Remove(from.clone()),Change::RefreshEntry(from),Change::RefreshEntry(to.clone())];
                if reconcile::directory_path(&to).is_dir() { out.push(Change::RefreshTree(to)); }
                out
            }
            FsEvent::Created(path) => {
                let path=norm(path);
                let mut out=vec![Change::RefreshEntry(path.clone())];
                if reconcile::directory_path(&path).is_dir() { out.push(Change::RefreshTree(path)); }
                out
            }
            FsEvent::Modified(path) => vec![Change::RefreshEntry(norm(path))],
            FsEvent::Deleted(path) => {
                let path=norm(path);
                vec![Change::Remove(path.clone()),Change::RefreshEntry(path)]
            }
            _ => changes::from_event(event),
        }
    }).collect()
}

#[cfg(windows)]
fn covered_path(mut path: &str, roots: &std::collections::HashSet<String>) -> bool {
    loop {
        if roots.contains(path) { return true; }
        let Some((parent,_)) = path.rsplit_once('/') else { return false; };
        path = parent;
    }
}

#[cfg(windows)]
fn disk_update_records(file:&Path, cfg:&Config, records:Vec<Change>, checkpoint:Option<&index::snapshot::Checkpoint>) -> Result<()> {
    let mut puts=Vec::new();
    let mut removes=Vec::new();
    let mut bytes=0usize;
    let mut directories=std::collections::HashSet::new();
    let mut entries=std::collections::HashSet::new();
    let mut trees=std::collections::HashSet::new();
    let own=platform::usn::disk_path(&cfg.state_dir).to_lowercase();
    let owned=|path:&str| {
        let path=platform::usn::disk_path(path).to_lowercase();
        path==own || path.strip_prefix(&own).is_some_and(|tail|tail.starts_with('/'))
    };
    let mut add_entry=|mut e:Entry| -> Result<()> {
        if !cfg.index_extra_fields { e.parent_mtime=0; }
        bytes += e.path.len()+e.name.len()+std::mem::size_of::<Entry>();
        if bytes>32*1024*1024 { return Err(AppError::new("NEED_FULL_RESCAN","变更批次超过内存上限")); }
        if owned(&e.path) { return Ok(()); }
        puts.push(e); Ok(())
    };
    for change in records {
        if match &change {Change::Remove(p)|Change::RefreshTree(p)|Change::Upsert(p)|Change::RefreshEntry(p)=>owned(p),Change::Rescan=>false} {continue;}
        match change {
            Change::Rescan => return Err(AppError::new("NEED_FULL_RESCAN","监听通知不完整")),
            Change::Remove(path) => removes.push(index::dir_key(&path).into_owned()),
            Change::RefreshTree(path) => { trees.insert(index::dir_key(&path).into_owned()); }
            Change::RefreshEntry(path) => { entries.insert(index::dir_key(&path).into_owned()); }
            Change::Upsert(path) => { directories.insert(index::dir_key(&path).into_owned()); }
        }
    }
    let mut missing=Vec::new();
    let historic:std::collections::HashSet<_>=removes.iter().map(String::as_str).collect();
    let renamed_away=|path:&str| -> bool {
        if !historic.contains(path) {return false;}
        std::fs::canonicalize(reconcile::directory_path(path)).is_ok_and(|p|platform::usn::disk_path(&p.to_string_lossy())!=path)
    };
    for root in &trees {
        if root.rsplit_once('/').is_some_and(|(parent,_)| covered_path(parent,&trees)) {continue;}
        if reconcile::excluded_path(root,&cfg.excludes) || renamed_away(root) {continue;}
        match reconcile::refresh_entry(root,cfg.index_extra_fields)? {
            Some(entry) => {
                let dir=entry.is_dir && !reconcile::is_directory_link(Path::new(root));
                add_entry(entry)?;
                if dir { reconcile::walk_stream(std::slice::from_ref(root),&cfg.excludes,&mut add_entry)?; }
            }
            None => missing.push(root.clone()),
        }
    }
    for path in entries {
        if covered_path(&path,&trees) || reconcile::excluded_path(&path,&cfg.excludes) || renamed_away(&path) {continue;}
        if let Some(entry)=reconcile::refresh_entry(&path,cfg.index_extra_fields)? {add_entry(entry)?;} else {missing.push(path);}
    }
    removes.extend(missing);
    for dir in directories {
        if !reconcile::excluded_path(&dir,&cfg.excludes) {
            match reconcile::list_dir_stream(&dir,&cfg.excludes,&mut add_entry) {
                Ok(()) => {},
                Err(_) if !reconcile::directory_path(&dir).exists() => {},
                Err(e) => return Err(e),
            }
        }
    }
    index::disk::apply(file,puts,removes,checkpoint)
}

#[cfg(windows)]
fn publish_disk(s:&Shared,key:&str,source:&Path,cfg:&Config) -> Result<()> {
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

#[cfg(windows)]
fn disk_groups(cfg:&Config) -> std::collections::BTreeMap<String,Config> {
    platform::usn::group_roots(&cfg.roots).into_iter().map(|(drive,roots)| {
        let mut part=cfg.clone();
        part.roots=roots;
        (drive.unwrap_or_else(||"other".into()),part)
    }).collect()
}

#[cfg(windows)]
fn in_disk_scope(path:&str,roots:&[String])->bool {
    roots.iter().any(|root| {
        let root=index::dir_key(root);
        path==root || path.strip_prefix(&*root).is_some_and(|tail|tail.starts_with('/'))
    })
}

#[cfg(windows)]
fn restore_disk(s:&Shared,key:&str,all:&Config,part:&Config,base:u64,weight:u64)->Result<Option<std::path::PathBuf>> {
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
fn reconcile_disk(s:&Shared, reuse:bool) -> Result<()> {
    let _scan=s.scan_lock.lock().map_err(|_|AppError::new("DISK_INDEX","对账锁不可用"))?;
    let cfg=s.cfg.read().map_err(|_|AppError::new("DISK_INDEX","配置读不了"))?.clone();
    let disk=s.disk.as_ref().unwrap();
    let revision=disk.revisions.load(Ordering::Acquire);
    let was_dirty=s.need_rescan.swap(false,Ordering::AcqRel);
    let was_fresh=s.fresh.load(Ordering::Acquire);
    if reuse || was_dirty || !was_fresh {s.progress.start("准备磁盘索引");}
    let result:Result<bool>=(|| {
        let groups=disk_groups(&cfg);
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

#[cfg(windows)]
fn load_disk(s:Shared,cfg:Config) {
    // Native watch starts before reading the snapshot; changes still queued
    // when the initial generation publishes are consumed by the collector.
    let mut watcher=if cfg.native_collector {platform::windows::create_bounded(&cfg).ok()}else{None};
    if let Ok(mut v)=s.index_source.write(){*v="磁盘索引（预览）".into();}
    if let Ok(mut v)=s.collector_mode.write(){*v=watcher.as_ref().map_or("无实时监听", |w|w.name()).into();}
    let bg=s.clone();
    let low_priority=cfg.low_priority;
    thread::spawn(move|| {
        if low_priority { bg.reconcile_low_priority.store(platform::lower_background_priority(),Ordering::Relaxed); }
        let _=reconcile_disk(&bg,true);
        reconcile_loop(bg,true);
    });
    let mut ticks=0_u64;
    while !s.stop.load(Ordering::Acquire) {
        ticks+=1;
        // 即使某批通知写入失败或锁被对账占用，也按当前索引真实值刷新对象数。
        if ticks%2==0 { let _=s.disk.as_ref().unwrap().refresh_count(); }
        if let Some(watch)=watcher.as_mut() {
            if let Ok(events)=watch.poll() {
                if !events.is_empty() {
                    let disk=s.disk.as_ref().unwrap();
                    let overflows=events.iter().filter(|event|matches!(event,FsEvent::NeedFullRescan)).count() as u64;
                    if overflows!=0 { s.event_overflows.fetch_add(overflows,Ordering::Relaxed); }
                    let result=(|| {
                        let _writer=disk.writes.lock().map_err(|_|AppError::new("DISK_INDEX","写入锁不可用"))?;
                        let records=disk_event_changes(&events);
                        let mut by_disk=std::collections::BTreeMap::<_,Vec<_>>::new();
                        for record in records {
                            let path=match &record {Change::Upsert(p)|Change::Remove(p)|Change::RefreshTree(p)|Change::RefreshEntry(p)=>p,
                                Change::Rescan=>{request_reconcile(&s);continue;}};
                            let key=platform::mft::volume_of(path).unwrap_or_else(||"other".into());
                            by_disk.entry(key).or_default().push(record);
                        }
                        let files=disk.active()?;
                        for (key,part) in disk_groups(&cfg) {
                            if let (Some(file),Some(records))=(files.get(&key),by_disk.remove(&key)) {
                                if disk_update_records(file,&part,records,None).is_err(){request_reconcile(&s);}
                            }
                        }
                        Ok::<_,AppError>(())
                    })();
                    if result.is_err() { request_reconcile(&s); }
                }
            } else { request_reconcile(&s); }
            if watch.degraded_reason().is_some() { watcher=None; request_reconcile(&s); }
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn load_startup(s: Shared, cfg: Config) {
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

fn startup_root_updates(s: &Shared, cfg: &Config) -> Vec<(String, Vec<Entry>)> {
    if !cfg.quick_check_on_start { return Vec::new(); }
    let updates: Vec<_> = cfg.roots.iter().filter_map(|root| {
        reconcile::list_dir(root, &cfg.excludes).ok().map(|fresh| (root.clone(), fresh))
    }).collect();
    s.startup_quick_check_roots.store(updates.len() as u64, Ordering::Relaxed);
    updates
}


pub fn start(cfg: Config) -> Result<String> {
    start_impl(cfg,None)
}

/// Explicit opt-in Windows integration. Never replaces the legacy snapshot or
/// attaches to the existing service: caller supplies an independent socket.
#[cfg(windows)]
pub fn start_disk_preview(cfg: Config, home: std::path::PathBuf) -> Result<String> {
    let home=std::path::absolute(home).map_err(|e|AppError::new("INVALID_ARGUMENT",e.to_string()))?;
    let socket=cfg.socket_path.as_str();
    const PREFIX:&str="diskseek-preview-";
    if !socket.starts_with(PREFIX) || socket.len()>100 || socket.len()<=PREFIX.len() || !socket.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-') {
        return Err(AppError::new("INVALID_ARGUMENT","实验索引必须使用自己的通道"));
    }
    let permission=crate::platform::security::Security::owner_and_system(true)
        .map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
    match std::fs::symlink_metadata(&home) {
        Err(e) if e.kind()==std::io::ErrorKind::NotFound => {
            use std::io::Write;
            permission.create_new_dir(&home).map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
            let mut kind=std::fs::OpenOptions::new().write(true).create_new(true).open(home.join("diskseek-preview-v1"))
                .map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
            kind.write_all(b"diskseek disk preview v1").and_then(|_|kind.sync_all())
                .map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
        }
        Ok(meta) if meta.is_dir() && !reconcile::is_directory_link(&home) && home.join("diskseek-preview-v1").is_file() => {
            permission.protect_path(&home).map_err(|e|AppError::new("DISK_INDEX",e.to_string()))?;
        }
        _=>return Err(AppError::new("DISK_INDEX","只接受空闲的新目录或之前的实验目录")),
    }
    let _exclusive=open_disk_lock(&home)?;
    let mut cfg=cfg;
    let normalized=platform::usn::disk_path(&home.to_string_lossy());
    cfg.state_dir=normalized;
    start_impl(cfg,Some(home))
}

#[cfg(windows)]
fn open_disk_lock(home:&Path)->Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0)
        .open(home.join("worker.lock")).map_err(|e|AppError::new("DISK_INDEX",format!("实验索引已有写入方或无权限：{e}")))
}

fn start_impl(cfg: Config, #[cfg_attr(not(windows),allow(unused_variables))] disk_home: Option<std::path::PathBuf>) -> Result<String> {
    if cfg.roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "serve 要 --root 指定要索引的目录"));
    }
    let shared = Shared {
        index: Arc::new(RwLock::new(Index { entries: Vec::new() })),
        cfg: Arc::new(RwLock::new(cfg.clone())),
        fresh: Arc::new(AtomicBool::new(false)),
        state: Arc::new(RwLock::new("building".into())),
        last_reconcile: Arc::new(AtomicI64::new(0)),
            startup_snapshot_at: Arc::new(AtomicI64::new(0)),
        stop: Arc::new(AtomicBool::new(false)),
        collector_mode: Arc::new(RwLock::new("初始化中".into())),
        degraded: Arc::new(RwLock::new(None)),
        index_source: Arc::new(RwLock::new("快照 + 增量重放".into())),
        need_rescan: Arc::new(AtomicBool::new(false)),
        progress: crate::progress::Progress::new(),
        degraded_volumes: Arc::new(RwLock::new(Vec::new())),
        first_index_ready: Arc::new(AtomicBool::new(false)),
        scan_lock: Arc::new(Mutex::new(())),
        next_snapshot_slot: Arc::new(Mutex::new(None)),
        reconcile_low_priority: Arc::new(AtomicBool::new(false)),
        collector_low_priority: Arc::new(AtomicBool::new(false)),
        startup_quick_check_roots: Arc::new(AtomicU64::new(0)),
        snapshot_extra_fields: Arc::new(AtomicBool::new(false)),
        event_overflows: Default::default(), completed_reconciles: Default::default(),
        record_lock: Default::default(),
        #[cfg(windows)]
        disk: disk_home.map(|home| Arc::new(DiskWorker {home,generations:Default::default(),writes:Default::default(),queries:Default::default(),total:Default::default(),revisions:Default::default()})),
    };
    let mut listener = ipc::server(&cfg.socket_path)?;
    // 常驻模式下也在终端显示扫盘进度，不然用户不知道后台扫到哪了。
    if cfg.progress {
        let shown = shared.clone();
        thread::spawn(move || {
            let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
            let mut last = String::new();
            while !shown.stop.load(Ordering::Relaxed) {
                if shown.progress.active() {
                    let key = format!("{:.2}|{}", shown.progress.percent(), shown.progress.stage());
                    if key != last {
                        if tty {
                            eprint!("\r扫描进度 {}", shown.progress.render());
                        } else {
                            eprintln!("扫描进度 {}", shown.progress.render());
                        }
                        last = key;
                    }
                }
                thread::sleep(Duration::from_millis(200));
            }
            if tty && !last.is_empty() {
                eprintln!("\r扫描进度 {}", shown.progress.render());
            }
        });
    }
    let loader = shared.clone();
    let load_cfg = cfg.clone();
    thread::spawn(move || load_startup(loader, load_cfg));
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok(conn) => {
                let s = shared.clone();
                thread::spawn(move || handle_conn(conn, s));
            }
            Err(_) => {
                if shared.stop.load(Ordering::Relaxed) { break; }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    Ok(ok_reply(None, vec![("stopped", Json::B(true))]))
}

fn round_trip(cfg: &Config, fields: Vec<(String, Json)>) -> Result<String> {
    let line = Json::O(fields).text();
    let mut client = ipc::client(&cfg.socket_path)?;
    client.write_line(&line)
        .map_err(|e| AppError::new("INTERNAL", format!("请求发不出去：{}", e)))?;
    match client.read_line() {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err(AppError::new("INTERNAL", "常驻服务没回话就断开了")),
        Err(e) => Err(AppError::new("INTERNAL", format!("读响应失败：{}", e))),
    }
}

pub fn remote_search(cfg: &Config, text: &str, limit: Option<usize>, cursor: Option<&str>,
                     case_sensitive: bool, regex_mode: bool, require_fresh: bool) -> Result<String> {
    let mut fields: Vec<(String, Json)> = vec![
        ("op".into(), Json::S("search".into())),
        ("text".into(), Json::S(text.into())),
        ("case_sensitive".into(), Json::B(case_sensitive)),
        ("regex".into(), Json::B(regex_mode)),
    ];
    if require_fresh { fields.push(("require_fresh".into(), Json::B(true))); }
    if let Some(n) = limit { fields.push(("limit".into(), Json::U(n as u64))); }
    if let Some(c) = cursor { fields.push(("cursor".into(), Json::S(c.into()))); }
    round_trip(cfg, fields)
}

pub fn remote_status(cfg: &Config) -> Result<String> {
    round_trip(cfg, vec![("op".into(), Json::S("status".into()))])
}

pub fn remote_rescan(cfg: &Config) -> Result<String> {
    round_trip(cfg, vec![("op".into(), Json::S("rescan".into()))])
}

pub fn remote_shutdown(cfg: &Config) -> Result<String> {
    let reply = round_trip(cfg, vec![("op".into(), Json::S("shutdown".into()))])?;
    if let Ok(mut wake) = ipc::client(&cfg.socket_path) {
        let _ = wake.write_line("");
    }
    Ok(reply)
}
