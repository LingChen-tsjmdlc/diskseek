//! Windows disk-backed index experiment. The live worker does not switch to it
//! until it passes the real-size and low-memory acceptance checks.
use super::{Entry, Index, snapshot};
use crate::error::{AppError, Result};
use crate::regex;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};

#[link(name = "winsqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        name: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        callback: *const c_void,
        arg: *mut c_void,
        err: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        bytes: c_int,
        stmt: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut c_void) -> c_int;
    fn sqlite3_reset(stmt: *mut c_void) -> c_int;
    fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut c_void, pos: c_int, value: i64) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut c_void,
        pos: c_int,
        data: *const c_char,
        bytes: c_int,
        copy: isize,
    ) -> c_int;
    fn sqlite3_column_text(stmt: *mut c_void, col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut c_void, col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut c_void, col: c_int) -> i64;
    fn sqlite3_last_insert_rowid(db: *mut c_void) -> i64;
    fn sqlite3_busy_timeout(db: *mut c_void, ms: c_int) -> c_int;
}

const ROW: i32 = 100;
const DONE: i32 = 101;
const OK: i32 = 0;
const CACHE_KIB: i32 = 48 * 1024;
const READ_CACHE_KIB: i32 = 12 * 1024;

fn err(message: impl Into<String>) -> AppError {
    AppError::new("DISK_INDEX", message)
}
fn io_err(e: std::io::Error) -> AppError {
    err(e.to_string())
}
fn str_c(value: &str) -> Result<CString> {
    CString::new(value).map_err(|_| err("路径或 SQL 包含无效字符"))
}

struct Db(NonNull<c_void>);
impl Drop for Db {
    fn drop(&mut self) {
        unsafe {
            sqlite3_close(self.0.as_ptr());
        }
    }
}
impl Db {
    fn open(path: &Path, writable: bool) -> Result<Self> {
        let name = str_c(
            path.to_str()
                .ok_or_else(|| err("数据库路径无法转换为 UTF-8"))?,
        )?;
        let mut raw = null_mut();
        // The file is created privately by the caller. Never implicitly create a DB here.
        let rc = unsafe {
            sqlite3_open_v2(
                name.as_ptr(),
                &mut raw,
                if writable { 2 } else { 1 },
                null(),
            )
        };
        let db = Self(NonNull::new(raw).ok_or_else(|| err(format!("无法打开磁盘索引（{rc}）")))?);
        db.check(rc)?;
        db.check(unsafe { sqlite3_busy_timeout(db.0.as_ptr(), 2000) })?;
        let cache = if writable { CACHE_KIB } else { READ_CACHE_KIB };
        db.exec(&format!("PRAGMA cache_size=-{cache}; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; PRAGMA cache_spill=ON;"))?;
        Ok(db)
    }
    fn check(&self, rc: i32) -> Result<()> {
        if rc == OK {
            return Ok(());
        }
        let text = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0.as_ptr())) }.to_string_lossy();
        Err(err(format!("SQLite {rc}: {text}")))
    }
    fn exec(&self, sql: &str) -> Result<()> {
        let sql = str_c(sql)?;
        self.check(unsafe {
            sqlite3_exec(
                self.0.as_ptr(),
                sql.as_ptr(),
                null(),
                null_mut(),
                null_mut(),
            )
        })
    }
    fn prepare(&self, sql: &str) -> Result<Stmt<'_>> {
        let sql = str_c(sql)?;
        let mut raw = null_mut();
        self.check(unsafe {
            sqlite3_prepare_v2(self.0.as_ptr(), sql.as_ptr(), -1, &mut raw, null_mut())
        })?;
        Ok(Stmt {
            db: self,
            ptr: NonNull::new(raw).ok_or_else(|| err("SQL 为空"))?,
        })
    }
    fn one_i(&self, sql: &str) -> Result<i64> {
        let mut stmt = self.prepare(sql)?;
        if !stmt.step()? {
            return Err(err("磁盘索引缺少必需数据"));
        }
        Ok(stmt.int(0))
    }
    fn last_id(&self) -> i64 {
        unsafe { sqlite3_last_insert_rowid(self.0.as_ptr()) }
    }
}
struct Stmt<'a> {
    db: &'a Db,
    ptr: NonNull<c_void>,
}
impl Drop for Stmt<'_> {
    fn drop(&mut self) {
        unsafe {
            sqlite3_finalize(self.ptr.as_ptr());
        }
    }
}
impl Stmt<'_> {
    fn bind(&mut self, pos: i32, value: &str) -> Result<()> {
        let len = i32::try_from(value.len()).map_err(|_| err("字符串过长"))?;
        // SQLITE_TRANSIENT (-1): SQLite copies exactly len bytes before returning.
        self.db.check(unsafe {
            sqlite3_bind_text(self.ptr.as_ptr(), pos, value.as_ptr().cast(), len, -1)
        })
    }
    fn number(&mut self, pos: i32, value: i64) -> Result<()> {
        self.db
            .check(unsafe { sqlite3_bind_int64(self.ptr.as_ptr(), pos, value) })
    }
    fn step(&mut self) -> Result<bool> {
        match unsafe { sqlite3_step(self.ptr.as_ptr()) } {
            ROW => Ok(true),
            DONE => Ok(false),
            rc => self.db.check(rc).map(|_| false),
        }
    }
    fn run(&mut self) -> Result<()> {
        if self.step()? {
            return Err(err("SQL 写入意外返回了结果"));
        }
        self.reset()
    }
    fn reset(&mut self) -> Result<()> {
        self.db.check(unsafe { sqlite3_reset(self.ptr.as_ptr()) })
    }
    fn int(&self, col: i32) -> i64 {
        unsafe { sqlite3_column_int64(self.ptr.as_ptr(), col) }
    }
    fn text(&self, col: i32) -> Result<&str> {
        // Call the text accessor before bytes so the pointer and length describe the same representation.
        let ptr = unsafe { sqlite3_column_text(self.ptr.as_ptr(), col) };
        if ptr.is_null() {
            return Err(err("索引中的字符串为空值"));
        }
        let len = unsafe { sqlite3_column_bytes(self.ptr.as_ptr(), col) } as usize;
        std::str::from_utf8(unsafe { std::slice::from_raw_parts(ptr, len) })
            .map_err(|_| err("索引中的字符串不是 UTF-8"))
    }
}

