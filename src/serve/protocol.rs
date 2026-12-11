#![allow(unused_imports)]
use super::*;
use crate::changes::{self, Change};
use crate::collector::Collector;
use crate::config::{self, Config};
use crate::error::{AppError, Result};
use crate::event::FsEvent;
use crate::index::{self, Entry, Index};
use crate::ipc::{self, Conn, Listen};
use crate::json::{self, Json};
use crate::platform::{self, NativeCollector};
use crate::reconcile;
use crate::regex;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
/// 组装成功响应。
pub(crate) fn ok_reply(id: Option<i64>, extra: Vec<(&str, Json)>) -> String {
    let mut fields: Vec<(String, Json)> = vec![
        ("ok".into(), Json::B(true)),
        ("v".into(), Json::U(1)),
    ];
    if let Some(n) = id { fields.push(("id".into(), Json::I(n))); }
    for (k, v) in extra { fields.push((k.into(), v)); }
    Json::O(fields).text()
}

/// 组装错误响应。
pub(crate) fn err_reply(id: Option<i64>, code: &str, message: &str) -> String {
    let mut fields: Vec<(String, Json)> = vec![
        ("ok".into(), Json::B(false)),
        ("v".into(), Json::U(1)),
        ("error".into(), Json::O(vec![
            ("code".into(), Json::S(code.into())),
            ("message".into(), Json::S(message.into())),
        ])),
    ];
    if let Some(n) = id { fields.push(("id".into(), Json::I(n))); }
    Json::O(fields).text()
}

/// 把配置覆盖项转成 JSON。
pub(crate) fn overridden_json(cfg: &Config) -> Json {
    Json::A(cfg.overridden.iter().map(|x| Json::S(x.clone())).collect())
}

/// 把当前配置转成 JSON。
pub(crate) fn config_json(cfg: &Config) -> Json {
    Json::O(vec![
        ("roots".into(), Json::A(cfg.roots.iter().map(|x| Json::S(x.clone())).collect())),
        ("excludes".into(), Json::A(cfg.excludes.iter().map(|x| Json::S(x.clone())).collect())),
        ("snapshot".into(), Json::S(cfg.snapshot_path.clone())),
        ("disk_index".into(), Json::S(cfg.disk_index_path.clone())),
        ("socket".into(), Json::S(cfg.socket_path.clone())),
        ("service_record".into(), Json::S(cfg.service_record_path.clone())),
        ("state".into(), Json::S(cfg.state_dir.clone())),
        ("reconcile_interval_secs".into(), Json::U(cfg.reconcile_interval_secs)),
        ("poll_interval_secs".into(), Json::U(cfg.poll_interval_secs)),
        ("low_priority".into(), Json::B(cfg.low_priority)),
        ("quick_check_on_start".into(), Json::B(cfg.quick_check_on_start)),
        ("index_extra_fields".into(), Json::B(cfg.index_extra_fields)),
        ("macos_file_events".into(), Json::B(cfg.macos_file_events)),
        ("native_collector".into(), Json::B(cfg.native_collector)),
        ("mft_first".into(), Json::B(cfg.mft_first)),
        ("request_elevation".into(), Json::B(cfg.request_elevation)),
        ("default_limit".into(), Json::U(cfg.default_limit as u64)),
        ("case_sensitive".into(), Json::B(cfg.case_sensitive)),
        ("progress".into(), Json::B(cfg.progress)),
        ("max_batch".into(), Json::U(cfg.max_batch as u64)),
        ("config_path".into(), Json::S(cfg.config_path.clone())),
        ("config_source".into(), Json::S(cfg.config_source.clone())),
        ("overridden".into(), overridden_json(cfg)),
    ])
}

