use crate::config::Config;
use crate::error::Result;
use crate::event::FsEvent;
use crate::platform::NativeCollector;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicUsize, Ordering}};
use std::thread;

type Handle = *mut c_void;

const FILE_LIST_DIRECTORY: u32 = 0x0001;
const FILE_SHARE: u32 = 0x00000007;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
const FILE_FLAG_OVERLAPPED: u32 = 0x40000000;
const ERROR_IO_PENDING: u32 = 997;
const ERROR_NOTIFY_ENUM_DIR: u32 = 1022;
const NOTIFY_FLAGS: u32 = 0x00000053;

#[repr(C)]
struct Overlapped { internal: usize, internal_high: usize, offset: u32, offset_high: u32, event: Handle }

unsafe extern "system" {
    /// 打开目录句柄。
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
        disp: u32, flags: u32, template: Handle) -> Handle;
    /// 订阅目录递归变更。
    fn ReadDirectoryChangesW(h: Handle, buf: *mut u8, len: u32, subtree: i32,
        flags: u32, returned: *mut u32, overlapped: *mut c_void,
        completion: *mut c_void) -> i32;
    /// 创建重叠 IO 事件。
    fn CreateEventW(sec: *mut c_void, manual: i32, initial: i32, name: *const u16) -> Handle;
    fn ResetEvent(event: Handle) -> i32;
    /// 读取重叠 IO 结果。
    fn GetOverlappedResult(h: Handle, overlapped: *mut Overlapped, returned: *mut u32, wait: i32) -> i32;
    fn CloseHandle(h: Handle) -> i32;
    /// 读取最近的系统错误码。
    fn GetLastError() -> u32;
    fn GetCurrentThread() -> Handle;
    /// 设置线程优先级。
    fn SetThreadPriority(h: Handle, priority: i32) -> i32;
}

/// 把路径转成 UTF-16 并补结尾零。
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把根目录与相对名拼成完整路径。
fn full_path(root: &str, rel: &str) -> PathBuf {
    let base = root.replace('\\', "/");
    let rel = rel.replace('\\', "/");
    PathBuf::from(format!("{}/{}", base.trim_end_matches('/'), rel))
}