const SCHEMA: &str = "
  CREATE TABLE directories(id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL);
  CREATE TABLE objects(id INTEGER PRIMARY KEY, parent INTEGER NOT NULL, name TEXT NOT NULL,
      kind INTEGER NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL, parent_mtime INTEGER NOT NULL);
  CREATE TABLE paths(path TEXT PRIMARY KEY, id INTEGER NOT NULL) WITHOUT ROWID;
  CREATE TABLE metadata(version INTEGER NOT NULL, count INTEGER NOT NULL, at INTEGER NOT NULL, extra INTEGER NOT NULL);
  CREATE TABLE delta(path TEXT PRIMARY KEY, base_id INTEGER, name TEXT NOT NULL, kind INTEGER NOT NULL,
      size INTEGER NOT NULL, mtime INTEGER NOT NULL, parent_mtime INTEGER NOT NULL, removed INTEGER NOT NULL) WITHOUT ROWID;
  CREATE INDEX delta_by_base ON delta(base_id);
  CREATE TABLE progress_marker(name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
  CREATE TABLE file_ids(volume TEXT NOT NULL, id INTEGER NOT NULL, path TEXT NOT NULL,
      PRIMARY KEY(volume,id)) WITHOUT ROWID;
  CREATE VIRTUAL TABLE terms USING fts5(name, content='', tokenize='trigram case_sensitive 1');
";

struct Writer<'a> {
    db: &'a Db,
    parent_insert: Stmt<'a>,
    parent_find: Stmt<'a>,
    object: Stmt<'a>,
    path: Stmt<'a>,
    term: Stmt<'a>,
    last_parent: String,
    last_id: Option<i64>,
    count: u64,
    previous_path: String,
}
impl<'a> Writer<'a> {
    fn new(db: &'a Db) -> Result<Self> {
        Ok(Self { db, parent_insert: db.prepare("INSERT OR IGNORE INTO directories(path) VALUES(?1)")?,
            parent_find: db.prepare("SELECT id FROM directories WHERE path=?1")?,
            object: db.prepare("INSERT INTO objects(parent,name,kind,size,mtime,parent_mtime) VALUES(?1,?2,?3,?4,?5,?6)")?,
            path: db.prepare("INSERT INTO paths(path,id) VALUES(?1,?2)")?,
            term: db.prepare("INSERT INTO terms(rowid,name) VALUES(?1,?2)")?,
            last_parent: String::new(), last_id: None, count: 0, previous_path: String::new() })
    }
    fn put(&mut self, e: Entry) -> Result<()> {
        if self.count != 0 && e.path <= self.previous_path {
            return Err(err("旧快照路径未严格排序，未生成新索引"));
        }
        let parent = e.dir();
        let id = if self.last_id.is_some() && self.last_parent == parent {
            self.last_id.unwrap()
        } else {
            self.parent_insert.bind(1, parent)?;
            self.parent_insert.run()?;
            self.parent_find.bind(1, parent)?;
            if !self.parent_find.step()? {
                return Err(err("缺少父目录"));
            }
            let id = self.parent_find.int(0);
            self.parent_find.reset()?;
            self.last_parent.clear();
            self.last_parent.push_str(parent);
            self.last_id = Some(id);
            id
        };
        self.object.number(1, id)?;
        self.object.bind(2, &e.name)?;
        for (i, value) in [i64::from(e.is_dir), e.size as i64, e.mtime, e.parent_mtime]
            .into_iter()
            .enumerate()
        {
            self.object.number(i as i32 + 3, value)?;
        }
        self.object.run()?;
        let id = self.db.last_id();
        self.path.bind(1, &e.path)?;
        self.path.number(2, id)?;
        self.path.run()?;
        self.term.number(1, id)?;
        if e.name.bytes().all(|b| !b.is_ascii_uppercase()) && e.name.is_ascii() {
            self.term.bind(2, &e.name)?;
        } else {
            self.term.bind(2, &e.name.to_lowercase())?;
        }
        self.term.run()?;
        self.count += 1;
        self.previous_path = e.path;
        Ok(())
    }
}

