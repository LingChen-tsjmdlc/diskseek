use crate::changes::Change;
use crate::error::{AppError, Result};
use crate::index::snapshot::JournalPosition;
use crate::progress::{scaled, Progress};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;

type Handle = *mut c_void;

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x000900f4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x000900bb;
const FSCTL_GET_NTFS_FILE_RECORD: u32 = 0x00090068;
const NTFS_RECORD_NUMBER: u64 = 0x0000_ffff_ffff_ffff;
const REASON_MASK: u32 = 0xFFFFFFFF;
const VOLUME_NAME_GUID: u32 = 1;
const MAX_RECORDS: usize = 200_000;
const MAX_RAW_RECORDS: usize = 1_000_000;
const MAX_DEPTH: usize = 512;
struct Record {
    frn: u64,
    parent: u64,
    reason: u32,
    is_dir: bool,
    name: String,
}
const USN_REASON_FILE_CREATE: u32 = 0x00000100;
const USN_REASON_FILE_DELETE: u32 = 0x00000200;
const USN_REASON_RENAME_OLD_NAME: u32 = 0x00001000;
const USN_REASON_RENAME_NEW_NAME: u32 = 0x00002000;

unsafe extern "system" {
    /// 打开卷句柄。
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
        disp: u32, flags: u32, template: Handle) -> Handle;
    /// 向卷发送控制码。
    fn DeviceIoControl(h: Handle, code: u32, input: *mut c_void, in_len: u32,
        output: *mut c_void, out_len: u32, returned: *mut u32,
        overlapped: *mut c_void) -> i32;
    /// 关闭句柄。
    fn CloseHandle(h: Handle) -> i32;
    fn OpenFileById(volume: Handle, id: *const FileId, access: u32, share: u32,
        security: *mut c_void, flags: u32) -> Handle;
    /// 按句柄读取最终路径。
    fn GetFinalPathNameByHandleW(h: Handle, path: *mut u16, len: u32, flags: u32) -> u32;
    fn GetLastError() -> u32;
    /// 读取卷的设备路径。
    fn GetVolumeNameForVolumeMountPointW(root: *const u16, name: *mut u16, len: u32) -> i32;
}

/// 发送日志控制码并返回有效字节数。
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

/// 从缓冲指定偏移读 u64。
fn u64_at(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

/// 从缓冲指定偏移读 u32。
fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

/// 从缓冲指定偏移读 u16。
fn u16_at(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())
}

/// 解析一条变更记录的编号、父编号、原因与名字。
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

/// 打开指定盘符的卷。
fn open_volume(volume_id: &str) -> Result<Handle> {
    let name: Vec<u16> = volume_id.trim_end_matches('\\')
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

/// 把根目录按所属卷分组。
pub fn group_roots(roots: &[String]) -> BTreeMap<Option<String>, Vec<String>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for root in roots {
        groups.entry(super::mft::volume_of(root)).or_default().push(root.clone());
    }
    groups
}

#[repr(C)]
struct FileId { size: u32, kind: u32, value: [u64; 2] }

/// 按文件编号还原目录路径。
fn directory_by_id(volume: Handle, volume_id: &str, drive: &str, id: u64) -> std::result::Result<String, u32> {
    let id = FileId { size: size_of::<FileId>() as u32, kind: 0, value: [id, 0] };
    let h = unsafe { OpenFileById(volume, &id, 0x80, 7, std::ptr::null_mut(), 0x0220_0000) };
    if h as isize == -1 { return Err(unsafe { GetLastError() }); }
    let mut path = vec![0u16; 512];
    let mut n = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), path.len() as u32, VOLUME_NAME_GUID) };
    if n as usize >= path.len() {
        path.resize(n as usize + 1, 0);
        n = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), path.len() as u32, VOLUME_NAME_GUID) };
    }
    let error = if n == 0 { unsafe { GetLastError() } } else { 0 };
    unsafe { CloseHandle(h); }
    if n == 0 { return Err(error); }
    if n as usize >= path.len() { return Err(122); }
    let path = String::from_utf16(&path[..n as usize]).map_err(|_| 13_u32)?;
    let relative = path.strip_prefix(volume_id).or_else(|| {
        path.eq_ignore_ascii_case(volume_id.trim_end_matches('\\')).then_some("")
    }).ok_or(13_u32)?;
    Ok(disk_path(&format!("{drive}:/{relative}")))
}

