use crate::changes::Change;
use crate::error::{AppError, Result};
use crate::index::snapshot::JournalPosition;
use crate::progress::{scaled, Progress};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;

type Handle = *mut c_void;

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x000900f4;
const FSCTL_READ_USN_JOURNAL: u32 = 0x000900bb;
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
    fn GetVolumeNameForVolumeMountPointW(root: *const u16, name: *mut u16, len: u32) -> i32;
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

pub fn group_roots(roots: &[String]) -> BTreeMap<Option<String>, Vec<String>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for root in roots {
        groups.entry(super::mft::volume_of(root)).or_default().push(root.clone());
    }
    groups
}

#[repr(C)]
struct FileId { size: u32, kind: u32, value: [u64; 2] }

fn directory_by_id(volume: Handle, volume_id: &str, drive: &str, id: u64) -> Option<String> {
    let id = FileId { size: size_of::<FileId>() as u32, kind: 0, value: [id, 0] };
    let h = unsafe { OpenFileById(volume, &id, 0x80, 7, std::ptr::null_mut(), 0x0220_0000) };
    if h as isize == -1 { return None; }
    let mut path = vec![0u16; 512];
    let mut n = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), path.len() as u32, VOLUME_NAME_GUID) };
    if n as usize >= path.len() {
        path.resize(n as usize + 1, 0);
        n = unsafe { GetFinalPathNameByHandleW(h, path.as_mut_ptr(), path.len() as u32, VOLUME_NAME_GUID) };
    }
    unsafe { CloseHandle(h); }
    if n == 0 || n as usize >= path.len() { return None; }
    let path = String::from_utf16(&path[..n as usize]).ok()?;
    let relative = path.strip_prefix(volume_id).or_else(|| {
        path.eq_ignore_ascii_case(volume_id.trim_end_matches('\\')).then_some("")
    })?;
    Some(disk_path(&format!("{drive}:/{relative}")))
}

fn within_roots(dir: &str, roots: &[String]) -> bool {
    let dir = normalized(dir);
    roots.iter().any(|root| path_contains(&normalized(root), &dir))
}

pub fn disk_path(path: &str) -> String {
    let mut path = path.strip_prefix("\\\\?\\").or_else(|| path.strip_prefix("//?/")).unwrap_or(path)
        .replace('\\', "/").trim_end_matches('/').to_owned();
    if path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && path.as_bytes().get(1) == Some(&b':') {
        path[..1].make_ascii_uppercase();
    }
    path
}

fn normalized(path: &str) -> String { disk_path(path).to_lowercase() }

fn path_contains(root: &str, path: &str) -> bool {
    path == root || path.strip_prefix(root).is_some_and(|tail| tail.starts_with('/'))
}

fn touches_root(path: &str, roots: &[String]) -> bool {
    let path = normalized(path);
    roots.iter().any(|root| path_contains(&path, &normalized(root)))
}

pub fn trackable(roots: &[String]) -> bool {
    roots.iter().all(|root| std::fs::canonicalize(root).is_ok_and(|path| {
        disk_path(&path.to_string_lossy()) == disk_path(root)
    }))
}

fn rebuild(why: &str) -> AppError { AppError::new("NEED_FULL_RESCAN", why) }

struct Volume(Handle);
impl Drop for Volume {
    fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
}

fn volume_id(drive: &str) -> Result<String> {
    let root: Vec<u16> = format!("{drive}:\\\0").encode_utf16().collect();
    let mut name = [0u16; 64];
    if unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), name.as_mut_ptr(), name.len() as u32) } == 0 {
        return Err(rebuild("读不了磁盘身份"));
    }
    Ok(String::from_utf16_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())]))
}

fn journal_head(h: Handle, volume_id: String) -> Result<(JournalPosition, u64)> {
    let mut journal = [0u8; 56];
    if ioctl(h, FSCTL_QUERY_USN_JOURNAL, &[], &mut journal)? < journal.len() {
        return Err(rebuild("磁盘变更日志信息不完整"));
    }
    Ok((JournalPosition { volume_id, journal_id: u64_at(&journal, 0), next: u64_at(&journal, 16) },
        u64_at(&journal, 8).max(u64_at(&journal, 24))))
}

