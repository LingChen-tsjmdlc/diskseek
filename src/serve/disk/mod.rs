#![allow(unused_imports)]
use super::*;
use crate::changes::disk_event_changes;
#[cfg(windows)]
use crate::scan::volume::disk_groups;
mod recovery;
mod events;
mod cleanup;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::reconcile_disk;
pub(crate) use recovery::*;
pub(crate) use events::*;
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
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
/// 启动正式常驻服务。
/// # Errors
/// 索引目录或服务通道不可用时返回错误。
pub fn start(cfg: Config) -> Result<String> {
    let (cfg, home, lock) = prepare_disk(cfg)?;
    start_impl(cfg, Some((home, lock)))
}

#[cfg(windows)]
/// 在单独的通道和目录上运行磁盘索引实验。
/// # Errors
/// 实验目录或独立通道校验失败时返回错误。
pub fn start_disk_preview(mut cfg: Config, home: std::path::PathBuf) -> Result<String> {
    let socket=cfg.socket_path.as_str();
    // 预览服务必须使用独立通道，避免抢占正式服务的连接。
    const PREFIX:&str="diskseek-preview-";
    if !socket.starts_with(PREFIX) || socket.len()>100 || socket.len()<=PREFIX.len() || !socket.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-') {
        return Err(AppError::new("INVALID_ARGUMENT","实验索引必须使用自己的通道"));
    }
    cfg.disk_index_path = home.to_string_lossy().into_owned();
    start(cfg)
}

/// 一次性构建与常驻服务共用的磁盘索引。
/// # Errors
/// 索引目录正在使用，或没有任何卷能生成索引时返回错误。
pub fn build_disk(cfg: Config) -> Result<String> {
    let (cfg, home, lock) = prepare_disk(cfg)?;
    let shared = shared_state(&cfg, Some((home, lock)));
    set_disk_source(&shared);
    if cfg.low_priority {
        shared.reconcile_low_priority.store(platform::lower_background_priority(), Ordering::Relaxed);
    }
    let reporter = report_progress(cfg.progress, &shared);
    let result = reconcile_disk(&shared, true);
    shared.stop.store(true, Ordering::Release);
    if let Some(reporter) = reporter { let _ = reporter.join(); }
    result?;
    if !shared.first_index_ready.load(Ordering::Acquire) {
        let reason = shared.degraded.read().ok().and_then(|reason| reason.clone());
        return Err(AppError::new("INDEX_BUILD_FAILED", reason.unwrap_or_else(|| "没有可用的卷索引".into())));
    }
    Ok(status_reply(None, &shared))
}

/// 准备共用的磁盘索引目录并取得后台独占锁。
fn prepare_disk(mut cfg: Config) -> Result<(Config, std::path::PathBuf, std::fs::File)> {
    #[cfg(windows)]
    if cfg.roots.is_empty() {
        cfg.roots = default_roots();
    }
    if cfg.roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "请用 --root 指定要索引的目录"));
    }
    for root in &mut cfg.roots {
        *root = crate::data::expand(root)?;
        if !Path::new(root).is_absolute() {
            *root = std::path::absolute(&*root)
                .map_err(|e| AppError::new("INVALID_ARGUMENT", e.to_string()))?
                .to_string_lossy().into_owned();
        }
    }
    let home = std::path::absolute(crate::data::expand(&cfg.disk_index_path)?)
        .map_err(|e| AppError::new("INVALID_ARGUMENT", e.to_string()))?;
    let exclusive = prepare_index_home(&home)?;
    cfg.disk_index_path = home.to_string_lossy().into_owned();
    Ok((cfg, home, exclusive))
}

const INDEX_MARKER: &str = "diskseek-preview-v1";
const INDEX_MARKER_PENDING: &str = "diskseek-preview-v1.tmp";
const INDEX_MARKER_CONTENTS: &[u8] = b"diskseek disk preview v1";
const WORKER_LOCK: &str = "worker.lock";

fn unrecognized_index_home() -> AppError {
    AppError::new("DISK_INDEX", "请选择空目录或已建立的 diskseek 磁盘索引目录")
}

