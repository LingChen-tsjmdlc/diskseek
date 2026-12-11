#![allow(unused_imports)]
use super::*;
use crate::error::{AppError, Result};
use crate::regex;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};

pub struct DiskIndex {
    pub(crate) db: Db,
    file: PathBuf,
    name_blocks: bool,
    has_delta: bool,
    pub count: u64,
    pub at: i64,
    pub extra: bool,
}
impl DiskIndex {
    /// 打开磁盘索引并读取元数据。
    /// # Errors
    /// 索引文件不可读或查询事务失败时返回 `DISK_INDEX`。
    pub fn open(file: &Path) -> Result<Self> {
        let db = Db::open(file, false)?;
        let (count, at, extra, name_blocks, has_delta) = {
            let mut meta = db.prepare("SELECT count,at,extra,
                EXISTS(SELECT 1 FROM pragma_table_info('name_blocks') WHERE name='first_entry'),
                EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='delta')
                FROM metadata WHERE version=1")?;
            if !meta.step()? { return Err(err("磁盘索引缺少元数据")); }
            (meta.int(0), meta.int(1), meta.int(2) != 0, meta.int(3) != 0, meta.int(4) != 0)
        };
        let count = u64::try_from(count)
            .map_err(|_| err("磁盘索引数量无效"))?;
        Ok(Self {
            db,
            file: file.to_owned(),
            name_blocks,
            has_delta,
            count,
            at,
            extra,
        })
    }
    /// 返回叠加增量后的可见条目数。
    /// # Errors
    /// 索引文件不可读或查询事务失败时返回 `DISK_INDEX`。
    pub fn visible_count(&self) -> Result<u64> {
        if !self.has_delta {
            return Ok(self.count);
        }
        let diff = self
            .db
            .one_i("SELECT COALESCE(sum((removed=0)-(base_id IS NOT NULL)),0) FROM delta")?;
        self.count
            .checked_add_signed(diff)
            .ok_or_else(|| err("索引对象数量无效"))
    }

    /// 在事务快照内执行一次查询。
    /// # Errors
    /// 索引文件不可读或查询事务失败时返回 `DISK_INDEX`。
    pub fn search(&self, q: &Query<'_>) -> Result<Page> {
        self.search_with_readers(q, 4)
    }

    /// 在事务快照内搜索，按已并行的分卷数限制块读取连接。
    fn search_with_readers(&self, q: &Query<'_>, readers: usize) -> Result<Page> {
        self.db.exec("BEGIN;")?;
        let result = self.search_at_generation(q, readers);
        let end = self.db.exec("ROLLBACK;");
        result.and_then(|page| end.map(|_| page))
    }

    /// 按当前代际执行搜索与分页。
    fn search_at_generation(&self, q: &Query<'_>, readers: usize) -> Result<Page> {
        let trace = search_timing_enabled().then(std::time::Instant::now);
        let cap = q.limit.min(10_000);
        let mut rows = Vec::new();
        let plain_browse = q.text.is_empty() && q.folder.is_none() && !q.regex;
        let has_changes = self.has_delta && self.db.one_i("SELECT EXISTS(SELECT 1 FROM delta)")? != 0;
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
            let count = if has_changes { self.visible_count()? } else { self.count };
            return Ok(merge_page(rows, added, cap, count));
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
        let names_start = trace.map(|_| std::time::Instant::now());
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
        } else if self.name_blocks || self.file.with_file_name("names.bin").is_file() {
            let needle = if q.case_sensitive { q.text } else { &folded };
            // Name blocks store valid UTF-8. A literal UTF-8 needle can be
            // matched directly against the stored bytes, including the folded name.
            let short = (compiled.is_none() && needle.len() >= 2 && needle.chars().count() <= 2)
                .then(|| memchr::memmem::Finder::new(needle.as_bytes()));
            let name_matches = |folder, original: &[u8], lower: &[u8]| {
                if q.folder.is_some_and(|wanted| wanted != folder) {
                    return Ok(false);
                }
                let name = if q.case_sensitive || lower.is_empty() {
                    original
                } else {
                    lower
                };
                let hit = if let Some(re) = &compiled {
                    re.is_match(std::str::from_utf8(name).map_err(|_| err("文件名不是 UTF-8"))?)
                } else {
                    match (needle.as_bytes(), short.as_ref()) {
                        ([], _) => true,
                        ([byte], _) => name.contains(byte),
                        (_, Some(finder)) => finder.find(name).is_some(),
                        (_, None) => std::str::from_utf8(name)
                            .map_err(|_| err("文件名不是 UTF-8"))?
                            .contains(needle),
                    }
                };
                Ok(hit)
            };
            if self.name_blocks {
                let (hits, page) = super::names::search_blocks(
                    &self.db, &self.file, self.count, readers, after, cap + 1, short.as_ref(),
                    |id, folder, original, lower| {
                        let bit = id as usize;
                        if blocked.get(bit / 64).is_some_and(|word| word & (1_u64 << (bit % 64)) != 0) {
                            return Ok(false);
                        }
                        name_matches(folder, original, lower)
                    },
                )?;
                total = hits;
                heap = std::collections::BinaryHeap::from(page);
            } else {
                scan_names(&self.file.with_file_name("names.bin"), self.count, |id, folder, original, lower| {
                    if name_matches(folder, original, lower)? { take(id); }
                    Ok(())
                })?;
            }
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
        let names_end = trace.map(|_| std::time::Instant::now());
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
        if let (Some(started), Some(names_start), Some(names_end)) = (trace, names_start, names_end) {
            eprintln!("disk_query_parts mode={} overlay_us={} names_us={} rows_us={}",
                if trigram { "trigram" } else { "scan" }, (names_start - started).as_micros(),
                (names_end - names_start).as_micros(), names_end.elapsed().as_micros());
        }
        Ok(merge_page(rows, added, cap, total + added_total))
    }
}

pub(crate) fn search_timing_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("DISKSEEK_SEARCH_TIMING").is_some())
}

/// 合并多个分卷索引的查询结果。
pub(crate) fn search_shards<'a>(
    files: impl IntoIterator<Item = &'a Path>,
    q: &Query<'_>,
) -> Result<(Page, i64, bool)> {
    let files: Vec<_> = files.into_iter().collect();
    if files.len() > 1 && files.len() <= 4 && (!q.text.is_empty() || q.folder.is_some()) {
        return std::thread::scope(|scope| {
            let workers: Vec<_> = files
                .iter()
                .map(|file| scope.spawn(move || query_shard(file, q, 1)))
                .collect();
            merge_shards(
                workers
                    .into_iter()
                    .map(|worker| worker.join().map_err(|_| err("查询线程异常"))?),
                q.limit,
            )
        });
    }
    let readers = if files.len() == 1 { 4 } else { 1 };
    merge_shards(files.into_iter().map(|file| query_shard(file, q, readers)), q.limit)
}

/// 查询单个分卷。
fn query_shard(file: &Path, q: &Query<'_>, readers: usize) -> Result<(Page, i64, bool)> {
    let index = DiskIndex::open(file)?;
    Ok((index.search_with_readers(q, readers)?, index.at, index.extra))
}

/// 归并各分卷页并生成总游标。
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

/// 把基础页与增量页合并成一页。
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

/// 顺序扫描名字流并对每条调用回调。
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

