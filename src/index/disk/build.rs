#![allow(unused_imports)]
use super::*;
use crate::error::{AppError, Result};
use crate::progress::{Progress, scaled};
use crate::regex;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};

/// 用目录遍历流式建立磁盘索引。
/// # Errors
/// 目录不可读或写库失败时返回 `DISK_INDEX`。
pub fn build_walk(directory: &Path, roots: &[String], excludes: &[String]) -> Result<Import> {
    build_walk_reported(directory, roots, excludes, None)
}

pub(crate) struct RebuildProgress<'a> {
    pub progress: &'a Progress,
    pub label: &'a str,
    pub base: u64,
    pub weight: u64,
}

impl RebuildProgress<'_> {
    /// 更新当前无确定总量的建库阶段。
    fn activity(&self, stage: &str) {
        self.progress.set_indeterminate(&format!("{} · {stage}", self.label));
    }
}

/// 遍历目录并报告实际扫描、写入条目数。
pub(crate) fn build_walk_reported(
    directory: &Path, roots: &[String], excludes: &[String], progress: Option<&RebuildProgress<'_>>,
) -> Result<Import> {
    build_from_disk(directory, roots, excludes, progress, |_, excludes, put| {
        if let Some(p) = progress { p.activity("扫描目录"); }
        crate::reconcile::walk_stream(roots, excludes, put)
    })
}

#[cfg(windows)]
/// 用主文件表流式建立磁盘索引。
pub fn build_mft(directory: &Path, roots: &[String], excludes: &[String]) -> Result<Import> {
    build_mft_reported(directory, roots, excludes, None)
}

#[cfg(windows)]
/// 建立主文件表索引并报告读取与展开阶段。
pub(crate) fn build_mft_reported(
    directory: &Path, roots: &[String], excludes: &[String], progress: Option<&RebuildProgress<'_>>,
) -> Result<Import> {
    build_from_disk(directory, roots, excludes, progress, |db, excludes, put| {
        mft_into(db, roots, excludes, put, progress, None)
    })
}

/// 按指定来源建立索引并落盘。
fn build_from_disk(
    directory: &Path,
    roots: &[String],
    excludes: &[String],
    progress: Option<&RebuildProgress<'_>>,
    scan: impl FnOnce(&Db, &[String], &mut dyn FnMut(Entry) -> Result<()>) -> Result<()>,
) -> Result<Import> {
    if roots.is_empty() {
        return Err(err("需要指定索引根目录"));
    }
    let output = std::path::absolute(directory).map_err(io_err)?;
    let output = crate::platform::index_path(&output.to_string_lossy());
    let mut excludes = excludes.to_owned();
    excludes.extend([output.clone(), format!("{output}/**")]);
    build_index(directory, |db, put| {
        stage_entries(db, progress, |put| scan(db, &excludes, put))?;
        let mut written = 0;
        let total = if let Some(p) = progress {
            p.progress.set_stage(&format!("{} · 写入 SQLite", p.label));
            p.progress.set_points(p.base);
            db.one_i("SELECT count(*) FROM stage")? as u64
        } else { 0 };
        let mut scan =
            db.prepare("SELECT path,name,kind,size,mtime,parent_mtime FROM stage ORDER BY path")?;
        while scan.step()? {
            put(row(&scan)?)?;
            written += 1;
            if let Some(p) = progress && (written == 1 || written % 1024 == 0 || written == total) {
                p.progress.set_processed(written);
                p.progress.set_points(p.base + scaled(written, total, p.weight));
            }
        }
        drop(scan);
        if let Some(p) = progress {
            p.activity("提交索引");
            p.progress.set_processed(written);
        }
        db.exec("DROP TABLE stage;")?;
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        Ok((at, true))
    })
}

/// Sort the scan by path on disk so comparison and generation creation can stream it.
pub(super) fn stage_entries(
    db: &Db,
    progress: Option<&RebuildProgress<'_>>,
    scan: impl FnOnce(&mut dyn FnMut(Entry) -> Result<()>) -> Result<()>,
) -> Result<()> {
    db.exec("CREATE TABLE stage(path TEXT PRIMARY KEY, name TEXT NOT NULL, kind INTEGER NOT NULL,
        size INTEGER NOT NULL, mtime INTEGER NOT NULL, parent_mtime INTEGER NOT NULL) WITHOUT ROWID;")?;
    let mut insert = db.prepare("INSERT OR IGNORE INTO stage VALUES(?1,?2,?3,?4,?5,?6)")?;
    let mut scanned: u64 = 0;
    scan(&mut |e: Entry| {
        insert.bind(1, &e.path)?;
        insert.bind(2, &e.name)?;
        for (i, value) in [i64::from(e.is_dir), e.size as i64, e.mtime, e.parent_mtime]
            .into_iter()
            .enumerate()
        {
            insert.number(i as i32 + 3, value)?;
        }
        insert.run()?;
        scanned += 1;
        if let Some(p) = progress && (scanned == 1 || scanned % 1024 == 0) {
            p.progress.set_processed(scanned);
        }
        Ok(())
    })
}

