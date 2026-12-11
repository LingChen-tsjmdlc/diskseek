#![allow(unused_imports)]
use super::*;
use crate::error::{AppError, Result};
use crate::regex;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};

use libsqlite3_sys::{
    SQLITE_TRANSIENT, sqlite3, sqlite3_bind_blob, sqlite3_bind_int64, sqlite3_bind_text, sqlite3_busy_timeout,
    sqlite3_close, sqlite3_column_blob, sqlite3_column_bytes, sqlite3_column_int64, sqlite3_column_text, sqlite3_errmsg,
    sqlite3_exec, sqlite3_finalize, sqlite3_last_insert_rowid, sqlite3_open_v2,
    sqlite3_prepare_v2, sqlite3_reset, sqlite3_step, sqlite3_stmt,
};

pub(crate) const ROW: i32 = 100;
pub(crate) const DONE: i32 = 101;
pub(crate) const OK: i32 = 0;
pub(crate) const CACHE_KIB: i32 = 48 * 1024;
pub(crate) const READ_CACHE_KIB: i32 = 12 * 1024;

/// 构造磁盘索引错误。
pub(crate) fn err(message: impl Into<String>) -> AppError {
    AppError::new("DISK_INDEX", message)
}
/// 把 IO 错误转成磁盘索引错误。
pub(crate) fn io_err(e: std::io::Error) -> AppError {
    err(e.to_string())
}
/// 把路径或 SQL 转成 C 字符串。
/// # Errors
/// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
pub(crate) fn str_c(value: &str) -> Result<CString> {
    CString::new(value).map_err(|_| err("路径或 SQL 包含无效字符"))
}

pub(crate) struct Db(NonNull<sqlite3>);
impl Drop for Db {
    /// 关闭数据库或释放语句句柄。
    fn drop(&mut self) {
        unsafe {
            sqlite3_close(self.0.as_ptr());
        }
    }
}
impl Db {
    /// 按读写需求打开数据库并设置缓存。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn open(path: &Path, writable: bool) -> Result<Self> {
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
    /// 检查最近一次 SQLite 调用结果。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn check(&self, rc: i32) -> Result<()> {
        if rc == OK {
            return Ok(());
        }
        let text = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0.as_ptr())) }.to_string_lossy();
        Err(err(format!("SQLite {rc}: {text}")))
    }
    /// 执行无需返回行的 SQL。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn exec(&self, sql: &str) -> Result<()> {
        let sql = str_c(sql)?;
        self.check(unsafe {
            sqlite3_exec(
                self.0.as_ptr(),
                sql.as_ptr(),
                None,
                null_mut(),
                null_mut(),
            )
        })
    }
    /// 编译 SQL 得到可复用语句。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn prepare(&self, sql: &str) -> Result<Stmt<'_>> {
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
    /// 执行聚合查询并返回单个整数。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn one_i(&self, sql: &str) -> Result<i64> {
        let mut stmt = self.prepare(sql)?;
        if !stmt.step()? {
            return Err(err("磁盘索引缺少必需数据"));
        }
        Ok(stmt.int(0))
    }
    /// 返回最后插入的行号。
    pub(crate) fn last_id(&self) -> i64 {
        unsafe { sqlite3_last_insert_rowid(self.0.as_ptr()) }
    }
}
pub(crate) struct Stmt<'a> {
    db: &'a Db,
    ptr: NonNull<sqlite3_stmt>,
}
impl Drop for Stmt<'_> {
    /// 关闭数据库或释放语句句柄。
    fn drop(&mut self) {
        unsafe {
            sqlite3_finalize(self.ptr.as_ptr());
        }
    }
}
impl Stmt<'_> {
    /// 把一块文件名数据绑定到 SQLite BLOB。
    pub(crate) fn bind_blob(&mut self, pos: i32, value: &[u8]) -> Result<()> {
        let len = i32::try_from(value.len()).map_err(|_| err("名字索引块过大"))?;
        self.db.check(unsafe {
            sqlite3_bind_blob(self.ptr.as_ptr(), pos, value.as_ptr().cast(), len, SQLITE_TRANSIENT())
        })
    }

    /// 读取当前行的文件名块，借用期间保持语句处于该行。
    pub(crate) fn blob(&self, col: i32) -> Result<&[u8]> {
        let ptr = unsafe { sqlite3_column_blob(self.ptr.as_ptr(), col) };
        if ptr.is_null() { return Err(err("名字索引块为空")); }
        let len = unsafe { sqlite3_column_bytes(self.ptr.as_ptr(), col) } as usize;
        Ok(unsafe { std::slice::from_raw_parts(ptr.cast(), len) })
    }

    /// 绑定文本参数。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn bind(&mut self, pos: i32, value: &str) -> Result<()> {
        let len = i32::try_from(value.len()).map_err(|_| err("字符串过长"))?;
        // SQLITE_TRANSIENT (-1): SQLite copies exactly len bytes before returning.
        self.db.check(unsafe {
            sqlite3_bind_text(self.ptr.as_ptr(), pos, value.as_ptr().cast(), len, SQLITE_TRANSIENT())
        })
    }
    /// 绑定整数参数。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn number(&mut self, pos: i32, value: i64) -> Result<()> {
        self.db
            .check(unsafe { sqlite3_bind_int64(self.ptr.as_ptr(), pos, value) })
    }
    /// 推进语句，返回是否还有行。
    pub(crate) fn step(&mut self) -> Result<bool> {
        match unsafe { sqlite3_step(self.ptr.as_ptr()) } {
            ROW => Ok(true),
            DONE => Ok(false),
            rc => self.db.check(rc).map(|_| false),
        }
    }
    /// 执行语句并确认完成。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn run(&mut self) -> Result<()> {
        if self.step()? {
            return Err(err("SQL 写入意外返回了结果"));
        }
        self.reset()
    }
    /// 重置语句状态。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn reset(&mut self) -> Result<()> {
        self.db.check(unsafe { sqlite3_reset(self.ptr.as_ptr()) })
    }
    /// 读取整数列。
    pub(crate) fn int(&self, col: i32) -> i64 {
        unsafe { sqlite3_column_int64(self.ptr.as_ptr(), col) }
    }
    /// 读取文本列。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn text(&self, col: i32) -> Result<&str> {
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