/// 通过 MFT 段号与序列号确认旧文件编号已失效。
fn stale_file_reference(id: u64, response: &[u8]) -> bool {
    // The control code returns the closest in-use record at or below the requested number.
    // The record header supplies the sequence number needed to detect reused slots.
    if response.len() < 36 || &response[12..16] != b"FILE" { return false; }
    let number = u64_at(response, 0) & NTFS_RECORD_NUMBER;
    let sequence = u64::from(u16_at(response, 28));
    let in_use = u16_at(response, 34) & 1 != 0;
    in_use && (number < (id & NTFS_RECORD_NUMBER)
        || (number == (id & NTFS_RECORD_NUMBER) && sequence != id >> 48))
}

/// 判断目录是否落在索引根范围内。
fn within_roots(dir: &str, roots: &[String]) -> bool {
    let dir = normalized(dir);
    roots.iter().any(|root| path_contains(&normalized(root), &dir))
}

/// 把系统路径统一成索引路径格式。
pub fn disk_path(path: &str) -> String {
    let mut path = path.strip_prefix("\\\\?\\").or_else(|| path.strip_prefix("//?/")).unwrap_or(path)
        .replace('\\', "/").trim_end_matches('/').to_owned();
    if path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && path.as_bytes().get(1) == Some(&b':') {
        path[..1].make_ascii_uppercase();
    }
    path
}

/// 去掉路径末尾分隔符。
fn normalized(path: &str) -> String { disk_path(path).to_lowercase() }

fn path_contains(root: &str, path: &str) -> bool {
    path == root || path.strip_prefix(root).is_some_and(|tail| tail.starts_with('/'))
}

/// 判断变更是否触及索引根或其上级。
fn touches_root(path: &str, roots: &[String]) -> bool {
    let path = normalized(path);
    roots.iter().any(|root| path_contains(&path, &normalized(root)))
}

/// 判断该组根目录是否有可用日志。
pub fn trackable(roots: &[String]) -> bool {
    roots.iter().all(|root| std::fs::canonicalize(root).is_ok_and(|path| {
        disk_path(&path.to_string_lossy()) == disk_path(root)
    }))
}

/// 构造需要全量重建的错误。
fn rebuild(why: &str) -> AppError { AppError::new("NEED_FULL_RESCAN", why) }

struct Volume(Handle);
impl Drop for Volume {
    /// 释放卷句柄。
    fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
}

/// 读取卷的设备标识。
fn volume_id(drive: &str) -> Result<String> {
    let root: Vec<u16> = format!("{drive}:\\\0").encode_utf16().collect();
    let mut name = [0u16; 64];
    if unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), name.as_mut_ptr(), name.len() as u32) } == 0 {
        return Err(rebuild("读不了磁盘身份"));
    }
    Ok(String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())]))
}

/// 读取变更日志的当前位置与起始位置。
fn journal_head(h: Handle, volume_id: String) -> Result<(JournalPosition, u64)> {
    let mut journal = [0u8; 56];
    if ioctl(h, FSCTL_QUERY_USN_JOURNAL, &[], &mut journal)? < journal.len() {
        return Err(rebuild("磁盘变更日志信息不完整"));
    }
    Ok((JournalPosition { volume_id, journal_id: u64_at(&journal, 0), next: u64_at(&journal, 16) },
        u64_at(&journal, 8).max(u64_at(&journal, 24))))
}

/// 读取指定卷的当前日志位置。
/// # Errors
/// 日志位置失效或路径无法还原时返回 `NEED_FULL_RESCAN`。
pub fn current(drive: &str) -> Result<JournalPosition> {
    let id = volume_id(drive)?;
    let h = Volume(open_volume(&id)?);
    journal_head(h.0, id).map(|(head, _)| head)
}

/// 验证开始扫描时的断点仍能补齐扫描期间的变更。
pub(crate) fn check_retained(drive: &str, baseline: &JournalPosition) -> Result<JournalPosition> {
    let id = volume_id(drive)?;
    let h = Volume(open_volume(&id)?);
    let (head, first) = journal_head(h.0, id)?;
    validate_position(baseline, &head, first)?;
    Ok(head)
}

/// 捕获各卷当前日志位置作为基线。
pub fn capture(roots: &[String]) -> BTreeMap<String, JournalPosition> {
    group_roots(roots).into_iter().filter_map(|(drive, roots)| {
        let drive = drive?;
        if !trackable(&roots) { return None; }
        current(&drive).ok().map(|p| (drive, p))
    }).collect()
}