#[cfg(windows)]
pub(super) struct MftRepairScan<'a> {
    pub unavailable: &'a mut dyn FnMut(&str, bool) -> Result<()>,
    pub stop: &'a std::sync::atomic::AtomicBool,
    pub foreground: Option<&'a std::sync::atomic::AtomicUsize>,
    pub attributes: Option<super::repair::AttributeScan<'a>>,
}

#[cfg(windows)]
impl MftRepairScan<'_> {
    fn wait_for_query(&self) -> Result<()> {
        yield_mft_repair(self.stop, self.foreground)
    }
}

#[cfg(windows)]
pub(super) fn yield_mft_repair(stop: &std::sync::atomic::AtomicBool, foreground: Option<&std::sync::atomic::AtomicUsize>) -> Result<()> {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    if let Some(queries) = foreground && queries.load(Ordering::Acquire) != 0 {
        // Yield without competing for the search mutex. A stream of searches
        // still leaves occasional work for the scanner.
        let until = Instant::now() + Duration::from_millis(75);
        while queries.load(Ordering::Acquire) != 0 && !stop.load(Ordering::Acquire) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    if stop.load(Ordering::Acquire) { return Err(err("后台已停止")); }
    Ok(())
}

/// 把主文件表记录展开成有序条目。
#[cfg(windows)]
pub(super) fn mft_into(
    db: &Db,
    roots: &[String],
    excludes: &[String],
    put: &mut dyn FnMut(Entry) -> Result<()>,
    progress: Option<&RebuildProgress<'_>>,
    mut repair: Option<MftRepairScan<'_>>,
) -> Result<()> {
    use crate::platform::{mft, usn};
    db.exec("CREATE TABLE mft_links(parent INTEGER NOT NULL,id INTEGER NOT NULL,name TEXT NOT NULL,kind INTEGER NOT NULL,usn INTEGER NOT NULL,
         PRIMARY KEY(parent,id)) WITHOUT ROWID;
         CREATE TABLE mft_queue(seq INTEGER PRIMARY KEY, id INTEGER UNIQUE NOT NULL, path TEXT NOT NULL, mtime INTEGER NOT NULL);")?;
    for (letter, roots) in usn::group_roots(roots) {
        let Some(letter) = letter else {
            if repair.is_some() { return Err(err("差异扫描需要本地 NTFS 卷")); }
            if let Some(p) = progress { p.activity("扫描目录"); }
            crate::reconcile::walk_stream(&roots, excludes, &mut *put)?;
            continue;
        };
        let mut link = db.prepare("INSERT OR REPLACE INTO mft_links VALUES(?1,?2,?3,?4,?5)")?;
        let mut root_id = None;
        let mut records: u64 = 0;
        let timing = repair.is_some() && std::env::var_os("DISKSEEK_SCAN_TIMING").is_some();
        let read_started = timing.then(std::time::Instant::now);
        if let Some(p) = progress { p.activity("读取主文件表"); }
        let enumerated = mft::stream_records(&letter, |id, parent, name, attrs, usn| {
            records += 1;
            if let Some(scan) = &repair && records % 1024 == 0 { scan.wait_for_query()?; }
            if let Some(p) = progress && (records == 1 || records % 1024 == 0) {
                p.progress.set_processed(records);
            }
            for frn in [id, parent] {
                if frn & 0x0000_ffff_ffff_ffff == 5 {
                    root_id.get_or_insert(frn);
                }
            }
            if name == "." || name.starts_with('$') || name.is_empty() {
                return Ok(());
            }
            link.number(1, parent as i64)?;
            link.number(2, id as i64)?;
            link.bind(3, &name)?;
            link.number(4, i64::from(attrs & mft::FILE_ATTRIBUTE_DIRECTORY != 0))?;
            let ordinary_usn = if attrs & (0x400 | 0x1000 | 0x0040_0000) == 0 { usn } else { 0 };
            link.number(5, ordinary_usn as i64)?;
            link.run()
        });
        drop(link);
        if let Err(e) = enumerated {
            if repair.is_none() && e.code == "PERMISSION_DENIED" {
                if let Some(p) = progress { p.activity("扫描目录"); }
                crate::reconcile::walk_stream(&roots, excludes, &mut *put)?;
                db.exec("DELETE FROM mft_links;")?;
                continue;
            }
            return Err(e);
        }
        if let Some(started) = read_started {
            eprintln!("mft_repair_read volume={letter} ms={} records={records}", started.elapsed().as_millis());
        }
        if let Some(p) = progress { p.activity("展开路径并核对属性"); }
        let expand_started = timing.then(std::time::Instant::now);
        let mut directories = 0_u64;
        let mut fallbacks = 0_u64;
        let mut directory_time = std::time::Duration::ZERO;
        let mut fallback_time = std::time::Duration::ZERO;
        let mut stage_time = std::time::Duration::ZERO;
        let mut foreground_wait = std::time::Duration::ZERO;
        let (mut seen_files, mut seen_dirs, mut reused_files, mut reused_dirs, mut verified) = (0_u64, 0_u64, 0_u64, 0_u64, 0_u64);
        let root_id = root_id.ok_or_else(|| err("主文件表里找不到卷根目录"))?;
        let mut get_child =
            db.prepare("SELECT id,name FROM mft_links WHERE parent=?1 AND kind=1")?;
        let mut iter =
            db.prepare("SELECT id,name,kind,usn FROM mft_links WHERE parent=?1 ORDER BY id")?;
        let mut sibling = db.prepare("SELECT 1 FROM mft_links WHERE parent=?1 LIMIT 1 OFFSET 1")?;
        let mut enqueue = db.prepare(
            "INSERT OR IGNORE INTO mft_queue(id,path,mtime)
            SELECT ?1,?2,?3 WHERE NOT EXISTS(SELECT 1 FROM file_ids WHERE volume=?4 AND id=?1)",
        )?;
        enqueue.bind(4, &letter)?;
        let mut pop = db.prepare("SELECT seq,id,path,mtime FROM mft_queue ORDER BY seq LIMIT 1")?;
        let mut remove = db.prepare("DELETE FROM mft_queue WHERE seq=?1")?;
        let mut save_parent = db.prepare("INSERT OR REPLACE INTO file_ids VALUES(?1,?2,?3)")?;
        for root in roots {
            let root = usn::disk_path(&root);
            let mut id = root_id;
            let mut path = format!("{letter}:");
            let mut found = true;
            for part in root.split('/').skip(1) {
                get_child.number(1, id as i64)?;
                let mut next = None;
                while get_child.step()? {
                    let name = get_child.text(1)?;
                    if name.eq_ignore_ascii_case(part) || name.to_lowercase() == part.to_lowercase()
                    {
                        next = Some((get_child.int(0) as u64, name.to_owned()));
                        break;
                    }
                }
                get_child.reset()?;
                let Some((child, name)) = next else {
                    found = false;
                    break;
                };
                id = child;
                path.push('/');
                path.push_str(&name);
            }
            if !found {
                if repair.is_some() { return Err(err("主文件表中找不到扫描根目录")); }
                crate::reconcile::walk_stream(&[root], excludes, &mut *put)?;
                continue;
            }
            let root_excluded = crate::reconcile::excluded_path(&path, excludes);
            let mtime = mft::stream_stat(
                &crate::reconcile::directory_path(&path).to_string_lossy(),
                true,
            )
            .map_or(0, |(_, m)| m);
            enqueue.number(1, id as i64)?;
            enqueue.bind(2, &path)?;
            enqueue.number(3, mtime)?;
            enqueue.run()?;
            while pop.step()? {
                if let Some(scan) = &repair {
                    let waiting = timing.then(std::time::Instant::now);
                    scan.wait_for_query()?;
                    if let Some(started) = waiting { foreground_wait += started.elapsed(); }
                }
                let seq = pop.int(0);
                let parent = pop.int(1);
                let path = pop.text(2)?.to_owned();
                let parent_mtime = pop.int(3);
                pop.reset()?;
                remove.number(1, seq)?;
                remove.run()?;
                save_parent.bind(1, &letter)?;
                save_parent.number(2, parent)?;
                save_parent.bind(3, &path)?;
                save_parent.run()?;
                if root_excluded { continue; }
                let same_parent = match repair.as_mut().and_then(|scan| scan.attributes.as_mut()) {
                    Some(cache) => cache.same_parent(&letter, parent, &path)?,
                    None => false,
                };
                let mut attrs = None;
                let mut children = 0_u64;
                iter.number(1, parent)?;
                while iter.step()? {
                    if let Some(scan) = &repair {
                        children += 1;
                        if children % 1024 == 0 {
                            let waiting = timing.then(std::time::Instant::now);
                            scan.wait_for_query()?;
                            if let Some(started) = waiting { foreground_wait += started.elapsed(); }
                        }
                    }
                    let id = iter.int(0);
                    if id == parent {
                        continue;
                    }
                    let name = iter.text(1)?;
                    let is_dir = iter.int(2) != 0;
                    let full = format!("{path}/{name}");
                    // The starting path was checked above, and every queued parent
                    // already passed this test when it was discovered.
                    if excludes.iter().any(|pattern| crate::reconcile::glob_match(pattern, &full)) {
                        continue;
                    }
                    let current = match repair.as_mut().and_then(|scan| scan.attributes.as_mut()) {
                        Some(cache) => cache.layout(id, iter.int(3) as u64, is_dir)?,
                        None => None,
                    };
                    let reused = match (&current, repair.as_mut().and_then(|scan| scan.attributes.as_mut())) {
                        (Some(record), Some(cache)) if same_parent => cache.reuse(record, parent, name)?,
                        _ => None,
                    };
                    if reused.is_none() && attrs.is_none() {
                        // Reading a full directory is only useful if there are
                        // multiple children, or if it avoids a second check for a junction.
                        let use_batch = if is_dir { true } else {
                            sibling.number(1, parent)?;
                            let has_sibling = sibling.step()?;
                            sibling.reset()?;
                            has_sibling
                        };
                        attrs = Some(if use_batch {
                            let started = timing.then(std::time::Instant::now);
                            let attributes = mft::bounded_directory_attributes(&path);
                            if let Some(started) = started {
                                directories += 1;
                                directory_time += started.elapsed();
                            }
                            attributes
                        } else { Default::default() });
                    }
                    let ordinary = attrs.as_ref().and_then(|attributes| attributes.get(name))
                        .filter(|(kind, _, _)| *kind == is_dir);
                    let info = reused.or_else(|| ordinary.map(|(_, size, mtime)| (*size, *mtime)))
                        .or_else(|| {
                            let started = timing.then(std::time::Instant::now);
                            let info = mft::stream_stat(&full, is_dir);
                            if let Some(started) = started {
                                fallbacks += 1;
                                fallback_time += started.elapsed();
                            }
                            info
                        });
                    if let Some((size, mtime)) = info {
                        if is_dir
                            && (reused.is_some() || ordinary.is_some()
                                || !crate::reconcile::is_directory_link(Path::new(&full)))
                        {
                            enqueue.number(1, id)?;
                            enqueue.bind(2, &full)?;
                            enqueue.number(3, mtime)?;
                            enqueue.run()?;
                        }
                        if is_dir { seen_dirs += 1; } else { seen_files += 1; }
                        if reused.is_some() {
                            if is_dir { reused_dirs += 1; } else { reused_files += 1; }
                        } else if let (Some(record), Some(cache)) = (&current, repair.as_mut().and_then(|scan| scan.attributes.as_mut()))
                            && cache.remember(record, parent, name, size, mtime)?
                        {
                            verified += 1;
                        }
                        let put_started = timing.then(std::time::Instant::now);
                        put(Entry {
                            path: full,
                            name: name.into(),
                            is_dir,
                            size,
                            mtime,
                            parent_mtime,
                        })?;
                        if let Some(started) = put_started { stage_time += started.elapsed(); }
                    } else if let Some(scan) = &mut repair {
                        (scan.unavailable)(&full, is_dir)?;
                    }
                }
                iter.reset()?;
            }
            pop.reset()?;
        }
        drop(get_child);
        drop(iter);
        drop(sibling);
        db.exec("DELETE FROM mft_links;")?;
        if let Some(started) = expand_started {
            eprintln!("mft_repair_expand volume={letter} ms={} directories={directories} directory_ms={} fallbacks={fallbacks} fallback_ms={} sqlite_stage_ms={} foreground_wait_ms={}",
                started.elapsed().as_millis(), directory_time.as_millis(), fallback_time.as_millis(), stage_time.as_millis(), foreground_wait.as_millis());
            eprintln!("mft_attribute_reuse volume={letter} files={seen_files} directories={seen_dirs} reused_files={reused_files} reused_dirs={reused_dirs} verified={verified}");
        }
    }
    db.exec("DROP TABLE mft_links; DROP TABLE mft_queue;")?;
    Ok(())
}

