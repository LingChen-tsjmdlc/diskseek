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
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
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
    pub stop: Arc<AtomicBool>,
    pub collector_mode: Arc<RwLock<String>>,
    pub degraded: Arc<RwLock<Option<String>>>,
    pub index_source: Arc<RwLock<String>>,
    pub need_rescan: Arc<AtomicBool>,
    pub progress: Arc<crate::progress::Progress>,
    pub degraded_volumes: Arc<RwLock<Vec<String>>>,
    first_index_ready: Arc<AtomicBool>,
    scan_lock: Arc<Mutex<()>>,
    reconcile_low_priority: Arc<AtomicBool>,
    collector_low_priority: Arc<AtomicBool>,
    startup_quick_check_roots: usize,
    snapshot_extra_fields: Arc<AtomicBool>,
    event_overflows: Arc<std::sync::atomic::AtomicU64>,
    completed_reconciles: Arc<std::sync::atomic::AtomicU64>,
    record_lock: Arc<Mutex<()>>,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn set_state(s: &Shared, v: &str) {
    if let Ok(mut g) = s.state.write() { *g = v.to_string(); }
}

// 对账开始时记下流水位置；换表前把这段时间里的变化补回新索引，避免刚进索引的文件被冲掉。
// 返回追平到的序号：水位只推到这个位置，之后新写的记录留给下次重放。
fn replay_into(idx: &mut Index, record_path: &str, seq_before: u64,
               excludes: &[String], roots: &[String]) -> u64 {
    let latest = if record_path.is_empty() {
        seq_before
    } else {
        match changes::load_since(record_path, seq_before) {
            Ok((records, latest)) => {
                let _ = changes::apply(idx, &records, excludes);
                latest
            }
            Err(_) => seq_before,
        }
    };
    // 扫描要几分钟，换表前重列每个根目录这一层，把扫描期间新建的文件按磁盘现状补回来。
    for root in roots {
        if let Ok(fresh) = reconcile::list_dir(root, excludes) {
            idx.replace_dir(root, fresh);
        }
    }
    latest
}