/// 处理搜索请求并返回分页结果。
pub(crate) fn search_reply(req: &Json, id: Option<i64>, s: &Shared) -> String {
    let text = req.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let browse = req.get("op").and_then(Json::as_str) == Some("browse");
    let kind = match req.get("kind") {
        None => None,
        Some(Json::S(kind)) if kind == "file" => Some(false),
        Some(Json::S(kind)) if kind == "folder" => Some(true),
        _ => return err_reply(id, "INVALID_ARGUMENT", "kind 应为 file 或 folder"),
    };
    if !browse && text.is_empty() {
        return err_reply(id, "INVALID_ARGUMENT", "text 不能为空");
    }
    if !s.first_index_ready.load(Ordering::Acquire) {
        if s.state.read().is_ok_and(|state| state.as_str() == "failed") {
            return err_reply(id, "INDEX_BUILD_FAILED", "首次建索引失败，请查看状态中的原因");
        }
        return err_reply(id, "INDEX_BUILDING", "索引还在建，稍后再查");
    }
    let regex_mode = !browse && req.get("regex").and_then(Json::as_bool).unwrap_or(false);
    let (limit, case_sensitive, max_batch, extra_fields) = match s.cfg.read() {
        Ok(c) => (
            req.get("limit").and_then(|v| v.as_i64())
                .map(|n| n.max(0) as usize).unwrap_or(c.default_limit),
            req.get("case_sensitive").and_then(|v| v.as_bool())
                .unwrap_or(c.case_sensitive),
            c.max_batch,
            c.index_extra_fields,
        ),
        Err(_) => return err_reply(id, "INTERNAL", "配置读不了"),
    };
    let cursor = req.get("cursor").and_then(|v| v.as_str());
    let pattern = if case_sensitive { text.to_string() } else { text.to_lowercase() };
    let compiled = if regex_mode {
        match regex::compile(&pattern) {
            Ok(re) => Some(re),
            Err(e) => return err_reply(id, "INVALID_ARGUMENT", &e),
        }
    } else {
        None
    };
    let require_fresh = match req.get("require_fresh") {
        None => false,
        Some(Json::B(value)) => *value,
        Some(_) => return err_reply(id, "INVALID_ARGUMENT", "require_fresh 必须是布尔值"),
    };
    if let Some(disk) = &s.disk {
        let fresh = is_fresh(s);
        if require_fresh && !fresh { return err_reply(id,"INDEX_NOT_FRESH","索引尚未追平，请稍后重试"); }
        let timing = index::disk::search_timing_enabled();
        let start = timing.then(std::time::Instant::now);
        let mut locked = None;
        let page = (|| {
            // At most one search cache per worker. Do not hold generation or write locks during scans.
            #[cfg(windows)]
            let _activity = disk.start_query();
            let _query = disk.queries.lock().map_err(|_| AppError::new("DISK_INDEX","读取锁不可用"))?;
            locked = timing.then(std::time::Instant::now);
            let files = disk.active()?;
            if files.is_empty() { return Err(AppError::new("INDEX_BUILDING","索引还在建，稍后再查")); }
            let q=index::disk::Query { text: if browse { "" } else { text }, limit:limit.min(max_batch), cursor, case_sensitive, regex:regex_mode, folder:kind };
            index::disk::search_shards(files.values().map(|p|p.as_path()),&q)
                .map(|(page,at,extra)| (page,at,extra && extra_fields))
        })();
        let finished = timing.then(std::time::Instant::now);
        let reply = match page {
            Ok((page,at,extra_fields)) => {
                let fresh = fresh && is_fresh(s);
                if require_fresh && !fresh { return err_reply(id,"INDEX_NOT_FRESH","索引尚未追平，请稍后重试"); }
                let mut fields = vec![("fresh",Json::B(fresh)),("total",Json::U(page.total)),
                    ("items",Json::A(page.rows.iter().map(|e| index::entry_json(e,extra_fields)).collect()))];
                if !fresh { fields.push(("snapshot_at",Json::I(at))); }
                if let Some(cursor)=page.cursor { fields.push(("cursor",Json::S(cursor))); }
                ok_reply(id,fields)
            }
            Err(e) => err_reply(id,e.code,&e.message),
        };
        if let (Some(start), Some(locked), Some(finished)) = (start, locked, finished) {
            eprintln!("disk_query_timing id={} queue_us={} run_us={} encode_us={}", id.unwrap_or(0),
                (locked - start).as_micros(), (finished - locked).as_micros(), finished.elapsed().as_micros());
        }
        return reply;
    }
    let (total, items, next, fresh, snapshot_at) = match s.index.read() {
        Ok(idx) => {
            let fresh = is_fresh(s);
            let snapshot_at = s.startup_snapshot_at.load(Ordering::Relaxed);
            if require_fresh && !fresh {
                return err_reply(id, "INDEX_NOT_FRESH", "索引尚未追平，请稍后重试");
            }
            let (total, page, next) = if browse && kind.is_none() {
                idx.browse(limit, cursor, max_batch)
            } else {
                let literal = Index::literal_matcher(text, case_sensitive);
                idx.search_entries(|entry| {
                    if kind.is_some_and(|folder| folder != entry.is_dir) { return false; }
                    if browse { return true; }
                    match &compiled {
                        Some(re) if case_sensitive => re.is_match(&entry.name),
                        Some(re) => re.is_match(&entry.name.to_lowercase()),
                        None => literal(&entry.name),
                    }
                }, limit, cursor, max_batch)
            };
            let extra_fields = extra_fields && s.snapshot_extra_fields.load(Ordering::Relaxed);
            let items: Vec<Json> = page.iter().map(|e| index::entry_json(*e, extra_fields)).collect();
            (total, items, next, fresh, snapshot_at)
        }
        Err(_) => return err_reply(id, "INTERNAL", "索引读不了"),
    };
    let mut extra: Vec<(&str, Json)> = vec![
        ("fresh", Json::B(fresh)),
        ("total", Json::U(total as u64)),
        ("items", Json::A(items)),
    ];
    if snapshot_at != 0 { extra.push(("snapshot_at", Json::I(snapshot_at))); }
    let cursor_value;
    if let Some(c) = next {
        cursor_value = c;
        extra.push(("cursor", Json::S(cursor_value)));
    }
    ok_reply(id, extra)
}

