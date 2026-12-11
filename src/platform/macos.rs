use crate::config::Config;
use crate::error::Result;
use crate::event::FsEvent;
use crate::platform::NativeCollector;
use std::ffi::{c_char, c_void};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type FSEventStreamRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFAllocatorRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x08000100;
const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: u64 = u64::MAX;
const FLAG_FILE_EVENTS: u32 = 0x00000010;
const FLAG_USE_CF_TYPES: u32 = 0x00000001;
const FLAG_NO_DEFER: u32 = 0x00000002;
const FLAG_MUST_SCAN_SUBDIRS: u32 = 0x00000001;
const FLAG_IDS_WRAPPED: u32 = 0x00000008;
const FLAG_ITEM_IS_FILE: u32 = 0x00010000;

#[repr(C)]
struct FSEventStreamContext {
    version: i64,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

type Callback = extern "C" fn(
    FSEventStreamRef,
    *mut c_void,
    usize,
    *mut c_void,
    *const u32,
    *const u64,
);

unsafe extern "C" {
    static kCFRunLoopDefaultMode: CFStringRef;
    static kCFTypeArrayCallBacks: c_void;
    /// 创建 CoreFoundation 字符串。
    fn CFStringCreateWithCString(alloc: CFAllocatorRef, s: *const c_char,
        encoding: u32) -> CFStringRef;
    /// 创建路径数组。
    fn CFArrayCreate(alloc: CFAllocatorRef, values: *const CFStringRef,
        count: isize, callbacks: *const c_void) -> CFArrayRef;
    /// 读取数组元素。
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> *const c_void;
    fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: isize,
        encoding: u32) -> i32;
    /// 取得当前运行循环。
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRun();
    /// 创建 FSEvents 流。
    fn FSEventStreamCreate(alloc: CFAllocatorRef, callback: Callback,
        context: *const FSEventStreamContext, paths: CFArrayRef, since_when: u64,
        latency: f64, flags: u32) -> FSEventStreamRef;
    /// 把流挂到运行循环。
    fn FSEventStreamScheduleWithRunLoop(stream: FSEventStreamRef,
        run_loop: CFRunLoopRef, mode: CFStringRef);
    /// 启动事件流。
    fn FSEventStreamStart(stream: FSEventStreamRef) -> i32;
    fn FSEventStreamGetLatestEventId(stream: FSEventStreamRef) -> u64;
    /// 释放事件流。
    fn FSEventStreamRelease(stream: FSEventStreamRef);
}

struct Ctx {
    tx: SyncSender<FsEvent>,
    reason: Arc<Mutex<Option<String>>>,
    cursor: String,
}

extern "C" fn on_event(
    _stream: FSEventStreamRef,
    info: *mut c_void,
    num: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const u64,
) {
    if info.is_null() || paths.is_null() { return; }
    let ctx = unsafe { &*(info as *const Ctx) };
    let flags = unsafe { std::slice::from_raw_parts(flags, num) };
    let ids = unsafe { std::slice::from_raw_parts(ids, num) };
    for i in 0..num {
        let mut buf = [0 as c_char; 4096];
        let raw = unsafe { CFArrayGetValueAtIndex(paths as CFArrayRef, i as isize) };
        let ok = unsafe {
            CFStringGetCString(raw as CFStringRef, buf.as_mut_ptr(),
                buf.len() as isize, K_CF_STRING_ENCODING_UTF8)
        };
        if ok == 0 { continue; }
        let bytes = unsafe {
            std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len())
        };
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let path = String::from_utf8_lossy(&bytes[..end]).to_string();
        if let Some(id) = ids.get(i) {
            let _ = fs::write(&ctx.cursor, id.to_string());
        }
        if flags[i] & (FLAG_MUST_SCAN_SUBDIRS | FLAG_IDS_WRAPPED) != 0 {
            let _ = ctx.tx.send(FsEvent::NeedFullRescan);
        } else if flags[i] & FLAG_ITEM_IS_FILE != 0 {
            let _ = ctx.tx.send(FsEvent::Modified(PathBuf::from(path)));
        } else {
            let _ = ctx.tx.send(FsEvent::Dirty(PathBuf::from(path)));
        }
    }
}

pub struct MacCollector {
    rx: Receiver<FsEvent>,
    reason: Arc<Mutex<Option<String>>>,
}

impl NativeCollector for MacCollector {
    /// 取出本轮事件。
    fn poll(&mut self) -> Result<Vec<FsEvent>> {
        Ok((0..2000).map_while(|_| self.rx.try_recv().ok()).collect())
    }

    /// 返回采集器名称。
    fn name(&self) -> &'static str {
        "macOS 文件系统事件（卷上持久历史）"
    }

    /// 返回降级原因。
    fn degraded_reason(&self) -> Option<String> {
        self.reason.lock().ok().and_then(|g| g.clone())
    }
}

/// 创建采集器。
/// # Errors
/// FSEvents 流创建或调度失败时返回错误。
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    let (tx, rx) = mpsc::sync_channel(2000);
    let reason = Arc::new(Mutex::new(None));
    let state_dir = cfg.state_dir.clone();
    let cursor = format!("{}/fsevents.cursor", state_dir.trim_end_matches('/'));
    let since = fs::read_to_string(&cursor)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW);
    let ctx = Box::new(Ctx { tx, reason: Arc::clone(&reason), cursor: cursor.clone() });
    let roots: Vec<String> = cfg.roots.clone();
    let file_events = cfg.macos_file_events;
    thread::spawn(move || {
        let mut cf = Vec::new();
        for r in &roots {
            if let Ok(c) = std::ffi::CString::new(r.as_str()) {
                let s = unsafe {
                    CFStringCreateWithCString(std::ptr::null(), c.as_ptr(),
                        K_CF_STRING_ENCODING_UTF8)
                };
                cf.push(s);
            }
        }
        let paths = unsafe {
            CFArrayCreate(std::ptr::null(), cf.as_ptr(), cf.len() as isize,
                std::ptr::addr_of!(kCFTypeArrayCallBacks))
        };
        let context = FSEventStreamContext {
            version: 0,
            info: (&*ctx) as *const Ctx as *mut c_void,
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };
        let flags = FLAG_NO_DEFER | FLAG_USE_CF_TYPES | (if file_events { FLAG_FILE_EVENTS } else { 0 });
        let stream = unsafe {
            FSEventStreamCreate(std::ptr::null(), on_event, &context, paths,
                since, 0.3, flags)
        };
        if stream.is_null() {
            if let Ok(mut g) = ctx.reason.lock() {
                *g = Some("建不了文件系统事件流".into());
            }
            let _ = ctx.tx.send(FsEvent::NeedFullRescan);
            return;
        }
        unsafe {
            FSEventStreamScheduleWithRunLoop(stream, CFRunLoopGetCurrent(),
                kCFRunLoopDefaultMode);
            if FSEventStreamStart(stream) == 0 {
                if let Ok(mut g) = ctx.reason.lock() {
                    *g = Some("文件系统事件流启动失败".into());
                }
                let _ = ctx.tx.send(FsEvent::NeedFullRescan);
            } else {
                if crate::data::ensure_state_dir(&state_dir).is_ok() {
                    let _ = fs::write(&cursor,
                        FSEventStreamGetLatestEventId(stream).to_string());
                }
                CFRunLoopRun();
            }
            FSEventStreamRelease(stream);
        }
    });
    Ok(Box::new(MacCollector { rx, reason }))
}
