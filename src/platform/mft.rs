use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use crate::progress::{self, Progress};
use crate::reconcile::glob_match;
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;
use std::time::{Duration, Instant};

type Handle = *mut c_void;

const GENERIC_READ: u32 = 0x80000000;
const FILE_SHARE_ALL: u32 = 0x00000007;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
const ERROR_CANT_ACCESS_FILE: u32 = 1920;
const FILE_READ_ATTRIBUTES: u32 = 0x00000080;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x00000010;
const FSCTL_QUERY_USN_JOURNAL: u32 = 0x000900f4;
const FSCTL_ENUM_USN_DATA: u32 = 0x000900b3;
const FSCTL_GET_NTFS_VOLUME_DATA: u32 = 0x00090064;
const FILETIME_EPOCH_DIFF: i64 = 116_444_736_000_000_000;

unsafe extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
        disp: u32, flags: u32, template: Handle) -> Handle;
    fn DeviceIoControl(h: Handle, code: u32, input: *mut c_void, in_len: u32,
        output: *mut c_void, out_len: u32, returned: *mut u32,
        overlapped: *mut c_void) -> i32;
    fn GetVolumeInformationW(root: *const u16, vol_name: *mut u16, vol_len: u32,
        serial: *mut u32, max_component: *mut u32, flags: *mut u32,
        fs_name: *mut u16, fs_len: u32) -> i32;
    fn GetFileInformationByHandle(h: Handle, info: *mut c_void) -> i32;
    fn GetFileAttributesExW(name: *const u16, level: i32, info: *mut c_void) -> i32;
    fn CloseHandle(h: Handle) -> i32;
    fn GetLastError() -> u32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

pub fn volume_of(root: &str) -> Option<String> {
    let p = root.strip_prefix("\\\\?\\").or_else(|| root.strip_prefix("//?/")).unwrap_or(root);
    let b = p.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':'
        && matches!(b[2], b'/' | b'\\')).then(|| (b[0].to_ascii_uppercase() as char).to_string())
}

fn normalize_root(root: &str) -> String {
    let root = root.strip_prefix("\\\\?\\").or_else(|| root.strip_prefix("//?/")).unwrap_or(root);
    let p = root.replace('\\', "/");
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let mut chars = p.chars();
        let drive = chars.next().unwrap().to_ascii_uppercase();
        let rest: String = chars.collect();
        return format!("{}{}", drive, rest.trim_end_matches('/'));
    }
    p.trim_end_matches('/').to_string()
}

fn open_volume(letter: &str) -> Result<Handle> {
    let name = wide(&format!("\\\\.\\{}:", letter));
    let h = unsafe {
        CreateFileW(name.as_ptr(), GENERIC_READ, FILE_SHARE_ALL,
            std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut())
    };
    if h as isize == -1 {
        return Err(AppError::new(
            "PERMISSION_DENIED",
            format!("打不开 {} 卷，需要管理员权限", letter),
        ));
    }
    Ok(h)
}

fn is_ntfs(letter: &str) -> bool {
    let root = wide(&format!("{}:\\", letter));
    let mut fs_name = vec![0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0,
            std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(),
            fs_name.as_mut_ptr(), fs_name.len() as u32)
    };
    if ok == 0 { return false; }
    let end = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
    String::from_utf16_lossy(&fs_name[..end]).eq_ignore_ascii_case("NTFS")
}

fn ioctl(h: Handle, code: u32, input: &mut [u8], out: &mut [u8], eof_is_end: bool)
    -> Result<usize>
{
    let mut ret: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(h, code,
            if input.is_empty() { std::ptr::null_mut() } else { input.as_mut_ptr() as *mut c_void },
            input.len() as u32, out.as_mut_ptr() as *mut c_void, out.len() as u32,
            &mut ret, std::ptr::null_mut())
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        // 38 = 到达主文件表末尾，是正常结束，不是失败
        if eof_is_end && err == 38 { return Ok(0); }
        return Err(AppError::new(
            "PERMISSION_DENIED",
            format!("读主文件表失败，系统错误 {}", err),
        ));
    }
    Ok(ret as usize)
}

#[derive(Clone)]
struct MftNode {
    parent: u64,
    name: String,
    is_dir: bool,
}

