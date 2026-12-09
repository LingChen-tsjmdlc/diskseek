pub mod snapshot;
#[cfg(windows)]
pub mod disk;

use crate::json::Json;
use crate::regex::Regex;
use std::borrow::Cow;

/// 把目录路径规范成索引键。
pub(crate) fn dir_key(dir: &str) -> Cow<'_, str> {
    #[cfg(windows)]
    {
        let bytes = dir.as_bytes();
        if dir.contains('\\') || dir.starts_with("//?/") ||
            (bytes.get(1) == Some(&b':') && bytes[0].is_ascii_lowercase()) {
            return Cow::Owned(crate::platform::usn::disk_path(dir));
        }
    }
    Cow::Borrowed(dir.trim_end_matches('/'))
}

/// 去除已排序序列中的重复路径。
pub(crate) fn dedup_sorted(entries: &mut Vec<Entry>) {
    entries.dedup_by(|later, earlier| {
        if later.path != earlier.path { return false; }
        std::mem::swap(later, earlier);
        true
    });
}

pub struct Entry {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub parent_mtime: i64,
}

impl Entry {
    /// 取条目的父目录键。
    pub(crate) fn dir(&self) -> &str {
        self.path.rsplit_once(['/', '\\']).map_or("", |(dir, _)| dir)
    }

    /// 取文件名扩展名。
    fn ext(&self) -> &str {
        if self.is_dir { return ""; }
        self.name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()).map_or("", |(_, ext)| ext)
    }
}

pub struct Index {
    pub entries: Vec<Entry>,
}

impl Index {
    // 结果按路径排序是对外约定，游标分页也依赖这个顺序，不能改。
    /// 按路径排序全部条目。
    pub fn sort(&mut self) {
        self.entries.sort_by(|a, b| a.path.cmp(&b.path));
        dedup_sorted(&mut self.entries);
    }

