use diskseek::{changes, collector, config, error, index, json, progress, reconcile, regex, serve};
#[cfg(any(windows, target_os = "linux"))]
use diskseek::platform;

use error::{AppError, Result};
use json::Json;
use std::collections::HashMap;
use std::path::Path;
use std::process;
use std::time::Instant;

struct Args {
    values: HashMap<String, Vec<String>>,
    flags: Vec<String>,
}

/// 解析命令行参数为取值与开关。
fn parse_args(parts: &[String]) -> Result<Args> {
    let valued = [
        "config", "root", "out", "snapshot", "socket", "exclude",
        "text", "limit", "cursor", "from-snapshot", "legacy-base", "compact-from", "index-dir",
    ];
    let known_flags = ["case-sensitive", "regex", "require-fresh", "no-elevate", "elevated", "mft-stream"];
    let mut values: HashMap<String, Vec<String>> = HashMap::new();
    let mut flags = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        let p = &parts[i];
        if !p.starts_with("--") {
            return Err(AppError::new("INVALID_ARGUMENT", format!("多余的参数：{}", p)));
        }
        let name = &p[2..];
        if valued.contains(&name) {
            let v = parts.get(i + 1)
                .ok_or_else(|| AppError::new("INVALID_ARGUMENT", format!("{} 缺一个值", p)))?;
            values.entry(name.to_string()).or_default().push(v.clone());
            i += 2;
        } else if known_flags.contains(&name) {
            flags.push(name.to_string());
            i += 1;
        } else {
            return Err(AppError::new("INVALID_ARGUMENT", format!("不认识的参数：{}", p)));
        }
    }
    Ok(Args { values, flags })
}

/// 把键值对组装成 JSON 响应。
fn response(fields: Vec<(&str, Json)>) -> String {
    Json::O(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect()).text()
}

/// 把配置覆盖项转成 JSON。
fn overridden_json(cfg: &config::Config) -> Json {
    Json::A(cfg.overridden.iter().map(|x| Json::S(x.clone())).collect())
}

/// 应用命令行上的通用配置覆盖。
fn apply_common(cfg: &mut config::Config, args: &Args) {
    if let Some(v) = args.values.get("root") {
        cfg.roots = v.clone();
        cfg.overridden.push("scope.roots".into());
    }
    if let Some(v) = args.values.get("exclude") {
        cfg.excludes = v.clone();
        cfg.overridden.push("scope.excludes".into());
    }
    if let Some(v) = args.values.get("socket") {
        cfg.socket_path = v[0].clone();
        cfg.overridden.push("paths.socket".into());
    }
    if let Some(v) = args.values.get("snapshot") {
        cfg.snapshot_path = v[0].clone();
        cfg.overridden.push("paths.snapshot".into());
    }
    if let Some(v) = args.values.get("out") {
        cfg.snapshot_path = v[0].clone();
        cfg.overridden.push("paths.snapshot".into());
    }
}