// 从卷数据里读主文件表有效长度和每条记录字节数，算出真实记录总数做进度分母。
fn mft_record_count(h: Handle) -> u64 {
    let mut buf = vec![0u8; 128];
    let n = match ioctl(h, FSCTL_GET_NTFS_VOLUME_DATA, &mut [], &mut buf, false) {
        Ok(n) => n,
        Err(_) => return 0,
    };
    if n < 64 { return 0; }
    let valid = i64::from_le_bytes(buf[56..64].try_into().unwrap()) as u64;
    let per = u32::from_le_bytes(buf[48..52].try_into().unwrap()) as u64;
    if per == 0 { 0 } else { (valid / per).max(1) }
}

// 顺序读一遍总表，只建「编号 → 节点」与「父编号 → 子编号」两张表，不逐条拼路径。
fn read_mft(h: Handle, progress: Option<&Progress>, base: u64, weight: u64)
    -> Result<(HashMap<u64, MftNode>, HashMap<u64, Vec<u64>>)>
{
    let mut journal = vec![0u8; 56];
    ioctl(h, FSCTL_QUERY_USN_JOURNAL, &mut [], &mut journal, false)?;
    let high_usn = i64::MAX;
    let mut map: HashMap<u64, MftNode> = HashMap::new();
    let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
    let mut start: u64 = 0;
    let mut buf = vec![0u8; 512 * 1024];
    let total_records = mft_record_count(h);
    let mut seen: u64 = 0;
    loop {
        let mut input = Vec::with_capacity(28);
        input.extend_from_slice(&start.to_le_bytes());
        input.extend_from_slice(&0i64.to_le_bytes());
        input.extend_from_slice(&high_usn.to_le_bytes());
        input.extend_from_slice(&2u16.to_le_bytes());
        input.extend_from_slice(&2u16.to_le_bytes());
        let n = ioctl(h, FSCTL_ENUM_USN_DATA, &mut input, &mut buf, true)?;
        if n <= 8 { break; }
        let next = u64_at(&buf, 0);
        let mut off = 8usize;
        while off + 60 <= n {
            let len = u32_at(&buf, off) as usize;
            if len < 60 || off + len > n { break; }
            let frn = u64_at(&buf, off + 8);
            let parent = u64_at(&buf, off + 16);
            let attrs = u32_at(&buf, off + 52);
            let name_len = u16_at(&buf, off + 56) as usize;
            let name_off = u16_at(&buf, off + 58) as usize;
            if name_off + name_len <= len {
                let units: Vec<u16> = buf[off + name_off..off + name_off + name_len]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                map.insert(frn, MftNode {
                    parent,
                    name: String::from_utf16_lossy(&units),
                    is_dir: attrs & FILE_ATTRIBUTE_DIRECTORY != 0,
                });
                children.entry(parent).or_default().push(frn);
            }
            seen += 1;
            off += len;
        }
        if let Some(p) = progress {
            // 分母拿不到时这一段就不报百分比，不编一个假的。
            if total_records > 0 {
                p.set_points(base + progress::scaled(seen, total_records, weight));
            }
        }
        if next <= start { break; }
        start = next;
    }
    if let Some(p) = progress {
        p.set_points(base + weight);
    }
    Ok((map, children))
}

fn full_path(frn: u64, map: &HashMap<u64, MftNode>, letter: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = frn;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..256 {
        let node = match map.get(&cur) {
            Some(n) => n,
            None => break,
        };
        if !seen.insert(cur) { break; }
        if node.name != "." && !node.name.is_empty() && !node.name.starts_with('$') {
            parts.push(node.name.clone());
        }
        if node.parent == cur || node.parent == 0 { break; }
        if !map.contains_key(&node.parent) { break; }
        cur = node.parent;
    }
    if parts.is_empty() { return None; }
    parts.reverse();
    Some(format!("{}:/{}", letter, parts.join("/")))
}

fn filetime_to_unix(ft: u64) -> i64 {
    ((ft as i64) - FILETIME_EPOCH_DIFF) / 10_000_000
}