    /// 按名称匹配器搜索并分页。
    pub fn search<'a, F>(
        &'a self,
        matcher: F,
        limit: usize,
        cursor: Option<&str>,
        max_batch: usize,
    ) -> (usize, Vec<&'a Entry>, Option<String>)
    where
        F: Fn(&str) -> bool,
    {
        self.search_entries(|entry| matcher(&entry.name), limit, cursor, max_batch)
    }

    /// 在已排序条目上执行匹配与游标。
    pub(crate) fn search_entries(
        &self,
        matcher: impl Fn(&Entry) -> bool,
        limit: usize,
        cursor: Option<&str>,
        max_batch: usize,
    ) -> (usize, Vec<&Entry>, Option<String>) {
        let cap = limit.min(max_batch);
        let mut page = Vec::new();
        let mut total = 0;
        let mut more = false;
        for e in &self.entries {
            if !matcher(e) { continue; }
            total += 1;
            if cursor.is_some_and(|c| e.path.as_str() <= c) { continue; }
            if page.len() < cap { page.push(e); } else { more = true; }
        }
        let next = if more { page.last().map(|e| e.path.clone()) } else { None };
        (total, page, next)
    }

    // Blank input is browsing, not a search that matches all entries.
    /// 无关键词时按路径顺序浏览。
    pub fn browse(&self, limit: usize, cursor: Option<&str>, max_batch: usize)
        -> (usize, Vec<&Entry>, Option<String>) {
        let start = cursor.map_or(0, |path| self.entries.partition_point(|e| e.path.as_str() <= path));
        let end = start.saturating_add(limit.min(max_batch)).min(self.entries.len());
        let page = &self.entries[start..end];
        let next = (end < self.entries.len()).then(|| page.last().map(|e| e.path.clone())).flatten();
        (self.entries.len(), page.iter().collect(), next)
    }

    /// 构造大小写敏感可选的字面子串匹配器。
    pub fn literal_matcher(text: &str, case_sensitive: bool) -> impl Fn(&str) -> bool {
        let needle = if case_sensitive { text.to_string() } else { text.to_lowercase() };
        move |name: &str| {
            if case_sensitive {
                name.contains(&needle)
            } else {
                as_ascii_match(name, &needle).unwrap_or_else(|| name.to_lowercase().contains(&needle))
            }
        }
    }

    /// 构造正则名称匹配器。
    pub fn regex_matcher<'a>(re: &'a Regex) -> impl Fn(&str) -> bool + 'a {
        move |name: &str| re.is_match(name)
    }

    /// 用新扫描结果替换单个目录的内容。
    pub fn replace_dir(&mut self, dir: &str, fresh: Vec<Entry>) {
        self.replace_dirs(vec![(dir.to_string(), fresh)]);
    }

    // 一次遍历替换所有受影响目录；接收所有权，避免克隆上百万条里的每一条。
    /// 一次遍历替换多个受影响目录。
    pub fn replace_dirs(&mut self, updates: Vec<(String, Vec<Entry>)>) {
        self.apply_updates(&[], updates, Vec::new());
    }

    /// 批量应用删除、目录更新与新增条目。
    pub fn apply_updates(&mut self, removes: &[String], updates: Vec<(String, Vec<Entry>)>,
                         mut right_all: Vec<Entry>) {
        if removes.is_empty() && updates.is_empty() && right_all.is_empty() { return; }
        if updates.is_empty() && right_all.is_empty() {
            self.remove_prefixes(removes);
            return;
        }
        let mut touched = std::collections::HashSet::new();
        for (dir, fresh) in updates.into_iter().rev() {
            if touched.insert(dir_key(&dir).into_owned()) { right_all.extend(fresh); }
        }
        right_all.sort_by(|a, b| a.path.cmp(&b.path));
        dedup_sorted(&mut right_all);
        let mut ranges = Vec::new();
        let bulk_remove = removes.len() >= 1_000 && removes.len() >= self.entries.len() / 16;
        if bulk_remove { self.remove_prefixes(removes); }
        for prefix in removes.iter().filter(|_| !bulk_remove) {
            let prefix = prefix.trim_end_matches('/');
            let exact = self.entries.partition_point(|e| e.path.as_str() < prefix);
            if self.entries.get(exact).is_some_and(|e| e.path == prefix) {
                ranges.push(exact..self.entries.partition_point(|e| e.path.as_str() <= prefix));
            }
            if let Some(range) = prefix_range(&self.entries, &format!("{prefix}/")) { ranges.push(range); }
        }
        ranges.sort_unstable_by_key(|range| range.start);
        let mut ranges = ranges.into_iter().peekable();
        let mut end = 0;
        let old = std::mem::take(&mut self.entries);
        let hint = old.len() + right_all.len();
        let mut left = old.into_iter().enumerate().filter_map(|(i, e)| {
            while ranges.peek().is_some_and(|range| range.start <= i) {
                end = end.max(ranges.next().unwrap().end);
            }
            (i >= end && (touched.is_empty() || !touched.contains(dir_key(e.dir()).as_ref()))).then_some(e)
        }).peekable();
        let mut right = right_all.into_iter().peekable();
        let mut merged = Vec::with_capacity(hint);
        loop {
            match (left.peek(), right.peek()) {
                (Some(a), Some(b)) => {
                    match a.path.cmp(&b.path) {
                        std::cmp::Ordering::Less => merged.push(left.next().unwrap()),
                        std::cmp::Ordering::Greater => merged.push(right.next().unwrap()),
                        std::cmp::Ordering::Equal => {
                            left.next();
                            merged.push(right.next().unwrap());
                        }
                    }
                }
                (Some(_), None) => merged.push(left.next().unwrap()),
                (None, Some(_)) => merged.push(right.next().unwrap()),
                (None, None) => break,
            }
        }
        dedup_sorted(&mut merged);
        self.entries = merged;
    }

    /// 删除某个路径及其子树。
    pub fn remove_prefix(&mut self, prefix: &str) {
        let with_sep = format!("{}/", prefix.trim_end_matches('/'));
        self.entries.retain(|e| {
            e.path != prefix && !e.path.starts_with(&with_sep)
        });
    }

    // 一次扫描删掉所有前缀及其子树；比逐个调用 remove_prefix 快得多，删除记录多时不会反复遍历整份索引。
    /// 批量删除多个子树且不影响同名前缀。
    pub fn remove_prefixes(&mut self, prefixes: &[String]) {
        if prefixes.is_empty() { return; }
        let set: std::collections::HashSet<&str> = prefixes.iter()
            .map(|p| p.trim_end_matches('/'))
            .collect();
        self.entries.retain(|e| !covered_by(&set, &e.path));
    }
}

/// 走 ASCII 快路径做大小写无关匹配。
fn as_ascii_match(name: &str, needle: &str) -> Option<bool> {
    let mut lower = [0u8; 256];
    if name.len() > lower.len() || !name.is_ascii() || !needle.is_ascii() { return None; }
    for (dst, src) in lower.iter_mut().zip(name.bytes()) { *dst = src.to_ascii_lowercase(); }
    Some(std::str::from_utf8(&lower[..name.len()]).ok()?.contains(needle))
}

/// 给出某前缀在有序序列中的下标范围。
fn prefix_range(entries: &[Entry], prefix: &str) -> Option<std::ops::Range<usize>> {
    let start = entries.partition_point(|e| e.path.as_str() < prefix);
    let len = entries[start..].partition_point(|e| e.path.starts_with(prefix));
    (len > 0).then_some(start..start + len)
}

// 判断路径自身或任一祖先目录是否在集合中，即该路径是否被整棵子树删除。
/// 判断条目是否属于任一给定前缀。
fn covered_by(set: &std::collections::HashSet<&str>, path: &str) -> bool {
    if set.contains(path) { return true; }
    let mut cur = path;
    while let Some(i) = cur.rfind('/') {
        cur = &cur[..i];
        if set.contains(cur) { return true; }
    }
    false
}

