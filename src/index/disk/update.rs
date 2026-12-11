#![allow(unused_imports)]
use super::*;
use crate::error::{AppError, Result};
use crate::regex;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};


/// Import to a new directory owned by the current user. No old snapshot or
/// live database is modified. A file with no committed metadata is never usable.
/// # Errors
/// 索引不可读或增量超限时返回 `DISK_INDEX` 或 `NEED_FULL_RESCAN`。
pub fn import_snapshot(source: &Path, directory: &Path) -> Result<Import> {
    import_filtered(source, directory, |_| true, |c| Some(c), None)
}

/// 按路径与断点条件筛选后迁移快照。
pub(crate) fn import_filtered(
    source: &Path,
    directory: &Path,
    include: impl Fn(&str) -> bool,
    checkpoint: impl FnOnce(snapshot::Checkpoint) -> Option<snapshot::Checkpoint>,
    progress: Option<(&crate::progress::Progress, u64, u64)>,
) -> Result<Import> {
    if directory.starts_with(source) {
        return Err(err("迁移目标不能在快照文件下"));
    }
    let total = std::fs::File::open(source)
        .and_then(|mut f| {
            let mut head = [0u8; 20];
            f.read_exact(&mut head)?;
            Ok(u64::from_le_bytes(head[12..20].try_into().unwrap()))
        })
        .unwrap_or(0);
    build_index(directory, |db, put| {
        let mut done = 0u64;
        let (at, extra, saved) = snapshot::stream_file(source, |entry| {
            done += 1;
            if let Some((bar, base, weight)) = &progress
                && (done & 0x3fff == 0 || done == total)
            {
                bar.set_points(base + crate::progress::scaled(done, total, *weight));
            }
            if include(&entry.path) {
                put(entry)?;
            }
            Ok(())
        })?;
        if let Some(saved) = saved.and_then(checkpoint) {
            write_checkpoint(db, &saved)?;
        }
        Ok((at, extra))
    })
}

/// Build without a legacy snapshot or holding the whole directory tree in RAM.
pub(crate) const DELTA_LIMIT: i64 = 100_000;
pub(crate) const DELTA_LIMIT_CODE: &str = "DISK_INDEX_DELTA_LIMIT";

/// Update a staged index, leaving the sorted base and compact name stream
/// unchanged. Both a replacement and its tombstone commit in one transaction.
pub fn update(
    file: &Path,
    upserts: impl IntoIterator<Item = Entry>,
    deletes: impl IntoIterator<Item = String>,
) -> Result<()> {
    apply(file, upserts, deletes, None).map_err(|e| {
        if e.code == DELTA_LIMIT_CODE { AppError::new("NEED_FULL_RESCAN", e.message) } else { e }
    })
}

/// 把断点写入进度标记表。
/// # Errors
/// 索引不可读或增量超限时返回 `DISK_INDEX` 或 `NEED_FULL_RESCAN`。
pub(crate) fn write_checkpoint(db: &Db, checkpoint: &snapshot::Checkpoint) -> Result<()> {
    let mut stmt = db.prepare("INSERT OR REPLACE INTO progress_marker VALUES('checkpoint',?1)")?;
    stmt.bind(1, &checkpoint.encode())?;
    stmt.run()
}

/// 提供按文件编号查目录的能力给回调。
#[cfg(windows)]
pub(crate) fn with_directory_lookup<T>(
    file: &Path,
    volume: &str,
    use_lookup: impl FnOnce(
        &mut dyn FnMut(u64) -> Option<String>,
        &mut dyn FnMut(&str) -> Result<Option<Vec<String>>>,
    ) -> T,
) -> Result<T> {
    let db = Db::open(file, false)?;
    let found = db.one_i(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='file_ids')",
    )? != 0;
    let mut indexed = |name: &str| -> Result<Option<Vec<String>>> {
        let folded = name.to_lowercase();
        let mut result = Vec::new();
        let mut bytes = 0;
        let mut check = |path: &str| -> Result<bool> {
            bytes += 64 + path.len();
            if result.len() >= 20_000 || bytes > 8 * 1024 * 1024 {
                return Ok(false);
            }
            result.push(path.to_owned());
            Ok(true)
        };
        if folded.chars().count() >= 3 && !folded.contains('\0') {
            let mut stmt=db.prepare("SELECT CASE WHEN d.path='' THEN '/'||o.name ELSE d.path||'/'||o.name END,o.name FROM terms t
                JOIN objects o ON o.id=t.rowid JOIN directories d ON d.id=o.parent WHERE terms MATCH ?1")?;
            stmt.bind(1, &format!("\"{}\"", folded.replace('"', "\"\"")))?;
            while stmt.step()? {
                if stmt.text(1)?.to_lowercase() == folded && !check(stmt.text(0)?)? {
                    return Ok(None);
                }
            }
        } else {
            let mut stmt=db.prepare("SELECT CASE WHEN d.path='' THEN '/'||o.name ELSE d.path||'/'||o.name END,o.name FROM objects o JOIN directories d ON d.id=o.parent")?;
            while stmt.step()? {
                if stmt.text(1)?.to_lowercase() == folded && !check(stmt.text(0)?)? {
                    return Ok(None);
                }
            }
        }
        let mut changes = db.prepare("SELECT path,name FROM delta WHERE removed=0")?;
        while changes.step()? {
            if changes.text(1)?.to_lowercase() == folded && !check(changes.text(0)?)? {
                return Ok(None);
            }
        }
        Ok(Some(result))
    };
    if !found {
        return Ok(use_lookup(&mut |_| None, &mut indexed));
    }
    let mut scan = db.prepare("SELECT path FROM file_ids WHERE volume=?1 AND id=?2")?;
    scan.bind(1, volume)?;
    Ok(use_lookup(
        &mut |id| {
            let result = (|| -> Result<Option<String>> {
                scan.number(2, id as i64)?;
                if scan.step()? {
                    Ok(Some(scan.text(0)?.to_owned()))
                } else {
                    Ok(None)
                }
            })();
            let _ = scan.reset();
            result.ok().flatten()
        },
        &mut indexed,
    ))
}