/// 校验保存的位置仍在日志有效范围内。
fn validate_position(saved: &JournalPosition, head: &JournalPosition, first: u64) -> Result<()> {
    if saved.volume_id != head.volume_id || saved.journal_id != head.journal_id {
        return Err(rebuild("磁盘身份或变更日志已更换"));
    }
    if saved.next < first || saved.next > head.next {
        return Err(rebuild("磁盘变更日志不再保留上次位置"));
    }
    Ok(())
}

/// 从保存位置重放变更直到日志头。
pub fn replay(volume: &str, roots: &[String], saved: &JournalPosition, progress: &Progress,
              base: u64, weight: u64) -> Result<(Vec<Change>, JournalPosition)> {
    replay_with_limits(volume,roots,saved,progress,base,weight,MAX_RAW_RECORDS,MAX_RECORDS,&mut |_|None,&mut |_|Ok(None))
}

/// 分批重放日志，附带目录编号与按名查索引能力。
pub(crate) fn replay_bounded(volume: &str, roots: &[String], saved: &JournalPosition, progress: &Progress,
    lookup:&mut dyn FnMut(u64)->Option<String>, indexed:&mut dyn FnMut(&str)->Result<Option<Vec<String>>>) -> Result<(Vec<Change>, JournalPosition)> {
    replay_with_limits(volume,roots,saved,progress,0,0,60_000,180_000,lookup,indexed)
}