pub fn current(drive: &str) -> Result<JournalPosition> {
    let id = volume_id(drive)?;
    let h = Volume(open_volume(&id)?);
    journal_head(h.0, id).map(|(head, _)| head)
}

pub fn capture(roots: &[String]) -> BTreeMap<String, JournalPosition> {
    group_roots(roots).into_iter().filter_map(|(drive, roots)| {
        let drive = drive?;
        if !trackable(&roots) { return None; }
        current(&drive).ok().map(|p| (drive, p))
    }).collect()
}

fn validate_position(saved: &JournalPosition, head: &JournalPosition, first: u64) -> Result<()> {
    if saved.volume_id != head.volume_id || saved.journal_id != head.journal_id {
        return Err(rebuild("磁盘身份或变更日志已更换"));
    }
    if saved.next < first || saved.next > head.next {
        return Err(rebuild("磁盘变更日志不再保留上次位置"));
    }
    Ok(())
}

pub fn replay(volume: &str, roots: &[String], saved: &JournalPosition, progress: &Progress,
              base: u64, weight: u64) -> Result<(Vec<Change>, JournalPosition)> {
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
                raw.push(Record { frn, parent, reason, is_dir, name });
            }
            off += len;
            if raw.len() >= MAX_RAW_RECORDS {
                overflow = true;
                break;
            }
        }
        progress.set_points(base + scaled(latest - since, span, weight));
        if overflow || latest >= next_usn { break; }
        input[0..8].copy_from_slice(&latest.to_le_bytes());
    }
    if overflow { return Err(rebuild("原始磁盘变更达到 100 万条")); }
    // 本次重放里每个文件编号最后一次出现时的（父编号，名字），用来给已删目录补路径。
    let known: HashMap<u64, (u64, &str)> = raw.iter()
        .map(|r| (r.frn, (r.parent, r.name.as_str())))
        .collect();
    let mut cache: HashMap<u64, Option<String>> = HashMap::new();
    let mut live = |id: u64| cache.entry(id)
        .or_insert_with(|| directory_by_id(h, &position.volume_id, volume, id)).clone();
    let mut out = Vec::new();
    let mut paths = ChangePaths::default();
    let mut unresolved = 0;
    for r in &raw {
        let Some(dir) = resolve_path(r.parent, &known, &mut live) else {
            unresolved += 1;
            continue;
        };
        collect_change(r, dir, roots, &mut paths, &mut out)?;
        if out.len() >= MAX_RECORDS {
            return Err(rebuild("待应用的磁盘变更达到 20 万条"));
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
    fn roots_on_the_same_drive_share_a_journal() {
        let groups = group_roots(&["c:/a".into(), "C:\\b".into(), "D:/c".into(), "relative".into()]);
        assert_eq!(groups[&Some("C".into())].len(), 2);
        assert_eq!(groups[&Some("D".into())], ["D:/c"]);
        assert_eq!(groups[&None], ["relative"]);
    }

    #[test]
    fn ntfs_metadata_does_not_trigger_normal_directory_reads() {
        let record = Record { frn: 30, parent: 5, reason: USN_REASON_FILE_CREATE, is_dir: false, name: "internal".into() };
        let mut paths = ChangePaths::default();
        let mut out = Vec::new();
        collect_change(&record, "D:/$Extend/$Deleted".into(), &["D:/".into()], &mut paths, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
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
    fn journal_scope_uses_component_boundaries() {
        let roots = ["c:\\users\\Owner\\".to_string()];
        assert!(within_roots("C:/Users/Owner/Desktop", &roots));
        assert!(!within_roots("C:/Users/Owner2", &roots));
        assert!(!within_roots("D:/Users/Owner/Desktop", &roots));
    }
}