pub(crate) const SCHEMA: &str = "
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

pub(crate) struct Writer<'a> {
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
    /// 创建按顺序写库的写入器。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn new(db: &'a Db) -> Result<Self> {
        Ok(Self { db, parent_insert: db.prepare("INSERT OR IGNORE INTO directories(path) VALUES(?1)")?,
            parent_find: db.prepare("SELECT id FROM directories WHERE path=?1")?,
            object: db.prepare("INSERT INTO objects(parent,name,kind,size,mtime,parent_mtime) VALUES(?1,?2,?3,?4,?5,?6)")?,
            path: db.prepare("INSERT INTO paths(path,id) VALUES(?1,?2)")?,
            term: db.prepare("INSERT INTO terms(rowid,name) VALUES(?1,?2)")?,
            last_parent: String::new(), last_id: None, count: 0, previous_path: String::new() })
    }
    /// 写入一条有序条目并更新计数。
    /// # Errors
    /// SQLite 调用或参数绑定失败时返回 `DISK_INDEX`。
    pub(crate) fn put(&mut self, e: Entry) -> Result<()> {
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
/// 在新目录中建立磁盘索引并写入名字流。
pub(crate) fn build_index(
    directory: &Path,
    source: impl FnOnce(&Db, &mut dyn FnMut(Entry) -> Result<()>) -> Result<(i64, bool)>,
) -> Result<Import> {
    let file = create_database(directory)?;
    let db = Db::open(&file, true)?;
    db.exec("PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL; BEGIN IMMEDIATE;")?;
    db.exec(SCHEMA)?;
    let mut writer = Writer::new(&db)?;
    let mut names = super::names::NameBlocks::new(&db)?;
    let (at, extra) = source(&db, &mut |entry| {
        names.put(&entry.name, entry.is_dir)?;
        writer.put(entry)
    })?;
    let count = writer.count;
    drop(writer);
    names.flush()?;
    drop(names);
    let mut meta = db.prepare("INSERT INTO metadata VALUES(1,?1,?2,?3)")?;
    meta.number(1, count as i64)?;
    meta.number(2, at)?;
    meta.number(3, i64::from(extra))?;
    meta.run()?;
    drop(meta);
    db.exec("COMMIT;")?;
    Ok(Import { file, count })
}

/// 在仅当前用户可访问的新目录中创建空数据库文件。
pub(crate) fn create_database(directory: &Path) -> Result<PathBuf> {
    crate::data::create_index_dir(directory)
        .map_err(|e| err(format!("目标必须是一个不存在且能限制访问权限的目录：{e}")))?;
    let file = directory.join("index.sqlite");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .map_err(|e| err(e.to_string()))?;
    crate::data::protect_file(&file.to_string_lossy())?;
    Ok(file)
}