/// 组装状态查询响应。
pub(crate) fn status_reply(id: Option<i64>, s: &Shared) -> String {
    #[cfg(windows)]
    let elevated = platform::elevation::is_elevated();
    #[cfg(not(windows))]
    let elevated = true;
    let degraded = s.degraded.read().ok().and_then(|g| g.clone());
    let collector_mode = s.collector_mode.read().map(|g| g.clone())
        .unwrap_or_else(|_| "未知".into());
    let base_state = s.state.read().map(|g| g.clone()).unwrap_or_else(|_| "failed".into());
    let state = if base_state == "ready" && degraded.is_some() { "degraded".into() }
        else { base_state };
    let (file_count, config_path, config_source, overridden, poll_interval) =
        match (s.index.read(), s.cfg.read()) {
            (Ok(idx), Ok(cfg)) => (
                idx.entries.len() as u64,
                cfg.config_path.clone(),
                cfg.config_source.clone(),
                overridden_json(&cfg),
                cfg.poll_interval_secs,
            ),
            _ => return err_reply(id, "INTERNAL", "状态读不了"),
        };
    let file_count = s.disk.as_ref().map_or(file_count, |d| d.total.load(Ordering::Relaxed));
    ok_reply(id, vec![
        ("state", Json::S(state)),
        ("file_count", Json::U(if s.first_index_ready.load(Ordering::Acquire) { file_count } else { 0 })),
        ("disk_index", s.disk.as_ref().map_or(Json::Null, |disk| Json::S(disk.home.to_string_lossy().into_owned()))),
        ("fresh", Json::B(is_fresh(s))),
        ("last_reconcile_at", Json::I(s.last_reconcile.load(Ordering::Relaxed))),
        ("reconcile_progress", Json::F(s.progress.percent())),
        ("progress_stage", Json::S(s.progress.stage())),
        ("progress_active", Json::B(s.progress.active())),
        ("progress_determinate", Json::B(s.progress.determinate())),
        ("progress_processed", Json::U(s.progress.processed())),
        ("progress_elapsed_secs", Json::U(s.progress.elapsed_secs())),
        ("poll_interval_secs", Json::U(poll_interval)),
        ("elevated", Json::B(elevated)),
        ("index_source", Json::S(s.index_source.read().map(|g| g.clone())
            .unwrap_or_else(|_| "未知".into()))),
        ("collector_mode", Json::S(collector_mode)),
        ("degraded_reason", degraded.map(Json::S).unwrap_or(Json::Null)),
        ("config_path", Json::S(config_path)),
        ("config_source", Json::S(config_source)),
        ("overridden", overridden),
        ("degraded_volumes", Json::A(s.degraded_volumes.read()
            .map(|g| g.iter().map(|v| Json::S(v.clone())).collect())
            .unwrap_or_default())),
        ("reconcile_low_priority", Json::B(s.reconcile_low_priority.load(Ordering::Relaxed))),
        ("collector_low_priority", Json::B(s.collector_low_priority.load(Ordering::Relaxed))),
        ("startup_quick_check_roots", Json::U(s.startup_quick_check_roots.load(Ordering::Relaxed))),
        ("snapshot_extra_fields", Json::B(s.snapshot_extra_fields.load(Ordering::Relaxed))),
        ("event_overflows", Json::U(s.event_overflows.load(Ordering::Relaxed))),
        ("completed_reconciles", Json::U(s.completed_reconciles.load(Ordering::Relaxed))),
        ("rescan_pending", Json::B(s.need_rescan.load(Ordering::Relaxed))),
        ("snapshot_format_version", Json::U(index::snapshot::VERSION as u64)),
        ("browse_and_kind_filter", Json::B(true)),
    ])
}