/// 读取索引当前断点。
/// # Errors
/// 索引不可读或增量超限时返回 `DISK_INDEX` 或 `NEED_FULL_RESCAN`。
pub(crate) fn checkpoint(file: &Path) -> Result<Option<snapshot::Checkpoint>> {
    read_checkpoint(&Db::open(file, false)?)
}
/// 从数据库读取断点记录。
pub(crate) fn read_checkpoint(db: &Db) -> Result<Option<snapshot::Checkpoint>> {
    if db.one_i(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='progress_marker')",
    )? == 0
    {
        return Ok(None);
    }
    let mut stmt = db.prepare("SELECT value FROM progress_marker WHERE name='checkpoint'")?;
    if !stmt.step()? {
        return Ok(None);
    }
    snapshot::Checkpoint::decode(stmt.text(0)?.as_bytes())
        .map(Some)
        .ok_or_else(|| err("磁盘索引进度已损坏"))
}

/// 应用变更并在同一事务内提交断点。
pub(crate) fn apply(
    file: &Path,
    upserts: impl IntoIterator<Item = Entry>,
    deletes: impl IntoIterator<Item = String>,
    position: Option<&snapshot::Checkpoint>,
) -> Result<()> {
    apply_inner(file, upserts, deletes, position, true)
}

/// Supply a complete batch to a private generation before folding it into a new base.
#[cfg(windows)]
pub(crate) fn apply_unbounded(file: &Path, upserts: Vec<Entry>, deletes: Vec<String>, position: &snapshot::Checkpoint) -> Result<()> {
    apply_inner(file, upserts, deletes, Some(position), false)
}

fn apply_inner(
    file: &Path,
    upserts: impl IntoIterator<Item = Entry>,
    deletes: impl IntoIterator<Item = String>,
    position: Option<&snapshot::Checkpoint>,
    limited: bool,
) -> Result<()> {
    let db = Db::open(file, true)?;
    db.one_i("SELECT count FROM metadata WHERE version=1")?;
    db.exec("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;")?;
    let mut put = db.prepare(
        "INSERT INTO delta(path,base_id,name,kind,size,mtime,parent_mtime,removed)
        SELECT ?1,(SELECT id FROM paths WHERE path=?1),?2,?3,?4,?5,?6,?7
        WHERE EXISTS(SELECT 1 FROM delta WHERE path=?1) OR NOT EXISTS(
            SELECT 1 FROM paths p JOIN objects o USING(id) WHERE p.path=?1 AND o.kind=?3
                AND o.size=?4 AND o.mtime=?5 AND (?6=0 OR o.parent_mtime=?6))
        ON CONFLICT(path) DO UPDATE SET name=excluded.name,kind=excluded.kind,size=excluded.size,
            mtime=excluded.mtime,parent_mtime=excluded.parent_mtime,removed=excluded.removed;",
    )?;
    let mut write = |e: Entry, removed: bool| {
        put.bind(1, &e.path)?;
        put.bind(2, &e.name)?;
        for (i, v) in [
            i64::from(e.is_dir),
            e.size as i64,
            e.mtime,
            e.parent_mtime,
            i64::from(removed),
        ]
        .into_iter()
        .enumerate()
        {
            put.number(i as i32 + 3, v)?;
        }
        put.run()
    };
    let mut erase_exact = db.prepare(
        "INSERT INTO delta(path,base_id,name,kind,size,mtime,parent_mtime,removed)
        SELECT path,id,'',0,0,0,0,1 FROM paths WHERE path=?1
        ON CONFLICT(path) DO UPDATE SET removed=1",
    )?;
    let mut erase_tree = db.prepare(
        "INSERT INTO delta(path,base_id,name,kind,size,mtime,parent_mtime,removed)
        SELECT path,id,'',0,0,0,0,1 FROM paths WHERE path>=?1 AND path<?2 LIMIT ?3
        ON CONFLICT(path) DO UPDATE SET removed=1",
    )?;
    erase_tree.number(3, if limited { DELTA_LIMIT + 1 } else { -1 })?;
    let mut erase_new_exact = db.prepare("DELETE FROM delta WHERE path=?1 AND base_id IS NULL")?;
    let mut erase_new_tree =
        db.prepare("DELETE FROM delta WHERE path>=?1 AND path<?2 AND base_id IS NULL")?;
    for path in deletes {
        let path = path.trim_end_matches('/');
        if path.is_empty() {
            return Err(err("不能删除空路径"));
        }
        let start = format!("{path}/");
        let end = format!("{path}0");
        for stmt in [&mut erase_exact, &mut erase_new_exact] {
            stmt.bind(1, path)?;
            stmt.run()?;
        }
        for stmt in [&mut erase_tree, &mut erase_new_tree] {
            stmt.bind(1, &start)?;
            stmt.bind(2, &end)?;
            stmt.run()?;
        }
    }
    drop((erase_exact, erase_tree, erase_new_exact, erase_new_tree));
    for entry in upserts {
        write(entry, false)?;
    }
    drop(put);
    db.exec("DELETE FROM delta WHERE removed=1 AND base_id IS NULL;")?;
    if limited && db.one_i("SELECT count(*) FROM delta")? > DELTA_LIMIT {
        return Err(AppError::new(
            DELTA_LIMIT_CODE,
            "增量索引达到上限，需要合并",
        ));
    }
    if let Some(position) = position {
        write_checkpoint(&db, position)?;
    }
    db.exec("COMMIT;")
}

