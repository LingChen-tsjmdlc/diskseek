#![allow(unused_imports)]
use super::*;
use crate::reconcile as scan_reconcile;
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
#[cfg(test)]
mod reconcile_tests {
    use super::*;
    use crate::index::Entry;

    /// 构造测试用条目。
    pub(crate) fn entry(path: &str) -> Entry {
        Entry {
            path: path.into(), name: path.rsplit('/').next().unwrap().into(),
            is_dir: false, size: 1, mtime: 1, parent_mtime: 1,
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "需要管理员权限、真实主目录和另一块 NTFS 卷上的隔离目录"]
    /// 验证真实主目录与第二卷重启。
    pub(crate) fn real_home_and_second_volume_restart() {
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
        let scanned = crate::reconcile::full_scan(&cfg.roots, &cfg.excludes, cfg.mft_first, Some(&progress), cfg.low_priority).unwrap();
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
    /// 测量经管道启动整盘索引。
    pub(crate) fn measure_full_disk_startup_over_ipc() {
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
    /// 验证重放能补回扫描期间的变更。
    pub(crate) fn replay_into_restores_changes_made_during_scan() {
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

    /// 构造测试用共享状态。
    pub(crate) fn test_shared(state: &str, fresh: bool, entries: Vec<Entry>) -> Shared {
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
            disk: None,
        }
    }

    #[cfg(windows)]
    struct DiskTestHome(std::path::PathBuf);

    #[cfg(windows)]
    impl DiskTestHome {
        /// 创建独立的磁盘索引测试目录和共享状态。
        fn new(label: &str) -> (Self, Shared) {
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "diskseek-reclaim-{label}-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
            ));
            std::fs::create_dir(&root).unwrap();
            let home = Self(root);
            let lock = std::fs::File::create(home.0.join("worker.lock")).unwrap();
            let mut shared = test_shared("ready", true, Vec::new());
            shared.disk = Some(Arc::new(DiskWorker::new(home.0.clone(), lock)));
            (home, shared)
        }

        /// 建立包含一个文件的小索引并发布为当前代。
        fn publish_fixture(&self, s: &Shared, key: &str) -> std::path::PathBuf {
            let source = self.0.join("files");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("sample.txt"), b"sample").unwrap();
            let roots = [source.to_string_lossy().into_owned()];
            let disk = s.disk.as_ref().unwrap();
            let dir = disk.allocate();
            let index = index::disk::build_walk(&dir, &roots, &[]).unwrap();
            let _write = disk.writes.lock().unwrap();
            publish_disk(s, key, &index.file, &Config::default()).unwrap();
            dir
        }
    }

