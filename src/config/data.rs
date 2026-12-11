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
# disk_index = \"~/.diskseek/disk-index\"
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
progress = true
max_batch = 1000
";

/// 返回当前用户主目录。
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

/// 返回 diskseek 数据根目录。
/// # Errors
/// 目录或文件权限不足时返回错误。
pub fn root() -> Result<PathBuf> {
    Ok(home()?.join(".diskseek"))
}

// ~ 指主目录本身，不是数据目录；默认值里已经写了 .diskseek 这一层。
/// 把 ~/ 前缀展开成绝对路径。
/// # Errors
/// 目录或文件权限不足时返回错误。
pub fn expand(s: &str) -> Result<String> {
    if s == "~" {
        return Ok(home()?.to_string_lossy().replace('\\', "/"));
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        return Ok(home()?.join(rest).to_string_lossy().replace('\\', "/"));
    }
    Ok(s.to_string())
}

/// 返回默认配置文件路径。
/// # Errors
/// 目录或文件权限不足时返回错误。
pub fn config_path() -> Result<String> {
    Ok(root()?.join("config.toml").to_string_lossy().replace('\\', "/"))
}

/// 构造限定本人与系统的安全描述符。
fn permission(path: &Path, e: std::io::Error) -> AppError {
    AppError::new("PERMISSION_DENIED", format!("不能准备 {}：{}", path.display(), e))
}

/// 以受限权限创建目录。
fn private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    return crate::platform::security::Security::owner_and_system(true)?.create_dir(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        if let Err(e) = builder.create(path) {
            if e.kind() != std::io::ErrorKind::AlreadyExists { return Err(e); }
        }
        if !fs::symlink_metadata(path)?.is_dir() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "数据目录不能指向链接"));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
}

/// 为新建的索引代设置仅本用户可用的目录权限。
pub(crate) fn create_index_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    return crate::platform::security::Security::owner_and_system(true)?.create_new_dir(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
}

/// 恢复现有索引目录的私有权限。
pub(crate) fn protect_index_dir(path: &Path) -> Result<()> {
    private_dir(path).map_err(|error| permission(path, error))
}

/// 以受限权限创建文件。
fn private_file(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "配置必须是普通文件"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "配置不能指向链接"));
        }
        crate::platform::security::Security::owner_and_system(false)?.protect_path(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
}

/// 确保数据目录与默认配置存在。
/// # Errors
/// 目录或文件权限不足时返回错误。
pub fn ensure() -> Result<()> {
    use std::io::Write;
    let r = root()?;
    private_dir(&r).map_err(|e| permission(&r, e))?;
    let p = r.join("config.toml");
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(&p) {
        Ok(mut f) => f.write_all(DEFAULT_CONFIG.as_bytes()).map_err(|e| permission(&p, e))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {},
        Err(e) => return Err(permission(&p, e)),
    }
    private_file(&p).map_err(|e| permission(&p, e))
}

/// 给自己写的数据文件上锁：拒绝链接，只让当前用户和系统账户访问。
/// 用配置把文件放到别处时，靠这一步兜住父目录没有继承权限的情况。
/// # Errors
/// 目录或文件权限不足时返回错误。
pub fn protect_file(path: &str) -> Result<()> {
    let p = Path::new(path);
    private_file(p).map_err(|e| permission(p, e))
}

/// 在保存 macOS 文件系统事件游标时准备状态目录。
/// # Errors
/// 目录或文件权限不足时返回错误。
#[cfg(target_os = "macos")]
pub(crate) fn ensure_state_dir(dir: &str) -> Result<()> {
    let path = Path::new(dir);
    if path == root()?.join("state") {
        return private_dir(path).map_err(|e| permission(path, e));
    }
    fs::create_dir_all(path).map_err(|e| permission(path, e))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::platform::security::{as_anonymous, describe};

    #[test]
    /// 验证默认权限仅属主与系统可访问。
    fn windows_default_permissions_allow_owner_and_system_only() {
        let dir = std::env::temp_dir().join(format!("diskseek-acl-test-{}", std::process::id()));
        private_dir(&dir).unwrap();
        let file = dir.join("config.toml");
        fs::write(&file, "private").unwrap();
        private_file(&file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "private");

        // 规则里必须有系统账户，且不能让其他用户进得来。
        let acl = describe(&dir).unwrap();
        assert!(acl.contains(";SY)"), "目录规则缺少系统账户：{acl}");
        assert!(acl.starts_with("D:P"), "目录规则应禁止继承：{acl}");
        assert_eq!(acl.matches("(A;").count(), 2, "只应有本人和系统账户：{acl}");

        assert!(as_anonymous(|| fs::read(&file)).is_err());
        assert!(as_anonymous(|| fs::OpenOptions::new().write(true).open(&file)).is_err());
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&dir).unwrap();
    }
}

// 命令行覆盖了快照位置时，把它的父目录建出来，避免写快照失败。
/// 确保目标文件的父目录存在。
/// # Errors
/// 目录或文件权限不足时返回错误。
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
