#![allow(unused_imports)]
use super::*;
use crate::changes::disk_event_changes;
use crate::scan::volume::disk_groups;
mod recovery;
mod events;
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
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
/// 启动正式常驻服务。
/// # Errors
/// 实验目录或独立通道校验失败时返回错误。
pub fn start(cfg: Config) -> Result<String> {
    start_impl(cfg,None)
}

/// Explicit opt-in Windows integration. Never replaces the legacy snapshot or
/// attaches to the existing service: caller supplies an independent socket.
#[cfg(windows)]
/// # Errors
/// 实验目录或独立通道校验失败时返回错误。
pub fn start_disk_preview(cfg: Config, home: std::path::PathBuf) -> Result<String> {
    let home=std::path::absolute(home).map_err(|e|AppError::new("INVALID_ARGUMENT",e.to_string()))?;
    let socket=cfg.socket_path.as_str();
    // 预览服务必须使用独立通道，避免抢占正式服务的连接。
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
/// 启动监听并装载分卷索引、处理实时事件。
pub(crate) fn load_disk(s:Shared,cfg:Config) {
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

#[cfg(windows)]
/// 独占打开实验目录的写入锁。
fn open_disk_lock(home:&Path)->Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0)
        .open(home.join("worker.lock")).map_err(|e|AppError::new("DISK_INDEX",format!("实验索引已有写入方或无权限：{e}")))
}

