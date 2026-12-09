use crate::error::{AppError, Result};
use crate::index::{Entry, Index};
use crate::json::{self, Json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"DSKSNAP1";
pub const VERSION: u32 = 3;
const EXTRA_FIELDS: u8 = 1;
const MAX_METADATA: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalPosition {
    pub volume_id: String,
    pub journal_id: u64,
    pub next: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Checkpoint {
    pub roots: Vec<String>,
    pub excludes: Vec<String>,
    pub mft_first: bool,
    pub watermark: u64,
    pub journals: BTreeMap<String, JournalPosition>,
}

impl Checkpoint {
    /// 按配置生成初始断点。
    pub fn for_config(cfg: &crate::config::Config, watermark: u64) -> Self {
        Self { roots: cfg.roots.clone(), excludes: cfg.excludes.clone(), mft_first: cfg.mft_first,
            watermark, journals: BTreeMap::new() }
    }

    /// 判断断点是否仍适用于当前配置。
    pub fn matches(&self, cfg: &crate::config::Config) -> bool {
        self.roots == cfg.roots && self.excludes == cfg.excludes && self.mft_first == cfg.mft_first
    }

    /// 把索引编码成快照字节。
    pub(crate) fn encode(&self) -> String {
        let strings = |v: &[String]| Json::A(v.iter().cloned().map(Json::S).collect());
        Json::O(vec![
            ("roots".into(), strings(&self.roots)), ("excludes".into(), strings(&self.excludes)),
            ("mft_first".into(), Json::B(self.mft_first)), ("watermark".into(), Json::U(self.watermark)),
            ("journals".into(), Json::O(self.journals.iter().map(|(drive, p)| {
                (drive.clone(), Json::A(vec![Json::S(p.volume_id.clone()), Json::U(p.journal_id), Json::U(p.next)]))
            }).collect())),
        ]).text()
    }

    /// 解析快照头部与条目。
    pub(crate) fn decode(data: &[u8]) -> Option<Self> {
        let v = json::parse(std::str::from_utf8(data).ok()?).ok()?;
        let strings = |key| match v.get(key)? {
            Json::A(xs) => xs.iter().map(|x| x.as_str().map(str::to_owned)).collect(),
            _ => None,
        };
        /// 读取无符号整数。
        fn unsigned(v: &Json) -> Option<u64> {
            match v { Json::U(n) => Some(*n), Json::I(n) => u64::try_from(*n).ok(), _ => None }
        }
        let Json::O(positions) = v.get("journals")? else { return None; };
        let mut journals = BTreeMap::new();
        for (drive, p) in positions {
            let Json::A(parts) = p else { return None; };
            let [volume_id, journal_id, next] = parts.as_slice() else { return None; };
            if journals.insert(drive.clone(), JournalPosition { volume_id: volume_id.as_str()?.into(),
                journal_id: unsigned(journal_id)?, next: unsigned(next)? }).is_some() { return None; }
        }
        Some(Self { roots: strings("roots")?, excludes: strings("excludes")?,
            mft_first: v.get("mft_first")?.as_bool()?, watermark: unsigned(v.get("watermark")?)?, journals })
    }
}

pub struct Loaded {
    pub index: Index,
    pub at: i64,
    pub extra_fields: bool,
    pub checkpoint: Option<Checkpoint>,
    slot: &'static str,
}

impl Loaded {
    /// 给出下一个 A/B 槽位。
    pub fn next_slot(&self) -> &'static str { if self.slot == "a" { "b" } else { "a" } }
}

/// 计算快照校验和。
fn checksum(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 构造快照损坏错误。
fn corrupt(why: &str) -> AppError {
    AppError::new("SNAPSHOT_CORRUPT", why)
}

/// 返回指定槽位的文件路径。
pub(crate) fn slot(base: &Path, which: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(".");
    os.push(which);
    PathBuf::from(os)
}

/// 把索引编码成快照字节。
fn encode(index: &Index, extra_fields: bool, checkpoint: &Checkpoint) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_le_bytes());
    buf.extend_from_slice(&(index.entries.len() as u64).to_le_bytes());
    buf.push(if extra_fields { EXTRA_FIELDS } else { 0 });
    let metadata = checkpoint.encode();
    if metadata.len() > MAX_METADATA { return Err(corrupt("快照附加信息过大")); }
    buf.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
    buf.extend_from_slice(metadata.as_bytes());
    for e in &index.entries {
        let p = e.path.as_bytes();
        buf.extend_from_slice(&(p.len() as u32).to_le_bytes());
        buf.extend_from_slice(p);
        buf.push(if e.is_dir { 1 } else { 0 });
        buf.extend_from_slice(&e.size.to_le_bytes());
        buf.extend_from_slice(&e.mtime.to_le_bytes());
        if extra_fields { buf.extend_from_slice(&e.parent_mtime.to_le_bytes()); }
    }
    let sum = checksum(&buf);
    buf.extend_from_slice(&sum.to_le_bytes());
    Ok(buf)
}

/// 解析快照头部与条目。
fn decode(data: &[u8]) -> Result<(Index, bool, Option<Checkpoint>)> {
    if data.len() < 28 {
        return Err(corrupt("快照文件太短"));
    }
    let body_end = data.len() - 8;
    if &data[..8] != &MAGIC[..] {
        return Err(corrupt("不是本项目的快照文件"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    let (pos, extra_fields) = match version {
        1 => (20, true),
        2 | VERSION if body_end > 20 && data[20] & !EXTRA_FIELDS == 0 => (21, data[20] != 0),
        _ => return Err(corrupt("快照格式版本不兼容，需要全量重建")),
    };
    let stored = u64::from_le_bytes(data[body_end..].try_into().unwrap());
    let body = &data[..body_end];
    let verify = || checksum(body) == stored;
    let parse = || decode_body(body, pos, version, extra_fields);
    // 保持旧格式和校验规则不变；大快照让校验与条目解码并行。
    let (valid, decoded) = if body.len() >= 32 * 1024 * 1024 {
        std::thread::scope(|scope| {
            let verified = std::thread::Builder::new().spawn_scoped(scope, verify);
            let decoded = parse();
            (verified.map_or_else(|_| verify(), |t| t.join().unwrap_or(false)), decoded)
        })
    } else {
        (verify(), parse())
    };
    if !valid { return Err(corrupt("校验和不匹配，快照可能被外部改动")); }
    decoded
}

/// 解析快照条目主体。
fn decode_body(data: &[u8], mut pos: usize, version: u32, extra_fields: bool)
    -> Result<(Index, bool, Option<Checkpoint>)> {
    let body_end = data.len();
    let checkpoint = if version == VERSION {
        if body_end - pos < 4 { return Err(corrupt("快照附加信息被截断")); }
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if len > MAX_METADATA || len > body_end - pos { return Err(corrupt("快照附加信息长度无效")); }
        let value = Checkpoint::decode(&data[pos..pos + len]).ok_or_else(|| corrupt("快照附加信息无效"))?;
        pos += len;
        Some(value)
    } else { None };
    let count = u64::from_le_bytes(data[12..20].try_into().unwrap());
    let fixed = if extra_fields { 25 } else { 17 };
    if count > ((body_end - pos) / (4 + fixed)) as u64 { return Err(corrupt("条目数量超出文件大小")); }
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if pos + 4 > body_end { return Err(corrupt("条目被截断")); }
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if len > (body_end - pos).saturating_sub(fixed) || body_end - pos < fixed {
            return Err(corrupt("条目被截断"));
        }
        let path = String::from_utf8(data[pos..pos + len].to_vec())
            .map_err(|_| corrupt("路径不是有效 UTF-8"))?;
        pos += len;
        let is_dir = data[pos] == 1;
        pos += 1;
        let size = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let mtime = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let parent_mtime = if extra_fields {
            let value = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
            pos += 8;
            value
        } else { 0 };
        let name = path.rsplit(['/', '\\']).next().unwrap_or("").to_owned();
        entries.push(Entry { path, name, is_dir, size, mtime, parent_mtime });
    }
    if pos != body_end { return Err(corrupt("快照末尾有多余数据")); }
    super::dedup_sorted(&mut entries);
    Ok((Index { entries }, extra_fields, checkpoint))
}

/// 按 A/B 槽位保存索引。
/// # Errors
/// 快照损坏、版本不兼容或校验失败时返回错误。
pub fn save(base: &Path, index: &Index, extra_fields: bool, checkpoint: &Checkpoint) -> Result<()> {
    save_to(base, index, extra_fields, checkpoint, None).map(|_| ())
}

/// 把已编码内容写入指定文件。
pub fn save_to(base: &Path, index: &Index, extra_fields: bool, checkpoint: &Checkpoint,
               next: Option<&'static str>) -> Result<&'static str> {
    let data = encode_checkpoint(index, extra_fields, checkpoint)?;
    save_encoded(base, &data, next)
}

/// 把断点附加到快照元数据。
/// # Errors
/// 快照损坏、版本不兼容或校验失败时返回错误。
pub(crate) fn encode_checkpoint(index: &Index, extra_fields: bool, checkpoint: &Checkpoint) -> Result<Vec<u8>> {
    encode(index, extra_fields, checkpoint)
}

/// 以原子替换方式写入快照。
pub(crate) fn save_encoded(base: &Path, data: &[u8], next: Option<&'static str>) -> Result<&'static str> {
    let next = next.unwrap_or_else(|| if modified_at(&slot(base, "a")) <= modified_at(&slot(base, "b")) { "a" } else { "b" });
    let target = slot(base, next);
    let tmp = slot(base, "tmp");
    let mut f = fs::File::create(&tmp)
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了临时快照：{}", e)))?;
    // 临时文件里同样是整份清单，落盘前就上锁，别留可读窗口。
    crate::data::protect_file(&tmp.to_string_lossy())?;
    f.write_all(data)
        .map_err(|e| corrupt(&format!("写快照失败：{}", e)))?;
    f.sync_all().map_err(|e| corrupt(&format!("刷盘失败：{}", e)))?;
    drop(f);
    fs::rename(&tmp, &target).map_err(|e| corrupt(&format!("替换快照失败：{}", e)))?;
    Ok(next)
}

/// 读取文件修改时间（Unix 秒）。
fn modified_at(p: &Path) -> SystemTime {
    fs::metadata(p).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH)
}

/// 加载快照并返回索引、时间与断点。
/// # Errors
/// 快照损坏、版本不兼容或校验失败时返回错误。
pub fn load(base: &Path) -> Result<(Index, i64, bool)> {
    let loaded = load_with_checkpoint(base)?;
    Ok((loaded.index, loaded.at, loaded.extra_fields))
}

/// 加载快照并附带解析断点。
/// # Errors
/// 快照损坏、版本不兼容或校验失败时返回错误。
pub fn load_with_checkpoint(base: &Path) -> Result<Loaded> {
    let mut candidates: Vec<_> = Vec::new();
    let mut denied = false;
    for which in ["a", "b"] {
        let p = slot(base, which);
        match fs::metadata(&p) {
            Ok(_) => candidates.push((modified_at(&p), p, which)),
            // 存在但读不到（权限不足）要和「根本没有」分开报，否则会误导成没建过索引。
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied = true,
            Err(_) => {}
        }
    }
    if candidates.is_empty() {
        return Err(if denied {
            AppError::new("PERMISSION_DENIED", "没有权限读快照，只能本人和系统账户读")
        } else {
            AppError::new("SNAPSHOT_MISSING", "快照文件不存在")
        });
    }
    candidates.sort_by_key(|(at, _, _)| std::cmp::Reverse(*at));
    let mut error = corrupt("两份快照都校验失败或被外部改动");
    for (at, p, which) in candidates {
        match fs::read(&p) {
            Ok(data) => if let Ok((index, extra_fields, checkpoint)) = decode(&data) {
                let seconds = at.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                return Ok(Loaded { index, at: seconds, extra_fields, checkpoint, slot: which });
            },
            Err(e) => error = AppError::new("PERMISSION_DENIED", format!("读不了快照：{}", e)),
        }
    }
    Err(error)
}

/// Read a legacy snapshot sequentially. The caller must stage its writes and
/// publish them only after this returns: the checksum is verified last.
#[cfg(windows)]
/// # Errors
/// 快照损坏、版本不兼容或校验失败时返回错误。
pub(crate) fn stream_file(path: &Path, mut visit: impl FnMut(Entry) -> Result<()>)
    -> Result<(i64, bool, Option<Checkpoint>)> {
    use std::io::{BufReader, Read};
    let file = fs::File::open(path).map_err(|e| AppError::new("SNAPSHOT_MISSING", e.to_string()))?;
    let meta = file.metadata().map_err(|e| corrupt(&e.to_string()))?;
    let mut body_left = meta.len().checked_sub(8).ok_or_else(|| corrupt("快照过短"))?;
    let mut src = BufReader::with_capacity(1024 * 1024, file);
    let mut hash = 0xcbf29ce484222325_u64;
    let mut take = |out: &mut [u8]| -> Result<()> {
        body_left = body_left.checked_sub(out.len() as u64).ok_or_else(|| corrupt("快照被截断"))?;
        src.read_exact(out).map_err(|e| corrupt(&e.to_string()))?;
        for &byte in out.iter() { hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3); }
        Ok(())
    };
    let mut header = [0_u8; 20];
    take(&mut header)?;
    if &header[..8] != MAGIC { return Err(corrupt("快照标识不匹配")); }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let count = u64::from_le_bytes(header[12..20].try_into().unwrap());
    if count > (meta.len() - 20) / 21 { return Err(corrupt("条目数量超出文件大小")); }
    let extra = match version {
        1 => true,
        2 | VERSION => { let mut flags = [0]; take(&mut flags)?; if flags[0] > 1 { return Err(corrupt("快照标志无效")); } flags[0] != 0 },
        _ => return Err(corrupt("快照版本不兼容")),
    };
    let checkpoint = if version == VERSION {
        let mut len = [0; 4]; take(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_METADATA { return Err(corrupt("快照附加信息过大")); }
        let mut data = vec![0; len]; take(&mut data)?;
        Some(Checkpoint::decode(&data).ok_or_else(|| corrupt("快照附加信息无效"))?)
    } else { None };
    let mut path = Vec::new();
    for _ in 0..count {
        let mut len = [0; 4]; take(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > 256 * 1024 { return Err(corrupt("路径过长")); }
        path.resize(len, 0); take(&mut path)?;
        let mut data = [0; 25]; take(&mut data[..if extra {25} else {17}])?;
        let path = std::str::from_utf8(&path).map_err(|_| corrupt("路径不是有效 UTF-8"))?;
        visit(Entry { path: path.into(), name: path.rsplit(['/', '\\']).next().unwrap_or("").into(),
            is_dir: data[0] == 1, size: u64::from_le_bytes(data[1..9].try_into().unwrap()),
            mtime: i64::from_le_bytes(data[9..17].try_into().unwrap()),
            parent_mtime: i64::from_le_bytes(data[17..25].try_into().unwrap()) })?;
    }
    if body_left != 0 { return Err(corrupt("快照末尾有多余数据")); }
    let mut tail = [0; 8]; src.read_exact(&mut tail).map_err(|e| corrupt(&e.to_string()))?;
    if u64::from_le_bytes(tail) != hash { return Err(corrupt("快照校验和不匹配")); }
    let at = meta.modified().unwrap_or(UNIX_EPOCH).duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    Ok((at, extra, checkpoint))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证可选字段确实改变快照内容。
    fn optional_field_changes_the_actual_snapshot() {
        let index = Index { entries: vec![Entry { path: "C:/demo.txt".into(),
            name: "demo.txt".into(), is_dir: false,
            size: 42, mtime: 12, parent_mtime: 34 }] };
        let mut full = encode(&index, true, &Checkpoint::default()).unwrap();
        let compact = encode(&index, false, &Checkpoint::default()).unwrap();
        assert_eq!(full.len() - compact.len(), 8);
        let (read, extra, _) = decode(&full).unwrap();
        assert!(extra);
        assert_eq!(read.entries[0].parent_mtime, 34);
        let (read, extra, _) = decode(&compact).unwrap();
        assert!(!extra);
        assert_eq!(read.entries[0].size, 42);
        full[21] ^= 1;
        assert!(decode(&full).is_err());
    }

    #[test]
    /// 验证备用槽位保存失败后仍可用。
    fn fallback_keeps_its_own_positions_and_survives_failed_save() {
        let folder = std::env::temp_dir().join(format!("diskseek-checkpoint-test-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let base = folder.join("index.snap");
        let index = Index { entries: Vec::new() };
        let mut checkpoint = Checkpoint { roots: vec!["C:/a".into(), "D:/b".into()], watermark: 20,
            ..Checkpoint::default() };
        checkpoint.journals.insert("C".into(), JournalPosition { volume_id: "c".into(), journal_id: u64::MAX, next: 100 });
        checkpoint.journals.insert("D".into(), JournalPosition { volume_id: "d".into(), journal_id: 2, next: 200 });
        save_to(&base, &index, false, &checkpoint, Some("a")).unwrap();
        let older = load_with_checkpoint(&base).unwrap();
        assert_eq!(older.checkpoint.as_ref(), Some(&checkpoint));
        checkpoint.journals.get_mut("D").unwrap().next = 201;
        save_to(&base, &index, false, &checkpoint, Some("b")).unwrap();
        fs::write(slot(&base, "b"), b"broken").unwrap();
        let recovered = load_with_checkpoint(&base).unwrap();
        assert_eq!(recovered.next_slot(), "b");
        assert_eq!(recovered.checkpoint.as_ref(), older.checkpoint.as_ref());
        fs::create_dir(slot(&base, "tmp")).unwrap();
        assert!(save_to(&base, &index, false, &checkpoint, Some(recovered.next_slot())).is_err());
        assert_eq!(load_with_checkpoint(&base).unwrap().checkpoint, older.checkpoint);
        fs::remove_dir(slot(&base, "tmp")).unwrap();
        save_to(&base, &index, false, &checkpoint, Some("b")).unwrap();
        assert_eq!(decode(&fs::read(slot(&base, "b")).unwrap()).unwrap().2, Some(checkpoint));
        fs::remove_file(slot(&base, "a")).unwrap();
        fs::remove_file(slot(&base, "b")).unwrap();
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    /// 验证加载去重并保留最新值。
    fn loading_removes_exact_duplicates_and_keeps_latest_value() {
        let entry = |size| Entry { path: "C:/root.txt".into(), name: "root.txt".into(),
            is_dir: false, size, mtime: 0, parent_mtime: 0 };
        let index = Index { entries: vec![entry(1), entry(2), entry(3)] };
        let bytes = encode(&index, false, &Checkpoint::default()).unwrap();
        let (loaded, _, _) = decode(&bytes).unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].size, 3);
    }

    #[test]
    /// 验证旧版本快照保留附加字段。
    fn old_snapshot_retains_extra_field() {
        for version in [1u32, 2] {
            let mut old = encode(&Index { entries: Vec::new() }, true, &Checkpoint::default()).unwrap();
            old[8..12].copy_from_slice(&version.to_le_bytes());
            old.truncate(if version == 1 { 20 } else { 21 });
            old.extend_from_slice(&checksum(&old).to_le_bytes());
            let (_, extra, checkpoint) = decode(&old).unwrap();
            assert!(extra);
            assert!(checkpoint.is_none());
        }
    }
}
