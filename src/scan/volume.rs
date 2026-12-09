#![allow(unused_imports)]
use crate::config::Config;
use crate::index;
use crate::platform;
use std::collections::{BTreeMap, HashSet};

#[cfg(windows)]
/// 按磁盘卷把索引根目录分组，每组生成独立配置。
pub(crate) fn disk_groups(cfg:&Config) -> std::collections::BTreeMap<String,Config> {
    platform::usn::group_roots(&cfg.roots).into_iter().map(|(drive,roots)| {
        let mut part=cfg.clone();
        part.roots=roots;
        (drive.unwrap_or_else(||"other".into()),part)
    }).collect()
}
#[cfg(windows)]
/// 判断路径是否落在指定根范围内。
pub(crate) fn in_disk_scope(path:&str,roots:&[String])->bool {
    roots.iter().any(|root| {
        let root=index::dir_key(root);
        path==root || path.strip_prefix(&*root).is_some_and(|tail|tail.starts_with('/'))
    })
}
#[cfg(windows)]
/// 判断路径是否已被某个重建根节点覆盖。
pub(crate) fn covered_path(mut path: &str, roots: &HashSet<String>) -> bool {
    loop {
        if roots.contains(path) { return true; }
        let Some((parent,_)) = path.rsplit_once('/') else { return false; };
        path = parent;
    }
}