/// 解析通知缓冲区中的文件名。
fn decode_name(buf: &[u8]) -> String {
    let units: Vec<u16> = buf.chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

// Ignore only paths owned by diskseek; custom storage must not silence the
// other files in its parent directory. Do this before enqueuing events.
struct WatchFilter {
    trees: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl WatchFilter {
    /// 构造路径排除过滤器。
    fn new(cfg: &Config) -> Self {
        let key = |path: &str| Self::key(Path::new(path));
        let mut trees: Vec<_> = crate::data::root().ok().map(|p| Self::key(&p)).into_iter().collect();
        if !cfg.state_dir.is_empty() { trees.push(key(&cfg.state_dir)); }
        let mut files: Vec<_> = [&cfg.service_record_path, &cfg.snapshot_path].into_iter()
            .filter(|p| !p.is_empty()).map(|p| key(p)).collect();
        if !cfg.snapshot_path.is_empty() {
            for suffix in ["a", "b", "tmp"] { files.push(key(&format!("{}.{suffix}", cfg.snapshot_path))); }
        }
        Self { trees, files }
    }

    /// 把路径转成比较用的键。
    fn key(path: &Path) -> PathBuf {
        let absolute = if path.is_absolute() { None } else { std::path::absolute(path).ok() };
        let path = absolute.as_deref().unwrap_or(path);
        PathBuf::from(super::usn::disk_path(&path.to_string_lossy()).to_lowercase())
    }

    /// 判断路径是否应被忽略。
    fn ignore(&self, path: &Path) -> bool {
        let path = Self::key(path);
        self.trees.iter().any(|dir| path.starts_with(dir)) || self.files.contains(&path)
    }

    /// 判断事件是否落在监听范围。
    fn filter(&self, event: FsEvent) -> Option<FsEvent> {
        match event {
            FsEvent::Created(ref p) | FsEvent::Deleted(ref p) | FsEvent::Modified(ref p) | FsEvent::Dirty(ref p)
                if self.ignore(p) => None,
            FsEvent::Renamed { from, to } => match (self.ignore(&from), self.ignore(&to)) {
                (true, true) => None,
                (true, false) => Some(FsEvent::Created(to)),
                (false, true) => Some(FsEvent::Deleted(from)),
                (false, false) => Some(FsEvent::Renamed { from, to }),
            },
            other => Some(other),
        }
    }
}

/// 估算事件占用的队列预算。
fn event_bytes(e:&FsEvent)->usize {
    std::mem::size_of::<FsEvent>() + match e {
        FsEvent::Created(p)|FsEvent::Deleted(p)|FsEvent::Modified(p)|FsEvent::Dirty(p)=>p.as_os_str().len(),
        FsEvent::Renamed{from,to}=>from.as_os_str().len()+to.as_os_str().len(),
        FsEvent::NeedFullRescan=>0,
    }
}

#[derive(Clone)]
enum EventSender {
    Unlimited(Sender<FsEvent>),
    Bounded(SyncSender<FsEvent>, Arc<AtomicBool>, Arc<AtomicUsize>),
}

impl EventSender {
    /// 投递事件并在队列满时标记丢失。
    fn send(&self, event:FsEvent)->std::result::Result<(),()> {
        match self {
            Self::Unlimited(tx)=>tx.send(event).map_err(|_|()),
            Self::Bounded(tx,loss,bytes)=> {
                const BUDGET:usize=8*1024*1024;
                let size=event_bytes(&event);
                let mut used=bytes.load(Ordering::Relaxed);
                loop {
                    let Some(next)=used.checked_add(size).filter(|n|*n<=BUDGET) else {
                        loss.store(true,Ordering::Release); return Ok(());
                    };
                    match bytes.compare_exchange_weak(used,next,Ordering::AcqRel,Ordering::Relaxed) {
                        Ok(_)=>break,
                        Err(actual)=>used=actual,
                    }
                }
                match tx.try_send(event) {
                    Ok(())=>Ok(()),
                    Err(TrySendError::Full(_))=>{bytes.fetch_sub(size,Ordering::AcqRel);loss.store(true,Ordering::Release);Ok(())},
                    Err(TrySendError::Disconnected(_))=>{bytes.fetch_sub(size,Ordering::AcqRel);Err(())},
                }
            },
        }
    }
}

/// 在一个根目录上启动递归监听线程。
fn watch_root(root: String, tx: EventSender, reason: Arc<Mutex<Option<String>>>, ready: Sender<()>,
              filter: Arc<WatchFilter>) {
    let name = wide(&root);
    let h = unsafe {
        CreateFileW(name.as_ptr(), FILE_LIST_DIRECTORY, FILE_SHARE,
            std::ptr::null_mut(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut())
    };
    if h as isize == -1 {
        let code = unsafe { GetLastError() };
        if let Ok(mut g) = reason.lock() {
            *g = Some(format!("打不开 {}，系统错误 {}", root, code));
        }
        let _ = tx.send(FsEvent::NeedFullRescan);
        return;
    }
    let event = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        if let Ok(mut g) = reason.lock() { *g = Some(format!("无法初始化 {} 的目录监听", root)); }
        let _ = tx.send(FsEvent::NeedFullRescan);
        unsafe { CloseHandle(h); }
        return;
    }
    let mut first = Some(ready);
    let mut buf = vec![0u8; 1024 * 1024];
    let mut pending_old: Option<String> = None;
    'watch: loop {
        let mut request = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, event };
        let mut returned: u32 = 0;
        let ok = unsafe {
            ResetEvent(event);
            let submitted = ReadDirectoryChangesW(h, buf.as_mut_ptr(), buf.len() as u32, 1,
                NOTIFY_FLAGS, std::ptr::null_mut(), (&mut request as *mut Overlapped).cast(), std::ptr::null_mut());
            if submitted != 0 || GetLastError() == ERROR_IO_PENDING {
                if let Some(tx) = first.take() { let _ = tx.send(()); }
                GetOverlappedResult(h, &mut request, &mut returned, 1)
            } else { 0 }
        };
        let code = if ok == 0 { unsafe { GetLastError() } } else { 0 };
        if code == ERROR_NOTIFY_ENUM_DIR || (ok != 0 && returned == 0) {
            pending_old = None;
            if tx.send(FsEvent::NeedFullRescan).is_err() { break; }
            continue;
        }
        if ok == 0 {
            if let Ok(mut g) = reason.lock() {
                *g = Some(format!("监听失败，系统错误 {}", code));
            }
            let _ = tx.send(FsEvent::NeedFullRescan);
            break;
        }
        let mut off = 0usize;
        loop {
            if off + 12 > returned as usize { break; }
            let next = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
            let action = u32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap());
            let name_len = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap()) as usize;
            if off + 12 + name_len > returned as usize { break; }
            let rel = decode_name(&buf[off + 12..off + 12 + name_len]);
            let path = full_path(&root, &rel);
            let event = match action {
                1 => Some(FsEvent::Created(path)),
                2 => Some(FsEvent::Deleted(path)),
                3 => Some(FsEvent::Modified(path)),
                4 => pending_old.replace(path.to_string_lossy().into_owned()).map(|old| FsEvent::Deleted(old.into())),
                5 => Some(match pending_old.take() {
                    Some(from) => FsEvent::Renamed { from: from.into(), to: path },
                    None => FsEvent::Created(path),
                }),
                _ => None,
            };
            if let Some(event) = event.and_then(|e| filter.filter(e)) {
                if tx.send(event).is_err() { break 'watch; }
            }
            if next == 0 { break; }
            off += next;
        }
    }
    unsafe { CloseHandle(event); CloseHandle(h); }
}