// 长路径长度按 Win32 使用的 UTF-16 单元计算。
fn win_path(path: &str) -> String {
    let p = path.replace('/', "\\");
    if p.len() >= 248 && p.encode_utf16().take(248).count() == 248 && !p.starts_with("\\\\?\\") {
        format!("\\\\?\\{}", p)
    } else {
        p
    }
}

// 取路径的大小与修改时间；失败时返回系统错误码，供末尾按原因分组统计。
// 遇到 1920（特殊重解析点，如应用别名、套接字文件）时，改成打开链接本身再取一次。
fn stat_path(path: &str, is_dir: bool) -> std::result::Result<(u64, i64), u32> {
    let wide_path = wide(&win_path(path));
    let mut attrs = [0u32; 9];
    let ok = unsafe { GetFileAttributesExW(wide_path.as_ptr(), 0, attrs.as_mut_ptr().cast()) };
    if ok != 0 && attrs[0] & 0x400 == 0 {
        let mtime = filetime_to_unix((attrs[6] as u64) << 32 | attrs[5] as u64);
        let size = if is_dir { 0 } else { (attrs[7] as u64) << 32 | attrs[8] as u64 };
        return Ok((size, mtime));
    }
    match stat_with_flags(&wide_path, is_dir, 0) {
        Err(ERROR_CANT_ACCESS_FILE) => stat_with_flags(&wide_path, is_dir, FILE_FLAG_OPEN_REPARSE_POINT),
        other => other,
    }
}

fn stat_with_flags(wide_path: &[u16], is_dir: bool, extra: u32) -> std::result::Result<(u64, i64), u32> {
    let flags = extra | if is_dir { FILE_FLAG_BACKUP_SEMANTICS } else { 0 };
    let h = unsafe {
        CreateFileW(wide_path.as_ptr(), FILE_READ_ATTRIBUTES, FILE_SHARE_ALL,
            std::ptr::null_mut(), OPEN_EXISTING, flags, std::ptr::null_mut())
    };
    if h as isize == -1 { return Err(unsafe { GetLastError() }); }
    let mut info = [0u32; 13];
    let ok = unsafe { GetFileInformationByHandle(h, info.as_mut_ptr().cast()) };
    let err = if ok == 0 { unsafe { GetLastError() } } else { 0 };
    unsafe { CloseHandle(h); }
    if ok == 0 { return Err(err); }
    let mtime = filetime_to_unix((info[6] as u64) << 32 | info[5] as u64);
    let size = ((info[8] as u64) << 32) | info[9] as u64;
    Ok((size, mtime))
}

fn directory_metadata(parent: &str) -> HashMap<String, std::fs::Metadata> {
    let path = if parent.ends_with(':') { format!("{parent}/") } else { parent.into() };
    let Ok(items) = std::fs::read_dir(path) else { return HashMap::new(); };
    items.flatten().filter_map(|item| {
        let meta = item.metadata().ok()?;
        if meta.file_attributes() & 0x400 != 0 { return None; }
        Some((item.file_name().into_string().ok()?, meta))
    }).collect()
}

// 常见错误码的白话说明；认不出的只显示数字。
fn describe_error(code: u32) -> &'static str {
    match code {
        2 => "文件不存在（扫描期间被删或改名）",
        3 => "路径不存在",
        5 => "拒绝访问（权限不足）",
        32 => "被其他程序独占打开",
        123 => "文件名或路径格式不合法",
        206 => "路径过长",
        1920 => "无法访问（云盘占位文件或特殊链接）",
        1921 => "无法解析名称（符号链接/挂载点）",
        _ => "其他",
    }
}

// 按名字反查根目录的编号；只对同名候选拼父链，不遍历整卷。
fn find_root_frn(map: &HashMap<u64, MftNode>, letter: &str, root: &str) -> Option<u64> {
    if root.len() == 2 && root.ends_with(':') {
        return map.values().map(|node| node.parent).chain(map.keys().copied())
            .find(|frn| frn & 0x0000_ffff_ffff_ffff == 5);
    }
    let last = root.rsplit('/').next().unwrap_or(root);
    for (frn, node) in map {
        if node.name.eq_ignore_ascii_case(last) {
            if let Some(p) = full_path(*frn, map, letter) {
                if p.eq_ignore_ascii_case(root) {
                    return Some(*frn);
                }
            }
        }
    }
    None
}

