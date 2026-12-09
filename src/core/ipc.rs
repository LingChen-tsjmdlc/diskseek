use crate::error::Result;
use std::io;

pub trait Conn: Send {
    /// 从连接读一行，以换行符为界。
    fn read_line(&mut self) -> io::Result<Option<String>>;
    fn write_line(&mut self, line: &str) -> io::Result<()>;
}

pub trait Listen {
    /// 接受一个客户端连接。
    fn accept(&mut self) -> io::Result<Box<dyn Conn>>;
}

/// 从缓冲区切出完整的一行。
fn take_line(buf: &mut Vec<u8>) -> Option<String> {
    let pos = buf.iter().position(|&b| b == b'\n')?;
    let mut line: Vec<u8> = buf.drain(..=pos).collect();
    line.pop();
    if line.last() == Some(&b'\r') { line.pop(); }
    Some(String::from_utf8_lossy(&line).to_string())
}

#[allow(unused_imports)]
pub use imp::{client, server, Client, Server};

#[cfg(unix)]
mod imp {
    use super::{take_line, Conn, Listen, Result};
    use crate::error::AppError;
    use std::fs;
    use std::io::{self, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    pub struct Server(UnixListener);
    pub struct Client { stream: UnixStream, buf: Vec<u8> }

    /// 创建监听端，等待客户端接入。
    /// # Errors
    /// 通道不可用或读写失败时返回 `IPC_ERROR`。
    pub fn server(path: &str) -> Result<Server> {
        if fs::metadata(path).is_ok() {
            if UnixStream::connect(path).is_ok() {
                return Err(AppError::new("INTERNAL", "本地通道已被占用，不接管"));
            }
            let _ = fs::remove_file(path);
        }
        let l = UnixListener::bind(path)
            .map_err(|e| AppError::new("PERMISSION_DENIED", format!("建不了本地通道：{}", e)))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| AppError::new("PERMISSION_DENIED", format!("通道权限设不了：{}", e)))?;
        l.set_nonblocking(true).map_err(|e| AppError::new("INTERNAL", e.to_string()))?;
        Ok(Server(l))
    }

    impl Listen for Server {
        /// 接受一个客户端连接。
        fn accept(&mut self) -> io::Result<Box<dyn Conn>> {
            let (s, _) = self.0.accept()?;
            Ok(Box::new(Client { stream: s, buf: Vec::new() }))
        }
    }

    /// 按通道名连接服务端。
    /// # Errors
    /// 通道不可用或读写失败时返回 `IPC_ERROR`。
    pub fn client(path: &str) -> Result<Client> {
        let s = UnixStream::connect(path).map_err(|_| {
            AppError::new("SERVICE_NOT_RUNNING", "连不上常驻服务，不会退回旧快照")
        })?;
        Ok(Client { stream: s, buf: Vec::new() })
    }

    impl Conn for Client {
        /// 从连接读一行，以换行符为界。
        fn read_line(&mut self) -> io::Result<Option<String>> {
            loop {
                if let Some(line) = take_line(&mut self.buf) { return Ok(Some(line)); }
                let mut tmp = [0u8; 4096];
                let n = self.stream.read(&mut tmp)?;
                if n == 0 {
                    if self.buf.is_empty() { return Ok(None); }
                    let line = String::from_utf8_lossy(&self.buf).to_string();
                    self.buf.clear();
                    return Ok(Some(line));
                }
                self.buf.extend_from_slice(&tmp[..n]);
            }
        }

