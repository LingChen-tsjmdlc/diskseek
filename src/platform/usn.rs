use crate::changes::Change;
use crate::error::{AppError, Result};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;

type Handle = *mut c_void;

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x000900f4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x000900bb;
const REASON_MASK: u32 = 0xFFFFFFFF;
const MAX_RECORDS: usize = 200_000;
const USN_REASON_FILE_DELETE: u32 = 0x00000200;
const USN_REASON_RENAME_OLD_NAME: u32 = 0x00001000;

unsafe extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
        disp: u32, flags: u32, template: Handle) -> Handle;
    fn DeviceIoControl(h: Handle, code: u32, input: *mut c_void, in_len: u32,
        output: *mut c_void, out_len: u32, returned: *mut u32,
        overlapped: *mut c_void) -> i32;
    fn CloseHandle(h: Handle) -> i32;
    fn OpenFileById(volume: Handle, id: *const FileId, access: u32, share: u32,
        security: *mut c_void, flags: u32) -> Handle;
    fn GetFinalPathNameByHandleW(h: Handle, path: *mut u16, len: u32, flags: u32) -> u32;
    fn GetLastError() -> u32;
}

fn ioctl(h: Handle, code: u32, input: &[u8], out: &mut [u8]) -> Result<usize> {
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(h, code, input.as_ptr() as *mut c_void, input.len() as u32,
            out.as_mut_ptr() as *mut c_void, out.len() as u32, &mut returned,
            std::ptr::null_mut())
    };
    if ok == 0 {
        let error = unsafe { GetLastError() };
        return Err(AppError::new(
            "PERMISSION_DENIED",
            format!("读不了磁盘持久变更流水，系统错误 {}（需要管理员权限，或该卷不是新技术文件系统）", error),
        ));
    }
    Ok(returned as usize)
}

fn u64_at(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn u16_at(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())
}

fn record(buf: &[u8], off: usize) -> Option<(usize, u64, u64, u32, String)> {
    if off + 60 > buf.len() { return None; }
    let len = u32_at(buf, off) as usize;
    if len < 60 || off + len > buf.len() { return None; }
    let frn = u64_at(buf, off + 8);
    let parent = u64_at(buf, off + 16);
    let reason = u32_at(buf, off + 40);
    let name_len = u16_at(buf, off + 56) as usize;
    let name_off = u16_at(buf, off + 58) as usize;
    if u16_at(buf, off + 4) != 2 || name_off < 60 || name_off + name_len > len || name_len % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = buf[off + name_off..off + name_off + name_len]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let name = String::from_utf16_lossy(&units);
    Some((len, frn, parent, reason, name))
}

fn open_volume(letter: &str) -> Result<Handle> {
    let name: Vec<u16> = format!("\\\\.\\{}:", letter)
        .encode_utf16().chain(std::iter::once(0)).collect();
    let h = unsafe {
        CreateFileW(name.as_ptr(), 0x80000000, 0x00000007, std::ptr::null_mut(), 3, 0,
            std::ptr::null_mut())
    };
    if h as isize == -1 {
        return Err(AppError::new(
            "PERMISSION_DENIED",
            "打不开卷，需要管理员权限或服务身份",
        ));
    }
    Ok(h)
}

fn volume_letter(roots: &[String]) -> String {
    for r in roots {
        let p = r.replace('/', "\\");
        let chars: Vec<char> = p.chars().collect();
        if chars.len() >= 2 && chars[1] == ':' {
            return chars[0].to_ascii_uppercase().to_string();
        }
    }
    "C".into()
}

#[repr(C)]
struct FileId { size: u32, kind: u32, value: [u64; 2] }

fn directory_by_id(volume: Handle, id: u64) -> Option<String> {
    let id = FileId { size: size_of::<FileId>() as u32, kind: 0, value: [id, 0] };
    let h = unsafe { OpenFileById(volume, &id, 0x80, 7, std::ptr::null_mut(), 0x0220_0000) };
    if h as isize == -1 { return None; }
    let mut path = vec![0u16; 512];
    let mut n = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), path.len() as u32, 0) };
    if n as usize >= path.len() {
        path.resize(n as usize + 1, 0);
        n = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), path.len() as u32, 0) };
    }
    unsafe { CloseHandle(h); }
    if n == 0 || n as usize >= path.len() { return None; }
    let path = String::from_utf16(&path[..n as usize]).ok()?;
    let path = path.strip_prefix("\\\\?\\").unwrap_or(&path);
    Some(path.replace('\\', "/"))
}

fn within_roots(dir: &str, roots: &[String]) -> bool {
    let dir = dir.trim_end_matches('/').to_lowercase();
    roots.iter().any(|root| {
        let root = root.replace('\\', "/").to_lowercase();
        let root = root.trim_end_matches('/');
        dir == root || dir.strip_prefix(root).is_some_and(|tail| tail.starts_with('/'))
    })
}

pub fn cursor_path(state_dir: &str) -> String {
    format!("{}/usn.cursor", state_dir.trim_end_matches('/'))
}