// 顺序读磁盘自己那张总表建索引，然后只展开目标根目录下的子树。
pub fn scan(roots: &[String], excludes: &[String], progress: Option<&Progress>,
            base: u64, weight: u64) -> Result<Index>
{
    if roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "没给要索引的根目录"));
    }
    let mut by_volume: HashMap<String, Vec<String>> = HashMap::new();
    for r in roots {
        let letter = volume_of(r).ok_or_else(|| {
            AppError::new("INVALID_ARGUMENT", format!("认不出根目录的盘符：{}", r))
        })?;
        by_volume.entry(letter).or_default().push(normalize_root(r));
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut skipped: u64 = 0;
    // 错误码 -> (数量, 最多 3 条样本路径)
    let mut skip_reasons: HashMap<u32, (u64, Vec<String>)> = HashMap::new();
    let mut enumerate_elapsed = Duration::ZERO;
    let mut count_elapsed = Duration::ZERO;
    let mut metadata_elapsed = Duration::ZERO;
    let volume_count = by_volume.len().max(1) as u64;
    let volume_weight = weight / volume_count;
    let read_weight = volume_weight * progress::WEIGHT_READ_MFT
        / (progress::WEIGHT_READ_MFT + progress::WEIGHT_EXPAND);
    let expand_weight = volume_weight - read_weight;
    let mut volume_index: u64 = 0;
    for (letter, normalized) in by_volume {
        if !is_ntfs(&letter) {
            return Err(AppError::new(
                "PERMISSION_DENIED",
                format!("{} 卷不是新技术文件系统，主文件表走不了", letter),
            ));
        }
        let enumerate_start = Instant::now();
        let h = open_volume(&letter)?;
        if let Some(p) = progress {
            p.set_stage(&format!("读 {} 卷的磁盘总表", letter));
        }
        let volume_base = base + volume_index * volume_weight;
        let (map, children) = match read_mft(h, progress, volume_base, read_weight) {
            Ok(m) => m,
            Err(e) => {
                unsafe { CloseHandle(h); }
                return Err(e);
            }
        };
        unsafe { CloseHandle(h); }
        enumerate_elapsed += enumerate_start.elapsed();
        let count_start = Instant::now();
        // 先纯遍历数一遍子树节点，得到真实分母，再逐条取属性时按比例报进度。
        let mut target_total: u64 = 0;
        for root in &normalized {
            if let Some(frn) = find_root_frn(&map, &letter, root) {
                target_total += count_subtree(&map, &children, frn, root, excludes);
            }
        }
        count_elapsed += count_start.elapsed();
        let metadata_start = Instant::now();
        let mut target_done: u64 = 0;
        let expand_base = volume_base + read_weight;
        if let Some(p) = progress {
            p.set_stage(&format!("展开 {} 卷的目录树", letter));
        }
        for root in &normalized {
            let root_frn = find_root_frn(&map, &letter, root).ok_or_else(|| {
                AppError::new(
                    "PERMISSION_DENIED",
                    format!("主文件表里找不到根目录 {}，退回遍历式采集", root),
                )
            })?;
            let root_path = if root.ends_with(':') { format!("{root}/") } else { root.clone() };
            let root_mtime = stat_path(&root_path, true).map(|(_, t)| t).unwrap_or(0);
            let mut stack: Vec<(u64, String, i64)> = vec![(root_frn, root.clone(), root_mtime)];
            while let Some((frn, parent_path, parent_mtime)) = stack.pop() {
                let kids = match children.get(&frn) {
                    Some(k) => k,
                    None => continue,
                };
                let mut listed = if kids.len() >= 8 {
                    directory_metadata(&parent_path)
                } else { HashMap::new() };
                for &child in kids {
                    let node = match map.get(&child) {
                        Some(n) => n,
                        None => continue,
                    };
                    if node.name.is_empty() || node.name == "." || node.name.starts_with('$') {
                        continue;
                    }
                    let path = format!("{}/{}", parent_path, node.name);
                    if excludes.iter().any(|p| glob_match(p, &path)) { continue; }
                    let ext = if node.is_dir {
                        String::new()
                    } else {
                        match node.name.rfind('.') {
                            Some(i) if i > 0 => node.name[i + 1..].to_string(),
                            _ => String::new(),
                        }
                    };
                    target_done += 1;
                    if let Some(p) = progress {
                        p.set_points(expand_base
                            + progress::scaled(target_done, target_total, expand_weight));
                    }
                    let stat = match listed.remove(&node.name) {
                        Some(meta) if meta.is_dir() == node.is_dir => Ok((
                            if node.is_dir { 0 } else { meta.file_size() },
                            filetime_to_unix(meta.last_write_time()),
                        )),
                        _ => stat_path(&path, node.is_dir),
                    };
                    let (size, mtime) = match stat {
                        Ok(v) => v,
                        Err(code) => {
                            skipped += 1;
                            let slot = skip_reasons.entry(code).or_insert((0, Vec::new()));
                            slot.0 += 1;
                            if slot.1.len() < 3 { slot.1.push(path.clone()); }
                            continue;
                        }
                    };
                    entries.push(Entry {
                        path: path.clone(),
                        name: node.name.clone(),
                        dir: parent_path.clone(),
                        is_dir: node.is_dir,
                        ext,
                        size,
                        mtime,
                        parent_mtime,
                    });
                    if node.is_dir {
                        stack.push((child, path, mtime));
                    }
                }
            }
        }
        metadata_elapsed += metadata_start.elapsed();
        volume_index += 1;
    }
    let sort_start = Instant::now();
    let mut index = Index { entries };
    index.sort();
    if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
        eprintln!("mft_timing_ms enumerate={} count={} metadata={} sort={}",
            enumerate_elapsed.as_millis(), count_elapsed.as_millis(), metadata_elapsed.as_millis(),
            sort_start.elapsed().as_millis());
    }
    if skipped > 0 {
        eprintln!("主文件表：{} 条路径取不到属性，按既定规则过滤", skipped);
        let mut reasons: Vec<_> = skip_reasons.iter().collect();
        reasons.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
        for (code, (count, samples)) in reasons {
            eprintln!("  错误码 {}（{}）：{} 条", code, describe_error(*code), count);
            for s in samples {
                eprintln!("    样本 {}", s);
            }
        }
    }
    if let Some(p) = progress {
        p.set_points(base + weight);
    }
    Ok(index)
}

