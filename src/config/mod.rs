pub mod data;
use crate::error::{AppError, Result};
use std::fs;
use std::path::Path;

#[derive(Clone)]
pub struct Config {
    pub roots: Vec<String>,
    pub excludes: Vec<String>,
    pub snapshot_path: String,
    pub socket_path: String,
    pub service_record_path: String,
    pub state_dir: String,
    pub disk_index_path: String,
    pub reconcile_interval_secs: u64,
    pub poll_interval_secs: u64,
    pub low_priority: bool,
    pub quick_check_on_start: bool,
    pub index_extra_fields: bool,
    pub macos_file_events: bool,
    pub native_collector: bool,
    pub mft_first: bool,
    pub request_elevation: bool,
    pub default_limit: usize,
    pub case_sensitive: bool,
    pub progress: bool,
    pub max_batch: usize,
    pub config_path: String,
    pub config_source: String,
    pub overridden: Vec<String>,
}

impl Default for Config {
    /// 给出默认配置。
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            excludes: vec!["**/.git/**".into(), "**/node_modules/**".into()],
            snapshot_path: "~/.diskseek/index/index.snap".into(),
            #[cfg(windows)]
            socket_path: "diskseek-preview-ui".into(),
            #[cfg(not(windows))]
            socket_path: "~/.diskseek/diskseek.sock".into(),
            service_record_path: "~/.diskseek/changes.log".into(),
            state_dir: "~/.diskseek/state".into(),
            disk_index_path: "~/.diskseek/disk-index".into(),
            reconcile_interval_secs: 300,
            poll_interval_secs: 2,
            low_priority: true,
            quick_check_on_start: true,
            index_extra_fields: false,
            macos_file_events: false,
            native_collector: true,
            mft_first: true,
            request_elevation: true,
            default_limit: 100,
            case_sensitive: false,
            progress: true,
            max_batch: 1000,
            config_path: "~/.diskseek/config.toml".into(),
            config_source: "default".into(),
            overridden: Vec::new(),
        }
    }
}

enum Val {
    Str(String),
    Int(i64),
    Bool(bool),
    List(Vec<String>),
}

/// 构造配置解析错误。
fn err(line_no: usize, key: &str, why: &str) -> AppError {
    AppError::new("CONFIG_INVALID", format!("第 {} 行 {}：{}", line_no, key, why))
}

/// 去掉 TOML 行内注释。
fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in line.bytes().enumerate() {
        if in_string {
            if escaped { escaped = false; continue; }
            if b == b'\\' { escaped = true; continue; }
            if b == b'"' { in_string = false; }
        } else if b == b'"' {
            in_string = true;
        } else if b == b'#' {
            return &line[..i];
        }
    }
    line
}

/// 解析带引号的字符串值。
fn parse_string(v: &str, line_no: usize, key: &str) -> Result<String> {
    let mut chars = v.chars();
    if chars.next() != Some('"') {
        return Err(err(line_no, key, "这里要写带引号的字符串"));
    }
    let mut out = String::new();
    loop {
        match chars.next() {
            None => return Err(err(line_no, key, "字符串缺结束引号")),
            Some('"') => break,
            Some('\\') => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(c) => out.push(c),
                None => return Err(err(line_no, key, "转义写了一半")),
            },
            Some(c) => out.push(c),
        }
    }
    if chars.next().is_some() {
        return Err(err(line_no, key, "引号后面还有多余内容"));
    }
    Ok(out)
}

/// 按类型解析配置值。
fn parse_value(raw: &str, line_no: usize, key: &str) -> Result<Val> {
    let v = raw.trim();
    if v.starts_with('"') {
        return Ok(Val::Str(parse_string(v, line_no, key)?));
    }
    if v == "true" { return Ok(Val::Bool(true)); }
    if v == "false" { return Ok(Val::Bool(false)); }
    if v.starts_with('[') && v.ends_with(']') {
        let inner = &v[1..v.len() - 1];
        let mut list = Vec::new();
        for part in inner.split(',') {
            let p = part.trim();
            if p.is_empty() { continue; }
            list.push(parse_string(p, line_no, key)?);
        }
        return Ok(Val::List(list));
    }
    match v.parse::<i64>() {
        Ok(n) => Ok(Val::Int(n)),
        Err(_) => Err(AppError::new(
            "CONFIG_UNSUPPORTED",
            format!("第 {} 行 {}：不支持的写法", line_no, key),
        )),
    }
}

/// 校验正整数配置。
fn positive(n: i64, line_no: usize, key: &str) -> Result<u64> {
    if n <= 0 {
        return Err(err(line_no, key, "这里要是大于 0 的整数"));
    }
    Ok(n as u64)
}

