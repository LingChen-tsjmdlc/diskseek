use crate::changes::Change;
use crate::error::{AppError, Result};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;

type Handle = *mut c_void;

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x000900f4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x000900bb;
const FSCTL_ENUM_USN_DATA: u32 = 0x000900b3;
const REASON_MASK: u32 = 0xFFFFFFFF;
const MAX_RECORDS: usize = 200_000;
const USN_REASON_FILE_DELETE: u32 = 0x00000002;
const USN_REASON_RENAME_OLD_NAME: u32 = 0x00001000;

unsafe extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
        disp: u32, flags: u32, template: Handle) -> Handle;
    fn DeviceIoControl(h: Handle, code: u32, input: *mut c_void, in_len: u32,
        output: *mut c_void, out_len: u32, returned: *mut u32,
        overlapped: *mut c_void) -> i32;
    fn CloseHandle(h: Handle) -> i32;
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
        let code = unsafe { GetLastError() };
        return Err(AppError::new(
            "PERMISSION_DENIED",
            format!("读不了磁盘持久变更流水，系统错误 {}（需要管理员权限，或该卷不是新技术文件系统）", code),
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
    if off + name_off + name_len > buf.len() { return None; }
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

fn build_frn_map(h: Handle) -> Result<HashMap<u64, (u64, String)>> {
    let mut map = HashMap::new();
    let mut start: u64 = 0;
    let mut buf = vec![0u8; 512 * 1024];
    loop {
        let mut input = Vec::with_capacity(28);
        input.extend_from_slice(&start.to_le_bytes());
        input.extend_from_slice(&0u64.to_le_bytes());
        input.extend_from_slice(&i64::MAX.to_le_bytes());
        input.extend_from_slice(&2u16.to_le_bytes());
        input.extend_from_slice(&2u16.to_le_bytes());
        let n = ioctl(h, FSCTL_ENUM_USN_DATA, &input, &mut buf)?;
        if n <= 8 { break; }
        start = u64_at(&buf, 0);
        let mut off = 8;
        while let Some((len, frn, parent, _, name)) = record(&buf[..n], off) {
            map.insert(frn, (parent, name));
            off += len;
            if len == 0 { break; }
        }
        if n < buf.len() { break; }
    }
    Ok(map)
}

fn full_path(frn: u64, map: &HashMap<u64, (u64, String)>, volume: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut cur = frn;
    for _ in 0..128 {
        let (parent, name) = map.get(&cur)?;
        parts.push(name.clone());
        if *parent == cur || *parent == 0 { break; }
        cur = *parent;
    }
    parts.reverse();
    Some(format!("{}:/{}", volume, parts.join("/")))
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) if i > 0 => path[..i].to_string(),
        _ => path.to_string(),
    }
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
    fs::write(cursor_path(state_dir), usn.to_string())
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了变更流水游标：{}", e)))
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
        let _ = write_cursor(state_dir, next_usn);
        return Ok(Vec::new());
    }
    let since = stored.max(first_usn).min(next_usn);
    if since >= next_usn {
        unsafe { CloseHandle(h); }
        return Ok(Vec::new());
    }
    let frn_map = match build_frn_map(h) {
        Ok(m) => m,
        Err(e) => {
            unsafe { CloseHandle(h); }
            return Err(e);
        }
    };
    let mut input = Vec::with_capacity(40);
    input.extend_from_slice(&since.to_le_bytes());
    input.extend_from_slice(&REASON_MASK.to_le_bytes());
    input.extend_from_slice(&0u32.to_le_bytes());
    input.extend_from_slice(&0u64.to_le_bytes());
    input.extend_from_slice(&0u64.to_le_bytes());
    input.extend_from_slice(&journal_id.to_le_bytes());
    let mut buf = vec![0u8; 1024 * 1024];
    let mut out = Vec::new();
    let mut latest = since;
    loop {
        let n = match ioctl(h, FSCTL_READ_USN_JOURNAL, &input, &mut buf) {
            Ok(n) => n,
            Err(e) => {
                unsafe { CloseHandle(h); }
                return Err(e);
            }
        };
        if n <= 8 { break; }
        latest = u64_at(&buf, 0);
        let mut off = 8;
        while let Some((len, frn, _, reason, name)) = record(&buf[..n], off) {
            if let Some(path) = full_path(frn, &frn_map, &volume) {
                if reason & (USN_REASON_FILE_DELETE | USN_REASON_RENAME_OLD_NAME) != 0 {
                    out.push(Change::Remove(path));
                } else if !name.is_empty() {
                    out.push(Change::Upsert(parent_of(&path)));
                }
            }
            off += len;
            if len == 0 { break; }
            if out.len() >= MAX_RECORDS {
                out.push(Change::Rescan);
                break;
            }
        }
        if n < 8 + 64 || out.len() >= MAX_RECORDS { break; }
        input[0..8].copy_from_slice(&latest.to_le_bytes());
    }
    unsafe { CloseHandle(h); }
    if let Err(e) = write_cursor(state_dir, latest.max(next_usn)) {
        return Err(e);
    }
    Ok(out)
}