/// 按原始记录与变更数量上限重放一批。
fn replay_with_limits(volume: &str, roots: &[String], saved: &JournalPosition, progress: &Progress,
    base:u64, weight:u64, raw_limit:usize, change_limit:usize,
    lookup:&mut dyn FnMut(u64)->Option<String>, indexed:&mut dyn FnMut(&str)->Result<Option<Vec<String>>>) -> Result<(Vec<Change>, JournalPosition)> {
    let id = volume_id(volume)?;
    let handle = Volume(open_volume(&id)?);
    let h = handle.0;
    let (mut position, first_usn) = journal_head(h, id)?;
    validate_position(saved, &position, first_usn)?;
    let journal_id = position.journal_id;
    let since = saved.next;
    let next_usn = position.next;
    if since == next_usn { return Ok((Vec::new(), position)); }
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
    let mut raw: Vec<Record> = Vec::new();
    let mut raw_bytes=0usize;
    let mut batch_done=false;
    let mut latest = since;
    let mut overflow = false;
    let span = next_usn.saturating_sub(since);
    loop {
        let n = ioctl(h, FSCTL_READ_USN_JOURNAL, &input, &mut buf)?;
        if n < 8 { return Err(rebuild("磁盘变更记录被截断")); }
        let next = u64_at(&buf, 0);
        if next <= latest { return Err(rebuild("磁盘变更日志无法继续读取")); }
        latest = next.min(next_usn);
        let mut off = 8;
        while off < n {
            let Some((len, frn, parent, reason, name)) = record(&buf[..n], off) else {
                return Err(rebuild("磁盘变更记录格式不支持或被截断"));
            };
            if u64_at(&buf, off + 24) >= next_usn { break; }
            if !name.is_empty() {
                let is_dir = u32_at(&buf, off + 52) & 0x10 != 0;
                raw_bytes+=std::mem::size_of::<Record>()+name.capacity();
                raw.push(Record { frn, parent, reason, is_dir, name });
            }
            off += len;
            if raw.len() >= raw_limit || (raw_limit < MAX_RAW_RECORDS && raw_bytes>=12*1024*1024) {
                batch_done=true;
                if raw_limit < MAX_RAW_RECORDS {
                    // Stop after the record just consumed. The next call starts
                    // at the first unread record, not the end of this IO buffer.
                    latest = if off + 32 <= n { u64_at(&buf,off+24).min(next_usn) } else { latest };
                } else { overflow = true; }
                break;
            }
        }
        progress.set_points(base + scaled(latest - since, span, weight));
        if batch_done || latest >= next_usn { break; }
        input[0..8].copy_from_slice(&latest.to_le_bytes());
    }
    if overflow { return Err(rebuild(&format!("原始磁盘变更达到本次 {} 条上限",raw_limit))); }
    // 本次重放里每个文件编号最后一次出现时的（父编号，名字），用来给已删目录补路径。
    let known: HashMap<u64, (u64, &str)> = raw.iter()
        .map(|r| (r.frn, (r.parent, r.name.as_str())))
        .collect();
    let mut cache: HashMap<u64, std::result::Result<String, u32>> = HashMap::new();
    let mut cache_bytes = 0usize;
    let mut live = |id: u64| {
        if let Some(path) = cache.get(&id) { return path.clone(); }
        let path = directory_by_id(h, &position.volume_id, volume, id);
        if raw_limit < MAX_RAW_RECORDS {
            cache_bytes += 64 + path.as_ref().map_or(0,String::capacity);
            if cache_bytes>8*1024*1024 {
                cache.clear();
                cache_bytes=64+path.as_ref().map_or(0,String::capacity);
            }
        }
        cache.insert(id,path.clone());
        path
    };
    let mut out = Vec::new();
    let mut paths = ChangePaths::default();
    let mut unresolved = 0;
    let mut stale = HashMap::new();
    for r in &raw {
        // NTFS metadata has no user-visible path. The normal filtering check
        // requires a parent path, so discard explicitly reserved names first.
        if r.name.starts_with('$') { continue; }
        let dir=resolve_path(r.parent, &known, &mut |id| live(id).ok()).or_else(||lookup(r.parent));
        let dir=dir.or_else(|| {
            // A surviving file can identify its parent even if it cannot be opened by directory ID.
            if raw_limit==MAX_RAW_RECORDS || r.reason & (USN_REASON_FILE_DELETE|USN_REASON_RENAME_OLD_NAME)!=0 {return None;}
            let path=live(r.frn).ok()?;
            let (parent,name)=path.rsplit_once('/')?;
            (name==r.name).then(||parent.to_owned())
        });
        let Some(dir)=dir else {
            let structural = r.reason & (USN_REASON_FILE_CREATE|USN_REASON_RENAME_NEW_NAME) != 0;
            let reconcile_by_name = raw_limit < MAX_RAW_RECORDS && (!structural || match live(r.frn) {
                Err(5) => matches!(live(r.parent), Err(5)),
                Err(2 | 3 | 87 | 1168) => *stale.entry(r.frn).or_insert_with(|| {
                    let mut record = [0_u8; 16 * 1024];
                    let number = (r.frn & NTFS_RECORD_NUMBER).to_le_bytes();
                    ioctl(h, FSCTL_GET_NTFS_FILE_RECORD, &number, &mut record)
                        .is_ok_and(|size| stale_file_reference(r.frn, &record[..size]))
                }),
                _ => false,
            });
            if reconcile_by_name {
                // A vanished file ID or an unreadable entry has no path to add. Recheck any
                // indexed paths with the same name, including entries indexed during the scan.
                if let Some(candidates)=indexed(&r.name)? {
                    for path in candidates {
                        if r.is_dir && (structural || r.reason & (USN_REASON_FILE_DELETE|USN_REASON_RENAME_OLD_NAME)!=0) && paths.trees.insert(path.clone()) {
                            out.push(Change::RefreshTree(path.clone()));
                        }
                        if paths.dirs.insert(path.clone()) {out.push(Change::RefreshEntry(path));}
                    }
                    if out.len()>change_limit {return Err(rebuild("路径补查达到本批上限"));}
                } else if structural {
                    return Err(rebuild("同名路径过多，无法核对已失效的变更记录"));
                }
                continue;
            }
            if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
                eprintln!("usn_unresolved volume={volume} frn={} parent={} reason={:#x} directory={}",r.frn,r.parent,r.reason,r.is_dir);
            }
            unresolved+=1;
            continue;
        };
        if raw_limit < MAX_RAW_RECORDS {
            collect_entry_change(r, dir, roots, &mut paths, &mut out)?;
        } else {
            collect_change(r, dir, roots, &mut paths, &mut out)?;
        }
        if out.len() > change_limit {
            return Err(rebuild(&format!("待应用的磁盘变更达到本次 {} 条上限",change_limit)));
        }
    }
    if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
        eprintln!("usn_replay volume={volume} from={since} to={latest} head={next_usn} records={} unresolved={unresolved} changes={}",
            raw.len(), out.len());
    }
    if unresolved != 0 { return Err(rebuild("有磁盘变更的路径无法还原")); }
    if volume_id(volume)? != position.volume_id { return Err(rebuild("盘符指向的磁盘已更换")); }
    position.next = latest;
    Ok((out, position))
}


#[derive(Default)]
struct ChangePaths {
    dirs: HashSet<String>,
    removed: HashSet<String>,
    trees: HashSet<String>,
}