    #[cfg(windows)]
    impl Drop for DiskTestHome {
        /// 移除测试独占创建的临时目录。
        fn drop(&mut self) {
            if self.0.canonicalize().is_ok_and(|path| path == self.0) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn delta_limit_compacts_and_commits_the_rejected_batch_to_the_new_generation() {
        let (home, s) = DiskTestHome::new("compact");
        let old = home.publish_fixture(&s, "C").join("index.sqlite");
        let checkpoint = index::snapshot::Checkpoint { watermark: 10, ..Default::default() };
        let db = index::disk::Db::open(&old, true).unwrap();
        db.exec("PRAGMA journal_mode=WAL;
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100000)
            INSERT INTO delta SELECT 'C:/synthetic-'||printf('%06d',i),NULL,'synthetic',0,0,0,0,0 FROM n;").unwrap();
        index::disk::write_checkpoint(&db, &checkpoint).unwrap();
        drop(db);

        let root = platform::index_path(&home.0.join("files").to_string_lossy());
        let added = format!("{root}/after.txt");
        std::fs::write(&added, b"change").unwrap();
        let cfg = Config { roots: vec![root], ..Config::default() };
        let next = index::snapshot::Checkpoint { watermark: 11, ..Default::default() };
        let disk = s.disk.as_ref().unwrap();
        let query = disk.queries.lock().unwrap();
        let new = apply_replay_batch(&s, &old, "C", &cfg, &[Change::RefreshEntry(added)], &next, 0, 10_000)
            .unwrap().unwrap();
        assert_ne!(old, new);
        assert_eq!(disk.active().unwrap()["C"], new);
        assert_eq!(index::disk::checkpoint(&old).unwrap(), Some(checkpoint));
        assert_eq!(index::disk::checkpoint(&new).unwrap(), Some(next));
        let new_db = index::disk::Db::open(&new, false).unwrap();
        assert_eq!(new_db.one_i("SELECT count(*) FROM delta WHERE name='after.txt'").unwrap(), 1);
        assert_eq!(new_db.one_i("SELECT count(*) FROM delta").unwrap(), 1);
        drop(new_db);
        drop(query);
    }

    #[cfg(windows)]
    #[test]
    /// 验证切换后正在查询的旧代仍可读，查询结束后才回收。
    fn reclaim_waits_for_old_query_and_keeps_current_generations() {
        let (home, s) = DiskTestHome::new("switch");
        let old = home.publish_fixture(&s, "C");
        let other = home.publish_fixture(&s, "D");
        let disk = s.disk.as_ref().unwrap();
        disk.generations.write().unwrap().remove("D");
        let unknown = disk.allocate();
        std::fs::create_dir(&unknown).unwrap();
        std::fs::write(unknown.join("unrelated.txt"), b"keep").unwrap();
        thread::scope(|scope| {
            let query = disk.queries.lock().unwrap();
            let old_files = disk.active().unwrap();
            let current = home.publish_fixture(&s, "C");
            let (finished, wait) = std::sync::mpsc::channel();
            let shared = &s;
            scope.spawn(move || {
                reconcile_disk(shared, false).unwrap();
                finished.send(()).unwrap();
            });
            assert_eq!(wait.recv_timeout(Duration::from_millis(100)), Err(std::sync::mpsc::RecvTimeoutError::Timeout));
            assert_eq!(index::disk::DiskIndex::open(&old_files["C"]).unwrap().visible_count().unwrap(), 1);
            drop(query);
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(!old.exists());
            assert!(current.join("index.sqlite").is_file());
            assert!(other.join("index.sqlite").is_file());
            assert!(unknown.join("unrelated.txt").is_file());
        });
    }

    #[cfg(windows)]
    #[test]
    /// 验证扫描根不存在导致建库失败时回收候选，并保留当前索引。
    fn failed_rebuild_reclaims_partial_generation() {
        let (home, s) = DiskTestHome::new("failure");
        let missing = home.0.join("missing");
        let root = platform::usn::disk_path(&missing.to_string_lossy());
        let key = platform::mft::volume_of(&root).unwrap();
        let current = home.publish_fixture(&s, &key);
        {
            let mut cfg = s.cfg.write().unwrap();
            cfg.roots = vec![root];
            cfg.state_dir = home.0.join("state").to_string_lossy().into_owned();
        }
        reconcile_disk(&s, false).unwrap();
        let disk = s.disk.as_ref().unwrap();
        assert!(!is_fresh(&s));
        assert_eq!(disk.active().unwrap()[&key], current.join("index.sqlite"));
        assert_eq!(std::fs::read_to_string(home.0.join(format!("active-{key}"))).unwrap(), current.file_name().unwrap().to_str().unwrap());
        let directories: Vec<_> = std::fs::read_dir(&home.0).unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with("generation-"))
            .collect();
        assert_eq!(directories, [current]);
    }

    #[test]
    /// 验证快检有结果时仍报告建索引中。
    pub(crate) fn index_building_is_reported_even_if_quick_check_found_entries() {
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
    /// 验证空搜索浏览分页。
    pub(crate) fn browse_pages_the_existing_index_without_changing_empty_search() {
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
    /// 验证类型筛选先于计数与分页。
    pub(crate) fn kind_filter_applies_before_counting_and_paging() {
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
    /// 验证启动快照可搜但严格搜索等待。
    pub(crate) fn startup_snapshot_is_searchable_but_strict_search_waits() {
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
    /// 验证多余恢复扫描退避。
    pub(crate) fn redundant_recovery_scans_back_off_without_delaying_regular_reconcile() {
        assert_eq!((0..7).map(|n| rescan_delay_secs(300, n)).collect::<Vec<_>>(),
            vec![30, 60, 120, 240, 300, 300, 300]);
        assert_eq!(rescan_delay_secs(15, 3), 15);
    }

    #[cfg(windows)]
    #[test]
    /// 验证事件突发不触发额外对账。
    pub(crate) fn complete_event_burst_updates_search_without_scheduling_rescan() {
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
    /// 验证通知丢失可见且触发对账。
    pub(crate) fn overflow_is_visible_and_requests_reconcile() {
        let s = test_shared("ready", true, Vec::new());
        apply_events(&s, vec![FsEvent::NeedFullRescan]);
        let reply = json::parse(&status_reply(None, &s)).unwrap();
        assert_eq!(reply.get("event_overflows").and_then(Json::as_i64), Some(1));
        assert_eq!(reply.get("rescan_pending").and_then(Json::as_bool), Some(true));
        assert_eq!(reply.get("fresh").and_then(Json::as_bool), Some(false));
    }

    #[test]
    /// 验证状态里进度与降级卷真实。
    pub(crate) fn progress_and_degraded_volumes_are_real_in_status() {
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