/// Fold an updated base into a separate immutable generation. Existing readers
/// stay on the old generation, and the new one is readable only after commit.
/// # Errors
/// 索引不可读或增量超限时返回 `DISK_INDEX` 或 `NEED_FULL_RESCAN`。
pub fn compact(file: &Path, directory: &Path) -> Result<Import> {
    compact_reported(file, directory, None)
}

pub(crate) fn compact_reported(
    file: &Path, directory: &Path,
    report: Option<(&RebuildProgress<'_>, &std::sync::atomic::AtomicBool)>,
) -> Result<Import> {
    let old = DiskIndex::open(file)?;
    old.db.exec("BEGIN;")?;
    let has_delta = old
        .db
        .one_i("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='delta'")?
        != 0;
    let position = read_checkpoint(&old.db)?;
    let total = if let Some((progress, _)) = report {
        progress.progress.set_stage(&format!("{} · 写入 SQLite", progress.label));
        progress.progress.set_points(progress.base);
        old.visible_count()?
    } else { 0 };
    build_index(directory, |db, put| {
        if old.db.one_i(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='file_ids')",
        )? != 0
        {
            copy_file_ids(&old.db, db, "SELECT volume,id,path FROM file_ids ORDER BY volume,id")?;
        }
        if let Some(position) = &position {
            write_checkpoint(db, position)?;
        }
        #[cfg(windows)]
        super::repair::copy_attribute_proofs(&old.db, db)?;
        let sql = if has_delta {
            "SELECT p.path,o.name,o.kind,o.size,o.mtime,o.parent_mtime FROM paths p JOIN objects o USING(id)
             WHERE NOT EXISTS(SELECT 1 FROM delta d WHERE d.path=p.path)
             UNION ALL SELECT path,name,kind,size,mtime,parent_mtime FROM delta WHERE removed=0 ORDER BY 1"
        } else {
            "SELECT p.path,o.name,o.kind,o.size,o.mtime,o.parent_mtime FROM paths p JOIN objects o USING(id) ORDER BY p.path"
        };
        let mut scan = old.db.prepare(sql)?;
        let mut written = 0;
        while scan.step()? {
            put(row(&scan)?)?;
            written += 1;
            if let Some((progress, stop)) = report && (written % 1024 == 0 || written == total) {
                if stop.load(std::sync::atomic::Ordering::Acquire) { return Err(err("后台已停止")); }
                progress.progress.set_processed(written);
                progress.progress.set_points(progress.base + crate::progress::scaled(written, total, progress.weight));
            }
        }
        Ok((old.at, old.extra))
    })
}

pub(super) fn copy_file_ids(source: &Db, target: &Db, query: &str) -> Result<()> {
    let mut read = source.prepare(query)?;
    let mut write = target.prepare("INSERT INTO file_ids VALUES(?1,?2,?3)")?;
    while read.step()? {
        write.bind(1, read.text(0)?)?;
        write.number(2, read.int(1))?;
        write.bind(3, read.text(2)?)?;
        write.run()?;
    }
    Ok(())
}

