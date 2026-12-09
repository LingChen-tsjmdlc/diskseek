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
