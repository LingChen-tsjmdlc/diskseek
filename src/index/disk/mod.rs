//! 磁盘索引实现：按职责分为数据库封装、建库、查询、增量与测试。
//! Windows disk-backed index experiment. The live worker does not switch to it
//! until it passes the real-size and low-memory acceptance checks.
#![allow(unused_imports)]
mod db;
mod names;
mod build;
mod query;
mod update;
#[cfg(any(windows, test))]
mod repair;
#[cfg(test)]
mod tests;
use super::{Entry, Index, snapshot};
use crate::error::{AppError, Result};
use std::ffi::CString;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub use build::build_mft;
pub use build::build_walk;
#[cfg(windows)]
pub(crate) use build::build_mft_reported;
pub(crate) use build::{RebuildProgress, build_walk_reported};
pub use query::DiskIndex;
pub use update::{compact, import_snapshot, update};
pub(crate) use db::{err, io_err, str_c, ROW, DONE, OK, CACHE_KIB, READ_CACHE_KIB, Db, Stmt, Writer, SCHEMA, build_index};
pub(crate) use query::{search_shards, search_timing_enabled};
pub(crate) use update::{apply, checkpoint, import_filtered, write_checkpoint};
#[cfg(windows)]
pub(crate) use update::{apply_unbounded, compact_reported, with_directory_lookup, DELTA_LIMIT_CODE};
#[cfg(windows)]
pub(crate) use repair::{apply_mft_diff, fold_mft_scan, scan_mft_for_repair};
#[cfg(windows)]
pub(crate) use names::upgrade_names;

pub struct Import {
    pub file: PathBuf,
    pub count: u64,
}
pub struct Page {
    pub total: u64,
    pub rows: Vec<Entry>,
    pub cursor: Option<String>,
}
pub struct Query<'a> {
    pub text: &'a str,
    pub limit: usize,
    pub cursor: Option<&'a str>,
    pub case_sensitive: bool,
    pub regex: bool,
    pub folder: Option<bool>,
}


/// 把当前语句行转成条目。
/// # Errors
/// 索引对象数量无效时返回 `DISK_INDEX`。
pub(crate) fn row(s: &Stmt<'_>) -> Result<Entry> {
    Ok(Entry {
        path: s.text(0)?.into(),
        name: s.text(1)?.into(),
        is_dir: s.int(2) != 0,
        size: s.int(3) as u64,
        mtime: s.int(4),
        parent_mtime: s.int(5),
    })
}

