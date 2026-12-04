pub mod snapshot;

use crate::json::Json;
use crate::regex::Regex;

pub struct Entry {
    pub path: String,
    pub name: String,
    pub dir: String,
    pub is_dir: bool,
    pub ext: String,
    pub size: u64,
    pub mtime: i64,
    pub parent_mtime: i64,
}

pub struct Index {
    pub entries: Vec<Entry>,
}

impl Index {
    // 结果按路径排序是对外约定，游标分页也依赖这个顺序，不能改。
    pub fn sort(&mut self) {
        self.entries.sort_by(|a, b| a.path.cmp(&b.path));
    }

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
        let matched: Vec<&Entry> = self.entries.iter()
            .filter(|e| matcher(&e.name))
            .collect();
        let total = matched.len();
        let cap = limit.min(max_batch);
        let mut page: Vec<&Entry> = Vec::new();
        let mut next: Option<String> = None;
        for e in matched {
            if let Some(c) = cursor {
                if e.path.as_str() <= c { continue; }
            }
            if page.len() >= cap {
                next = page.last().map(|x| x.path.clone());
                break;
            }
            page.push(e);
        }
        (total, page, next)
    }

    pub fn literal_matcher(text: &str, case_sensitive: bool) -> impl Fn(&str) -> bool {
        let needle = if case_sensitive { text.to_string() } else { text.to_lowercase() };
        move |name: &str| {
            if case_sensitive {
                name.contains(&needle)
            } else {
                name.to_lowercase().contains(&needle)
            }
        }
    }

    pub fn regex_matcher<'a>(re: &'a Regex) -> impl Fn(&str) -> bool + 'a {
        move |name: &str| re.is_match(name)
    }

    pub fn replace_dir(&mut self, dir: &str, fresh: Vec<Entry>) {
        self.replace_dirs(vec![(dir.to_string(), fresh)]);
    }

    // 一次遍历替换所有受影响目录；接收所有权，避免克隆上百万条里的每一条。
    pub fn replace_dirs(&mut self, updates: Vec<(String, Vec<Entry>)>) {
        if updates.is_empty() { return; }
        let mut touched: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut right_all: Vec<Entry> = Vec::new();
        for (dir, fresh) in &updates {
            touched.insert(dir.as_str());
            right_all.extend(fresh.iter().map(|e| Entry {
                path: e.path.clone(), name: e.name.clone(), dir: e.dir.clone(),
                is_dir: e.is_dir, ext: e.ext.clone(), size: e.size,
                mtime: e.mtime, parent_mtime: e.parent_mtime,
            }));
        }
        right_all.sort_by(|a, b| a.path.cmp(&b.path));
        let old = std::mem::take(&mut self.entries);
        let hint = old.len() + right_all.len();
        let mut left = old.into_iter().filter(|e| !touched.contains(e.dir.as_str())).peekable();
        let mut right = right_all.into_iter().peekable();
        let mut merged = Vec::with_capacity(hint);
        loop {
            match (left.peek(), right.peek()) {
                (Some(a), Some(b)) => {
                    if a.path <= b.path {
                        merged.push(left.next().unwrap());
                    } else {
                        merged.push(right.next().unwrap());
                    }
                }
                (Some(_), None) => merged.push(left.next().unwrap()),
                (None, Some(_)) => merged.push(right.next().unwrap()),
                (None, None) => break,
            }
        }
        self.entries = merged;
    }

    pub fn remove_prefix(&mut self, prefix: &str) {
        let with_sep = format!("{}/", prefix.trim_end_matches('/'));
        self.entries.retain(|e| {
            e.path != prefix && !e.path.starts_with(&with_sep)
        });
    }
}

pub fn entry_json(e: &Entry, extra_fields: bool) -> Json {
    let mut fields = vec![
        ("path".into(), Json::S(e.path.clone())),
        ("name".into(), Json::S(e.name.clone())),
        ("dir".into(), Json::S(e.dir.clone())),
        ("is_dir".into(), Json::B(e.is_dir)),
        ("ext".into(), Json::S(e.ext.clone())),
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

    fn sample() -> Index {
        let mk = |name: &str, dir: &str| Entry {
            path: format!("{}/{}", dir, name),
            name: name.into(),
            dir: dir.into(),
            is_dir: false,
            ext: "rs".into(),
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
    fn replace_dirs_handles_many_dirs_in_one_pass() {
        let mut idx = sample();
        idx.sort();
        let updates = vec![
            ("/d".to_string(), vec![Entry {
                path: "/d/n1.rs".into(), name: "n1.rs".into(), dir: "/d".into(),
                is_dir: false, ext: "rs".into(), size: 1, mtime: 1, parent_mtime: 1,
            }]),
            ("/d/sub".to_string(), vec![Entry {
                path: "/d/sub/n2.txt".into(), name: "n2.txt".into(), dir: "/d/sub".into(),
                is_dir: false, ext: "txt".into(), size: 1, mtime: 1, parent_mtime: 1,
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
    fn replace_dir_keeps_sorted_order() {
        let mut idx = sample();
        idx.sort();
        idx.replace_dir("/d", vec![Entry {
            path: "/d/new.rs".into(), name: "new.rs".into(), dir: "/d".into(),
            is_dir: false, ext: "rs".into(), size: 1, mtime: 1, parent_mtime: 1,
        }]);
        let paths: Vec<&str> = idx.entries.iter().map(|e| e.path.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
        assert!(paths.contains(&"/d/new.rs"));
    }

    #[test]
    fn replace_dir_and_remove_prefix() {
        let mut idx = sample();
        let fresh = vec![Entry {
            path: "/d/new.rs".into(), name: "new.rs".into(), dir: "/d".into(),
            is_dir: false, ext: "rs".into(), size: 1, mtime: 1, parent_mtime: 1,
        }];
        idx.replace_dir("/d", fresh);
        assert_eq!(idx.entries.len(), 2);
        assert!(idx.entries.iter().any(|e| e.name == "new.rs"));
        idx.remove_prefix("/d/sub");
        assert_eq!(idx.entries.len(), 1);
    }

    #[test]
    fn regex_match() {
        let mut idx = sample();
        idx.sort();
        let re = crate::regex::compile("^a.*\\.rs$").unwrap();
        let (total, _, _) = idx.search(Index::regex_matcher(&re), 10, None, 100);
        assert_eq!(total, 1);
    }
}