/// 把一条记录转成逐文件的刷新或删除。
fn collect_entry_change(r: &Record, dir: String, roots: &[String], paths: &mut ChangePaths,
                        out: &mut Vec<Change>) -> Result<()> {
    if dir.split('/').any(|part| part.starts_with('$')) { return Ok(()); }
    let full = format!("{}/{}", dir.trim_end_matches('/'), r.name);
    let deleted = r.reason & (USN_REASON_FILE_DELETE | USN_REASON_RENAME_OLD_NAME) != 0;
    let created = r.reason & (USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME) != 0;
    if r.is_dir && (deleted || created) && touches_root(&full, roots) {
        return Err(rebuild("索引根目录或其上级发生变化"));
    }
    if !within_roots(&dir, roots) { return Ok(()); }
    if deleted && paths.removed.insert(full.clone()) { out.push(Change::Remove(full.clone())); }
    if paths.dirs.insert(full.clone()) { out.push(Change::RefreshEntry(full.clone())); }
    if r.is_dir && (created || deleted) && paths.trees.insert(full.clone()) {
        out.push(Change::RefreshTree(full));
    }
    Ok(())
}

/// 把一条记录转成目录级或子树级变更。
fn collect_change(r: &Record, dir: String, roots: &[String], paths: &mut ChangePaths,
                  out: &mut Vec<Change>) -> Result<()> {
    let destructive = r.reason & (USN_REASON_FILE_DELETE | USN_REASON_RENAME_OLD_NAME) != 0;
    let new_tree = r.is_dir && r.reason & (USN_REASON_RENAME_NEW_NAME | USN_REASON_FILE_CREATE) != 0;
    let full = (destructive || new_tree).then(|| format!("{}/{}", dir.trim_end_matches('/'), r.name));
    if r.is_dir && full.as_deref().is_some_and(|path| touches_root(path, roots)) {
        return Err(rebuild("索引根目录或其上级发生变化"));
    }
    // 与 MFT 初次扫描一致，不把 NTFS 内部元数据目录交给普通目录读取。
    if dir.split('/').any(|part| part.starts_with('$')) || r.name.starts_with('$') { return Ok(()); }
    if !within_roots(&dir, roots) { return Ok(()); }
    if destructive {
        let full = full.unwrap();
        if paths.removed.insert(full.clone()) { out.push(Change::Remove(full)); }
    } else if new_tree {
        let full = full.unwrap();
        if paths.trees.insert(full.clone()) { out.push(Change::RefreshTree(full)); }
    }
    if (!destructive || r.is_dir) && paths.dirs.insert(dir.clone()) { out.push(Change::Upsert(dir)); }
    Ok(())
}

