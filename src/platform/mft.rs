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
    let mut map: HashMap<u64, MftNode> = HashMap::new();
    let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
    enumerate_mft(h, progress, base, weight, |frn, parent, name, is_dir| {
        map.insert(frn, MftNode { parent, name, is_dir });
        children.entry(parent).or_default().push(frn);
        Ok(())
    })?;
    Ok((map, children))
}

fn enumerate_mft(h: Handle, progress: Option<&Progress>, base: u64, weight: u64,
                 mut emit: impl FnMut(u64,u64,String,bool) -> Result<()>) -> Result<()> {
    let mut journal = vec![0u8; 56];
    ioctl(h, FSCTL_QUERY_USN_JOURNAL, &mut [], &mut journal, false)?;
    let high_usn = i64::MAX;
    let mut start: u64 = 0;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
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
                emit(frn, parent, String::from_utf16_lossy(&units), attrs & FILE_ATTRIBUTE_DIRECTORY != 0)?;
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
    Ok(())
}

pub(crate) fn stream_records(letter: &str, mut emit: impl FnMut(u64,u64,String,bool) -> Result<()>) -> Result<()> {
    if !is_ntfs(letter) { return Err(AppError::new("PERMISSION_DENIED", format!("{letter}: 不是 NTFS"))); }
    let h = open_volume(letter)?;
    let out = enumerate_mft(h, None, 0, 0, &mut emit);
    unsafe { CloseHandle(h); }
    out
}

pub(crate) fn stream_stat(path: &str, is_dir: bool) -> Option<(u64,i64)> { stat_path(path, is_dir).ok() }

/// On Windows ReadDir already carries NTFS metadata. Keep only one directory's
/// lookups, with a byte cap; if it is too large, query individual entries.
pub(crate) fn bounded_directory_attributes(parent: &str) -> HashMap<String,(bool,u64,i64)> {
    let path = crate::reconcile::directory_path(parent);
    let Ok(dir)=std::fs::read_dir(path) else { return HashMap::new(); };
    let mut out=HashMap::new();
    let mut bytes=0usize;
    for item in dir.flatten() {
        let Ok(name)=item.file_name().into_string() else { continue; };
        bytes+=64+name.capacity();
        if bytes>512*1024 { return HashMap::new(); }
        let Ok(meta)=item.metadata() else { continue; };
        if meta.file_attributes() & 0x400 != 0 { continue; }
        out.insert(name,(meta.is_dir(),if meta.is_dir(){0}else{meta.file_size()},filetime_to_unix(meta.last_write_time())));
    }
    out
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

// 子项达到这个数才批量读整个目录；小目录逐条取属性更快。可用环境变量覆盖，供对比测量。
fn dir_threshold() -> usize {
    std::env::var("DISKSEEK_DIR_THRESHOLD").ok()
        .and_then(|v| v.parse().ok()).unwrap_or(4)
}

// 读目录时的线程数：跟着 CPU 核数走，封顶 16。实测这台 20 核机器 16 路最稳，再多反而抖。
fn io_threads() -> usize {
    std::env::var("DISKSEEK_IO_THREADS").ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism()
            .map(|n| n.get()).unwrap_or(8).min(16).max(4))
}

// 一个待展开的目录；mtime 是本目录自身的修改时间，会写进子项的 parent_mtime。
struct DirTask {
    frn: u64,
    path: String,
    mtime: i64,
}

// 一批目录处理完的产出；错误按系统错误码分组，保留最多 3 条样本。
#[derive(Default)]
struct DirOutput {
    entries: Vec<Entry>,
    subdirs: Vec<DirTask>,
    skip_reasons: HashMap<u32, (u64, Vec<String>)>,
}

impl DirOutput {
    fn merge(&mut self, other: DirOutput) {
        self.entries.extend(other.entries);
        self.subdirs.extend(other.subdirs);
        for (code, (count, samples)) in other.skip_reasons {
            let slot = self.skip_reasons.entry(code).or_insert((0, Vec::new()));
            slot.0 += count;
            for s in samples {
                if slot.1.len() < 3 { slot.1.push(s); }
            }
        }
    }
}