pub struct WindowsCollector {
    rx: Receiver<FsEvent>,
    reason: Arc<Mutex<Option<String>>>,
    lost: Arc<AtomicBool>,
    bytes: Option<Arc<AtomicUsize>>,
}

impl NativeCollector for WindowsCollector {
    /// 取出本轮通知，队列丢失时追加全量重扫标记。
    fn poll(&mut self) -> Result<Vec<FsEvent>> {
        // Cap work per poll, not the queue contents. Pending notifications are
        // still in the channel; only Windows can tell us that it lost them.
        let mut events:Vec<_>=self.rx.try_iter().take(8192).collect();
        if let Some(bytes)=&self.bytes { bytes.fetch_sub(events.iter().map(event_bytes).sum(),Ordering::AcqRel); }
        if self.lost.swap(false,Ordering::AcqRel) { events.push(FsEvent::NeedFullRescan); }
        Ok(events)
    }

    /// 返回采集器名称。
    fn name(&self) -> &'static str {
        "Windows 读取目录变更接口（递归监视）"
    }

    /// 返回降级原因。
    fn degraded_reason(&self) -> Option<String> {
        self.reason.lock().ok().and_then(|g| g.clone())
    }
}

/// 创建无上限的原生采集器。
/// # Errors
/// 原生监听初始化或句柄创建失败时返回错误。
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> { create_inner(cfg,false) }

pub(crate) fn create_bounded(cfg: &Config) -> Result<Box<dyn NativeCollector>> { create_inner(cfg,true) }

