use crate::{
    client::{Client, Failure, Status},
    config,
};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const START_TIMEOUT: Duration = Duration::from_secs(15);

pub enum Connection {
    Connecting,
    Starting,
    Ready(Status),
    Failed(Failure),
}

pub struct Engine {
    client: Client,
    child: Option<(Child, Instant)>,
    startup_failure: Option<Failure>,
}

impl Engine {
    /// 创建连接状态机。
    pub fn new(client: Client) -> Self {
        Self {
            client,
            child: None,
            startup_failure: None,
        }
    }

    /// 推进一次连接检查。
    pub fn tick(&mut self, retry: bool) -> Connection {
        self.tick_with(retry, Client::status, spawn)
    }

    /// 以可注入的探测与启动逻辑推进连接检查。
    fn tick_with(
        &mut self,
        retry: bool,
        probe: impl FnOnce(&Client) -> Result<Status, Failure>,
        launch: impl FnOnce(&Client) -> Result<Child, Failure>,
    ) -> Connection {
        if retry {
            self.startup_failure = None;
        }
        match probe(&self.client) {
            Ok(status) => {
                self.child = None;
                self.startup_failure = None;
                return Connection::Ready(status);
            }
            Err(error) if error.code == "IPC_BUSY" => return Connection::Connecting,
            Err(error) if error.code != "SERVICE_NOT_RUNNING" => return Connection::Failed(error),
            Err(error) if self.client.attach_only => return Connection::Failed(error),
            Err(_) => {}
        }
        if let Some((child, since)) = self.child.as_mut() {
            match child.try_wait() {
                Ok(None) if since.elapsed() < START_TIMEOUT => return Connection::Starting,
                Ok(None) => {
                    return Connection::Failed(Failure::new(
                        "ENGINE_TIMEOUT",
                        "索引进程没有按时响应。可以重试连接。",
                    ));
                }
                result => {
                    self.child = None;
                    if matches!(result, Ok(Some(status)) if status.code() == Some(75)) {
                        return Connection::Connecting;
                    }
                    let note = match result {
                        Ok(Some(status)) => format!(
                            "索引进程已退出（{status}）。请检查配置和数据目录的访问权限，再重试。"
                        ),
                        _ => "无法检查索引进程。请重试。".into(),
                    };
                    let failure = Failure::new("ENGINE_EXITED", note);
                    self.startup_failure = Some(failure.clone());
                    return Connection::Failed(failure);
                }
            }
        }
        if let Some(failure) = &self.startup_failure {
            return Connection::Failed(failure.clone());
        }
        match launch(&self.client) {
            Ok(child) => {
                self.child = Some((child, Instant::now()));
                Connection::Starting
            }
            Err(error) => {
                self.startup_failure = Some(error.clone());
                Connection::Failed(error)
            }
        }
    }
}

/// 启动自身的后台索引进程。
fn spawn(client: &Client) -> Result<Child, Failure> {
    let exe = std::env::current_exe().map_err(|e| Failure::new("ENGINE_LAUNCH", e.to_string()))?;
    let mut command = Command::new(exe);
    command
        .arg("--index-worker")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = &client.config_path {
        command.arg(path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .spawn()
        .map_err(|e| Failure::new("ENGINE_LAUNCH", format!("无法启动索引进程：{e}")))
}

#[cfg(windows)]
/// 按平台启动正式服务或磁盘索引预览。
fn start_backend(mut cfg: config::Config) -> diskseek::error::Result<String> {
    cfg.socket_path = "diskseek-preview-ui".into();
    let home = diskseek::data::expand("~/.diskseek/disk-index")?;
    diskseek::serve::start_disk_preview(cfg, std::path::PathBuf::from(home))
}

#[cfg(not(windows))]
/// 按平台启动正式服务或磁盘索引预览。
fn start_backend(cfg: config::Config) -> diskseek::error::Result<String> {
    diskseek::serve::start(cfg)
}

/// 以后台进程模式运行索引服务。
/// # Errors
/// 索引进程启动或连接失败时转成界面失败。
pub fn run_worker(path: Option<&str>) -> diskseek::error::Result<()> {
    let mut cfg = config::load(path)?;
    if cfg.roots.is_empty() {
        cfg.roots = default_roots();
    }
    cfg.progress = false;
    let socket = {
        #[cfg(windows)]
        { "diskseek-preview-ui".to_string() }
        #[cfg(not(windows))]
        { cfg.socket_path.clone() }
    };
    match start_backend(cfg) {
        Err(error) if error.code == "PERMISSION_DENIED" => {
            if diskseek::ipc::client(&socket).is_ok() {
                std::process::exit(75);
            }
            Err(error)
        }
        result => result.map(|_| ()),
    }
}

#[cfg(windows)]
/// 枚举本机固定磁盘作为默认索引根。
fn default_roots() -> Vec<String> {
    unsafe extern "system" {
        /// 读取逻辑驱动器位图。
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    let drives = unsafe { GetLogicalDrives() };
    let roots: Vec<_> = (0..26)
        .filter_map(|i| {
            let drive = b'A' + i;
            let path = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
            (drives & (1 << i) != 0 && unsafe { GetDriveTypeW(path.as_ptr()) } == 3)
                .then(|| format!("{}:/", char::from(drive)))
        })
        .collect();
    roots
}

#[cfg(not(windows))]
/// 枚举本机固定磁盘作为默认索引根。
fn default_roots() -> Vec<String> {
    diskseek::data::expand("~").into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造测试用客户端。
    fn client(attach_only: bool) -> Client {
        Client {
            socket: String::new(),
            config_path: None,
            attach_only,
        }
    }

    #[test]
    /// 验证复用已有服务不再启动。
    fn reuses_existing_index_without_launching_another() {
        let connected = Status {
            state: "ready".into(),
            count: 50,
            fresh: true,
            progress: None,
            reason: None,
            generation: 0,
            browse_and_kind_filter: true,
        };
        let result = Engine::new(client(false)).tick_with(
            false,
            |_| Ok(connected),
            |_| panic!("must reuse"),
        );
        assert!(matches!(result, Connection::Ready(s) if s.count == 50));
    }

    #[test]
    /// 验证仅在缺失时启动且重试需用户操作。
    fn autostarts_only_when_missing_and_only_retries_after_user_action() {
        fn missing(_: &Client) -> Result<Status, Failure> {
            Err(Failure::new("SERVICE_NOT_RUNNING", "missing"))
        }
        /// 模拟启动失败。
        fn launch_fails(_: &Client) -> Result<Child, Failure> {
            Err(Failure::new("ENGINE_LAUNCH", "launch failed"))
        }
        let mut engine = Engine::new(client(false));
        assert!(
            matches!(engine.tick_with(false, missing, launch_fails), Connection::Failed(e) if e.code == "ENGINE_LAUNCH")
        );
        assert!(
            matches!(engine.tick_with(false, missing, |_| panic!("must not loop")), Connection::Failed(e) if e.code == "ENGINE_LAUNCH")
        );
        assert!(
            matches!(engine.tick_with(true, missing, launch_fails), Connection::Failed(e) if e.code == "ENGINE_LAUNCH")
        );
        assert!(
            matches!(Engine::new(client(true)).tick_with(false, missing, |_| panic!("attach only")), Connection::Failed(e) if e.code == "SERVICE_NOT_RUNNING")
        );
        assert!(matches!(
            Engine::new(client(false)).tick_with(
                false,
                |_| Err(Failure::new("IPC_BUSY", "busy")),
                |_| panic!("must not duplicate")
            ),
            Connection::Connecting
        ));
    }
}