fn has_index_marker(home: &Path) -> Result<bool> {
    match fs::symlink_metadata(home.join(INDEX_MARKER)) {
        Ok(meta) if meta.is_file() && !reconcile::metadata_is_link(&meta) => Ok(true),
        Ok(_) => Err(unrecognized_index_home()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(index::disk::io_err(error)),
    }
}

/// 只接管空目录和留下初始化文件的目录。
fn is_initializing_index_home(home: &Path) -> Result<bool> {
    for entry in fs::read_dir(home).map_err(index::disk::io_err)? {
        let entry = entry.map_err(index::disk::io_err)?;
        let name = entry.file_name();
        let meta = entry.metadata().map_err(index::disk::io_err)?;
        if !meta.is_file() || reconcile::metadata_is_link(&meta) {
            return Ok(false);
        }
        match name.to_str() {
            Some(WORKER_LOCK) if meta.len() == 0 => {}
            Some(INDEX_MARKER_PENDING) if meta.len() <= INDEX_MARKER_CONTENTS.len() as u64 => {
                match fs::read(entry.path()) {
                    Ok(bytes) if INDEX_MARKER_CONTENTS.starts_with(&bytes) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Ok(_) => return Ok(false),
                    Err(error) => return Err(index::disk::io_err(error)),
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn prepare_index_home(home: &Path) -> Result<fs::File> {
    if fs::symlink_metadata(home).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        crate::data::ensure_parent(&home.to_string_lossy())?;
        match crate::data::create_index_dir(home) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(index::disk::io_err(error)),
        }
    }
    let meta = fs::symlink_metadata(home).map_err(index::disk::io_err)?;
    if !meta.is_dir() || reconcile::metadata_is_link(&meta) {
        return Err(unrecognized_index_home());
    }
    if !has_index_marker(home)? && !is_initializing_index_home(home)? && !has_index_marker(home)? {
        return Err(unrecognized_index_home());
    }
    crate::data::protect_index_dir(home)?;
    let exclusive = open_disk_lock(home)?;
    if !has_index_marker(home)? {
        // Recheck after acquiring the writer lock before changing an incomplete directory.
        if !is_initializing_index_home(home)? {
            return Err(unrecognized_index_home());
        }
        let pending = home.join(INDEX_MARKER_PENDING);
        match fs::remove_file(&pending) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(index::disk::io_err(error)),
        }
        let mut marker = fs::OpenOptions::new().write(true).create_new(true).open(&pending)
            .map_err(index::disk::io_err)?;
        marker.write_all(INDEX_MARKER_CONTENTS).and_then(|_| marker.sync_all())
            .map_err(index::disk::io_err)?;
        drop(marker);
        fs::rename(&pending, home.join(INDEX_MARKER)).map_err(index::disk::io_err)?;
    }
    Ok(exclusive)
}

#[cfg(windows)]
/// 枚举当前机器的固定磁盘作为默认索引根。
pub(super) fn default_roots() -> Vec<String> {
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    let drives = unsafe { GetLogicalDrives() };
    (0..26).filter_map(|i| {
        let drive = b'A' + i;
        let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
        (drives & (1 << i) != 0 && unsafe { GetDriveTypeW(root.as_ptr()) } == 3)
            .then(|| format!("{}:/", char::from(drive)))
    }).collect()
}

/// 显示当前使用的 SQLite 后端。
fn set_disk_source(s: &Shared) {
    if let Ok(mut source) = s.index_source.write() {
        *source = "SQLite 磁盘索引".into();
    }
}

/// 启动监听并装载分卷索引、处理实时事件。
pub(crate) fn load_disk(s:Shared,cfg:Config) {
    // Native watch starts before reading the snapshot; changes still queued
    // when the initial generation publishes are consumed by the collector.
    let mut watcher=if cfg.native_collector {platform::create_for_index(&cfg).ok()}else{None};
    set_disk_source(&s);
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
                            let key=platform::disk_group(path);
                            by_disk.entry(key).or_default().push(record);
                        }
                        let files=disk.active()?;
                        #[cfg(windows)]
                        for (key,part) in disk_groups(&cfg) {
                            if let (Some(file),Some(records))=(files.get(&key),by_disk.remove(&key)) {
                                if disk_update_records(file,&part,&records,None).is_err(){request_reconcile(&s);}
                            }
                        }
                        #[cfg(unix)]
                        if let (Some(file), Some(records)) = (files.get("other"), by_disk.remove("other")) {
                            if disk_update_records(file, &cfg, &records, None).is_err() {
                                request_reconcile(&s);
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

#[cfg(windows)]
/// 独占打开实验目录的写入锁。
fn open_disk_lock(home:&Path)->Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0)
        .open(home.join(WORKER_LOCK)).map_err(|e|AppError::new("DISK_INDEX",format!("实验索引已有写入方或无权限：{e}")))
}

#[cfg(unix)]
/// 持有 SQLite 数据目录的跨进程独占锁。
fn open_disk_lock(home: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600)
        .open(home.join(WORKER_LOCK))
        .map_err(|e| AppError::new("DISK_INDEX", e.to_string()))?;
    lock.try_lock().map_err(|e| AppError::new("DISK_INDEX", format!("索引目录已有写入方或无权限：{e}")))?;
    Ok(lock)
}

#[cfg(test)]
mod initialization_tests {
    use super::*;

    #[test]
    fn recovers_interrupted_marker_only_in_an_index_initialization_directory() {
        let home = std::env::temp_dir().join(format!("diskseek-marker-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&home).unwrap();
        let pending = home.join(INDEX_MARKER_PENDING);
        let foreign = home.join("keep.txt");
        fs::write(&pending, &INDEX_MARKER_CONTENTS[..8]).unwrap();
        fs::write(&foreign, b"user file").unwrap();
        assert!(prepare_index_home(&home).is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"user file");
        assert_eq!(fs::read(&pending).unwrap(), &INDEX_MARKER_CONTENTS[..8]);
        assert!(!home.join(WORKER_LOCK).exists());
        fs::remove_file(&foreign).unwrap();

        fs::write(home.join(WORKER_LOCK), []).unwrap();
        let exclusive = prepare_index_home(&home).unwrap();
        let marker = home.join(INDEX_MARKER);
        assert_eq!(fs::read(&marker).unwrap(), INDEX_MARKER_CONTENTS);
        assert!(!pending.exists());
        assert!(prepare_index_home(&home).is_err());
        drop(exclusive);
        drop(prepare_index_home(&home).unwrap());
        fs::remove_file(marker).unwrap();
        fs::remove_file(home.join(WORKER_LOCK)).unwrap();
        fs::remove_dir(home).unwrap();
    }
}