/// 执行一次建索引动作。
fn build(cfg: &mut config::Config, args: &Args) -> Result<String> {
    apply_common(cfg, args);
    if cfg.roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "build 要用 --root 指定要索引的目录"));
    }
    let prog = progress::Progress::new();
    // 首次扫盘把进度打印到标准错误，不混进标准输出的结果里。
    let reporter = if cfg.progress {
        let p = prog.clone();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let handle = std::thread::spawn(move || {
            // 终端里原地刷新一行；重定向到文件时只在进度或阶段变化时追加一行。
            let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
            let mut last = String::new();
            while !s.load(std::sync::atomic::Ordering::Relaxed) {
                let key = format!("{:.2}|{}", p.percent(), p.stage());
                if key != last {
                    if tty {
                        eprint!("\r扫描进度 {}", p.render());
                    } else {
                        eprintln!("扫描进度 {}", p.render());
                    }
                    last = key;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            if tty {
                eprintln!("\r扫描进度 {}", p.render());
            } else {
                eprintln!("扫描进度 {}", p.render());
            }
        });
        Some((handle, stop))
    } else {
        None
    };
    let started = Instant::now();
    let watermark = changes::last_seq(&cfg.service_record_path);
    #[allow(unused_mut)]
    let mut checkpoint = index::snapshot::Checkpoint::for_config(cfg, watermark);
    #[cfg(windows)]
    { checkpoint.journals = platform::usn::capture(&cfg.roots); }
    let outcome = reconcile::full_scan(&cfg.roots, &cfg.excludes, cfg.mft_first, Some(&prog), cfg.low_priority)
        .and_then(|out| {
            let scan_ms = started.elapsed().as_millis();
            let save_started = Instant::now();
            if let Some(reason) = &out.degraded_reason {
                eprintln!("首次扫描降级到遍历目录树：{}", reason);
            }
            prog.set_stage("写索引快照");
            index::snapshot::save(Path::new(&cfg.snapshot_path), &out.index, cfg.index_extra_fields, &checkpoint)?;
            if std::env::var_os("DISKSEEK_SCAN_TIMING").is_some() {
                eprintln!("build_timing_ms scan={scan_ms} snapshot={} total={}",
                    save_started.elapsed().as_millis(), started.elapsed().as_millis());
            }
            Ok(out)
        });
    if outcome.is_ok() { prog.finish(); } else { prog.fail(); }
    // 写完快照、进度到 100.00% 之后才停打印线程，末尾一定有完整的一行。
    if let Some((handle, stop)) = reporter {
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = handle.join();
    }
    let out = outcome?;
    Ok(response(vec![
        ("ok", Json::B(true)),
        ("v", Json::U(1)),
        ("fresh", Json::B(true)),
        ("file_count", Json::U(out.index.entries.len() as u64)),
        ("index_source", Json::S(out.index_source.into())),
        ("degraded_volumes", Json::A(out.degraded_volumes.into_iter().map(Json::S).collect())),
        ("snapshot_extra_fields", Json::B(cfg.index_extra_fields)),
        ("config_path", Json::S(cfg.config_path.clone())),
        ("config_source", Json::S(cfg.config_source.clone())),
        ("overridden", overridden_json(cfg)),
    ]))
}

/// 直接读取本地快照执行搜索。
fn local_search(cfg: &config::Config, base: &str, text: &str,
                limit: Option<usize>, cursor: Option<&str>, case_sensitive: bool,
                regex_mode: bool) -> Result<String> {
    let (index, snapshot_at, snapshot_has_extra) = index::snapshot::load(Path::new(base))?;
    let cap = limit.unwrap_or(cfg.default_limit);
    let pattern = if case_sensitive { text.to_string() } else { text.to_lowercase() };
    let compiled = if regex_mode {
        Some(regex::compile(&pattern)
            .map_err(|e| AppError::new("INVALID_ARGUMENT", e))?)
    } else {
        None
    };
    let (total, page, next) = if let Some(re) = &compiled {
        if case_sensitive {
            index.search(index::Index::regex_matcher(re), cap, cursor, cfg.max_batch)
        } else {
            index.search(|n: &str| re.is_match(&n.to_lowercase()), cap, cursor, cfg.max_batch)
        }
    } else {
        index.search(crate::index::Index::literal_matcher(text, case_sensitive),
            cap, cursor, cfg.max_batch)
    };
    let items: Vec<Json> = page.iter().map(|e| index::entry_json(*e,
        cfg.index_extra_fields && snapshot_has_extra)).collect();
    let mut fields = vec![
        ("ok".to_string(), Json::B(true)),
        ("v".to_string(), Json::U(1)),
        ("fresh".to_string(), Json::B(false)),
        ("total".to_string(), Json::U(total as u64)),
        ("snapshot_at".to_string(), Json::I(snapshot_at)),
        ("items".to_string(), Json::A(items)),
    ];
    if let Some(c) = next {
        fields.push(("cursor".to_string(), Json::S(c)));
    }
    Ok(Json::O(fields).text())
}

/// 执行搜索动作。
fn search(cfg: &mut config::Config, args: &Args) -> Result<String> {
    if let Some(v) = args.values.get("socket") {
        cfg.socket_path = v[0].clone();
        cfg.overridden.push("paths.socket".into());
    }
    let text = args.values.get("text").and_then(|v| v.first())
        .ok_or_else(|| AppError::new("INVALID_ARGUMENT", "search 要用 --text 给关键词"))?
        .clone();
    let limit = args.values.get("limit")
        .and_then(|v| v.first())
        .and_then(|s| s.parse::<usize>().ok());
    let cursor = args.values.get("cursor").and_then(|v| v.first()).map(|s| s.as_str());
    let case_sensitive = args.flags.iter().any(|f| f == "case-sensitive") || cfg.case_sensitive;
    let regex_mode = args.flags.iter().any(|f| f == "regex");
    let require_fresh = args.flags.iter().any(|f| f == "require-fresh");

    if let Some(base) = args.values.get("from-snapshot").and_then(|v| v.first()) {
        if require_fresh {
            return Err(AppError::new("INVALID_ARGUMENT", "旧快照不能用于 --require-fresh"));
        }
        return local_search(cfg, base, &text, limit, cursor, case_sensitive, regex_mode);
    }
    let response = serve::remote_search(cfg, &text, limit, cursor, case_sensitive, regex_mode, require_fresh)?;
    if require_fresh {
        let reply = json::parse(&response).map_err(|_| AppError::new("INTERNAL", "服务返回了无效的搜索响应"))?;
        if reply.get("fresh").and_then(Json::as_bool) != Some(true) {
            let message = reply.get("error").and_then(|e| e.get("message")).and_then(Json::as_str)
                .unwrap_or("服务未返回已追平的搜索结果");
            let code = match reply.get("error").and_then(|e| e.get("code")).and_then(Json::as_str) {
                Some("INDEX_BUILDING") => "INDEX_BUILDING",
                Some("INDEX_BUILD_FAILED") => "INDEX_BUILD_FAILED",
                Some("INVALID_ARGUMENT") => "INVALID_ARGUMENT",
                Some("INTERNAL") => "INTERNAL",
                _ => "INDEX_NOT_FRESH",
            };
            return Err(AppError::new(code, message));
        }
    }
    Ok(response)
}

/// 运行查询基准。
fn bench(cfg: &mut config::Config, args: &Args) -> Result<String> {
    apply_common(cfg, args);
    if cfg.roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "bench 要用 --root 指定要测的目录"));
    }
    let t0 = Instant::now();
    let index = reconcile::walk(&cfg.roots, &cfg.excludes, None)?;
    let walk_us = t0.elapsed().as_micros() as u64;
    let t1 = Instant::now();
    let dirs = collector::dir_mtimes(&cfg.roots, &cfg.excludes)
        .map_err(|e| AppError::new("INTERNAL", e))?;
    let dir_mtimes_us = t1.elapsed().as_micros() as u64;
    Ok(response(vec![
        ("ok", Json::B(true)),
        ("v", Json::U(1)),
        ("dir_count", Json::U(dirs.len() as u64)),
        ("file_count", Json::U(index.entries.len() as u64)),
        ("walk_us", Json::U(walk_us)),
        ("dir_mtimes_us", Json::U(dir_mtimes_us)),
        ("excluded", Json::A(cfg.excludes.iter().map(|x| Json::S(x.clone())).collect())),
        ("roots", Json::A(cfg.roots.iter().map(|x| Json::S(x.clone())).collect())),
    ]))
}