/// 按上限设置创建采集器并等待首个监听就绪。
fn create_inner(cfg: &Config, bounded:bool) -> Result<Box<dyn NativeCollector>> {
    let lost=Arc::new(AtomicBool::new(false));
    let (tx,rx,bytes)=if bounded {
        let (tx,rx)=mpsc::sync_channel(8192);
        let bytes=Arc::new(AtomicUsize::new(0));
        (EventSender::Bounded(tx,lost.clone(),bytes.clone()),rx,Some(bytes))
    } else {
        let (tx,rx)=mpsc::channel();
        (EventSender::Unlimited(tx),rx,None)
    };
    let filter = Arc::new(WatchFilter::new(cfg));
    let reason = Arc::new(Mutex::new(None));
    let mut receivers = Vec::new();
    for root in &cfg.roots {
        let tx = tx.clone();
        let reason = Arc::clone(&reason);
        let root = root.clone();
        let (ready, receiver) = mpsc::channel();
        receivers.push(receiver);
        let filter = Arc::clone(&filter);
        thread::spawn(move || watch_root(root, tx, reason, ready, filter));
    }
    for receiver in receivers { let _ = receiver.recv(); }
    drop(tx);
    Ok(Box::new(WindowsCollector { rx, reason, lost,bytes }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证创建后首个监听已就绪。
    fn create_returns_after_the_first_watch_is_armed() {
        let root = std::env::temp_dir().join(format!("diskseek-watch-test-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let cfg = Config { roots: vec![root.to_string_lossy().into_owned()], ..Config::default() };
        let mut watch = create(&cfg).unwrap();
        assert!(watch.degraded_reason().is_none());
        let added = root.join("ready-probe.txt");
        std::fs::write(&added, b"probe").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let observed = loop {
            let events = watch.poll().unwrap();
            if events.iter().any(|e| matches!(e, FsEvent::Created(path) if path.file_name() == added.file_name())) {
                break true;
            }
            if std::time::Instant::now() >= deadline { break false; }
            thread::yield_now();
        };
        drop(watch);
        std::fs::remove_file(&added).unwrap();
        std::fs::remove_dir(&root).unwrap();
        assert!(observed);
    }

    #[test]
    /// 验证大队列保序且不误报丢失。
    fn large_queue_preserves_order_and_does_not_invent_notification_loss() {
        let (tx, rx) = mpsc::channel();
        let mut watch = WindowsCollector { rx, reason: Default::default(), lost:Default::default(),bytes:None };
        for i in 0..10_000 {
            tx.send(FsEvent::Created(format!("C:/docs/{i}/new.txt").into())).unwrap();
        }
        let stem: PathBuf = "C:/docs/renamed".into();
        tx.send(FsEvent::Deleted(stem.clone())).unwrap();
        tx.send(FsEvent::Created(stem.clone())).unwrap();
        tx.send(FsEvent::NeedFullRescan).unwrap();
        let mut all = watch.poll().unwrap();
        assert_eq!(all.len(), 8192);
        all.extend(watch.poll().unwrap());
        assert_eq!(all.len(), 10_003);
        for (i, event) in all[..10_000].iter().enumerate() {
            assert!(matches!(event, FsEvent::Created(p) if *p == PathBuf::from(format!("C:/docs/{i}/new.txt"))));
        }
        assert!(matches!(&all[10_000..], [FsEvent::Deleted(a), FsEvent::Created(b), FsEvent::NeedFullRescan] if *a == stem && *b == stem));
        assert!(watch.poll().unwrap().is_empty());
    }

    #[test]
    /// 验证队列满时仍能报告丢失。
    fn bounded_watch_reports_dropped_notifications_even_without_room_for_marker() {
        let (send,rx)=mpsc::sync_channel(1);
        let lost=Arc::new(AtomicBool::new(false));
        let bytes=Arc::new(AtomicUsize::new(0));
        let sender=EventSender::Bounded(send,lost.clone(),bytes.clone());
        let mut watcher=WindowsCollector {rx,reason:Default::default(),lost,bytes:Some(bytes.clone())};
        sender.send(FsEvent::Created("C:/kept".into())).unwrap();
        sender.send(FsEvent::Created("C:/lost".into())).unwrap();
        assert!(matches!(watcher.poll().unwrap().as_slice(),[FsEvent::Created(_),FsEvent::NeedFullRescan]));
        assert_eq!(bytes.load(Ordering::Relaxed),0);
        assert!(watcher.poll().unwrap().is_empty());
    }

    #[test]
    /// 验证自身文件过滤不误伤邻居。
    fn own_files_are_filtered_without_hiding_neighbors_or_rename_destinations() {
        let cfg = Config { state_dir: "C:/cache/diskseek".into(), snapshot_path: "D:/data/index.snap".into(),
            service_record_path: "D:/data/changes.log".into(), ..Config::default() };
        let filter = WatchFilter::new(&cfg);
        for path in ["d:/DATA/CHANGES.LOG", "D:/data/index.snap.tmp", "D:/data/index.snap.a", "D:/data/index.snap.b", "C:/cache/diskseek/private"] {
            assert!(filter.ignore(Path::new(path)), "{path}");
        }
        for path in ["D:/data/index.snap.unrelated", "D:/data/report.txt", "C:/cache/diskseek-other/private"] {
            assert!(!filter.ignore(Path::new(path)), "{path}");
        }
        let internal: PathBuf = "D:/data/index.snap.tmp".into();
        let external: PathBuf = "D:/data/document.txt".into();
        assert!(filter.filter(FsEvent::Renamed { from: internal.clone(), to: "D:/data/index.snap.a".into() }).is_none());
        assert!(matches!(filter.filter(FsEvent::Renamed { from: internal.clone(), to: external.clone() }), Some(FsEvent::Created(p)) if p == external));
        assert!(matches!(filter.filter(FsEvent::Renamed { from: external.clone(), to: internal }), Some(FsEvent::Deleted(p)) if p == external));
    }
}

// 后台模式：CPU 和磁盘 IO 同时降到最低优先级，前台程序先拿资源。
// 磁盘空闲时仍能跑满，繁忙时自动让路，所以既快又不卡。
const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;

/// 验证后台线程降优先级。
pub fn lower_priority() -> bool {
    unsafe {
        let h = GetCurrentThread();
        SetThreadPriority(h, THREAD_MODE_BACKGROUND_BEGIN) != 0
            || SetThreadPriority(h, -1) != 0
    }
}
