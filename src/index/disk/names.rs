use super::{Db, Stmt, err};
use crate::error::Result;
use std::path::Path;

const BLOCK_SIZE: usize = 1024 * 1024;

pub(super) struct NameBlocks<'db> {
    insert: Stmt<'db>,
    bytes: Vec<u8>,
    first_entry: i64,
    next_entry: i64,
}

impl<'db> NameBlocks<'db> {
    /// 创建顺序存放文件名的 SQLite 表。
    pub(super) fn new(db: &'db Db) -> Result<Self> {
        db.exec("CREATE TABLE name_blocks(id INTEGER PRIMARY KEY, first_entry INTEGER NOT NULL, data BLOB NOT NULL);")?;
        Ok(Self {
            insert: db.prepare("INSERT INTO name_blocks(first_entry,data) VALUES(?1,?2)")?,
            bytes: Vec::with_capacity(BLOCK_SIZE),
            first_entry: 1,
            next_entry: 1,
        })
    }

    /// 追加一个文件名，完整记录保留在同一块内。
    pub(super) fn put(&mut self, name: &str, folder: bool) -> Result<()> {
        let lower = if name.is_ascii() && !name.bytes().any(|b| b.is_ascii_uppercase()) {
            String::new()
        } else {
            name.to_lowercase()
        };
        let lower = if lower == name { "" } else { lower.as_str() };
        let original_len = u16::try_from(name.len()).map_err(|_| err("文件名过长"))?;
        let lower_len = u16::try_from(lower.len()).map_err(|_| err("文件名过长"))?;
        if self.bytes.len() + 5 + name.len() + lower.len() > BLOCK_SIZE {
            self.flush()?;
        }
        self.bytes.extend_from_slice(&original_len.to_le_bytes());
        self.bytes.extend_from_slice(&lower_len.to_le_bytes());
        self.bytes.push(u8::from(folder));
        self.bytes.extend_from_slice(name.as_bytes());
        self.bytes.extend_from_slice(lower.as_bytes());
        self.next_entry += 1;
        Ok(())
    }

    /// 提交当前积累的数据块。
    pub(super) fn flush(&mut self) -> Result<()> {
        if !self.bytes.is_empty() {
            self.insert.number(1, self.first_entry)?;
            self.insert.bind_blob(2, &self.bytes)?;
            self.insert.run()?;
            self.bytes.clear();
            self.first_entry = self.next_entry;
        }
        Ok(())
    }
}

/// 判断数据库是否已经保存了文件名块。
#[cfg(windows)]
pub(super) fn has_blocks(db: &Db) -> Result<bool> {
    Ok(db.one_i("SELECT EXISTS(SELECT 1 FROM pragma_table_info('name_blocks') WHERE name='first_entry')")? != 0)
}

struct BlockMatches {
    scanned: u64,
    total: u64,
    page: Vec<i64>,
}

/// 在固定数量的连接上扫描文件名块，汇总总数并保留按路径排序的这一页。
pub(super) fn search_blocks(
    db: &Db,
    file: &Path,
    count: u64,
    readers: usize,
    after: i64,
    limit: usize,
    short: Option<&memchr::memmem::Finder<'_>>,
    filter: impl Fn(i64, bool, &[u8], &[u8]) -> Result<bool> + Sync,
) -> Result<(u64, Vec<i64>)> {
    let blocks = db.one_i("SELECT COALESCE(max(id),0) FROM name_blocks")?;
    let readers = readers.min(std::thread::available_parallelism().map_or(1, usize::from)) as i64;
    let segments = if readers <= 1 || blocks < 8 {
        vec![scan_range(db, 1..=blocks, count, after, limit, short, &filter)?]
    } else {
        std::thread::scope(|scope| {
            let filter = &filter;
            let scans: Vec<_> = (0..readers).map(|i| {
                let range = blocks * i / readers + 1..=blocks * (i + 1) / readers;
                scope.spawn(move || {
                    scan_range(&Db::open(file, false)?, range, count, after, limit, short, filter)
                })
            }).collect();
            scans.into_iter().map(|scan| scan.join().map_err(|_| err("名字索引读取线程失败"))?).collect::<Result<Vec<_>>>()
        })?
    };
    if segments.iter().map(|part| part.scanned).sum::<u64>() != count {
        return Err(err("名字索引条数不匹配"));
    }
    let total = segments.iter().map(|part| part.total).sum();
    let page = segments.into_iter().flat_map(|part| part.page).take(limit).collect();
    Ok((total, page))
}

