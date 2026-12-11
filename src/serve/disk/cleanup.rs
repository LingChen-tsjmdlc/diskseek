use super::DiskWorker;
use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use crate::scan::reconcile::metadata_is_link;
const INDEX_FILES: [&str; 5] = [
    "index.sqlite",
    "index.sqlite-journal",
    "index.sqlite-shm",
    "index.sqlite-wal",
    "names.bin",
];

impl DiskWorker {
    /// 在对账锁内、两次建库之间回收旧代和未发布的候选目录。
    pub(super) fn reclaim_generations(&self) {
        if let Err(error) = self.remove_unreferenced_generations() {
            eprintln!("回收磁盘索引目录失败：{error}");
        }
    }

    /// 保留磁盘指针和内存索引引用的代，等待已开始的查询退出后回收其余代。
    /// # Errors
    /// 保护范围无法确定时返回错误，保留现有目录供下次对账重试。
    fn remove_unreferenced_generations(&self) -> io::Result<()> {
        let home = fs::symlink_metadata(&self.home)?;
        if !home.is_dir() || metadata_is_link(&home) {
            return Err(io::Error::other("索引根路径不是常规目录"));
        }
        let mut protected = HashSet::new();
        let active = self
            .active()
            .map_err(|error| io::Error::other(error.message))?;
        for file in active.values() {
            let name = file
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::other("内存索引缺少代号"))?;
            protected.insert(name.to_ascii_lowercase());
        }

        let mut candidates = Vec::new();
        for entry in fs::read_dir(&self.home)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
                continue;
            };
            if name.starts_with("active-") && !name.ends_with(".tmp") {
                let meta = fs::symlink_metadata(entry.path())?;
                if !meta.is_file()
                    || metadata_is_link(&meta)
                    || meta.len() > 128
                {
                    return Err(io::Error::other("索引指针不是有效的常规文件"));
                }
                let target = fs::read_to_string(entry.path())?.to_ascii_lowercase();
                if !target.starts_with("generation-")
                    || !target
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err(io::Error::other("索引指针包含无效的代号"));
                }
                protected.insert(target);
            } else if is_generation(&name) {
                candidates.push((name, entry.path()));
            }
        }

        candidates.retain(|(name, _)| !protected.contains(name));
        if candidates.is_empty() {
            return Ok(());
        }
        // 新查询只会取得当前代。等持有旧路径的查询结束后，删除阶段无需占用查询锁。
        drop(
            self.queries
                .lock()
                .map_err(|_| io::Error::other("读取锁不可用"))?,
        );
        for (_, directory) in candidates {
            if let Err(error) = remove_generation(&directory) {
                eprintln!("回收索引 {} 失败：{error}", directory.display());
            }
        }
        Ok(())
    }
}

/// 校验代号由时间戳、进程号和序号组成。
fn is_generation(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("generation-") else {
        return false;
    };
    let mut fields = suffix.split('-');
    fields.clone().count() == 3
        && fields.all(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
}

/// 仅删除平铺的已知索引文件，遇到链接、子目录或其他文件时保留整代。
/// # Errors
/// 读取目录或删除常规索引文件失败时返回系统错误。
fn remove_generation(directory: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(directory) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !meta.is_dir() || metadata_is_link(&meta) {
        return Ok(());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if !meta.is_file()
            || metadata_is_link(&meta)
            || !entry
                .file_name()
                .to_str()
                .is_some_and(|name| INDEX_FILES.contains(&name))
        {
            return Ok(());
        }
        files.push(entry.path());
    }
    for file in files {
        fs::remove_file(file)?;
    }
    fs::remove_dir(directory)
}