fn read_cursor(state_dir: &str) -> u64 {
    fs::read_to_string(cursor_path(state_dir))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn write_cursor(state_dir: &str, usn: u64) -> Result<()> {
    let path = cursor_path(state_dir);
    fs::write(&path, usn.to_string())
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了变更流水游标：{}", e)))?;
    crate::data::protect_file(&path)
}

pub fn current_usn(roots: &[String]) -> Result<u64> {
    let h = open_volume(&volume_letter(roots))?;
    let mut journal = vec![0u8; 56];
    let result = ioctl(h, FSCTL_QUERY_USN_JOURNAL, &[], &mut journal)
        .map(|_| u64_at(&journal, 16));
    unsafe { CloseHandle(h); }
    result
}

pub fn replay(roots: &[String], state_dir: &str) -> Result<Vec<Change>> {
    let volume = volume_letter(roots);
    if roots.iter().any(|root| super::mft::volume_of(root).as_deref() != Some(volume.as_str())) {
        return Err(AppError::new("NEED_FULL_RESCAN", "多个卷的变更流水需要全量重建"));
    }
    let h = open_volume(&volume)?;
    let mut journal = vec![0u8; 56];
    let n = ioctl(h, FSCTL_QUERY_USN_JOURNAL, &[], &mut journal);
    if let Err(e) = n {
        unsafe { CloseHandle(h); }
        return Err(e);
    }
    let journal_id = u64_at(&journal, 0);
    let first_usn = u64_at(&journal, 8);
    let next_usn = u64_at(&journal, 16);
    let stored = read_cursor(state_dir);
    if stored == 0 {
        unsafe { CloseHandle(h); }
        return Err(AppError::new("NEED_FULL_RESCAN", "还没有可用的磁盘变更游标"));
    }
    if stored < first_usn || stored > next_usn {
        unsafe { CloseHandle(h); }
        return Err(AppError::new("NEED_FULL_RESCAN", "磁盘变更日志不再保留上次记录，需要全量重建"));
    }
    let since = stored;
    if since >= next_usn {
        unsafe { CloseHandle(h); }
        return Ok(Vec::new());
    }
    let mut parents = HashMap::new();
    let mut input = Vec::with_capacity(48);
    input.extend_from_slice(&since.to_le_bytes());
    input.extend_from_slice(&REASON_MASK.to_le_bytes());
    input.extend_from_slice(&0u32.to_le_bytes());
    input.extend_from_slice(&0u64.to_le_bytes());
    input.extend_from_slice(&0u64.to_le_bytes());
    input.extend_from_slice(&journal_id.to_le_bytes());
    input.extend_from_slice(&2u16.to_le_bytes());
    input.extend_from_slice(&2u16.to_le_bytes());
    let mut buf = vec![0u8; 1024 * 1024];
    let mut out = Vec::new();
    let mut latest = since;
    let mut dirs = std::collections::HashSet::new();
    let mut seen_records = 0;
    let mut unresolved = 0;
    loop {
        let n = match ioctl(h, FSCTL_READ_USN_JOURNAL, &input, &mut buf) {
            Ok(n) => n,
            Err(e) => {
                unsafe { CloseHandle(h); }
                return Err(e);
            }
        };
        if n <= 8 { break; }
        let next = u64_at(&buf, 0);
        if next <= latest { break; }
        latest = next;
        let mut off = 8;
        while let Some((len, _, parent, reason, name)) = record(&buf[..n], off) {
            seen_records += 1;
            let dir = parents.entry(parent).or_insert_with(|| directory_by_id(h, parent));
            if let Some(dir) = dir {
                if !name.is_empty() && within_roots(dir, roots) {
                    if reason & (USN_REASON_FILE_DELETE | USN_REASON_RENAME_OLD_NAME) != 0 {
                        out.push(Change::Remove(format!("{}/{}", dir.trim_end_matches('/'), name)));
                    } else {
                        if dirs.insert(dir.clone()) { out.push(Change::Upsert(dir.clone())); }
                    }
                }
            } else {
                unresolved += 1;
            }
            off += len;
            if out.len() >= MAX_RECORDS {
                out.push(Change::Rescan);
                break;
            }
        }
        if latest >= next_usn || out.len() >= MAX_RECORDS { break; }
        input[0..8].copy_from_slice(&latest.to_le_bytes());
    }
    unsafe { CloseHandle(h); }
    if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
        eprintln!("usn_replay volume={volume} from={since} to={latest} head={next_usn} map={} records={seen_records} unresolved={unresolved} changes={}",
            parents.len(), out.len());
    }
    if unresolved != 0 { out.push(Change::Rescan); }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_scope_uses_component_boundaries() {
        let roots = ["c:\\users\\Owner\\".to_string()];
        assert!(within_roots("C:/Users/Owner/Desktop", &roots));
        assert!(!within_roots("C:/Users/Owner2", &roots));
        assert!(!within_roots("D:/Users/Owner/Desktop", &roots));
    }
}
