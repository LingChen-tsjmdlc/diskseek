use super::update::{DELTA_LIMIT, DELTA_LIMIT_CODE};
use super::{Db, err, snapshot::Checkpoint, write_checkpoint};
#[cfg(windows)]
use super::{Import, build_index, row};
use crate::error::{AppError, Result};
use std::path::Path;

pub(super) const SCAN_TABLES: &str = "
    CREATE TABLE file_ids(volume TEXT NOT NULL, id INTEGER NOT NULL, path TEXT NOT NULL,
        PRIMARY KEY(volume,id)) WITHOUT ROWID;
    CREATE TABLE unreadable(path TEXT PRIMARY KEY) WITHOUT ROWID;
    CREATE TABLE unreadable_trees(first_path TEXT PRIMARY KEY, end_path TEXT NOT NULL) WITHOUT ROWID;";

// Unreadable directories are not descended, so their descendant ranges are disjoint.
// Looking up the nearest range avoids scanning all unreadable directories for each removal.
const UNREADABLE: &str = "(EXISTS(SELECT 1 FROM mft.unreadable u WHERE u.path=item.path)
    OR coalesce((SELECT item.path < t.end_path FROM mft.unreadable_trees t
        WHERE t.first_path<=item.path ORDER BY t.first_path DESC LIMIT 1),0))";
const REPAIR_CACHE_KIB: i32 = 32 * 1024;
#[cfg(windows)]
const ATTRIBUTE_CONTEXT: &str = "ntfs_attribute_context";
#[cfg(windows)]
const ATTRIBUTE_TABLE: &str = "CREATE TABLE IF NOT EXISTS ntfs_attributes(
    id INTEGER PRIMARY KEY, parent INTEGER NOT NULL, name TEXT NOT NULL, kind INTEGER NOT NULL,
    creation INTEGER NOT NULL, written INTEGER NOT NULL, usn INTEGER NOT NULL, size INTEGER NOT NULL);";
#[cfg(windows)]
const ATTRIBUTE_COLUMNS: &str = "id,parent,name,kind,creation,written,usn,size";

#[cfg(windows)]
pub(super) struct AttributeScan<'a> {
    layout: super::Stmt<'a>,
    old_parent: Option<super::Stmt<'a>>,
    old_attributes: Option<super::Stmt<'a>>,
    remember: super::Stmt<'a>,
    retain: super::Stmt<'a>,
}