/// 把条目转成响应 JSON。
pub fn entry_json(e: &Entry, extra_fields: bool) -> Json {
    let mut fields = vec![
        ("path".into(), Json::S(e.path.clone())),
        ("name".into(), Json::S(e.name.clone())),
        ("dir".into(), Json::S(e.dir().into())),
        ("is_dir".into(), Json::B(e.is_dir)),
        ("ext".into(), Json::S(e.ext().into())),
        ("size".into(), Json::U(e.size)),
        ("mtime".into(), Json::I(e.mtime)),
    ];
    // 七个必备字段不变；打开 index_extra_fields 才多带一项。
    if extra_fields {
        fields.push(("parent_mtime".into(), Json::I(e.parent_mtime)));
    }
    Json::O(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造测试用索引样本。
    fn sample() -> Index {
        let mk = |name: &str, dir: &str| Entry {
            path: format!("{}/{}", dir, name),
            name: name.into(),
            is_dir: false,
            size: 1,
            mtime: 1,
            parent_mtime: 1,
        };
        Index {
            entries: vec![
                mk("a.rs", "/d"),
                mk("b.rs", "/d"),
                mk("c.txt", "/d/sub"),
            ],
        }
    }

    #[test]
    /// 验证字面量匹配与游标分页。
    fn literal_match_and_paging() {
        let mut idx = sample();
        idx.sort();
        let (total, page, next) = idx.search(
            Index::literal_matcher("RS", false), 1, None, 100);
        assert_eq!(total, 2);
        assert_eq!(page.len(), 1);
        assert!(next.is_some());
    }

    #[test]
    /// 验证删子树不影响同名兄弟。
    fn sparse_subtree_removal_preserves_sibling_prefixes() {
        let mut idx = sample();
        let make = |path: &str| Entry { path: path.into(), name: String::new(),
            is_dir: false, size: 0, mtime: 0, parent_mtime: 0 };
        idx.entries.extend([make("/d/sub"), make("/d/sub-other"), make("/d/sub2/file")]);
        idx.sort();
        idx.apply_updates(&["/d/sub".into(), "/d/sub/c.txt".into()], Vec::new(), vec![make("/d/new")]);
        let paths: Vec<_> = idx.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["/d/a.rs", "/d/b.rs", "/d/new", "/d/sub-other", "/d/sub2/file"]);
    }

    #[test]
    /// 验证多目录替换只需一次遍历。
    fn replace_dirs_handles_many_dirs_in_one_pass() {
        let mut idx = sample();
        idx.sort();
        let updates = vec![
            ("/d".to_string(), vec![Entry {
                path: "/d/n1.rs".into(), name: "n1.rs".into(),
                is_dir: false, size: 1, mtime: 1, parent_mtime: 1,
            }]),
            ("/d/sub".to_string(), vec![Entry {
                path: "/d/sub/n2.txt".into(), name: "n2.txt".into(),
                is_dir: false, size: 1, mtime: 1, parent_mtime: 1,
            }]),
        ];
        idx.replace_dirs(updates);
        let paths: Vec<&str> = idx.entries.iter().map(|e| e.path.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
        assert_eq!(idx.entries.len(), 2);
        assert!(paths.contains(&"/d/n1.rs"));
        assert!(paths.contains(&"/d/sub/n2.txt"));
    }

    #[test]
    /// 验证盘根更新不产生重复。
    fn updating_drive_root_replaces_entries_without_duplicates() {
        let make = |name: &str, size| Entry {
            path: format!("C:/{name}"), name: name.into(),
            is_dir: false, size, mtime: 0, parent_mtime: 0,
        };
        let mut idx = Index { entries: vec![make("keep.txt", 1), make("stale.txt", 1)] };
        for size in [2, 3, 4] {
            idx.replace_dir("C:/", vec![make("keep.txt", size)]);
            assert_eq!(idx.entries.len(), 1);
            assert_eq!(idx.entries[0].size, size);
        }
    }

    #[test]
    /// 验证目录替换后仍有序。
    fn replace_dir_keeps_sorted_order() {
        let mut idx = sample();
        idx.sort();
        idx.replace_dir("/d", vec![Entry {
            path: "/d/new.rs".into(), name: "new.rs".into(),
            is_dir: false, size: 1, mtime: 1, parent_mtime: 1,
        }]);
        let paths: Vec<&str> = idx.entries.iter().map(|e| e.path.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
        assert!(paths.contains(&"/d/new.rs"));
    }

    #[test]
    /// 验证替换与前缀删除组合。
    fn replace_dir_and_remove_prefix() {
        let mut idx = sample();
        let fresh = vec![Entry {
            path: "/d/new.rs".into(), name: "new.rs".into(),
            is_dir: false, size: 1, mtime: 1, parent_mtime: 1,
        }];
        idx.replace_dir("/d", fresh);
        assert_eq!(idx.entries.len(), 2);
        assert!(idx.entries.iter().any(|e| e.name == "new.rs"));
        idx.remove_prefix("/d/sub");
        assert_eq!(idx.entries.len(), 1);
    }

    #[test]
    /// 验证正则搜索。
    fn regex_match() {
        let mut idx = sample();
        idx.sort();
        let re = crate::regex::compile("^a.*\\.rs$").unwrap();
        let (total, _, _) = idx.search(Index::regex_matcher(&re), 10, None, 100);
        assert_eq!(total, 1);
    }
}
