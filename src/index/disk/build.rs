#![allow(unused_imports)]
use super::*;
use crate::error::{AppError, Result};
use crate::regex;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};

/// 用目录遍历流式建立磁盘索引。
/// # Errors
/// 目录不可读或写库失败时返回 `DISK_INDEX`。
pub fn build_walk(directory: &Path, roots: &[String], excludes: &[String]) -> Result<Import> {
    build_from_disk(directory, roots, excludes, false)
}

/// 用主文件表流式建立磁盘索引。
pub fn build_mft(directory: &Path, roots: &[String], excludes: &[String]) -> Result<Import> {
    build_from_disk(directory, roots, excludes, true)
}

/// 按指定来源建立索引并落盘。
fn build_from_disk(
    directory: &Path,
    roots: &[String],
    excludes: &[String],
    mft: bool,
) -> Result<Import> {
    if roots.is_empty() {
        return Err(err("需要指定索引根目录"));
    }
    let output = std::path::absolute(directory).map_err(io_err)?;
    let output = crate::platform::usn::disk_path(&output.to_string_lossy());
    let mut excludes = excludes.to_owned();
    excludes.extend([output.clone(), format!("{output}/**")]);
    build_index(directory, |db, put| {
        // The pathname index sorts on disk so record IDs have the same ordering
        // as in migrated snapshots, including sibling directories with common prefixes.
        db.exec("CREATE TABLE stage(path TEXT PRIMARY KEY, name TEXT NOT NULL, kind INTEGER NOT NULL,
            size INTEGER NOT NULL, mtime INTEGER NOT NULL, parent_mtime INTEGER NOT NULL) WITHOUT ROWID;")?;
        let mut insert = db.prepare("INSERT OR IGNORE INTO stage VALUES(?1,?2,?3,?4,?5,?6)")?;
        let mut stage = |e: Entry| {
            insert.bind(1, &e.path)?;
            insert.bind(2, &e.name)?;
            for (i, value) in [i64::from(e.is_dir), e.size as i64, e.mtime, e.parent_mtime]
                .into_iter()
                .enumerate()
            {
                insert.number(i as i32 + 3, value)?;
            }
            insert.run()
        };
        if mft {
            mft_into(db, roots, &excludes, &mut stage)?;
        } else {
            crate::reconcile::walk_stream(roots, &excludes, &mut stage)?;
        }
        drop(insert);
        let mut scan =
            db.prepare("SELECT path,name,kind,size,mtime,parent_mtime FROM stage ORDER BY path")?;
        while scan.step()? {
            put(row(&scan)?)?;
        }
        drop(scan);
        db.exec("DROP TABLE stage;")?;
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        Ok((at, true))
    })
}

/// 把主文件表记录展开成有序条目。
fn mft_into(
    db: &Db,
    roots: &[String],
    excludes: &[String],
    put: &mut dyn FnMut(Entry) -> Result<()>,
) -> Result<()> {
    use crate::platform::{mft, usn};
    db.exec("CREATE TABLE mft_links(parent INTEGER NOT NULL,id INTEGER NOT NULL,name TEXT NOT NULL,kind INTEGER NOT NULL,
         PRIMARY KEY(parent,id)) WITHOUT ROWID;
         CREATE TABLE mft_queue(seq INTEGER PRIMARY KEY, id INTEGER UNIQUE NOT NULL, path TEXT NOT NULL, mtime INTEGER NOT NULL);")?;
    for (letter, roots) in usn::group_roots(roots) {
        let Some(letter) = letter else {
            crate::reconcile::walk_stream(&roots, excludes, &mut *put)?;
            continue;
        };
        let mut link = db.prepare("INSERT OR REPLACE INTO mft_links VALUES(?1,?2,?3,?4)")?;
        let mut root_id = None;
        let enumerated = mft::stream_records(&letter, |id, parent, name, folder| {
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
            link.number(4, i64::from(folder))?;
            link.run()
        });
        drop(link);
        if let Err(e) = enumerated {
            if e.code == "PERMISSION_DENIED" {
                crate::reconcile::walk_stream(&roots, excludes, &mut *put)?;
                db.exec("DELETE FROM mft_links;")?;
                continue;
            }
            return Err(e);
        }
        let root_id = root_id.ok_or_else(|| err("主文件表里找不到卷根目录"))?;
        let mut get_child =
            db.prepare("SELECT id,name FROM mft_links WHERE parent=?1 AND kind=1")?;
        let mut iter =
            db.prepare("SELECT id,name,kind FROM mft_links WHERE parent=?1 ORDER BY id")?;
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
                crate::reconcile::walk_stream(&[root], excludes, &mut *put)?;
                continue;
            }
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
                let attrs = mft::bounded_directory_attributes(&path);
                iter.number(1, parent)?;
                while iter.step()? {
                    let id = iter.int(0);
                    if id == parent {
                        continue;
                    }
                    let name = iter.text(1)?;
                    let is_dir = iter.int(2) != 0;
                    let full = format!("{path}/{name}");
                    if crate::reconcile::excluded_path(&full, excludes) {
                        continue;
                    }
                    let ordinary = attrs.get(name).filter(|(kind, _, _)| *kind == is_dir);
                    let info = ordinary
                        .map(|(_, size, mtime)| (*size, *mtime))
                        .or_else(|| mft::stream_stat(&full, is_dir));
                    if let Some((size, mtime)) = info {
                        if is_dir
                            && (ordinary.is_some()
                                || !crate::reconcile::is_directory_link(Path::new(&full)))
                        {
                            enqueue.number(1, id)?;
                            enqueue.bind(2, &full)?;
                            enqueue.number(3, mtime)?;
                            enqueue.run()?;
                        }
                        put(Entry {
                            path: full,
                            name: name.into(),
                            is_dir,
                            size,
                            mtime,
                            parent_mtime,
                        })?;
                    }
                }
                iter.reset()?;
            }
            pop.reset()?;
        }
        drop(get_child);
        drop(iter);
        db.exec("DELETE FROM mft_links;")?;
    }
    db.exec("DROP TABLE mft_links; DROP TABLE mft_queue;")?;
    Ok(())
}