fn do_reconcile(s: &Shared) -> Result<()> {
    let _scan = s.scan_lock.lock().map_err(|_| AppError::new("INTERNAL", "对账锁不可用"))?;
    s.need_rescan.store(false, Ordering::Relaxed);
    let cfg = s.cfg.read().map_err(|_| AppError::new("INTERNAL", "配置读不了"))?.clone();
    if !s.first_index_ready.load(Ordering::Acquire) { set_state(s, "building"); }
    let result: Result<()> = (|| {
        let seq_before = {
            let _record = s.record_lock.lock().map_err(|_| AppError::new("INTERNAL", "变更流水锁不可用"))?;
            changes::last_seq(&cfg.service_record_path)
        };
        #[cfg(windows)]
        let usn_before = platform::usn::current_usn(&cfg.roots).ok();
        let out = reconcile::full_scan(&cfg.roots, &cfg.excludes, cfg.mft_first,
            Some(&s.progress), cfg.low_priority)?;
        let mut idx = out.index;
        s.progress.set_stage("补齐扫描期间的变化");
        let saved_seq = {
            let _record = s.record_lock.lock().map_err(|_| AppError::new("INTERNAL", "变更流水锁不可用"))?;
            replay_into(&mut idx, &cfg.service_record_path, seq_before, &cfg.excludes, &cfg.roots)
        };
        s.progress.set_stage("写索引快照");
        index::snapshot::save(Path::new(&cfg.snapshot_path), &idx, cfg.index_extra_fields)?;
        s.progress.set_stage("发布索引");
        {
            let _record = s.record_lock.lock().map_err(|_| AppError::new("INTERNAL", "变更流水锁不可用"))?;
            let (records, _) = changes::load_since(&cfg.service_record_path, saved_seq)?;
            if changes::apply(&mut idx, &records, &cfg.excludes)? {
                s.need_rescan.store(true, Ordering::Relaxed);
            }
            let mut cur = s.index.write().map_err(|_| AppError::new("INTERNAL", "索引写不了"))?;
            *cur = idx;
            s.snapshot_extra_fields.store(cfg.index_extra_fields, Ordering::Relaxed);
        }
        if !cfg.service_record_path.is_empty() {
            changes::write_watermark(&cfg.state_dir, saved_seq)?;
        }
        #[cfg(windows)]
        if let Some(usn) = usn_before { platform::usn::write_cursor(&cfg.state_dir, usn)?; }
        if let Ok(mut g) = s.index_source.write() { *g = out.index_source.into(); }
        if let Ok(mut g) = s.degraded_volumes.write() { *g = out.degraded_volumes; }
        if let Ok(mut g) = s.degraded.write() { *g = out.degraded_reason; }
        s.last_reconcile.store(now(), Ordering::Relaxed);
        s.fresh.store(true, Ordering::Relaxed);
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

fn reconcile_loop(s: Shared) {
    if s.cfg.read().map(|c| c.low_priority).unwrap_or(false) {
        s.reconcile_low_priority.store(platform::lower_background_priority(), Ordering::Relaxed);
    }
    loop {
        if s.stop.load(Ordering::Relaxed) { return; }
        let _ = do_reconcile(&s);
        let interval = s.cfg.read()
            .map(|c| c.reconcile_interval_secs.max(1))
            .unwrap_or(300);
        // 每秒看一眼溢出标志；溢出在高频写入下会连发，合并成一次重扫，不排队。
        for waited in 0..interval {
            if s.stop.load(Ordering::Relaxed) { return; }
            if waited > 0 && s.need_rescan.load(Ordering::Relaxed) { break; }
            thread::sleep(Duration::from_secs(1));
        }
    }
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
                if let Ok(mut idx) = s.index.write() {
                    idx.remove_prefix(&d);
                }
                Vec::new()
            }
            FsEvent::NeedFullRescan => {
                // 溢出不在这里同步跑全量对账，否则采集线程被几分钟的扫描堵死。
                // 立刻重列根目录这一层，让刚发生的变化马上可见，全量重扫由后台补。
                s.event_overflows.fetch_add(1, Ordering::Relaxed);
                s.need_rescan.store(true, Ordering::Relaxed);
                roots.clone()
            }
        };
        for dir in dirty_dirs {
            if excludes.iter().any(|pattern| reconcile::glob_match(pattern, &dir)) { continue; }
            if pending.contains_key(&dir) { continue; }
            match reconcile::list_dir(&dir, &excludes) {
                Ok(fresh) => { pending.insert(dir, fresh); }
                Err(_) if !Path::new(&dir).exists() => {},
                Err(_) => need_full = true,
            }
        }
    }
    if !pending.is_empty() {
        let updates: Vec<(String, Vec<Entry>)> = pending.into_iter().collect();
        if let Ok(mut idx) = s.index.write() {
            idx.replace_dirs(updates);
        }
    }
    if need_full {
        s.need_rescan.store(true, Ordering::Relaxed);
    }
}

fn record_events(s: &Shared, events: &[FsEvent]) {
    let records: Vec<Change> = events.iter().flat_map(changes::from_event).collect();
    if records.is_empty() { return; }
    let path = s.cfg.read().map(|c| c.service_record_path.clone()).unwrap_or_default();
    if path.is_empty() { return; }
    if let Ok(_record) = s.record_lock.lock() {
        if changes::append(&path, &records).is_err() {
            s.need_rescan.store(true, Ordering::Relaxed);
        }
    }
}

