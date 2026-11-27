pub mod snapshot;

use crate::json::Json;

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
    pub fn sort(&mut self) {
        self.entries.sort_by(|a, b| a.path.cmp(&b.path));
    }

    pub fn search<'a>(
        &'a self,
        text: &str,
        case_sensitive: bool,
        limit: usize,
        cursor: Option<&str>,
        max_batch: usize,
    ) -> (usize, Vec<&'a Entry>, Option<String>) {
        let needle = if case_sensitive { text.to_string() } else { text.to_lowercase() };
        let matched: Vec<&Entry> = self.entries.iter().filter(|e| {
            let name = if case_sensitive { e.name.clone() } else { e.name.to_lowercase() };
            name.contains(&needle)
        }).collect();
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
}

pub fn entry_json(e: &Entry) -> Json {
    Json::O(vec![
        ("path".into(), Json::S(e.path.clone())),
        ("name".into(), Json::S(e.name.clone())),
        ("dir".into(), Json::S(e.dir.clone())),
        ("is_dir".into(), Json::B(e.is_dir)),
        ("ext".into(), Json::S(e.ext.clone())),
        ("size".into(), Json::U(e.size)),
        ("mtime".into(), Json::I(e.mtime)),
    ])
}