/// 把 TOML 文本应用到配置。
fn apply_toml(cfg: &mut Config, text: &str) -> Result<()> {
    let mut section = String::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(line).trim();
        if line.is_empty() { continue; }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        let (k, v) = line.split_once('=')
            .ok_or_else(|| err(line_no, line, "不是 键 = 值 的写法"))?;
        let key = if section.is_empty() {
            k.trim().to_string()
        } else {
            format!("{}.{}", section, k.trim())
        };
        if matches!(key.as_str(),
            "security.channel_mode" | "freshness.deadline_ms" | "freshness.overflow_policy")
        {
            return Err(AppError::new(
                "CONFIG_UNSUPPORTED",
                format!("第 {} 行 {}：这一项写死，不许配", line_no, key),
            ));
        }
        let val = parse_value(v, line_no, &key)?;
        match (key.as_str(), val) {
            ("scope.roots", Val::List(x)) => cfg.roots = x,
            ("scope.excludes", Val::List(x)) => cfg.excludes = x,
            ("paths.snapshot", Val::Str(x)) => cfg.snapshot_path = x,
            ("paths.socket", Val::Str(x)) => cfg.socket_path = x,
            ("paths.service_record", Val::Str(x)) => cfg.service_record_path = x,
            ("paths.state", Val::Str(x)) => cfg.state_dir = x,
            ("paths.disk_index", Val::Str(x)) => cfg.disk_index_path = x,
            ("freshness.reconcile_interval_secs", Val::Int(n)) =>
                cfg.reconcile_interval_secs = positive(n, line_no, &key)?,
            ("freshness.poll_interval_secs", Val::Int(n)) =>
                cfg.poll_interval_secs = positive(n, line_no, &key)?,
            ("freshness.low_priority", Val::Bool(x)) => cfg.low_priority = x,
            ("freshness.quick_check_on_start", Val::Bool(x)) => cfg.quick_check_on_start = x,
            ("collection.index_extra_fields", Val::Bool(x)) => cfg.index_extra_fields = x,
            ("collection.macos_file_events", Val::Bool(x)) => cfg.macos_file_events = x,
            ("collection.native_collector", Val::Bool(x)) => cfg.native_collector = x,
            ("collection.mft_first", Val::Bool(x)) => cfg.mft_first = x,
            ("collection.request_elevation", Val::Bool(x)) => cfg.request_elevation = x,
            ("output.default_limit", Val::Int(n)) =>
                cfg.default_limit = positive(n, line_no, &key)? as usize,
            ("output.case_sensitive", Val::Bool(x)) => cfg.case_sensitive = x,
            ("output.progress", Val::Bool(x)) => cfg.progress = x,
            ("output.max_batch", Val::Int(n)) =>
                cfg.max_batch = positive(n, line_no, &key)? as usize,
            _ => return Err(err(line_no, &key, "未知配置项，或者类型不对")),
        }
    }
    Ok(())
}

/// 加载配置并确保相关目录可写。
/// # Errors
/// 配置不存在、不可读或取值非法时返回错误。
pub fn load(path: Option<&str>) -> Result<Config> {
    if path.is_none() { crate::data::ensure()?; }
    let cfg = load_readonly(path)?;
    crate::data::ensure_parent(&cfg.service_record_path)?;
    crate::data::ensure_parent(&cfg.socket_path)?;
    Ok(cfg)
}

/// 只读取配置，不创建任何目录或文件。
/// # Errors
/// 配置不存在、不可读或取值非法时返回错误。
pub fn load_readonly(path: Option<&str>) -> Result<Config> {
    let mut cfg = Config::default();
    let default_path = crate::data::config_path()?;
    cfg.config_path = crate::data::expand(path.unwrap_or(&default_path))?;
    if !Path::new(&cfg.config_path).exists() {
        if path.is_some() {
            return Err(AppError::new(
                "CONFIG_INVALID", format!("配置文件不存在：{}", cfg.config_path)));
        }
    } else {
        let text = fs::read_to_string(&cfg.config_path)
            .map_err(|e| AppError::new("CONFIG_INVALID", format!("读不了 {}：{}", cfg.config_path, e)))?;
        apply_toml(&mut cfg, &text)?;
        cfg.config_source = "file".into();
    }
    cfg.snapshot_path = crate::data::expand(&cfg.snapshot_path)?;
    cfg.socket_path = crate::data::expand(&cfg.socket_path)?;
    cfg.service_record_path = crate::data::expand(&cfg.service_record_path)?;
    cfg.state_dir = crate::data::expand(&cfg.state_dir)?;
    cfg.disk_index_path = crate::data::expand(&cfg.disk_index_path)?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 验证空数组与布尔项覆盖默认值。
    fn empty_excludes_and_boolean_options_override_defaults() {
        let mut cfg = Config::default();
        apply_toml(&mut cfg, "[scope]\nexcludes = []\n[freshness]\nlow_priority = false\nquick_check_on_start = false\n[collection]\nindex_extra_fields = true\n").unwrap();
        assert!(cfg.excludes.is_empty());
        assert!(!cfg.low_priority && !cfg.quick_check_on_start && cfg.index_extra_fields);
    }

    #[test]
    /// 验证非法间隔与安全项被拒。
    fn rejects_invalid_intervals_and_security_overrides() {
        let mut cfg = Config::default();
        assert_eq!(apply_toml(&mut cfg, "[freshness]\npoll_interval_secs = 0").unwrap_err().code,
            "CONFIG_INVALID");
        assert_eq!(apply_toml(&mut cfg, "[security]\nchannel_mode = 511").unwrap_err().code,
            "CONFIG_UNSUPPORTED");
    }
}