// 处理一批目录：只读，可安全并发；不修改传入的两张表。
fn process_dirs(tasks: &[DirTask], map: &HashMap<u64, MftNode>,
                children: &HashMap<u64, Vec<u64>>, excludes: &[String]) -> DirOutput
{
    let mut out = DirOutput::default();
    for task in tasks {
        let kids = match children.get(&task.frn) {
            Some(k) => k,
            None => continue,
        };
        // 子项多的目录一次读全（一次系统调用拿回全部属性），少的逐条问更快。
        let mut listed = if kids.len() >= dir_threshold() {
            directory_metadata(&task.path)
        } else { HashMap::new() };
        for &child in kids {
            let node = match map.get(&child) {
                Some(n) => n,
                None => continue,
            };
            if node.name.is_empty() || node.name == "." || node.name.starts_with('$') {
                continue;
            }
            let path = format!("{}/{}", task.path, node.name);
            if excludes.iter().any(|p| glob_match(p, &path)) { continue; }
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
                    let slot = out.skip_reasons.entry(code).or_insert((0, Vec::new()));
                    slot.0 += 1;
                    if slot.1.len() < 3 { slot.1.push(path); }
                    continue;
                }
            };
            out.entries.push(Entry {
                name: node.name.clone(),
                is_dir: node.is_dir,
                size,
                mtime,
                parent_mtime: task.mtime,
                path: path.clone(),
            });
            if node.is_dir {
                out.subdirs.push(DirTask { frn: child, path, mtime });
            }
        }
    }
    out
}

// 按层展开：每层里的目录并发去读，读完整层再拼下一层。
// 返回全部条目；每层读完回调一次进度，回调参数是（已完成条目数, 估算剩余条目数）。
fn expand_levels(
    mut level: Vec<DirTask>,
    map: &HashMap<u64, MftNode>,
    children: &HashMap<u64, Vec<u64>>,
    excludes: &[String],
    low_priority: bool,
    mut on_progress: impl FnMut(u64, u64),
) -> DirOutput
{
    let mut total = DirOutput::default();
    let mut done: u64 = 0;
    let threads = io_threads();
    while !level.is_empty() {
        let width = level.len().div_ceil(threads).max(1);
        let mut merged = if level.len() < 8 {
            process_dirs(&level, map, children, excludes)
        } else {
            std::thread::scope(|s| {
                let handles: Vec<_> = level.chunks(width).map(|slice| {
                    s.spawn(move || {
                        // 低优先级模式下每个读目录线程都进后台模式，不和前台程序抢 CPU 与磁盘。
                        if low_priority { crate::platform::lower_background_priority(); }
                        process_dirs(slice, map, children, excludes)
                    })
                }).collect();
                let mut acc = DirOutput::default();
                for h in handles {
                    if let Ok(part) = h.join() { acc.merge(part); }
                }
                acc
            })
        };
        done += merged.entries.len() as u64;
        // 下一层直接把内容搬走，不整层克隆路径字符串。
        let next_level = std::mem::take(&mut merged.subdirs);
        // 剩余量直接从总表里数已知子项数，不用真去走一遍。
        let remaining: u64 = next_level.iter()
            .map(|d| children.get(&d.frn).map(|k| k.len() as u64).unwrap_or(0))
            .sum();
        on_progress(done, remaining);
        total.merge(merged);
        level = next_level;
    }
    total
}

