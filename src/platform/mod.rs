use crate::config::Config;
use crate::error::Result;
use crate::event::FsEvent;

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub mod usn;
#[cfg(windows)]
pub mod mft;
#[cfg(windows)]
pub mod elevation;
#[cfg(windows)]
pub mod security;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod linux;

pub trait NativeCollector: Send {
    /// 取出本轮原生事件。
    fn poll(&mut self) -> Result<Vec<FsEvent>>;
    fn name(&self) -> &'static str;
    /// 返回降级原因。
    fn degraded_reason(&self) -> Option<String>;
}

/// 把系统路径转成索引使用的路径。
pub(crate) fn index_path(path: &str) -> String {
    #[cfg(windows)]
    return usn::disk_path(path);
    #[cfg(unix)]
    path.to_owned()
}

/// 返回适用于路径的磁盘索引分组。
pub(crate) fn disk_group(#[cfg_attr(unix, allow(unused_variables))] path: &str) -> String {
    #[cfg(windows)]
    if let Some(volume) = mft::volume_of(path) {
        return volume;
    }
    "other".into()
}

/// 创建供磁盘索引使用的原生采集器。
pub(crate) fn create_for_index(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    #[cfg(windows)]
    return windows::create_bounded(cfg);
    #[cfg(unix)]
    create(cfg)
}

#[cfg(windows)]
/// 按平台创建原生采集器。
/// # Errors
/// 当前平台的采集器初始化失败时返回错误。
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    windows::create(cfg)
}

// 后台线程降优先级，别让全量对账抢前台查询的 CPU。非 Windows 暂不生效。
#[cfg(windows)]
/// 降低后台线程优先级。
pub fn lower_background_priority() -> bool {
    windows::lower_priority()
}

#[cfg(not(windows))]
/// 降低后台线程优先级。
pub fn lower_background_priority() -> bool { false }

#[cfg(target_os = "macos")]
/// 按平台创建原生采集器。
/// # Errors
/// 当前平台的采集器初始化失败时返回错误。
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    macos::create(cfg)
}

#[cfg(target_os = "linux")]
/// 按平台创建原生采集器。
/// # Errors
/// 当前平台的采集器初始化失败时返回错误。
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    linux::create(cfg)
}