#[cfg(windows)]
impl<'a> AttributeScan<'a> {
    fn new(stage: &'a Db, old: Option<&'a Db>) -> Result<Self> {
        Ok(Self {
            layout: stage.prepare("SELECT creation,written,size FROM layout WHERE id=?1 AND usn=?2 AND kind=?3")?,
            old_parent: old.map(|db| db.prepare("SELECT path FROM file_ids WHERE volume=?1 AND id=?2")).transpose()?,
            old_attributes: old.map(|db| db.prepare("SELECT written,size FROM ntfs_attributes
                WHERE id=?1 AND parent=?2 AND name=?3 AND kind=?4 AND creation=?5 AND written=?6 AND usn=?7 AND size=?8")).transpose()?,
            remember: stage.prepare("INSERT OR REPLACE INTO ntfs_attributes VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?,
            retain: stage.prepare("INSERT OR IGNORE INTO retained_attributes VALUES(?1)")?,
        })
    }

    pub(super) fn same_parent(&mut self, volume: &str, id: i64, path: &str) -> Result<bool> {
        let Some(stmt) = &mut self.old_parent else { return Ok(false); };
        stmt.bind(1, volume)?;
        stmt.number(2, id)?;
        let same = stmt.step()? && stmt.text(0)? == path;
        stmt.reset()?;
        Ok(same)
    }

    pub(super) fn layout(&mut self, id: i64, usn: u64, directory: bool) -> Result<Option<crate::platform::mft::FileLayout>> {
        if usn == 0 || usn > i64::MAX as u64 { return Ok(None); }
        self.layout.number(1, id)?;
        self.layout.number(2, usn as i64)?;
        self.layout.number(3, i64::from(directory))?;
        let found = self.layout.step()?.then(|| crate::platform::mft::FileLayout {
            id: id as u64, usn, directory, creation: self.layout.int(0), write_time: self.layout.int(1), size: self.layout.int(2) as u64,
        });
        self.layout.reset()?;
        Ok(found)
    }

    pub(super) fn reuse(&mut self, record: &crate::platform::mft::FileLayout, parent: i64, name: &str)
        -> Result<Option<(u64, i64)>>
    {
        let Some(stmt) = &mut self.old_attributes else { return Ok(None); };
        bind_attributes(stmt, record, parent, name)?;
        let found = stmt.step()?.then(|| (stmt.int(1) as u64, crate::platform::mft::filetime_to_unix(stmt.int(0) as u64)));
        stmt.reset()?;
        if found.is_some() {
            self.retain.number(1, record.id as i64)?;
            self.retain.run()?;
        }
        Ok(found)
    }

    pub(super) fn remember(&mut self, record: &crate::platform::mft::FileLayout, parent: i64, name: &str, size: u64, mtime: i64)
        -> Result<bool>
    {
        if size != record.size || mtime != crate::platform::mft::filetime_to_unix(record.write_time as u64) { return Ok(false); }
        bind_attributes(&mut self.remember, record, parent, name)?;
        self.remember.run()?;
        Ok(true)
    }
}

#[cfg(windows)]
fn bind_attributes(stmt: &mut super::Stmt<'_>, record: &crate::platform::mft::FileLayout, parent: i64, name: &str) -> Result<()> {
    stmt.number(1, record.id as i64)?;
    stmt.number(2, parent)?;
    stmt.bind(3, name)?;
    for (offset, value) in [i64::from(record.directory), record.creation, record.write_time, record.usn as i64, record.size as i64].into_iter().enumerate() {
        stmt.number(offset as i32 + 4, value)?;
    }
    Ok(())
}

#[cfg(windows)]
fn attribute_context(db: &Db, table: &str) -> Result<Option<String>> {
    let mut read = db.prepare(&format!("SELECT value FROM {table} WHERE name='{ATTRIBUTE_CONTEXT}'"))?;
    if read.step()? { Ok(Some(read.text(0)?.to_owned())) } else { Ok(None) }
}

#[cfg(windows)]
fn write_attribute_context(db: &Db, context: &str) -> Result<()> {
    let mut write = db.prepare(&format!("INSERT OR REPLACE INTO progress_marker VALUES('{ATTRIBUTE_CONTEXT}',?1)"))?;
    write.bind(1, context)?;
    write.run()
}

#[cfg(windows)]
/// 把 MFT 扫描结果暂存到独立 SQLite 文件，供按路径比较。
pub(crate) fn scan_mft_for_repair(
    directory: &Path,
    roots: &[String],
    excludes: &[String],
    progress: &super::RebuildProgress<'_>,
    stop: &std::sync::atomic::AtomicBool,
    foreground: Option<&std::sync::atomic::AtomicUsize>,
    previous: &Path,
    volume: &str,
    position: &crate::index::snapshot::JournalPosition,
) -> Result<std::path::PathBuf> {
    use super::build::{MftRepairScan, mft_into, stage_entries};
    use std::sync::atomic::Ordering;
    let file = super::db::create_database(directory)?;
    let db = Db::open(&file, true)?;
    let context = format!("{}\n{}", position.volume_id, position.journal_id);
    let old = Db::open(previous, false)?;
    let old_position = super::update::read_checkpoint(&old)?;
    let old_matches = old_position.as_ref().and_then(|cp| cp.journals.get(volume))
        .is_some_and(|pos| pos.volume_id == position.volume_id && pos.journal_id == position.journal_id)
        && attribute_context(&old, "progress_marker")?.as_deref() == Some(context.as_str());
    let cache_kib = if old_matches { REPAIR_CACHE_KIB - 8 * 1024 } else { REPAIR_CACHE_KIB };
    if old_matches { old.exec("PRAGMA cache_size=-8192;")?; }
    db.exec(&format!("PRAGMA cache_size=-{cache_kib};
        PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL; BEGIN IMMEDIATE;"))?;
    db.exec(SCAN_TABLES)?;
    db.exec("CREATE TABLE progress_marker(name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;")?;
    let timing = std::env::var_os("DISKSEEK_SCAN_TIMING").is_some();
    let layout_enabled = if std::env::var_os("DISKSEEK_DISABLE_NTFS_ATTRIBUTE_REUSE").is_none() {
        progress.progress.set_indeterminate(&format!("{} · 读取文件属性表", progress.label));
        let started = timing.then(std::time::Instant::now);
        db.exec("SAVEPOINT reading_layout;
            CREATE TABLE layout(id INTEGER PRIMARY KEY, usn INTEGER NOT NULL, kind INTEGER NOT NULL,
                creation INTEGER NOT NULL, written INTEGER NOT NULL, size INTEGER NOT NULL);")?;
        let mut batch = db.prepare("INSERT OR REPLACE INTO layout VALUES(?1,?2,?3,?4,?5,?6)")?;
        let mut written = 0_u64;
        let result = crate::platform::mft::stream_file_layout(position, |record| {
            if written % 1024 == 0 {
                super::build::yield_mft_repair(stop, foreground)?;
                progress.progress.set_processed(written);
            }
            for (i, value) in [record.id as i64, record.usn as i64, i64::from(record.directory), record.creation, record.write_time, record.size as i64]
                .into_iter().enumerate()
            {
                batch.number(i as i32 + 1, value)?;
            }
            batch.run()?;
            written += 1;
            Ok(())
        });
        drop(batch);
        match result {
            Ok(()) if written != 0 => {
                db.exec("RELEASE reading_layout; CREATE TABLE retained_attributes(id INTEGER PRIMARY KEY);")?;
                db.exec(ATTRIBUTE_TABLE)?;
                write_attribute_context(&db, &context)?;
                if let Some(started) = started {
                    eprintln!("mft_attribute_layout volume={volume} ms={} entries={written} prior_identity={old_matches}", started.elapsed().as_millis());
                }
                true
            }
            other => {
                if stop.load(Ordering::Acquire) { return Err(err("后台已停止")); }
                db.exec("ROLLBACK TO reading_layout; RELEASE reading_layout;")?;
                if timing { eprintln!("mft_attribute_layout_fallback volume={volume} reason={}", other.err().map_or("属性表为空".into(), |e| e.message)); }
                false
            }
        }
    } else { false };
    {
        let mut exact = db.prepare("INSERT OR IGNORE INTO unreadable VALUES(?1)")?;
        let mut tree = db.prepare("INSERT OR IGNORE INTO unreadable_trees VALUES(?1,?2)")?;
        let mut unavailable = |path: &str, directory: bool| {
            exact.bind(1, path)?;
            exact.run()?;
            if directory {
                tree.bind(1, &format!("{path}/"))?;
                tree.bind(2, &format!("{path}0"))?;
                tree.run()?;
            }
            Ok(())
        };
        let attributes = layout_enabled.then(|| AttributeScan::new(&db, old_matches.then_some(&old))).transpose()?;
        stage_entries(&db, Some(progress), |put| {
            mft_into(&db, roots, excludes, put, Some(progress), Some(MftRepairScan { unavailable: &mut unavailable, stop, foreground, attributes }))
        })?;
    }
    if layout_enabled { db.exec("DROP TABLE layout;")?; }
    db.exec("COMMIT;")?;
    Ok(file)
}

fn attach_scan(db: &Db, scan: &Path) -> Result<()> {
    let mut attach = db.prepare("ATTACH DATABASE ?1 AS mft")?;
    attach.bind(1, scan.to_str().ok_or_else(|| err("MFT 扫描文件路径不是 UTF-8"))?)?;
    attach.run()?;
    db.exec("PRAGMA mft.cache_size=-8192; PRAGMA mft.mmap_size=0; PRAGMA temp.cache_size=-8192;")
}

/// 将文件差异、目录编号和可重放断点写入同一个 WAL 事务。
pub(crate) fn apply_mft_diff(
    file: &Path, scan: &Path, checkpoint: &Checkpoint, extra: bool,
    check_journal: impl FnOnce() -> Result<()>,
) -> Result<u64> {
    let db = Db::open(file, true)?;
    attach_scan(&db, scan)?;
    db.exec(&format!("PRAGMA main.cache_size=-{REPAIR_CACHE_KIB};
        PRAGMA main.journal_mode=WAL; PRAGMA main.synchronous=FULL; BEGIN IMMEDIATE;
        CREATE TEMP TABLE patch(path TEXT PRIMARY KEY, base_id INTEGER, name TEXT NOT NULL, kind INTEGER NOT NULL,
            size INTEGER NOT NULL, mtime INTEGER NOT NULL, parent_mtime INTEGER NOT NULL,
            removed INTEGER NOT NULL, omit INTEGER NOT NULL) WITHOUT ROWID;"))?;

    // A patch can remove at most DELTA_LIMIT existing overlays, so a larger patch
    // can always be folded directly into a new base without touching the live one.
    let patch_limit = DELTA_LIMIT * 2 + 1;
    let parent_is_current = if extra { " AND coalesce(d.parent_mtime,o.parent_mtime)=s.parent_mtime" } else { "" };
    let parent_is_base = if extra { " AND o.parent_mtime=s.parent_mtime" } else { "" };
    db.exec(&format!("INSERT INTO patch
        SELECT s.path,p.id,s.name,s.kind,s.size,s.mtime,s.parent_mtime,0,
               coalesce(o.name=s.name AND o.kind=s.kind AND o.size=s.size AND o.mtime=s.mtime{parent_is_base},0)
        FROM mft.stage s
        LEFT JOIN main.paths p ON p.path=s.path
        LEFT JOIN main.objects o ON o.id=p.id
        LEFT JOIN main.delta d ON d.path=s.path
        WHERE NOT coalesce(coalesce(d.removed,0)=0 AND coalesce(d.name,o.name)=s.name
            AND coalesce(d.kind,o.kind)=s.kind AND coalesce(d.size,o.size)=s.size
            AND coalesce(d.mtime,o.mtime)=s.mtime{parent_is_current},0)
        LIMIT {patch_limit};"))?;
    let remaining = patch_limit - db.one_i("SELECT count(*) FROM patch")?;
    db.exec(&format!("INSERT INTO patch
        SELECT item.path,item.id,'',0,0,0,0,1,0 FROM main.paths item
        WHERE NOT EXISTS(SELECT 1 FROM mft.stage s WHERE s.path=item.path)
          AND NOT EXISTS(SELECT 1 FROM main.delta d WHERE d.path=item.path AND d.removed=1)
          AND NOT {UNREADABLE}
        LIMIT {remaining};"))?;
    let remaining = patch_limit - db.one_i("SELECT count(*) FROM patch")?;
    db.exec(&format!("INSERT INTO patch
        SELECT item.path,NULL,'',0,0,0,0,1,1 FROM main.delta item
        WHERE item.base_id IS NULL
          AND NOT EXISTS(SELECT 1 FROM mft.stage s WHERE s.path=item.path)
          AND NOT {UNREADABLE}
        LIMIT {remaining};"))?;
    let changed = db.one_i("SELECT count(*) FROM patch")?;
    let projected = db.one_i("SELECT (SELECT count(*) FROM main.delta) + coalesce(sum(
        (patch.omit=0) - EXISTS(SELECT 1 FROM main.delta d WHERE d.path=patch.path)),0) FROM patch")?;
    if changed == patch_limit || projected > DELTA_LIMIT {
        return Err(AppError::new(DELTA_LIMIT_CODE, "MFT 差异需要合并入 SQLite 基础索引"));
    }

    db.exec(&format!("DELETE FROM main.delta WHERE path IN (SELECT path FROM patch WHERE omit=1);
        INSERT INTO main.delta SELECT path,base_id,name,kind,size,mtime,parent_mtime,removed FROM patch WHERE omit=0
        ON CONFLICT(path) DO UPDATE SET name=excluded.name,kind=excluded.kind,size=excluded.size,
            mtime=excluded.mtime,parent_mtime=excluded.parent_mtime,removed=excluded.removed;
        DELETE FROM main.file_ids AS item
        WHERE NOT EXISTS(SELECT 1 FROM mft.file_ids s WHERE s.volume=item.volume AND s.id=item.id)
          AND NOT {UNREADABLE};
        INSERT INTO main.file_ids SELECT s.volume,s.id,s.path FROM mft.file_ids s
        WHERE NOT EXISTS(SELECT 1 FROM main.file_ids f WHERE f.volume=s.volume AND f.id=s.id AND f.path=s.path)
        ON CONFLICT(volume,id) DO UPDATE SET path=excluded.path;"))?;
    #[cfg(windows)]
    sync_attribute_proofs(&db)?;
    check_journal()?;
    if extra { db.exec("UPDATE metadata SET extra=1 WHERE version=1 AND extra=0;")?; }
    write_checkpoint(&db, checkpoint)?;
    db.exec("COMMIT;")?;
    Ok(changed as u64)
}

#[cfg(windows)]
fn sync_attribute_proofs(db: &Db) -> Result<()> {
    if db.one_i("SELECT EXISTS(SELECT 1 FROM mft.sqlite_master WHERE name='ntfs_attributes')")? == 0 {
        return Ok(());
    }
    let Some(context) = attribute_context(db, "mft.progress_marker")? else { return Ok(()); };
    db.exec(ATTRIBUTE_TABLE)?;
    if attribute_context(db, "main.progress_marker")?.as_deref() != Some(context.as_str()) {
        db.exec("DELETE FROM main.ntfs_attributes;")?;
    }
    db.exec(&format!("DELETE FROM main.ntfs_attributes AS cached
        WHERE NOT EXISTS(SELECT 1 FROM mft.retained_attributes r WHERE r.id=cached.id)
            AND NOT EXISTS(SELECT 1 FROM mft.ntfs_attributes v WHERE v.id=cached.id);
        INSERT OR REPLACE INTO main.ntfs_attributes SELECT {ATTRIBUTE_COLUMNS} FROM mft.ntfs_attributes v
        WHERE NOT EXISTS(SELECT 1 FROM main.ntfs_attributes c WHERE c.id=v.id AND c.parent=v.parent
            AND c.name=v.name AND c.kind=v.kind AND c.creation=v.creation AND c.written=v.written
            AND c.usn=v.usn AND c.size=v.size);"))?;
    write_attribute_context(db, &context)
}

#[cfg(windows)]
fn copy_attribute_rows(source: &Db, target: &Db, context: &str, sql: &str) -> Result<()> {
    target.exec(ATTRIBUTE_TABLE)?;
    let mut read = source.prepare(sql)?;
    let mut write = target.prepare("INSERT INTO ntfs_attributes VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?;
    while read.step()? {
        for column in [0, 1, 3, 4, 5, 6, 7] { write.number(column + 1, read.int(column))?; }
        write.bind(3, read.text(2)?)?;
        write.run()?;
    }
    write_attribute_context(target, context)
}

#[cfg(windows)]
pub(super) fn copy_attribute_proofs(source: &Db, target: &Db) -> Result<()> {
    if source.one_i("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='ntfs_attributes')")? != 0
        && let Some(context) = attribute_context(source, "main.progress_marker")?
    {
        copy_attribute_rows(source, target, &context, &format!("SELECT {ATTRIBUTE_COLUMNS} FROM main.ntfs_attributes ORDER BY id"))?;
    }
    Ok(())
}

/// 差异超过增量表预算时，由已读出的 MFT 快照直接生成索引，保留未能核对的旧条目。
#[cfg(windows)]
pub(crate) fn fold_mft_scan(file: &Path, scan: &Path, target: &Path, extra: bool) -> Result<Import> {
    let old = super::DiskIndex::open(file)?;
    attach_scan(&old.db, scan)?;
    old.db.exec("BEGIN;")?;
    let entries = format!("SELECT path,name,kind,size,mtime,parent_mtime FROM mft.stage
        UNION ALL SELECT item.path,o.name,o.kind,o.size,o.mtime,o.parent_mtime
        FROM main.paths item JOIN main.objects o USING(id)
        WHERE {UNREADABLE} AND NOT EXISTS(SELECT 1 FROM main.delta d WHERE d.path=item.path)
            AND NOT EXISTS(SELECT 1 FROM mft.stage s WHERE s.path=item.path)
        UNION ALL SELECT item.path,item.name,item.kind,item.size,item.mtime,item.parent_mtime
        FROM main.delta item WHERE item.removed=0 AND {UNREADABLE}
            AND NOT EXISTS(SELECT 1 FROM mft.stage s WHERE s.path=item.path)
        ORDER BY 1");
    let ids = format!("SELECT volume,id,path FROM mft.file_ids UNION ALL
        SELECT volume,id,path FROM main.file_ids item WHERE {UNREADABLE}
        AND NOT EXISTS(SELECT 1 FROM mft.file_ids s WHERE s.volume=item.volume AND s.id=item.id)");
    build_index(target, |db, put| {
        super::update::copy_file_ids(&old.db, db, &ids)?;
        if old.db.one_i("SELECT EXISTS(SELECT 1 FROM mft.sqlite_master WHERE name='ntfs_attributes')")? != 0
            && let Some(context) = attribute_context(&old.db, "mft.progress_marker")?
        {
            let mut proof_rows = format!("SELECT {ATTRIBUTE_COLUMNS} FROM mft.ntfs_attributes");
            if old.db.one_i("SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE name='ntfs_attributes')")? != 0
                && attribute_context(&old.db, "main.progress_marker")?.as_deref() == Some(context.as_str())
            {
                proof_rows.push_str(&format!(" UNION ALL SELECT {ATTRIBUTE_COLUMNS} FROM main.ntfs_attributes old
                    WHERE EXISTS(SELECT 1 FROM mft.retained_attributes r WHERE r.id=old.id)
                    AND NOT EXISTS(SELECT 1 FROM mft.ntfs_attributes v WHERE v.id=old.id) ORDER BY 1"));
            }
            copy_attribute_rows(&old.db, db, &context, &proof_rows)?;
        }
        let mut stmt = old.db.prepare(&entries)?;
        while stmt.step()? { put(row(&stmt)?)?; }
        Ok((crate::serve::now(), extra))
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::platform::mft::FileLayout;

    #[test]
    fn reuse_requires_same_identity_name_and_current_layout_attributes() {
        let fixture = super::super::tests::Fixture::new("ntfs-attribute-proof");
        let file = super::super::db::create_database(&fixture.0.join("scan")).unwrap();
        let old_file = super::super::db::create_database(&fixture.0.join("prior")).unwrap();
        let stage = Db::open(&file, true).unwrap();
        let old = Db::open(&old_file, true).unwrap();
        stage.exec("CREATE TABLE layout(id INTEGER PRIMARY KEY,usn,kind,creation,written,size);
            CREATE TABLE retained_attributes(id INTEGER PRIMARY KEY);").unwrap();
        stage.exec(ATTRIBUTE_TABLE).unwrap();
        old.exec(SCAN_TABLES).unwrap();
        old.exec(ATTRIBUTE_TABLE).unwrap();
        let written = 116_444_736_000_000_123_i64;
        old.exec(&format!("INSERT INTO file_ids VALUES('C',23,'C:/original');
            INSERT INTO ntfs_attributes VALUES(12,23,'data.bin',0,100,{written},85,10);")).unwrap();
        let mut file = FileLayout { id: 12, directory: false, creation: 100, write_time: written, usn: 85, size: 10 };
        let mut scan = AttributeScan::new(&stage, Some(&old)).unwrap();
        assert!(scan.same_parent("C", 23, "C:/original").unwrap());
        assert!(!scan.same_parent("C", 23, "C:/renamed").unwrap());
        assert_eq!(scan.reuse(&file, 23, "data.bin").unwrap(), Some((10, 0)));
        assert_eq!(scan.reuse(&file, 23, "other.bin").unwrap(), None);
        file.size = 11;
        assert_eq!(scan.reuse(&file, 23, "data.bin").unwrap(), None);
        file.size = 10;
        file.write_time += 1;
        assert_eq!(scan.reuse(&file, 23, "data.bin").unwrap(), None);
        file.write_time = written;
        file.id = (1 << 48) | 12;
        assert_eq!(scan.reuse(&file, 23, "data.bin").unwrap(), None);
        file.id = 12;
        file.creation += 1;
        assert_eq!(scan.reuse(&file, 23, "data.bin").unwrap(), None);
        file.creation = 100;
        file.usn = 86;
        assert_eq!(scan.reuse(&file, 23, "data.bin").unwrap(), None);
        assert_eq!(stage.one_i("SELECT count(*) FROM retained_attributes").unwrap(), 1);
    }
}