fn directory_metadata(parent: &str) -> HashMap<String, std::fs::Metadata> {    let path = if parent.ends_with(':') { format!("{parent}/") } else { parent.into() };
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
            base: u64, weight: u64, low_priority: bool) -> Result<Index>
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
    let mut collected = DirOutput::default();
    let mut enumerate_elapsed = Duration::ZERO;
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
        let metadata_start = Instant::now();
        let expand_base = volume_base + read_weight;
        if let Some(p) = progress {
            p.set_stage(&format!("展开 {} 卷的目录树", letter));
        }
        let mut level: Vec<DirTask> = Vec::new();
        for root in &normalized {
            let root_frn = find_root_frn(&map, &letter, root).ok_or_else(|| {
                AppError::new(
                    "PERMISSION_DENIED",
                    format!("主文件表里找不到根目录 {}，退回遍历式采集", root),
                )
            })?;
            let root_path = if root.ends_with(':') { format!("{root}/") } else { root.clone() };
            let root_mtime = stat_path(&root_path, true).map(|(_, t)| t).unwrap_or(0);
            level.push(DirTask { frn: root_frn, path: root.clone(), mtime: root_mtime });
        }
        let mut reached: u64 = 0;
        let out = expand_levels(level, &map, &children, excludes, low_priority, |done, remaining| {
            if let Some(p) = progress {
                let points = expand_base
                    + progress::scaled(done, done + remaining, expand_weight);
                if points > reached { reached = points; }
                p.set_points(reached.min(base + weight));
            }
        });
        metadata_elapsed += metadata_start.elapsed();
        collected.merge(out);
        volume_index += 1;
    }
    let sort_start = Instant::now();
    let mut index = Index { entries: collected.entries };
    index.sort();
    if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
        eprintln!("mft_timing_ms enumerate={} metadata={} sort={}",
            enumerate_elapsed.as_millis(), metadata_elapsed.as_millis(),
            sort_start.elapsed().as_millis());
    }
    let skipped: u64 = collected.skip_reasons.values().map(|(c, _)| *c).sum();
    if skipped > 0 {
        eprintln!("主文件表：{} 条路径取不到属性，按既定规则过滤", skipped);
        let mut reasons: Vec<_> = collected.skip_reasons.iter().collect();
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

    // 建一棵 10 个目录、每目录 2 个文件的真树，确认并发展开的结果和预期一致。
    #[test]
    fn layered_expand_collects_every_entry() {
        let base = std::env::temp_dir().join(format!("diskseek-expand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let subs = 10u64;
        for i in 0..subs {
            let d = base.join(format!("d{i}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("a.txt"), b"x").unwrap();
            std::fs::write(d.join("b.txt"), b"y").unwrap();
        }
        let base_str = base.to_string_lossy().replace('\\', "/");

        let mut map: HashMap<u64, MftNode> = HashMap::new();
        let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
        map.insert(100, MftNode { parent: 5, name: "root".into(), is_dir: true });
        let mut kids = Vec::new();
        for i in 0..subs {
            let dir_frn = 101 + i;
            map.insert(dir_frn, MftNode { parent: 100, name: format!("d{i}"), is_dir: true });
            kids.push(dir_frn);
            children.insert(dir_frn, vec![200 + i * 2, 201 + i * 2]);
            map.insert(200 + i * 2, MftNode { parent: dir_frn, name: "a.txt".into(), is_dir: false });
            map.insert(201 + i * 2, MftNode { parent: dir_frn, name: "b.txt".into(), is_dir: false });
        }
        children.insert(100, kids);

        let level = vec![DirTask { frn: 100, path: base_str.clone(), mtime: 7 }];
        let mut last = (0u64, 0u64);
        let out = expand_levels(level, &map, &children, &[], false, |done, remaining| {
            last = (done, remaining);
        });
        // 10 个子目录 + 20 个文件
        assert_eq!(out.entries.len(), 30, "条目数不对");
        assert!(out.subdirs.is_empty(), "最后一层不该再有子目录");
        assert_eq!(out.entries.iter().filter(|e| e.is_dir).count(), subs as usize);
        assert!(out.entries.iter().all(|e| e.path.starts_with(&base_str)));
        assert!(out.skip_reasons.is_empty(), "不该有取不到属性的条目");
        assert_eq!(last.0, 30, "进度累计的完成数不对");
        assert_eq!(out.entries.iter().filter(|e| e.parent_mtime == 7).count(), subs as usize);

        let _ = std::fs::remove_dir_all(&base);
    }
}

