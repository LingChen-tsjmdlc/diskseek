use crate::config::Config;
use crate::error::Result;
use crate::event::FsEvent;
use crate::platform::NativeCollector;
use std::ffi::{c_char, c_void, CString};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

const FAN_CLASS_NOTIF: u32 = 0x00000004;
const FAN_MARK_ADD: u32 = 0x00000001;
const FAN_MARK_MOUNT: u32 = 0x00000010;
const FAN_CREATE: u64 = 0x00000100;
const FAN_DELETE: u64 = 0x00000200;
const FAN_MOVED_FROM: u64 = 0x00000040;
const FAN_MOVED_TO: u64 = 0x00000080;
const FAN_Q_OVERFLOW: u64 = 0x00004000;
const O_RDONLY: u32 = 0;
const AT_FDCWD: i32 = -100;

#[repr(C)]
struct FanotifyEventMetadata {
    event_len: u32,
    vers: u8,
    reserved: u8,
    metadata_len: u16,
    mask: u64,
    fd: i32,
    pid: i32,
}

unsafe extern "C" {
    /// 初始化 fanotify 实例。
    fn fanotify_init(flags: u32, event_f_flags: u32) -> i32;
    fn fanotify_mark(fd: i32, flags: u32, mask: u64, dirfd: i32,
        pathname: *const c_char) -> i32;
    /// 读取通知。
    fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}

/// 在指定根目录上启动监听线程。
fn watch(fd: i32, tx: Sender<FsEvent>, reason: Arc<Mutex<Option<String>>>) {
    let mut buf = vec![0u8; 65536];
    loop {
        let n = unsafe {
            read(fd, buf.as_mut_ptr() as *mut c_void, buf.len())
        };
        if n <= 0 {
            if let Ok(mut g) = reason.lock() {
                *g = Some("全挂载点监听读失败".into());
            }
            let _ = tx.send(FsEvent::NeedFullRescan);
            break;
        }
        let mut off = 0usize;
        while off + 24 <= n as usize {
            let meta = unsafe {
                &*(buf[off..].as_ptr() as *const FanotifyEventMetadata)
            };
            let len = meta.event_len as usize;
            if len < 24 || off + len > n as usize { break; }
            if meta.mask & FAN_Q_OVERFLOW != 0 {
                let _ = tx.send(FsEvent::NeedFullRescan);
            } else if meta.fd >= 0 {
                let link = format!("/proc/self/fd/{}", meta.fd);
                if let Ok(p) = std::fs::read_link(&link) {
                    let path = PathBuf::from(p.to_string_lossy().to_string());
                    if meta.mask & FAN_CREATE != 0 || meta.mask & FAN_MOVED_TO != 0 {
                        let _ = tx.send(FsEvent::Created(path));
                    } else if meta.mask & FAN_DELETE != 0
                        || meta.mask & FAN_MOVED_FROM != 0
                    {
                        let _ = tx.send(FsEvent::Deleted(path));
                    } else {
                        let _ = tx.send(FsEvent::Dirty(path));
                    }
                }
                unsafe { close(meta.fd); }
            }
            off += len;
        }
    }
}

pub struct LinuxCollector {
    rx: Receiver<FsEvent>,
    reason: Arc<Mutex<Option<String>>>,
}

impl NativeCollector for LinuxCollector {
    /// 取出本轮事件。
    fn poll(&mut self) -> Result<Vec<FsEvent>> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() { out.push(ev); }
        if out.len() > 2000 { return Ok(vec![FsEvent::NeedFullRescan]); }
        Ok(out)
    }

    /// 返回采集器名称。
    fn name(&self) -> &'static str {
        "Linux 全挂载点监听"
    }

    /// 返回降级原因。
    fn degraded_reason(&self) -> Option<String> {
        self.reason.lock().ok().and_then(|g| g.clone())
    }
}

/// 创建采集器。
/// # Errors
/// fanotify 初始化或监听失败时返回错误。
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    let fd = unsafe { fanotify_init(FAN_CLASS_NOTIF, O_RDONLY) };
    if fd < 0 {
        return Err(crate::error::AppError::new(
            "PERMISSION_DENIED",
            "全挂载点监听需要管理员权限，建不起来",
        ));
    }
    let mask = FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO;
    let mut marked = 0;
    for r in &cfg.roots {
        if let Ok(c) = CString::new(r.as_str()) {
            let ok = unsafe {
                fanotify_mark(fd, FAN_MARK_ADD | FAN_MARK_MOUNT, mask,
                    AT_FDCWD, c.as_ptr())
            };
            if ok == 0 { marked += 1; }
        }
    }
    if marked == 0 {
        unsafe { close(fd); }
        return Err(crate::error::AppError::new(
            "PERMISSION_DENIED",
            "挂载点一个都没挂上，可能是权限不足或内核版本不够",
        ));
    }
    let (tx, rx) = mpsc::channel();
    let reason = Arc::new(Mutex::new(None));
    let r = Arc::clone(&reason);
    thread::spawn(move || watch(fd, tx, r));
    Ok(Box::new(LinuxCollector { rx, reason }))
}