/// 按块顺序扫描一个范围并保留游标后的首批匹配项。
fn scan_range(
    db: &Db,
    range: std::ops::RangeInclusive<i64>,
    count: u64,
    after: i64,
    limit: usize,
    short: Option<&memchr::memmem::Finder<'_>>,
    filter: &impl Fn(i64, bool, &[u8], &[u8]) -> Result<bool>,
) -> Result<BlockMatches> {
    let sql = if short.is_some() {
        "SELECT b.first_entry,b.data,coalesce((SELECT next.first_entry FROM name_blocks next
            WHERE next.id>b.id ORDER BY next.id LIMIT 1),?3)
         FROM name_blocks b WHERE b.id BETWEEN ?1 AND ?2 ORDER BY b.id"
    } else {
        "SELECT first_entry,data FROM name_blocks WHERE id BETWEEN ?1 AND ?2 ORDER BY id"
    };
    let mut blocks = db.prepare(sql)?;
    blocks.number(1, *range.start())?;
    blocks.number(2, *range.end())?;
    let end_id = i64::try_from(count + 1).map_err(|_| err("名字索引条数不匹配"))?;
    if short.is_some() {
        blocks.number(3, end_id)?;
    }
    let mut result = BlockMatches { scanned: 0, total: 0, page: Vec::new() };
    while blocks.step()? {
        let first_id = blocks.int(0);
        let block = blocks.blob(1)?;
        if let Some(finder) = short {
            // Block starts encode how many entries a wholly unmatched block owns.
            let next_id = blocks.int(2);
            if first_id < 1 || next_id <= first_id || next_id > end_id {
                return Err(err("名字索引条数不匹配"));
            }
            let count = (next_id - first_id) as u64;
            let Some(mut candidate) = finder.find(block) else {
                result.scanned += count;
                continue;
            };
            let before = result.scanned;
            scan_block(block, first_id, after, limit, &mut result, |id, folder, name, lower, start, end| {
                // Advance across runs of names, then confirm the chosen spelling
                // and its boundaries with the full name filter.
                if candidate < start {
                    candidate = finder.find(&block[start..]).map_or(block.len(), |offset| start + offset);
                }
                if candidate < end { filter(id, folder, name, lower) } else { Ok(false) }
            })?;
            if result.scanned - before != count {
                return Err(err("名字索引条数不匹配"));
            }
        } else {
            scan_block(block, first_id, after, limit, &mut result,
                |id, folder, name, lower, _, _| filter(id, folder, name, lower))?;
        }
    }
    Ok(result)
}

/// 解码块内条目的边界，并用选定的匹配算法累积结果。
fn scan_block(
    block: &[u8],
    mut id: i64,
    after: i64,
    limit: usize,
    result: &mut BlockMatches,
    mut filter: impl FnMut(i64, bool, &[u8], &[u8], usize, usize) -> Result<bool>,
) -> Result<()> {
    let mut bytes = block;
    while !bytes.is_empty() {
        let Some((header, rest)) = bytes.split_first_chunk::<5>() else { return Err(err("名字索引块被截断")) };
        let name_len = u16::from_le_bytes([header[0], header[1]]) as usize;
        let lower_len = u16::from_le_bytes([header[2], header[3]]) as usize;
        let Some((name, rest)) = rest.split_at_checked(name_len) else { return Err(err("文件名被截断")) };
        let Some((lower, rest)) = rest.split_at_checked(lower_len) else { return Err(err("文件名被截断")) };
        let start = block.len() - bytes.len() + header.len();
        let end = block.len() - rest.len();
        if filter(id, header[4] != 0, name, lower, start, end)? {
            result.total += 1;
            if id > after && result.page.len() < limit { result.page.push(id); }
        }
        result.scanned += 1;
        id += 1;
        bytes = rest;
    }
    Ok(())
}

/// 在一个事务内把旧索引的文件名加速数据迁入 SQLite。
#[cfg(windows)]
pub(crate) fn upgrade_names(file: &Path, progress: &crate::progress::Progress) -> Result<()> {
    if !has_blocks(&Db::open(file, false)?)? {
        let db = Db::open(file, true)?;
        db.exec("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;")?;
        db.exec("DROP TABLE IF EXISTS name_blocks;")?;
        let mut blocks = NameBlocks::new(&db)?;
        let mut objects = db.prepare("SELECT name,kind FROM objects ORDER BY id")?;
        let mut processed = 0;
        while objects.step()? {
            blocks.put(objects.text(0)?, objects.int(1) != 0)?;
            processed += 1;
            if processed == 1 || processed % 1024 == 0 {
                progress.set_processed(processed);
            }
        }
        progress.set_processed(processed);
        blocks.flush()?;
        drop(objects);
        drop(blocks);
        db.exec("COMMIT;")?;
    }
    Ok(())
}