// 纯遍历数出目标子树里会被处理的节点数，不打开文件，用来做进度的真实分母。
fn count_subtree(map: &HashMap<u64, MftNode>, children: &HashMap<u64, Vec<u64>>,
                 root_frn: u64, root: &str, excludes: &[String]) -> u64
{
    let mut count = 0u64;
    let mut stack: Vec<(u64, String)> = vec![(root_frn, root.to_string())];
    while let Some((frn, parent_path)) = stack.pop() {
        let kids = match children.get(&frn) {
            Some(k) => k,
            None => continue,
        };
        for &child in kids {
            let node = match map.get(&child) {
                Some(n) => n,
                None => continue,
            };
            if node.name.is_empty() || node.name == "." || node.name.starts_with('$') {
                continue;
            }
            let path = format!("{}/{}", parent_path, node.name);
            if excludes.iter().any(|p| glob_match(p, &path)) { continue; }
            count += 1;
            if node.is_dir {
                stack.push((child, path));
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_root_and_utf16_long_paths() {
        let map = HashMap::from([(42, MftNode {
            parent: 0x0005_0000_0000_0005, name: "Users".into(), is_dir: true,
        })]);
        assert_eq!(find_root_frn(&map, "C", "C:"), Some(0x0005_0000_0000_0005));
        assert_eq!(volume_of("\\\\?\\c:\\Users"), Some("C".into()));
        assert!(!win_path(&format!("C:/{}", "字".repeat(100))).starts_with("\\\\?\\"));
        assert!(win_path(&format!("C:/{}", "字".repeat(250))).starts_with("\\\\?\\"));
    }

    #[test]
    fn attribute_lookup_handles_regular_files_without_changing_metadata() {
        let path = std::env::current_exe().unwrap();
        let path = path.to_str().unwrap();
        assert_eq!(stat_path(path, false), stat_with_flags(&wide(&win_path(path)), false, 0));
    }
}