        /// 写入一行并追加换行。
        fn write_line(&mut self, line: &str) -> io::Result<()> {
            self.stream.write_all(line.as_bytes())?;
            self.stream.write_all(b"\n")?;
            self.stream.flush()
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::{take_line, Conn, Listen, Result};
    use crate::error::AppError;
    use crate::platform::security::Security;
    use std::ffi::c_void;
    use std::io;

    const DUPLEX: u32 = 3;
    const FIRST_INSTANCE: u32 = 0x0008_0000;
    const NONBLOCKING: u32 = 1;
    const REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const CLIENT_IDENTIFICATION: u32 = 0x0011_0000;

    type Handle = *mut c_void;

    unsafe extern "system" {
        /// 创建命名管道实例。
        fn CreateNamedPipeW(name: *const u16, open_mode: u32, pipe_mode: u32,
            max_instances: u32, out_buf: u32, in_buf: u32, timeout: u32,
            sec: *mut c_void) -> Handle;
        /// 等待客户端连上管道。
        fn ConnectNamedPipe(h: Handle, ov: *mut c_void) -> i32;
        fn SetNamedPipeHandleState(h: Handle, mode: *const u32, count: *const u32, timeout: *const u32) -> i32;
        /// 从句柄读取数据。
        fn ReadFile(h: Handle, buf: *mut u8, n: u32, got: *mut u32, ov: *mut c_void) -> i32;
        fn WriteFile(h: Handle, buf: *const u8, n: u32, written: *mut u32, ov: *mut c_void) -> i32;
        /// 关闭系统句柄。
        fn CloseHandle(h: Handle) -> i32;
        fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
            disp: u32, flags: u32, template: Handle) -> Handle;
        /// 等待管道实例可用。
        fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    }

