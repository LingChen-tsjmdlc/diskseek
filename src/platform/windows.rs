use crate::config::Config;
use crate::error::Result;
use crate::event::FsEvent;
use crate::platform::NativeCollector;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

type Handle = *mut c_void;

const FILE_LIST_DIRECTORY: u32 = 0x0001;
const FILE_SHARE: u32 = 0x00000007;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
const NOTIFY_FLAGS: u32 = 0x00000053;

unsafe extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
        disp: u32, flags: u32, template: Handle) -> Handle;
    fn ReadDirectoryChangesW(h: Handle, buf: *mut u8, len: u32, subtree: i32,
        flags: u32, returned: *mut u32, overlapped: *mut c_void,
        completion: *mut c_void) -> i32;
    fn CloseHandle(h: Handle) -> i32;
    fn GetLastError() -> u32;
    fn GetCurrentThread() -> Handle;
    fn SetThreadPriority(h: Handle, priority: i32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn full_path(root: &str, rel: &str) -> PathBuf {
    let base = root.replace('\\', "/");
    let rel = rel.replace('\\', "/");
    PathBuf::from(format!("{}/{}", base.trim_end_matches('/'), rel))
}

fn decode_name(buf: &[u8]) -> String {
    let units: Vec<u16> = buf.chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn watch_root(root: String, tx: Sender<FsEvent>, reason: Arc<Mutex<Option<String>>>) {
    let name = wide(&root);
    let h = unsafe {
        CreateFileW(name.as_ptr(), FILE_LIST_DIRECTORY, FILE_SHARE,
            std::ptr::null_mut(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS,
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
    // 主目录持续大量读写时 64KB 会频繁溢出，这里给到 1MB；真溢出仍会显式报「我漏了」。
    let mut buf = vec![0u8; 1024 * 1024];
    let mut pending_old: Option<String> = None;
    loop {
        let mut returned: u32 = 0;
        let ok = unsafe {
            ReadDirectoryChangesW(h, buf.as_mut_ptr(), buf.len() as u32, 1,
                NOTIFY_FLAGS, &mut returned, std::ptr::null_mut(), std::ptr::null_mut())
        };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            if let Ok(mut g) = reason.lock() {
                *g = Some(format!("监听失败，系统错误 {}", code));
            }
            let _ = tx.send(FsEvent::NeedFullRescan);
            break;
        }
        if returned == 0 {
            // 溢出时内核已丢弃这一批通知，立刻重扫；短暂休眠避免空转吃满 CPU。
            let _ = tx.send(FsEvent::NeedFullRescan);
            thread::sleep(std::time::Duration::from_millis(50));
            continue;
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
            match action {
                1 => { let _ = tx.send(FsEvent::Created(path)); }
                2 => { let _ = tx.send(FsEvent::Deleted(path)); }
                3 => { let _ = tx.send(FsEvent::Modified(path)); }
                4 => { pending_old = Some(path.to_string_lossy().to_string()); }
                5 => {
                    if let Some(from) = pending_old.take() {
                        let _ = tx.send(FsEvent::Renamed {
                            from: PathBuf::from(from),
                            to: path,
                        });
                    } else {
                        let _ = tx.send(FsEvent::Created(path));
                    }
                }
                _ => {}
            }
            if next == 0 { break; }
            off += next;
        }
    }
    unsafe { CloseHandle(h); }
}

pub struct WindowsCollector {
    rx: Receiver<FsEvent>,
    reason: Arc<Mutex<Option<String>>>,
}

impl NativeCollector for WindowsCollector {
    fn poll(&mut self) -> Result<Vec<FsEvent>> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        Ok(coalesce_events(out))
    }

    fn name(&self) -> &'static str {
        "Windows 读取目录变更接口（递归监视）"
    }

    fn degraded_reason(&self) -> Option<String> {
        self.reason.lock().ok().and_then(|g| g.clone())
    }
}

fn coalesce_events(out: Vec<FsEvent>) -> Vec<FsEvent> {
        if out.len() > 2000 {
            // 事件风暴时按「受影响目录」去重，保留具体变化；只补一条重扫标记保证最终一致。
            let mut dirs: Vec<PathBuf> = Vec::new();
            for ev in &out {
                let mut add = |p: &std::path::Path| {
                    let d = if p.is_dir() {
                        p.to_path_buf()
                    } else {
                        p.parent().map(|x| x.to_path_buf()).unwrap_or_else(|| p.to_path_buf())
                    };
                    if !dirs.contains(&d) && dirs.len() < 64 { dirs.push(d); }
                };
                match ev {
                    FsEvent::Dirty(p) => add(p),
                    FsEvent::Created(p) | FsEvent::Modified(p) | FsEvent::Deleted(p) => add(p),
                    FsEvent::Renamed { from, to } => { add(from); add(to); }
                    FsEvent::NeedFullRescan => {}
                }
            }
            let mut merged: Vec<FsEvent> = dirs.into_iter()
                .map(FsEvent::Dirty)
                .collect();
            merged.push(FsEvent::NeedFullRescan);
            return merged;
        }
        out
}

pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    let (tx, rx) = mpsc::channel();
    let reason = Arc::new(Mutex::new(None));
    for root in &cfg.roots {
        let tx = tx.clone();
        let reason = Arc::clone(&reason);
        let root = root.clone();
        thread::spawn(move || watch_root(root, tx, reason));
    }
    drop(tx);
    Ok(Box::new(WindowsCollector { rx, reason }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_burst_requests_a_full_rescan() {
        let path = PathBuf::from("C:/diskseek-probe/file.txt");
        let events = (0..2001).map(|_| FsEvent::Created(path.clone())).collect();
        let merged = coalesce_events(events);
        assert!(matches!(merged.as_slice(), [FsEvent::Dirty(_), FsEvent::NeedFullRescan]));
    }
}

// 后台模式：CPU 和磁盘 IO 同时降到最低优先级，前台程序先拿资源。
// 磁盘空闲时仍能跑满，繁忙时自动让路，所以既快又不卡。
const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;

pub fn lower_priority() -> bool {
    unsafe {
        let h = GetCurrentThread();
        SetThreadPriority(h, THREAD_MODE_BACKGROUND_BEGIN) != 0
            || SetThreadPriority(h, -1) != 0
    }
}
