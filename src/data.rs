use crate::error::{AppError, Result};
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_CONFIG: &str = "\
# diskseek 配置（程序启动时自动生成）
# 删掉这个文件，下次启动会用内置默认值重新生成一份。
# 路径不写就用 ~/.diskseek/ 下的默认位置；想改就取消注释，写绝对路径或 ~/ 开头。

[scope]
# roots = [\"D:/\"]
# excludes = [\"**/.git/**\", \"**/node_modules/**\"]

[paths]
# snapshot = \"~/.diskseek/index/index.snap\"
# socket = \"~/.diskseek/diskseek.sock\"
# service_record = \"~/.diskseek/changes.log\"
# state = \"~/.diskseek/state\"

[freshness]
reconcile_interval_secs = 300
poll_interval_secs = 2
low_priority = true
quick_check_on_start = true

[collection]
index_extra_fields = false
macos_file_events = false
native_collector = true
mft_first = true
request_elevation = true

[output]
default_limit = 100
case_sensitive = false
progress = false
max_batch = 1000
";

fn home() -> Result<PathBuf> {
    for key in ["USERPROFILE", "HOME"] {
        if let Ok(v) = std::env::var(key) {
            if !v.is_empty() {
                return Ok(PathBuf::from(v));
            }
        }
    }
    Err(AppError::new("PERMISSION_DENIED", "找不到用户主目录"))
}

pub fn root() -> Result<PathBuf> {
    Ok(home()?.join(".diskseek"))
}

// ~ 指主目录本身，不是数据目录；默认值里已经写了 .diskseek 这一层。
pub fn expand(s: &str) -> Result<String> {
    if s == "~" {
        return Ok(home()?.to_string_lossy().replace('\\', "/"));
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        return Ok(home()?.join(rest).to_string_lossy().replace('\\', "/"));
    }
    Ok(s.to_string())
}

pub fn config_path() -> Result<String> {
    Ok(root()?.join("config.toml").to_string_lossy().replace('\\', "/"))
}

fn tighten(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

// 首次运行把数据目录和默认配置一次建好；已有文件一律不覆盖。
pub fn ensure() -> Result<()> {
    let r = root()?;
    fs::create_dir_all(&r)
        .map_err(|e| AppError::new("PERMISSION_DENIED", format!("建不了 {}：{}", r.display(), e)))?;
    tighten(&r, 0o700);
    for sub in ["index", "state"] {
        let d = r.join(sub);
        fs::create_dir_all(&d)
            .map_err(|e| AppError::new("PERMISSION_DENIED", format!("建不了 {}：{}", d.display(), e)))?;
        tighten(&d, 0o700);
    }
    let p = r.join("config.toml");
    if !p.exists() {
        fs::write(&p, DEFAULT_CONFIG)
            .map_err(|e| AppError::new("PERMISSION_DENIED", format!("写不了默认配置：{}", e)))?;
        tighten(&p, 0o600);
    }
    Ok(())
}

pub fn ensure_state_dir(dir: &str) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| {
        AppError::new("PERMISSION_DENIED", format!("建不了 {}：{}", dir, e))
    })?;
    tighten(std::path::Path::new(dir), 0o700);
    Ok(())
}

// 命令行覆盖了快照位置时，把它的父目录建出来，避免写快照失败。
pub fn ensure_parent(path: &str) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                AppError::new("PERMISSION_DENIED", format!("建不了 {}：{}", parent.display(), e))
            })?;
        }
    }
    Ok(())
}