    /// 把通道名转成 Windows 管道路径。
    fn pipe_name(path: &str) -> Vec<u16> {
        let part: String = path.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(180)
            .collect();
        format!("\\\\.\\pipe\\diskseek_{}", part)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    /// 判断句柄是否无效。
    fn invalid(h: Handle) -> bool { h as isize == -1 }

    pub struct Server { name: Vec<u16>, guard: Option<Handle>, security: Security }
    pub struct Client { h: Handle, buf: Vec<u8> }

    unsafe impl Send for Client {}

    /// 创建单个管道实例。
    fn instance(name: &[u16], security: &Security, first: bool) -> io::Result<Handle> {
        let mut attrs = security.attributes();
        let mode = DUPLEX | if first { FIRST_INSTANCE } else { 0 };
        let h = unsafe {
            CreateNamedPipeW(name.as_ptr(), mode, REJECT_REMOTE_CLIENTS | NONBLOCKING, 16, 65536, 65536, 0,
                (&mut attrs as *mut crate::platform::security::Attributes).cast())
        };
        if invalid(h) { Err(io::Error::last_os_error()) } else { Ok(h) }
    }

    /// 创建监听端，等待客户端接入。
    /// # Errors
    /// 通道不可用或读写失败时返回 `IPC_ERROR`。
    pub fn server(path: &str) -> Result<Server> {
        let name = pipe_name(path);
        let security = Security::owner_and_system(false).map_err(|e| {
            AppError::new("PERMISSION_DENIED", format!("不能设置本地通道权限：{e}"))
        })?;
        let guard = instance(&name, &security, true).map_err(|e| {
            AppError::new("PERMISSION_DENIED", format!("不能创建独占本地通道：{e}"))
        })?;
        Ok(Server { name, guard: Some(guard), security })
    }

    impl Drop for Server {
        /// 释放连接占用的句柄。
        fn drop(&mut self) {
            if let Some(h) = self.guard.take() {
                unsafe { CloseHandle(h); }
            }
        }
    }

    impl Listen for Server {
        /// 接受一个客户端连接。
        fn accept(&mut self) -> io::Result<Box<dyn Conn>> {
            let h = match self.guard.take() {
                Some(h) => h,
                None => instance(&self.name, &self.security, false)?,
            };
            let ok = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) };
            if ok == 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(535) => {},
                    Some(536) => { self.guard = Some(h); return Err(e); }
                    _ => { unsafe { CloseHandle(h); } return Err(e); }
                }
            }
            if unsafe { SetNamedPipeHandleState(h, &0, std::ptr::null(), std::ptr::null()) } == 0 {
                let error = io::Error::last_os_error();
                unsafe { CloseHandle(h); }
                return Err(error);
            }
            Ok(Box::new(Client { h, buf: Vec::new() }))
        }
    }

    /// 按通道名连接服务端。
    /// # Errors
    /// 通道不可用或读写失败时返回 `IPC_ERROR`。
    pub fn client(path: &str) -> Result<Client> {
        let name = pipe_name(path);
        let open = || unsafe {
            CreateFileW(name.as_ptr(), 0x80000000 | 0x40000000, 0,
                std::ptr::null_mut(), 3, 0x80 | CLIENT_IDENTIFICATION, std::ptr::null_mut())
        };
        let mut h = open();
        if invalid(h) {
            let mut error = io::Error::last_os_error();
            if error.raw_os_error() == Some(231) {
                if unsafe { WaitNamedPipeW(name.as_ptr(), 2000) } != 0 {
                    h = open();
                    if !invalid(h) { return Ok(Client { h, buf: Vec::new() }); }
                }
                error = io::Error::last_os_error();
            }
            return Err(match error.raw_os_error() {
                Some(5) => AppError::new("PERMISSION_DENIED", "没有权限连接本地通道，只能本人和系统账户连"),
                Some(2 | 3) => AppError::new("SERVICE_NOT_RUNNING", "连不上常驻服务，不会退回旧快照"),
                Some(121 | 231) => AppError::new("IPC_BUSY", "索引连接正在处理其他请求"),
                _ => AppError::new("INTERNAL", format!("本地通道连接失败：{error}")),
            });
        }
        Ok(Client { h, buf: Vec::new() })
    }

    impl Conn for Client {
        /// 从连接读一行，以换行符为界。
        fn read_line(&mut self) -> io::Result<Option<String>> {
            loop {
                if let Some(line) = take_line(&mut self.buf) { return Ok(Some(line)); }
                let mut tmp = [0u8; 4096];
                let mut got: u32 = 0;
                let ok = unsafe {
                    ReadFile(self.h, tmp.as_mut_ptr(), 4096, &mut got, std::ptr::null_mut())
                };
                if ok == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() == Some(109) {
                        if self.buf.is_empty() { return Ok(None); }
                        let line = String::from_utf8_lossy(&self.buf).to_string();
                        self.buf.clear();
                        return Ok(Some(line));
                    }
                    return Err(e);
                }
                if got == 0 {
                    if self.buf.is_empty() { return Ok(None); }
                    let line = String::from_utf8_lossy(&self.buf).to_string();
                    self.buf.clear();
                    return Ok(Some(line));
                }
                self.buf.extend_from_slice(&tmp[..got as usize]);
            }
        }

        /// 写入一行并追加换行。
        fn write_line(&mut self, line: &str) -> io::Result<()> {
            let mut data = line.as_bytes().to_vec();
            data.push(b'\n');
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(self.h, data.as_ptr(), data.len() as u32, &mut written,
                    std::ptr::null_mut())
            };
            if ok == 0 { return Err(io::Error::last_os_error()); }
            Ok(())
        }
    }

    impl Drop for Client {
        /// 释放连接占用的句柄。
        fn drop(&mut self) {
            unsafe { CloseHandle(self.h); }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::platform::security::as_anonymous;

        #[test]
        /// 验证匿名访问被拒、属主可连。
        fn windows_pipe_rejects_anonymous_and_accepts_owner() {
            let path = format!("ipc-test-{}", std::process::id());
            let mut listener = server(&path).unwrap();
            assert!(server(&path).is_err());
            let open_other = as_anonymous(|| client(&path));
            assert!(open_other.is_err());
            let mut sender = client(&path).unwrap();
            let mut receiver = listener.accept().unwrap();
            sender.write_line("hello").unwrap();
            assert_eq!(receiver.read_line().unwrap().as_deref(), Some("hello"));
            receiver.write_line("ok").unwrap();
            assert_eq!(sender.read_line().unwrap().as_deref(), Some("ok"));
        }
    }
}
