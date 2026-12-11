#![allow(unused_imports)]
mod state;
mod protocol;
mod reconcile;
pub(crate) mod disk;
#[cfg(test)]
mod tests;
use crate::changes::{self, Change};
use crate::collector::Collector;
use crate::config::{self, Config};
use crate::error::{AppError, Result};
use crate::event::FsEvent;
use crate::index::{self, Entry, Index};
use crate::ipc::{self, Conn, Listen};
use crate::json::{self, Json};
use crate::platform::{self, NativeCollector};
pub(crate) use crate::reconcile as scan_reconcile;
use crate::regex;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use disk::{build_disk, start};
#[cfg(windows)]
pub use disk::start_disk_preview;
pub(crate) use state::*;
pub(crate) use protocol::*;
pub(crate) use reconcile::*;
pub(crate) use disk::*;

/// 取路径的父目录。
fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) if i > 0 => path[..i].to_string(),
        _ => path.to_string(),
    }
}


/// 创建供常驻服务或一次性建索引使用的共享状态。
fn shared_state(
    cfg: &Config,
    disk: Option<(std::path::PathBuf, std::fs::File)>,
) -> Shared {
    Shared {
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
        disk: disk.map(|(home, lock)| Arc::new(DiskWorker::new(home, lock))),
    }
}


/// 按需在标准错误报告当前索引进度。
fn report_progress(enabled: bool, shared: &Shared) -> Option<std::thread::JoinHandle<()>> {
    enabled.then(|| {
        let shown = shared.clone();
        thread::spawn(move || {
            let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
            let mut last = String::new();
            while !shown.stop.load(Ordering::Relaxed) {
                if shown.progress.active() {
                    let elapsed = shown.progress.elapsed_secs();
                    let key = format!("{:.2}|{}|{}|{}", shown.progress.percent(), shown.progress.stage(),
                        shown.progress.processed(), if tty { elapsed } else { elapsed / 5 });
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
        })
    })
}

/// 启动常驻服务并监听请求。
fn start_impl(
    cfg: Config,
    disk: Option<(std::path::PathBuf, std::fs::File)>,
) -> Result<String> {
    if cfg.roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "serve 要 --root 指定要索引的目录"));
    }
    let shared = shared_state(&cfg, disk);
    let mut listener = ipc::server(&cfg.socket_path)?;
    // 常驻模式下也在终端显示扫盘进度，不然用户不知道后台扫到哪了。
    let _reporter = report_progress(cfg.progress, &shared);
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


/// 从命令行发起一次远程搜索。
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

/// 查询常驻服务状态。
/// # Errors
/// 请求或索引状态异常时返回对应错误码。
pub fn remote_status(cfg: &Config) -> Result<String> {
    round_trip(cfg, vec![("op".into(), Json::S("status".into()))])
}

/// 请求常驻服务发起一次对账。
pub fn remote_rescan(cfg: &Config) -> Result<String> {
    round_trip(cfg, vec![("op".into(), Json::S("rescan".into()))])
}

/// 请求常驻服务退出。
/// # Errors
/// 请求或索引状态异常时返回对应错误码。
pub fn remote_shutdown(cfg: &Config) -> Result<String> {
    let reply = round_trip(cfg, vec![("op".into(), Json::S("shutdown".into()))])?;
    if let Ok(mut wake) = ipc::client(&cfg.socket_path) {
        let _ = wake.write_line("");
    }
    Ok(reply)
}