/// 处理重新加载配置的请求。
pub(crate) fn reload_reply(id: Option<i64>, s: &Shared) -> String {
    let path = match s.cfg.read() {
        Ok(c) => c.config_path.clone(),
        Err(_) => return err_reply(id, "INTERNAL", "配置读不了"),
    };
    match config::load(Some(&path)) {
        Ok(mut new) => {
            match s.cfg.write() {
                Ok(mut g) => {
                    if let Some(disk) = &s.disk {
                        // 寿命与服务相同的管道、索引目录由启动时的独占锁保护。
                        new.socket_path = g.socket_path.clone();
                        new.disk_index_path = disk.home.to_string_lossy().into_owned();
                        #[cfg(windows)]
                        if new.roots.is_empty() {
                            new.roots = super::disk::default_roots();
                        }
                    }
                    *g = new;
                }
                Err(_) => return err_reply(id, "INTERNAL", "配置写不了"),
            }
            ok_reply(id, vec![("reloaded", Json::B(true))])
        }
        Err(e) => err_reply(id, e.code, &e.message),
    }
}

/// 解析一行请求并分派处理。
pub(crate) fn process(line: &str, s: &Shared) -> (String, bool) {
    let req = match json::parse(line) {
        Ok(v) => v,
        Err(e) => return (err_reply(None, "INVALID_ARGUMENT", &e), false),
    };
    let id = req.get("id").and_then(|v| v.as_i64());
    let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
    match op {
        "search" | "browse" => (search_reply(&req, id, s), false),
        "status" => (status_reply(id, s), false),
        "rescan" => {
            let reply = match do_reconcile(s) {
                Ok(()) => ok_reply(id, vec![("rescanned", Json::B(true))]),
                Err(e) => err_reply(id, e.code, &e.message),
            };
            (reply, false)
        }
        "shutdown" => (ok_reply(id, vec![("stopped", Json::B(true))]), true),
        "config" => {
            let cfg_json = match s.cfg.read() {
                Ok(c) => config_json(&c),
                Err(_) => return (err_reply(id, "INTERNAL", "配置读不了"), false),
            };
            (ok_reply(id, vec![("config", cfg_json)]), false)
        }
        "reload" => {
            #[cfg(windows)]
            if s.disk.is_some() {
                return (err_reply(id,"INVALID_ARGUMENT","磁盘索引预览必须重新启动并传入实验配置"),false);
            }
            (reload_reply(id, s), false)
        },
        _ => (err_reply(id, "UNKNOWN_OP", "不认识的请求动作"), false),
    }
}

/// 处理单个客户端连接的请求循环。
pub(crate) fn handle_conn(mut conn: Box<dyn Conn>, s: Shared) {
    loop {
        match conn.read_line() {
            Ok(Some(line)) if !line.trim().is_empty() => {
                let (reply, stop) = process(&line, &s);
                if conn.write_line(&reply).is_err() { return; }
                if stop {
                    s.stop.store(true, Ordering::Relaxed);
                    return;
                }
            }
            Ok(Some(_)) => continue,
            _ => return,
        }
    }
}

/// 向本地索引服务发送一次请求。
/// # Errors
/// 请求字段非法时返回 `INVALID_ARGUMENT`。
pub(crate) fn round_trip(cfg: &Config, fields: Vec<(String, Json)>) -> Result<String> {
    let line = Json::O(fields).text();
    let mut client = ipc::client(&cfg.socket_path)?;
    client.write_line(&line)
        .map_err(|e| AppError::new("INTERNAL", format!("请求发不出去：{}", e)))?;
    match client.read_line() {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err(AppError::new("INTERNAL", "常驻服务没回话就断开了")),
        Err(e) => Err(AppError::new("INTERNAL", format!("读响应失败：{}", e))),
    }
}