// 优先查现存目录；已删除的目录用这批日志补出路径。
/// 按本批记录中的父编号链还原目录路径。
fn resolve_path(id: u64, known: &HashMap<u64, (u64, &str)>,
                live: &mut dyn FnMut(u64) -> Option<String>) -> Option<String> {
    let mut names: Vec<&str> = Vec::new();
    let mut cur = id;
    for _ in 0..MAX_DEPTH {
        if let Some(base) = live(cur) {
            let mut path = base.trim_end_matches('/').to_string();
            for name in names.iter().rev() {
                path.push('/');
                path.push_str(name);
            }
            return Some(path);
        }
        let (parent, name) = known.get(&cur)?;
        names.push(name);
        cur = *parent;
    }
    None
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mft_sequence_distinguishes_stale_references_from_live_files() {
        let mut record = [0_u8; 36];
        record[..8].copy_from_slice(&10_u64.to_le_bytes());
        record[12..16].copy_from_slice(b"FILE");
        record[28..30].copy_from_slice(&7_u16.to_le_bytes());
        record[34..36].copy_from_slice(&1_u16.to_le_bytes());

        assert!(!stale_file_reference((7 << 48) | 10, &record));
        assert!(stale_file_reference((6 << 48) | 10, &record));
        assert!(stale_file_reference((7 << 48) | 11, &record));
        assert!(!stale_file_reference((7 << 48) | 9, &record));
        assert!(!stale_file_reference((6 << 48) | 10, &record[..20]));
    }

    #[test]
    /// 验证已删目录链可从记录还原。
    fn resolve_path_rebuilds_deleted_chain_from_records() {
        let known: HashMap<u64, (u64, &str)> = HashMap::from([
            (10, (5, "Old")),
            (11, (10, "Deep")),
        ]);
        let mut live = |id: u64| if id == 5 { Some("C:/root/".to_string()) } else { None };
        assert_eq!(resolve_path(11, &known, &mut live).as_deref(), Some("C:/root/Old/Deep"));
        assert_eq!(resolve_path(5, &known, &mut live).as_deref(), Some("C:/root"));
        assert_eq!(resolve_path(99, &known, &mut live), None);
    }

    #[test]
    /// 验证卷标识与日志范围校验。
    fn validates_each_journal_identity_and_range() {
        let head = JournalPosition { volume_id: "volume-a".into(), journal_id: 11, next: 300 };
        let valid = JournalPosition { next: 200, ..head.clone() };
        assert!(validate_position(&valid, &head, 200).is_ok());
        assert!(validate_position(&valid, &head, 201).is_err());
        assert!(validate_position(&JournalPosition { next: 301, ..valid.clone() }, &head, 200).is_err());
        assert!(validate_position(&JournalPosition { journal_id: 12, ..valid.clone() }, &head, 200).is_err());
        assert!(validate_position(&JournalPosition { volume_id: "volume-b".into(), ..valid }, &head, 200).is_err());
    }

    #[test]
    /// 验证同盘根目录共用日志。
    fn roots_on_the_same_drive_share_a_journal() {
        let groups = group_roots(&["c:/a".into(), "C:\\b".into(), "D:/c".into(), "relative".into()]);
        assert_eq!(groups[&Some("C".into())].len(), 2);
        assert_eq!(groups[&Some("D".into())], ["D:/c"]);
        assert_eq!(groups[&None], ["relative"]);
    }

    #[test]
    /// 验证元数据变更不触发普通目录读。
    fn ntfs_metadata_does_not_trigger_normal_directory_reads() {
        let record = Record { frn: 30, parent: 5, reason: USN_REASON_FILE_CREATE, is_dir: false, name: "internal".into() };
        let mut paths = ChangePaths::default();
        let mut out = Vec::new();
        collect_change(&record, "D:/$Extend/$Deleted".into(), &["D:/".into()], &mut paths, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    /// 验证目录移动分别删除与刷新。
    fn directory_moves_scope_removal_and_refresh_independently() {
        let old = Record { frn: 30, parent: 5, reason: USN_REASON_RENAME_OLD_NAME, is_dir: true, name: "Old".into() };
        let new = Record { reason: USN_REASON_RENAME_NEW_NAME, name: "New".into(), ..old };
        let roots = ["D:/".into()];
        let mut out = Vec::new();
        let mut paths = ChangePaths::default();
        collect_change(&old, "D:".into(), &roots, &mut paths, &mut out).unwrap();
        collect_change(&new, "D:/inside".into(), &roots, &mut paths, &mut out).unwrap();
        assert!(out.contains(&Change::Remove("D:/Old".into())));
        assert!(out.contains(&Change::RefreshTree("D:/inside/New".into())));
        let roots = ["D:/inside".into()];
        let mut out = Vec::new();
        let mut paths = ChangePaths::default();
        collect_change(&old, "D:/inside".into(), &roots, &mut paths, &mut out).unwrap();
        collect_change(&new, "D:/outside".into(), &roots, &mut paths, &mut out).unwrap();
        assert!(out.contains(&Change::Remove("D:/inside/Old".into())));
        assert!(out.iter().all(|c| !matches!(c, Change::RefreshTree(_))));
        let mut out = Vec::new();
        let mut paths = ChangePaths::default();
        collect_change(&old, "D:/outside".into(), &roots, &mut paths, &mut out).unwrap();
        collect_change(&new, "D:/inside".into(), &roots, &mut paths, &mut out).unwrap();
        assert!(out.contains(&Change::RefreshTree("D:/inside/New".into())));
        assert!(out.iter().all(|c| !matches!(c, Change::Remove(_))));
        let root_move = Record { name: "inside".into(), ..old };
        assert!(collect_change(&root_move, "D:".into(), &roots, &mut paths, &mut out).is_err());
    }

    #[test]
    /// 验证日志范围按路径分段判断。
    fn journal_scope_uses_component_boundaries() {
        let roots = ["c:\\users\\Owner\\".to_string()];
        assert!(within_roots("C:/Users/Owner/Desktop", &roots));
        assert!(!within_roots("C:/Users/Owner2", &roots));
        assert!(!within_roots("D:/Users/Owner/Desktop", &roots));
    }
}