/// Import to a new directory owned by the current user. No old snapshot or
/// live database is modified. A file with no committed metadata is never usable.
pub fn import_snapshot(source: &Path, directory: &Path) -> Result<Import> {
    import_filtered(source, directory, |_| true, |c| Some(c), None)
}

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
pub fn build_walk(directory: &Path, roots: &[String], excludes: &[String]) -> Result<Import> {
    build_from_disk(directory, roots, excludes, false)
}

pub fn build_mft(directory: &Path, roots: &[String], excludes: &[String]) -> Result<Import> {
    build_from_disk(directory, roots, excludes, true)
}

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

fn build_index(
    directory: &Path,
    source: impl FnOnce(&Db, &mut dyn FnMut(Entry) -> Result<()>) -> Result<(i64, bool)>,
) -> Result<Import> {
    crate::platform::security::Security::owner_and_system(true)
        .and_then(|security| security.create_new_dir(directory))
        .map_err(|e| err(format!("目标必须是一个不存在且能限制访问权限的目录：{e}")))?;
    let file = directory.join("index.sqlite");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .map_err(|e| err(e.to_string()))?;
    crate::data::protect_file(&file.to_string_lossy())?;
    let db = Db::open(&file, true)?;
    db.exec("PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL; BEGIN IMMEDIATE;")?;
    db.exec(SCHEMA)?;
    let mut writer = Writer::new(&db)?;
    let names_file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(directory.join("names.bin"))
        .map_err(io_err)?;
    let mut names = BufWriter::with_capacity(1024 * 1024, names_file);
    names.write_all(b"DSKNAME1").map_err(io_err)?;
    let (at, extra) = source(&db, &mut |entry| {
        let len = u16::try_from(entry.name.len()).map_err(|_| err("文件名过长"))?;
        // Save a folded copy only when the filename actually changes.
        let lower = if entry.name.is_ascii() && !entry.name.bytes().any(|b| b.is_ascii_uppercase())
        {
            String::new()
        } else {
            entry.name.to_lowercase()
        };
        let lower = if lower == entry.name {
            ""
        } else {
            lower.as_str()
        };
        let folded_len = u16::try_from(lower.len()).map_err(|_| err("文件名过长"))?;
        names.write_all(&len.to_le_bytes()).map_err(io_err)?;
        names.write_all(&folded_len.to_le_bytes()).map_err(io_err)?;
        names.write_all(&[u8::from(entry.is_dir)]).map_err(io_err)?;
        names.write_all(entry.name.as_bytes()).map_err(io_err)?;
        names.write_all(lower.as_bytes()).map_err(io_err)?;
        writer.put(entry)
    })?;
    let count = writer.count;
    drop(writer);
    names.flush().map_err(io_err)?;
    names.get_ref().sync_all().map_err(io_err)?;
    let mut meta = db.prepare("INSERT INTO metadata VALUES(1,?1,?2,?3)")?;
    meta.number(1, count as i64)?;
    meta.number(2, at)?;
    meta.number(3, i64::from(extra))?;
    meta.run()?;
    drop(meta);
    db.exec("COMMIT;")?;
    Ok(Import { file, count })
}

const DELTA_LIMIT: i64 = 100_000;

/// Update a staged index, leaving the sorted base and compact name stream
/// unchanged. Both a replacement and its tombstone commit in one transaction.
pub fn update(
    file: &Path,
    upserts: impl IntoIterator<Item = Entry>,
    deletes: impl IntoIterator<Item = String>,
) -> Result<()> {
    apply(file, upserts, deletes, None)
}

fn write_checkpoint(db: &Db, checkpoint: &snapshot::Checkpoint) -> Result<()> {
    let mut stmt = db.prepare("INSERT OR REPLACE INTO progress_marker VALUES('checkpoint',?1)")?;
    stmt.bind(1, &checkpoint.encode())?;
    stmt.run()
}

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