/// 以常驻模式运行。
fn daemon(cfg: &config::Config) -> Result<String> {
    #[cfg(target_os = "linux")]
    {
        let mut collector = platform::create(cfg)?;
        loop {
            let events = collector.poll()?;
            if !events.is_empty() {
                let records: Vec<changes::Change> = events.iter()
                    .flat_map(changes::from_event)
                    .collect();
                changes::append(&cfg.service_record_path, &records)?;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cfg;
        Err(AppError::new(
            "FEATURE_NOT_READY",
            "攒变化的常驻服务只在 Linux 上提供",
        ))
    }
}

#[cfg(windows)]
/// 运行磁盘索引实验命令。
fn index_lab(args: &Args) -> Result<String> {
    use index::disk::{DiskIndex, Query, build_mft, build_walk, compact, import_snapshot};
    let arg = |name| args.values.get(name).and_then(|v| v.first()).map(String::as_str);
    if let Some(input) = arg("compact-from") {
        let dir = arg("out").ok_or_else(|| AppError::new("INVALID_ARGUMENT", "合并需要 --out 指定新目录"))?;
        let started = Instant::now();
        let out = compact(Path::new(input),Path::new(dir))?;
        return Ok(response(vec![("entries",Json::U(out.count)),("database",Json::S(out.file.to_string_lossy().into_owned())),
            ("elapsed_ms",Json::U(started.elapsed().as_millis() as u64))]));
    }
    if let Some(input) = arg("from-snapshot") {
        let dir = arg("out").ok_or_else(|| AppError::new("INVALID_ARGUMENT", "迁移需要 --out 指定新目录"))?;
        let started = Instant::now();
        let out = import_snapshot(Path::new(input), Path::new(dir))?;
        return Ok(response(vec![("entries",Json::U(out.count)),("database",Json::S(out.file.to_string_lossy().into_owned())),
            ("elapsed_ms",Json::U(started.elapsed().as_millis() as u64))]));
    }
    if let Some(roots) = args.values.get("root") {
        let dir = arg("out").ok_or_else(|| AppError::new("INVALID_ARGUMENT", "实验建索引需要 --out 指定新目录"))?;
        let started = Instant::now();
        let excludes = args.values.get("exclude").map(Vec::as_slice).unwrap_or_default();
        let out = if args.flags.iter().any(|f| f == "mft-stream") {
            build_mft(Path::new(dir), roots, excludes)?
        } else { build_walk(Path::new(dir), roots, excludes)? };
        return Ok(response(vec![("entries",Json::U(out.count)),("database",Json::S(out.file.to_string_lossy().into_owned())),
            ("elapsed_ms",Json::U(started.elapsed().as_millis() as u64))]));
    }
    let open = Instant::now();
    let legacy = arg("legacy-base").map(|p| index::snapshot::load(Path::new(p)).map(|(idx, _, _)| idx)).transpose()?;
    let disk = if legacy.is_none() {
        let input = arg("snapshot").ok_or_else(|| AppError::new("INVALID_ARGUMENT", "需要 --snapshot 指定实验数据库"))?;
        Some(DiskIndex::open(Path::new(input))?)
    } else { None };
    let count = legacy.as_ref().map(|idx| idx.entries.len() as u64).or_else(|| disk.as_ref().map(|idx| idx.count)).unwrap();
    let open_us = open.elapsed().as_micros() as u64;
    let terms = args.values.get("text");
    let mut times = Vec::new();
    for text in terms.into_iter().flatten() {
        let started = Instant::now();
        let q = Query { text, cursor: arg("cursor"), limit: arg("limit").and_then(|v| v.parse().ok()).unwrap_or(200),
            case_sensitive: args.flags.iter().any(|f| f == "case-sensitive"), regex: args.flags.iter().any(|f| f == "regex"), folder: None };
        let (total, first, cursor) = if let Some(index) = &disk {
            let page = index.search(&q)?;
            (page.total, page.rows.first().map(|row| row.path.clone()), page.cursor)
        } else {
            let idx = legacy.as_ref().unwrap();
            let (n, page, cursor) = if q.regex {
                let re = regex::compile(&if q.case_sensitive { text.clone() } else { text.to_lowercase() })
                    .map_err(|e| AppError::new("INVALID_ARGUMENT",e))?;
                idx.search(|name| if q.case_sensitive { re.is_match(name) } else { re.is_match(&name.to_lowercase()) }, q.limit, q.cursor, 10_000)
            } else if text.is_empty() { idx.browse(q.limit, q.cursor, 10_000) }
            else { idx.search(index::Index::literal_matcher(text,q.case_sensitive), q.limit,q.cursor,10_000) };
            (n as u64, page.first().map(|row| row.path.clone()), cursor)
        };
        times.push(Json::O(vec![("text".into(),Json::S(text.clone())),("query_us".into(),Json::U(started.elapsed().as_micros() as u64)),
            ("total".into(),Json::U(total)),("first".into(), first.map_or(Json::Null,Json::S)),
            ("cursor".into(),cursor.map_or(Json::Null,Json::S))]));
    }
    Ok(response(vec![("entries",Json::U(count)),("open_us",Json::U(open_us)),("queries",Json::A(times))]))
}

/// 分派动作并返回响应文本。
fn run() -> Result<String> {
    let raw: Vec<String> = std::env::args().collect();
    if raw.get(1).is_some_and(|v| v == "--version") {
        return Ok(concat!("diskseek ", env!("CARGO_PKG_VERSION")).into());
    }
    let action = raw.get(1)
        .ok_or_else(|| AppError::new(
            "INVALID_ARGUMENT", "要给出动作：build / serve / search / status / rescan / shutdown / bench / daemon"))?
        .clone();
    let args = parse_args(&raw[2..])?;
    #[cfg(windows)]
    if action == "index-lab" { return index_lab(&args); }
    #[cfg(windows)]
    if action == "serve-disk-preview" {
        let get = |key| args.values.get(key).and_then(|v| v.first()).cloned();
        let home = get("index-dir").map(std::path::PathBuf::from)
            .ok_or_else(||AppError::new("INVALID_ARGUMENT","实验服务需要 --index-dir"))?;
        let socket = get("socket").ok_or_else(||AppError::new("INVALID_ARGUMENT","实验服务需独立的 diskseek-preview- 通道"))?;
        let snapshot = get("snapshot").unwrap_or_else(||home.join("no-legacy").to_string_lossy().into_owned());
        let mut cfg=config::Config { state_dir:home.to_string_lossy().into_owned(), socket_path:socket,
            snapshot_path:snapshot, service_record_path:String::new(), progress:false, ..config::Config::default() };
        if let Some(roots)=args.values.get("root") {cfg.roots=roots.clone();}
        if let Some(excludes)=args.values.get("exclude") {cfg.excludes=excludes.clone();}
        cfg.mft_first=args.flags.iter().any(|f|f=="mft-stream");
        return serve::start_disk_preview(cfg,home);
    }
    let mut cfg = config::load(
        args.values.get("config").and_then(|v| v.first()).map(|s| s.as_str())
    )?;
    #[cfg(windows)]
    {
        let skip = args.flags.iter().any(|f| f == "no-elevate" || f == "elevated")
            || !cfg.request_elevation;
        platform::elevation::ensure(skip);
    }
    match action.as_str() {
        "build" => build(&mut cfg, &args),
        "search" => search(&mut cfg, &args),
        "serve" => {
            apply_common(&mut cfg, &args);
            serve::start(cfg)
        }
        "status" | "rescan" | "shutdown" => {
            if let Some(v) = args.values.get("socket") {
                cfg.socket_path = v[0].clone();
            }
            match action.as_str() {
                "status" => serve::remote_status(&cfg),
                "rescan" => serve::remote_rescan(&cfg),
                _ => serve::remote_shutdown(&cfg),
            }
        }
        "bench" => bench(&mut cfg, &args),
        "daemon" => {
            apply_common(&mut cfg, &args);
            daemon(&cfg)
        }
        _ => Err(AppError::new("INVALID_ARGUMENT", format!("不认识的动作：{}", action))),
    }
}

/// 进程入口，输出响应或错误 JSON。
fn main() {
    match run() {
        Ok(out) => println!("{}", out),
        Err(e) => {
            eprintln!("{}", e.to_json());
            process::exit(e.exit_code());
        }
    }
}