fn collect_loop(s: Shared, roots: Vec<String>, excludes: Vec<String>, native: bool) {
    if s.cfg.read().map(|c| c.low_priority).unwrap_or(false) {
        s.collector_low_priority.store(platform::lower_background_priority(), Ordering::Relaxed);
    }
    // 只有要用快检兜底时才预热它；原生采集器可用时不做首次全盘目录遍历，
    // 否则上百万条规模下要几分钟才建得起来，这段时间里新文件事件全丢。
    let mut fallback = Collector::new(roots, excludes);
    if !native {
        let _ = fallback.poll();
    }
    let mut primary: Option<Box<dyn NativeCollector>> = if native {
        match s.cfg.read() {
            Ok(c) => match platform::create(&c) {
                Ok(collector) => {
                    if let Ok(mut g) = s.collector_mode.write() {
                        *g = collector.name().to_string();
                    }
                    Some(collector)
                }
                Err(e) => {
                    if let Ok(mut g) = s.degraded.write() {
                        *g = Some(e.message.clone());
                    }
                    if let Ok(mut g) = s.collector_mode.write() {
                        *g = "目录快检（降级：原生采集建不起来）".into();
                    }
                    None
                }
            },
            Err(_) => None,
        }
    } else {
        if let Ok(mut g) = s.collector_mode.write() {
            *g = "目录快检（配置里关掉了原生采集）".into();
        }
        None
    };
    loop {
        if s.stop.load(Ordering::Relaxed) { return; }
        if let Some(c) = primary.as_mut() {
            match c.poll() {
                Ok(events) if !events.is_empty() => {
                    record_events(&s, &events);
                    apply_events(&s, events);
                }
                Ok(_) => {}
                Err(_) => s.need_rescan.store(true, Ordering::Relaxed),
            }
            if let Some(reason) = c.degraded_reason() {
                if let Ok(mut g) = s.degraded.write() { *g = Some(reason); }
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
                Err(_) => s.need_rescan.store(true, Ordering::Relaxed),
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
    if text.is_empty() {
        return err_reply(id, "INVALID_ARGUMENT", "text 不能为空");
    }
    if !s.first_index_ready.load(Ordering::Acquire) {
        if s.state.read().is_ok_and(|state| state.as_str() == "failed") {
            return err_reply(id, "INDEX_BUILD_FAILED", "首次建索引失败，请查看状态中的原因");
        }
        return err_reply(id, "INDEX_BUILDING", "索引还在建，稍后再查");
    }
    let regex_mode = req.get("regex").and_then(|v| v.as_bool()).unwrap_or(false);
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
    let (total, items, next) = match s.index.read() {
        Ok(idx) => {
            let (total, page, next) = if let Some(re) = &compiled {
                if case_sensitive {
                    idx.search(Index::regex_matcher(re), limit, cursor, max_batch)
                } else {
                    let lowered = re;
                    idx.search(|name: &str| lowered.is_match(&name.to_lowercase()),
                        limit, cursor, max_batch)
                }
            } else {
                idx.search(Index::literal_matcher(text, case_sensitive),
                    limit, cursor, max_batch)
            };
            let extra_fields = extra_fields && s.snapshot_extra_fields.load(Ordering::Relaxed);
            let items: Vec<Json> = page.iter().map(|e| index::entry_json(*e, extra_fields)).collect();
            (total, items, next)
        }
        Err(_) => return err_reply(id, "INTERNAL", "索引读不了"),
    };
    let mut extra: Vec<(&str, Json)> = vec![
        ("fresh", Json::B(s.fresh.load(Ordering::Relaxed))),
        ("total", Json::U(total as u64)),
        ("items", Json::A(items)),
    ];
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
            dir: path.rsplit_once('/').map(|x| x.0).unwrap_or("").into(),
            is_dir: false, ext: String::new(), size: 1, mtime: 1, parent_mtime: 1,
        }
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
        let latest = replay_into(&mut idx, &p, before, &[], &[]);
        assert_eq!(latest, seq);
        assert!(idx.entries.is_empty());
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
            stop: Arc::new(AtomicBool::new(false)),
            collector_mode: Arc::new(RwLock::new("测试中".into())),
            degraded: Arc::new(RwLock::new(None)),
            index_source: Arc::new(RwLock::new("主文件表（顺序读总表）".into())),
            need_rescan: Arc::new(AtomicBool::new(false)),
            progress: crate::progress::Progress::new(),
            degraded_volumes: Arc::new(RwLock::new(vec!["D:".into()])),
            first_index_ready: Arc::new(AtomicBool::new(state == "ready")),
            scan_lock: Arc::new(Mutex::new(())),
            reconcile_low_priority: Arc::new(AtomicBool::new(false)),
            collector_low_priority: Arc::new(AtomicBool::new(false)),
            startup_quick_check_roots: 0,
            snapshot_extra_fields: Arc::new(AtomicBool::new(false)),
            event_overflows: Default::default(), completed_reconciles: Default::default(),
            record_lock: Default::default(),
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
    fn overflow_is_visible_and_requests_reconcile() {
        let s = test_shared("ready", true, Vec::new());
        apply_events(&s, vec![FsEvent::NeedFullRescan]);
        let reply = json::parse(&status_reply(None, &s)).unwrap();
        assert_eq!(reply.get("event_overflows").and_then(Json::as_i64), Some(1));
        assert_eq!(reply.get("rescan_pending").and_then(Json::as_bool), Some(true));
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
    ok_reply(id, vec![
        ("state", Json::S(state)),
        ("file_count", Json::U(if s.first_index_ready.load(Ordering::Acquire) { file_count } else { 0 })),
        ("fresh", Json::B(s.fresh.load(Ordering::Relaxed))),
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
        ("startup_quick_check_roots", Json::U(s.startup_quick_check_roots as u64)),
        ("snapshot_extra_fields", Json::B(s.snapshot_extra_fields.load(Ordering::Relaxed))),
        ("event_overflows", Json::U(s.event_overflows.load(Ordering::Relaxed))),
        ("completed_reconciles", Json::U(s.completed_reconciles.load(Ordering::Relaxed))),
        ("rescan_pending", Json::B(s.need_rescan.load(Ordering::Relaxed))),
        ("snapshot_format_version", Json::U(index::snapshot::VERSION as u64)),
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
        "search" => (search_reply(&req, id, s), false),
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
        "reload" => (reload_reply(id, s), false),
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

pub fn start(cfg: Config) -> Result<String> {
    if cfg.roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "serve 要 --root 指定要索引的目录"));
    }
    let mut startup_note: Option<String> = None;
    let (mut initial, snapshot_at, snapshot_has_extra) = match index::snapshot::load(Path::new(&cfg.snapshot_path)) {
        Ok((idx, at, extra)) => (idx, Some(at), extra),
        Err(_) => (Index { entries: Vec::new() }, None, false),
    };
    #[cfg(windows)]
    if snapshot_at.is_some() {
        match platform::usn::replay(&cfg.roots, &cfg.state_dir) {
            Ok(records) if !records.is_empty() => { changes::append(&cfg.service_record_path, &records)?; }
            Ok(_) => {}
            Err(e) => startup_note = Some(e.message),
        }
    }
    let watermark = changes::read_watermark(&cfg.state_dir);
    let (records, _) = changes::load_since(&cfg.service_record_path, watermark)?;
    let replay_incomplete = changes::apply(&mut initial, &records, &cfg.excludes)?;
    if replay_incomplete && startup_note.is_none() {
        startup_note = Some("变更流水需要全量重建".into());
    }
    let mut quick_checked = 0;
    if cfg.quick_check_on_start {
        for root in &cfg.roots {
            if let Ok(fresh) = reconcile::list_dir(root, &cfg.excludes) {
                initial.replace_dir(root, fresh);
                quick_checked += 1;
            }
        }
    }
    let complete = snapshot_at.is_some();
    let caught_up = complete && startup_note.is_none();
    let shared = Shared {
        index: Arc::new(RwLock::new(initial)),
        cfg: Arc::new(RwLock::new(cfg.clone())),
        fresh: Arc::new(AtomicBool::new(caught_up)),
        state: Arc::new(RwLock::new(if complete { "ready" } else { "building" }.into())),
        last_reconcile: Arc::new(AtomicI64::new(snapshot_at.unwrap_or(0))),
        stop: Arc::new(AtomicBool::new(false)),
        collector_mode: Arc::new(RwLock::new("初始化中".into())),
        degraded: Arc::new(RwLock::new(startup_note)),
        index_source: Arc::new(RwLock::new("快照 + 增量重放".into())),
        need_rescan: Arc::new(AtomicBool::new(false)),
        progress: crate::progress::Progress::new(),
        degraded_volumes: Arc::new(RwLock::new(Vec::new())),
        first_index_ready: Arc::new(AtomicBool::new(complete)),
        scan_lock: Arc::new(Mutex::new(())),
        reconcile_low_priority: Arc::new(AtomicBool::new(false)),
        collector_low_priority: Arc::new(AtomicBool::new(false)),
        startup_quick_check_roots: quick_checked,
        snapshot_extra_fields: Arc::new(AtomicBool::new(snapshot_has_extra)),
        event_overflows: Default::default(), completed_reconciles: Default::default(),
        record_lock: Default::default(),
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
    let bg = shared.clone();
    thread::spawn(move || reconcile_loop(bg));
    let poller = shared.clone();
    let roots = cfg.roots.clone();
    let excludes = cfg.excludes.clone();
    let native = cfg.native_collector;
    thread::spawn(move || collect_loop(poller, roots, excludes, native));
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
                     case_sensitive: bool, regex_mode: bool) -> Result<String> {
    let mut fields: Vec<(String, Json)> = vec![
        ("op".into(), Json::S("search".into())),
        ("text".into(), Json::S(text.into())),
        ("case_sensitive".into(), Json::B(case_sensitive)),
        ("regex".into(), Json::B(regex_mode)),
    ];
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
