mod config;
mod error;
mod index;
mod json;
mod reconcile;

use error::{AppError, Result};
use json::Json;
use std::collections::HashMap;
use std::path::Path;
use std::process;

struct Args {
    values: HashMap<String, Vec<String>>,
    flags: Vec<String>,
}

fn parse_args(parts: &[String]) -> Result<Args> {
    let valued = [
        "config", "root", "out", "snapshot", "socket", "exclude",
        "text", "limit", "cursor", "from-snapshot",
    ];
    let known_flags = ["case-sensitive", "regex"];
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

fn response(fields: Vec<(&str, Json)>) -> String {
    Json::O(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect()).text()
}

fn overridden_json(cfg: &config::Config) -> Json {
    Json::A(cfg.overridden.iter().map(|x| Json::S(x.clone())).collect())
}

fn build(cfg: &mut config::Config, args: &Args) -> Result<String> {
    if let Some(v) = args.values.get("root") {
        cfg.roots = v.clone();
        cfg.overridden.push("scope.roots".into());
    }
    if let Some(v) = args.values.get("out") {
        cfg.snapshot_path = v[0].clone();
        cfg.overridden.push("paths.snapshot".into());
    }
    if let Some(v) = args.values.get("exclude") {
        cfg.excludes = v.clone();
        cfg.overridden.push("scope.excludes".into());
    }
    if cfg.roots.is_empty() {
        return Err(AppError::new("INVALID_ARGUMENT", "build 要用 --root 指定要索引的目录"));
    }
    if cfg.progress {
        eprintln!("开始遍历 {} 个根目录", cfg.roots.len());
    }
    let index = reconcile::walk(&cfg.roots, &cfg.excludes)?;
    let count = index.entries.len();
    index::snapshot::save(Path::new(&cfg.snapshot_path), &index)?;
    Ok(response(vec![
        ("ok", Json::B(true)),
        ("v", Json::U(1)),
        ("fresh", Json::B(true)),
        ("file_count", Json::U(count as u64)),
        ("config_path", Json::S(cfg.config_path.clone())),
        ("overridden", overridden_json(cfg)),
    ]))
}

fn search(cfg: &mut config::Config, args: &Args) -> Result<String> {
    if args.flags.iter().any(|f| f == "regex") {
        return Err(AppError::new("FEATURE_NOT_READY", "正则模式这一版还没接上"));
    }
    let text = args.values.get("text").and_then(|v| v.first())
        .ok_or_else(|| AppError::new("INVALID_ARGUMENT", "search 要用 --text 给关键词"))?
        .clone();
    let base = match args.values.get("from-snapshot").and_then(|v| v.first()) {
        Some(p) => p.clone(),
        None => {
            return Err(AppError::new(
                "FEATURE_NOT_READY",
                "常驻服务这一版还没接上；要查旧清单请显式写 --from-snapshot",
            ));
        }
    };
    let (index, snapshot_at) = index::snapshot::load(Path::new(&base))?;
    let limit = args.values.get("limit")
        .and_then(|v| v.first())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(cfg.default_limit);
    let case_sensitive = args.flags.iter().any(|f| f == "case-sensitive") || cfg.case_sensitive;
    let cursor = args.values.get("cursor").and_then(|v| v.first()).map(|s| s.as_str());
    let (total, page, next) = index.search(&text, case_sensitive, limit, cursor, cfg.max_batch);
    let items: Vec<Json> = page.iter().map(|e| index::entry_json(*e)).collect();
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

fn run() -> Result<String> {
    let raw: Vec<String> = std::env::args().collect();
    let action = raw.get(1)
        .ok_or_else(|| AppError::new("INVALID_ARGUMENT", "要给出动作：build / serve / search"))?
        .clone();
    let args = parse_args(&raw[2..])?;
    let mut cfg = config::load(
        args.values.get("config").and_then(|v| v.first()).map(|s| s.as_str())
    )?;
    match action.as_str() {
        "build" => build(&mut cfg, &args),
        "search" => search(&mut cfg, &args),
        "serve" => Err(AppError::new(
            "FEATURE_NOT_READY",
            "常驻模式与本地通道这一版还没接上",
        )),
        _ => Err(AppError::new("INVALID_ARGUMENT", format!("不认识的动作：{}", action))),
    }
}

fn main() {
    match run() {
        Ok(out) => println!("{}", out),
        Err(e) => {
            eprintln!("{}", e.to_json());
            process::exit(e.exit_code());
        }
    }
}
