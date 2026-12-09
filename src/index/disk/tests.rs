#![allow(unused_imports)]
use super::*;
use crate::error::{AppError, Result};
use crate::regex;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};

    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        /// 创建隔离的测试目录。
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
        /// 清理测试目录。
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    /// 验证迁移后查询与旧索引一致。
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
    /// 验证增量下分页与计数正确。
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
    /// 验证分卷合并与分页。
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
    /// 验证流式遍历排序与排除。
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
