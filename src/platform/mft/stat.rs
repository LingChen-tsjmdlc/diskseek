#![allow(unused_imports)]
use super::*;
use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use crate::progress::{self, Progress};
use crate::reconcile::glob_match;
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;
use std::time::{Duration, Instant};

/// 读取路径的大小与修改时间。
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

/// 把 FILETIME 转成 Unix 秒。
pub(crate) fn filetime_to_unix(ft: u64) -> i64 {
    ((ft as i64) - FILETIME_EPOCH_DIFF) / 10_000_000
}

// 长路径长度按 Win32 使用的 UTF-16 单元计算。
/// 把索引路径转成 Windows 长路径。
pub(crate) fn win_path(path: &str) -> String {
    let p = path.replace('/', "\\");
    if p.len() >= 248 && p.encode_utf16().take(248).count() == 248 && !p.starts_with("\\\\?\\") {
        format!("\\\\?\\{}", p)
    } else {
        p
    }
}

// 取路径的大小与修改时间；失败时返回系统错误码，供末尾按原因分组统计。
// 遇到 1920（特殊重解析点，如应用别名、套接字文件）时，改成打开链接本身再取一次。
/// 按路径读取大小与时间，返回系统错误码。
/// # Errors
/// 路径无效或属性读取失败时返回错误码。
pub(crate) fn stat_path(path: &str, is_dir: bool) -> std::result::Result<(u64, i64), u32> {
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

/// 按指定标志打开文件并读取属性。
/// # Errors
/// 路径无效或属性读取失败时返回错误码。
pub(crate) fn stat_with_flags(wide_path: &[u16], is_dir: bool, extra: u32) -> std::result::Result<(u64, i64), u32> {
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
/// 列出目录内文件名与元数据。
pub(crate) fn directory_metadata(parent: &str) -> HashMap<String, std::fs::Metadata> {    let path = if parent.ends_with(':') { format!("{parent}/") } else { parent.into() };
    let Ok(items) = std::fs::read_dir(path) else { return HashMap::new(); };
    items.flatten().filter_map(|item| {
        let meta = item.metadata().ok()?;
        if meta.file_attributes() & 0x400 != 0 { return None; }
        Some((item.file_name().into_string().ok()?, meta))
    }).collect()
}

// 常见错误码的白话说明；认不出的只显示数字。

/// 把系统错误码转成可读说明。
pub(crate) fn describe_error(code: u32) -> &'static str {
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

/// 定位指定根目录的文件编号。
pub(crate) fn find_root_frn(map: &HashMap<u64, MftNode>, letter: &str, root: &str) -> Option<u64> {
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

/// 从字节缓冲指定偏移读 u64。
/// # Panics
/// 缓冲区长度不足或偏移越界时会 panic。
pub(crate) fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// 从字节缓冲指定偏移读 u32。
/// # Panics
/// 缓冲区长度不足或偏移越界时会 panic。
pub(crate) fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// 从字节缓冲指定偏移读 u16。
/// # Panics
/// 缓冲区长度不足或偏移越界时会 panic。
pub(crate) fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