pub(crate) fn checkpoint(file: &Path) -> Result<Option<snapshot::Checkpoint>> {
    read_checkpoint(&Db::open(file, false)?)
}
fn read_checkpoint(db: &Db) -> Result<Option<snapshot::Checkpoint>> {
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

pub(crate) fn apply(
    file: &Path,
    upserts: impl IntoIterator<Item = Entry>,
    deletes: impl IntoIterator<Item = String>,
    position: Option<&snapshot::Checkpoint>,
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
        SELECT path,id,'',0,0,0,0,1 FROM paths WHERE path>=?1 AND path<?2 LIMIT 100001
        ON CONFLICT(path) DO UPDATE SET removed=1",
    )?;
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
    if db.one_i("SELECT count(*) FROM delta")? > DELTA_LIMIT {
        return Err(AppError::new(
            "NEED_FULL_RESCAN",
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
pub fn compact(file: &Path, directory: &Path) -> Result<Import> {
    let old = DiskIndex::open(file)?;
    old.db.exec("BEGIN;")?;
    let has_delta = old
        .db
        .one_i("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='delta'")?
        != 0;
    let position = read_checkpoint(&old.db).ok().flatten();
    build_index(directory, |db, put| {
        if old.db.one_i(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='file_ids')",
        )? != 0
        {
            let mut read = old
                .db
                .prepare("SELECT volume,id,path FROM file_ids ORDER BY volume,id")?;
            let mut write = db.prepare("INSERT INTO file_ids VALUES(?1,?2,?3)")?;
            while read.step()? {
                write.bind(1, read.text(0)?)?;
                write.number(2, read.int(1))?;
                write.bind(3, read.text(2)?)?;
                write.run()?;
            }
        }
        if let Some(position) = &position {
            write_checkpoint(db, position)?;
        }
        let sql = if has_delta {
            "SELECT p.path,o.name,o.kind,o.size,o.mtime,o.parent_mtime FROM paths p JOIN objects o USING(id)
             WHERE NOT EXISTS(SELECT 1 FROM delta d WHERE d.path=p.path)
             UNION ALL SELECT path,name,kind,size,mtime,parent_mtime FROM delta WHERE removed=0 ORDER BY 1"
        } else {
            "SELECT p.path,o.name,o.kind,o.size,o.mtime,o.parent_mtime FROM paths p JOIN objects o USING(id) ORDER BY p.path"
        };
        let mut scan = old.db.prepare(sql)?;
        while scan.step()? {
            put(row(&scan)?)?;
        }
        Ok((old.at, old.extra))
    })
}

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

pub struct DiskIndex {
    db: Db,
    names: PathBuf,
    pub count: u64,
    pub at: i64,
    pub extra: bool,
}
impl DiskIndex {
    pub fn open(file: &Path) -> Result<Self> {
        let db = Db::open(file, false)?;
        let count = u64::try_from(db.one_i("SELECT count FROM metadata WHERE version=1")?)
            .map_err(|_| err("磁盘索引数量无效"))?;
        let at = db.one_i("SELECT at FROM metadata WHERE version=1")?;
        let extra = db.one_i("SELECT extra FROM metadata WHERE version=1")? != 0;
        Ok(Self {
            db,
            names: file.with_file_name("names.bin"),
            count,
            at,
            extra,
        })
    }
    pub fn visible_count(&self) -> Result<u64> {
        let has_delta = self.db.one_i(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='delta')",
        )? != 0;
        if !has_delta {
            return Ok(self.count);
        }
        let diff = self
            .db
            .one_i("SELECT COALESCE(sum((removed=0)-(base_id IS NOT NULL)),0) FROM delta")?;
        self.count
            .checked_add_signed(diff)
            .ok_or_else(|| err("索引对象数量无效"))
    }

    pub fn search(&self, q: &Query<'_>) -> Result<Page> {
        self.db.exec("BEGIN;")?;
        let result = self.search_at_generation(q);
        let end = self.db.exec("ROLLBACK;");
        result.and_then(|page| end.map(|_| page))
    }

    fn search_at_generation(&self, q: &Query<'_>) -> Result<Page> {
        let cap = q.limit.min(10_000);
        let mut rows = Vec::new();
        // Earlier isolated databases may not contain a delta table.
        let delta_exists = self
            .db
            .one_i("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='delta'")?
            != 0;
        let plain_browse = q.text.is_empty() && q.folder.is_none() && !q.regex;
        let has_changes = delta_exists && self.db.one_i("SELECT EXISTS(SELECT 1 FROM delta)")? != 0;
        let mut blocked = Vec::new();
        let mut added = Vec::new();
        let mut added_total = 0;
        if plain_browse && has_changes {
            let mut stmt=self.db.prepare("SELECT path,name,kind,size,mtime,parent_mtime FROM delta WHERE removed=0 AND path>?1 ORDER BY path LIMIT ?2")?;
            stmt.bind(1, q.cursor.unwrap_or(""))?;
            stmt.number(2, cap as i64 + 1)?;
            while stmt.step()? {
                added.push(row(&stmt)?);
            }
        } else if has_changes {
            let words = self.count / 64 + 1;
            if words > 2_000_000 {
                return Err(err("索引分卷超过当前查询预算"));
            }
            blocked.resize(words as usize, 0_u64);
            let folded = if q.case_sensitive {
                q.text.to_owned()
            } else {
                q.text.to_lowercase()
            };
            let re = q
                .regex
                .then(|| regex::compile(&folded))
                .transpose()
                .map_err(|e| AppError::new("INVALID_ARGUMENT", e))?;
            let matcher = Index::literal_matcher(q.text, q.case_sensitive);
            let mut s = self.db.prepare("SELECT path,name,kind,size,mtime,parent_mtime,coalesce(base_id,0),removed FROM delta ORDER BY path")?;
            while s.step()? {
                let id = s.int(6);
                if id > 0 {
                    let slot = id as usize / 64;
                    let word = blocked
                        .get_mut(slot)
                        .ok_or_else(|| err("增量索引编号无效"))?;
                    *word |= 1_u64 << (id as usize % 64);
                }
                if s.int(7) != 0 || q.folder.is_some_and(|f| f != (s.int(2) != 0)) {
                    continue;
                }
                let name = s.text(1)?;
                let valid = if let Some(re) = &re {
                    if q.case_sensitive {
                        re.is_match(name)
                    } else {
                        re.is_match(&name.to_lowercase())
                    }
                } else {
                    matcher(name)
                };
                if valid {
                    added_total += 1;
                    if added.len() <= cap && q.cursor.is_none_or(|c| s.text(0).is_ok_and(|p| p > c))
                    {
                        added.push(row(&s)?);
                    }
                }
            }
        }
        if plain_browse {
            let sql = if !has_changes {
                "SELECT p.path,o.name,o.kind,o.size,o.mtime,o.parent_mtime FROM paths p JOIN objects o USING(id) WHERE p.path>?1 ORDER BY p.path LIMIT ?2"
            } else {
                "SELECT p.path,o.name,o.kind,o.size,o.mtime,o.parent_mtime FROM paths p JOIN objects o USING(id)
                 WHERE p.path>?1 AND NOT EXISTS(SELECT 1 FROM delta x WHERE x.path=p.path) ORDER BY p.path LIMIT ?2"
            };
            let mut s = self.db.prepare(sql)?;
            s.bind(1, q.cursor.unwrap_or(""))?;
            s.number(2, cap as i64 + 1)?;
            while s.step()? {
                rows.push(row(&s)?);
            }
            return Ok(merge_page(rows, added, cap, self.visible_count()?));
        }
        let folded = q.text.to_lowercase();
        let trigram =
            !q.regex && !q.case_sensitive && folded.chars().count() >= 3 && !folded.contains('\0');
        let compiled = if q.regex {
            Some(
                regex::compile(if q.case_sensitive { q.text } else { &folded })
                    .map_err(|e| AppError::new("INVALID_ARGUMENT", e))?,
            )
        } else {
            None
        };
        let literal = Index::literal_matcher(q.text, q.case_sensitive);
        let matches = |name: &str| match &compiled {
            Some(re) if !q.case_sensitive => re.is_match(&name.to_lowercase()),
            Some(re) => re.is_match(name),
            None => literal(name),
        };
        // Migration assigns ids in path order. Keep only the first page of ids
        // without building paths or reading metadata for the rest.
        let mut after = 0;
        if let Some(cursor) = q.cursor {
            let mut cur = self
                .db
                .prepare("SELECT id FROM paths WHERE path<=?1 ORDER BY path DESC LIMIT 1")?;
            cur.bind(1, cursor)?;
            if cur.step()? {
                after = cur.int(0);
            }
        }
        let mut heap = std::collections::BinaryHeap::with_capacity(cap + 1);
        let mut total = 0_u64;
        let mut take = |id| {
            let bit = id as usize;
            if blocked
                .get(bit / 64)
                .is_some_and(|word| word & (1_u64 << (bit % 64)) != 0)
            {
                return;
            }
            total += 1;
            if id <= after {
                return;
            }
            if heap.len() <= cap {
                heap.push(id);
            } else if heap.peek().is_some_and(|max| id < *max) {
                heap.pop();
                heap.push(id);
            }
        };
        if trigram {
            // A quoted case-folded trigram phrase is already an exact substring
            // match; joining the object table is only needed for a type filter.
            let sql = if q.folder.is_some() {
                "SELECT t.rowid FROM terms t JOIN objects o ON o.id=t.rowid WHERE terms MATCH ?1 AND o.kind=?2"
            } else {
                "SELECT rowid FROM terms WHERE terms MATCH ?1"
            };
            let mut scan = self.db.prepare(sql)?;
            scan.bind(1, &format!("\"{}\"", folded.replace('"', "\"\"")))?;
            if let Some(folder) = q.folder {
                scan.number(2, i64::from(folder))?;
            }
            while scan.step()? {
                take(scan.int(0));
            }
        } else if self.names.is_file() {
            let needle = if q.case_sensitive { q.text } else { &folded };
            scan_names(&self.names, self.count, |id, folder, original, lower| {
                if q.folder.is_some_and(|wanted| wanted != folder) {
                    return Ok(());
                }
                let name = if q.case_sensitive || lower.is_empty() {
                    original
                } else {
                    lower
                };
                let hit = if let Some(re) = &compiled {
                    re.is_match(std::str::from_utf8(name).map_err(|_| err("文件名不是 UTF-8"))?)
                } else {
                    match needle.as_bytes() {
                        [] => true,
                        [a] => name.contains(a),
                        [a, b] => name.windows(2).any(|p| p[0] == *a && p[1] == *b),
                        _ => std::str::from_utf8(name)
                            .map_err(|_| err("文件名不是 UTF-8"))?
                            .contains(needle),
                    }
                };
                if hit {
                    take(id);
                }
                Ok(())
            })?;
        } else {
            let mut scan = self
                .db
                .prepare("SELECT id,name,kind FROM objects ORDER BY id")?;
            while scan.step()? {
                if q.folder.is_none_or(|folder| folder == (scan.int(2) != 0))
                    && matches(scan.text(1)?)
                {
                    take(scan.int(0));
                }
            }
        }
        let ids = heap.into_sorted_vec();
        let mut item = self.db.prepare("SELECT CASE WHEN d.path='' THEN '/'||o.name ELSE d.path||'/'||o.name END,
            o.name,o.kind,o.size,o.mtime,o.parent_mtime FROM objects o JOIN directories d ON d.id=o.parent WHERE o.id=?1")?;
        for id in ids {
            item.number(1, id)?;
            if !item.step()? {
                return Err(err("索引中的结果条目丢失"));
            }
            rows.push(row(&item)?);
            item.reset()?;
        }
        Ok(merge_page(rows, added, cap, total + added_total))
    }
}

pub(crate) fn search_shards<'a>(
    files: impl IntoIterator<Item = &'a Path>,
    q: &Query<'_>,
) -> Result<(Page, i64, bool)> {
    let files: Vec<_> = files.into_iter().collect();
    if files.len() > 1 && files.len() <= 4 && (!q.text.is_empty() || q.folder.is_some()) {
        return std::thread::scope(|scope| {
            let workers: Vec<_> = files
                .iter()
                .map(|file| scope.spawn(move || query_shard(file, q)))
                .collect();
            merge_shards(
                workers
                    .into_iter()
                    .map(|worker| worker.join().map_err(|_| err("查询线程异常"))?),
                q.limit,
            )
        });
    }
    merge_shards(files.into_iter().map(|file| query_shard(file, q)), q.limit)
}

fn query_shard(file: &Path, q: &Query<'_>) -> Result<(Page, i64, bool)> {
    let index = DiskIndex::open(file)?;
    Ok((index.search(q)?, index.at, index.extra))
}

fn merge_shards(
    pages: impl IntoIterator<Item = Result<(Page, i64, bool)>>,
    limit: usize,
) -> Result<(Page, i64, bool)> {
    let cap = limit.min(10_000);
    let mut rows = Vec::new();
    let mut total = 0;
    let mut more = false;
    let mut at = i64::MAX;
    let mut extra = true;
    for page in pages {
        let (result, saved_at, has_extra) = page?;
        at = at.min(saved_at);
        extra &= has_extra;
        total += result.total;
        more |= result.cursor.is_some();
        rows.extend(result.rows);
        if rows.len() > cap {
            more = true;
            rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            rows.truncate(cap);
        }
    }
    rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let cursor = if more {
        rows.last().map(|e| e.path.clone())
    } else {
        None
    };
    Ok((
        Page {
            total,
            rows,
            cursor,
        },
        at,
        extra,
    ))
}

fn merge_page(mut base: Vec<Entry>, changes: Vec<Entry>, cap: usize, total: u64) -> Page {
    base.extend(changes);
    base.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let more = base.len() > cap;
    base.truncate(cap);
    let cursor = if more {
        base.last().map(|e| e.path.clone())
    } else {
        None
    };
    Page {
        total,
        rows: base,
        cursor,
    }
}

fn scan_names(
    path: &Path,
    count: u64,
    mut visit: impl FnMut(i64, bool, &[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let file = std::fs::File::open(path).map_err(io_err)?;
    let mut input = BufReader::with_capacity(1024 * 1024, file);
    let mut magic = [0; 8];
    input.read_exact(&mut magic).map_err(io_err)?;
    if &magic != b"DSKNAME1" {
        return Err(err("名字索引版本不兼容"));
    }
    let mut scratch = Vec::new();
    for id in 1..=count {
        let mut header = [0; 5];
        let got = input.fill_buf().map_err(io_err)?;
        if got.len() >= 5 {
            header.copy_from_slice(&got[..5]);
            input.consume(5);
        } else {
            input.read_exact(&mut header).map_err(io_err)?;
        }
        let len = u16::from_le_bytes([header[0], header[1]]) as usize;
        let folded_len = u16::from_le_bytes([header[2], header[3]]) as usize;
        let total = len + folded_len;
        let data = input.fill_buf().map_err(io_err)?;
        let mut process =
            |data: &[u8]| visit(id as i64, header[4] != 0, &data[..len], &data[len..]);
        if data.len() >= total {
            process(&data[..total])?;
            input.consume(total);
        } else {
            scratch.resize(total, 0);
            input.read_exact(&mut scratch).map_err(io_err)?;
            process(&scratch)?;
        }
    }
    if !input.fill_buf().map_err(io_err)?.is_empty() {
        return Err(err("名字索引条数不匹配"));
    }
    Ok(())
}

fn row(s: &Stmt<'_>) -> Result<Entry> {
    Ok(Entry {
        path: s.text(0)?.into(),
        name: s.text(1)?.into(),
        is_dir: s.int(2) != 0,
        size: s.int(3) as u64,
        mtime: s.int(4),
        parent_mtime: s.int(5),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("diskseek-lab-{}-{label}", std::process::id()));
            crate::platform::security::Security::owner_and_system(true)
                .unwrap()
                .create_new_dir(&path)
                .unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn migrated_queries_match_legacy_totals_pages_and_order() {
        let root = Fixture::new("migrate");
        let base = root.0.join("legacy");
        let mut memory = Index {
            entries: [
                "C:/D",
                "C:/D+/设计稿",
                "C:/D/hello.PNG",
                "C:/D/readme.txt",
                "D:/other/hello.png",
                "D:/other/İstanbul.txt",
                "E:/foo/ΟΣ.ogg",
                "E:/foo/read-me",
            ]
            .into_iter()
            .map(|path| Entry {
                path: path.into(),
                name: path.rsplit('/').next().unwrap().into(),
                is_dir: path == "C:/D",
                size: 7,
                mtime: -3,
                parent_mtime: 4,
            })
            .collect(),
        };
        memory.sort();
        snapshot::save_to(
            &base,
            &memory,
            true,
            &snapshot::Checkpoint::default(),
            Some("a"),
        )
        .unwrap();
        let mut file = base.into_os_string();
        file.push(".a");
        let file = PathBuf::from(file);
        let dest = root.0.join("new");
        let out = import_snapshot(&file, &dest).unwrap();
        assert_eq!(out.count, 8);
        assert!(import_snapshot(&file, &dest).is_err());
        let disk = DiskIndex::open(&out.file).unwrap();
        for (term, sensitive, regex, folder) in [
            ("", false, false, None),
            ("", false, false, Some(true)),
            ("png", false, false, None),
            ("png", true, false, None),
            ("设计", false, false, None),
            ("设计稿", false, false, None),
            ("İst", false, false, None),
            ("oss", false, false, None),
            ("^read", false, true, None),
            ("nt", false, false, None),
            ("\"x\"", false, false, None),
        ] {
            for cursor in [None, Some("C:/D+"), Some("D:/other/hello.png"), Some("Z:/")] {
                for limit in [0, 1, 3, 200] {
                    let disk = disk
                        .search(&Query {
                            text: term,
                            limit,
                            cursor,
                            case_sensitive: sensitive,
                            regex,
                            folder,
                        })
                        .unwrap();
                    let plain = Index::literal_matcher(term, sensitive);
                    let re = regex.then(|| crate::regex::compile(term).unwrap());
                    let (total, rows, next) = memory.search_entries(
                        |entry| {
                            folder.is_none_or(|f| f == entry.is_dir)
                                && match &re {
                                    Some(re) => re.is_match(&entry.name.to_lowercase()),
                                    None => plain(&entry.name),
                                }
                        },
                        limit,
                        cursor,
                        10_000,
                    );
                    assert_eq!((disk.total, disk.cursor), (total as u64, next), "{term}");
                    assert_eq!(
                        disk.rows
                            .iter()
                            .map(|r| super::super::entry_json(r, true).text())
                            .collect::<Vec<_>>(),
                        rows.into_iter()
                            .map(|r| super::super::entry_json(r, true).text())
                            .collect::<Vec<_>>(),
                        "{term}"
                    );
                }
            }
        }
        let corrupt = root.0.join("corrupt");
        let mut bytes = std::fs::read(&file).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&corrupt, bytes).unwrap();
        let failed = root.0.join("failed");
        assert!(import_snapshot(&corrupt, &failed).is_err());
        assert!(DiskIndex::open(&failed.join("index.sqlite")).is_err());
    }

    #[test]
    fn delta_keeps_paging_totals_and_reopens_after_commit() {
        let root = Fixture::new("delta");
        let make = |path: &str| Entry {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            is_dir: false,
            size: 1,
            mtime: 1,
            parent_mtime: 1,
        };
        let out = build_index(&root.0.join("base"), |_, put| {
            put(make("C:/a.png"))?;
            put(make("C:/c.png"))?;
            put(make("C:/z.pdf"))?;
            Ok((1, false))
        })
        .unwrap();
        let reader = DiskIndex::open(&out.file).unwrap();
        let q = |text, cursor| Query {
            text,
            limit: 1,
            cursor,
            case_sensitive: false,
            regex: false,
            folder: None,
        };
        assert_eq!(reader.search(&q("png", None)).unwrap().total, 2);
        update(
            &out.file,
            [make("C:/b.png"), make("C:/m.png")],
            ["C:/a.png".into(), "C:/z.pdf".into()],
        )
        .unwrap();
        let page = reader.search(&q("png", None)).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.rows[0].name, "b.png");
        assert_eq!(page.cursor.as_deref(), Some("C:/b.png"));
        assert_eq!(
            reader
                .search(&q("png", page.cursor.as_deref()))
                .unwrap()
                .rows[0]
                .name,
            "c.png"
        );
        assert_eq!(reader.search(&q("", None)).unwrap().total, 3);
        drop(reader);
        assert_eq!(
            DiskIndex::open(&out.file)
                .unwrap()
                .search(&q(".p", None))
                .unwrap()
                .total,
            3
        );
        let new = compact(&out.file, &root.0.join("compacted")).unwrap();
        assert_eq!(new.count, 3);
        let r = DiskIndex::open(&new.file).unwrap();
        assert_eq!(r.count, 3);
        assert_eq!(r.search(&q("png", None)).unwrap().rows[0].name, "b.png");
    }

    #[test]
    fn shards_merge_totals_and_pagination_after_local_changes() {
        let root = Fixture::new("shards");
        let build = |key: &str| {
            build_index(&root.0.join(key), |_, put| {
                for name in ["a.png", "b.png", "c.png"] {
                    put(Entry {
                        path: format!("{key}:/{name}"),
                        name: name.into(),
                        is_dir: false,
                        size: 1,
                        mtime: 2,
                        parent_mtime: 0,
                    })?;
                }
                Ok((1, false))
            })
            .unwrap()
            .file
        };
        let c = build("C");
        let d = build("D");
        update(&d, [], ["D:/a.png".into()]).unwrap();
        let q = Query {
            text: "png",
            limit: 2,
            cursor: Some("C:/b.png"),
            case_sensitive: false,
            regex: false,
            folder: Some(false),
        };
        let (page, _, _) = search_shards([c.as_path(), d.as_path()], &q).unwrap();
        assert_eq!(page.total, 5);
        assert_eq!(
            page.rows
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            ["C:/c.png", "D:/b.png"]
        );
        let q = Query {
            text: "",
            folder: None,
            cursor: page.cursor.as_deref(),
            ..q
        };
        let (last, _, _) = search_shards([c.as_path(), d.as_path()], &q).unwrap();
        assert_eq!(last.total, 5);
        assert_eq!(last.rows[0].path, "D:/c.png");
        assert!(last.cursor.is_none());
    }

    #[test]
    fn streaming_walk_sorts_and_excludes_output_and_configured_subtrees() {
        let root = Fixture::new("walk");
        std::fs::write(root.0.join("z.txt"), b"z").unwrap();
        std::fs::create_dir(root.0.join("skip")).unwrap();
        std::fs::write(root.0.join("skip/hidden.txt"), b"x").unwrap();
        std::fs::write(root.0.join("a测试.txt"), b"a").unwrap();
        let out = build_walk(
            &root.0.join("new"),
            &[root.0.to_string_lossy().into_owned()],
            &["**/skip/**".into()],
        )
        .unwrap();
        let index = DiskIndex::open(&out.file).unwrap();
        let page = index
            .search(&Query {
                text: "",
                limit: 10,
                cursor: None,
                case_sensitive: false,
                regex: false,
                folder: None,
            })
            .unwrap();
        assert_eq!(
            page.rows
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a测试.txt", "skip", "z.txt"]
        );
    }
}
