use crate::error::Result;
use std::io;

pub trait Conn: Send {
    fn read_line(&mut self) -> io::Result<Option<String>>;
    fn write_line(&mut self, line: &str) -> io::Result<()>;
}

pub trait Listen {
    fn accept(&mut self) -> io::Result<Box<dyn Conn>>;
}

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
        Ok(Server(l))
    }

    impl Listen for Server {
        fn accept(&mut self) -> io::Result<Box<dyn Conn>> {
            let (s, _) = self.0.accept()?;
            Ok(Box::new(Client { stream: s, buf: Vec::new() }))
        }
    }

    pub fn client(path: &str) -> Result<Client> {
        let s = UnixStream::connect(path).map_err(|_| {
            AppError::new("SERVICE_NOT_RUNNING", "连不上常驻服务，不会退回旧快照")
        })?;
        Ok(Client { stream: s, buf: Vec::new() })
    }

    impl Conn for Client {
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
    use std::ffi::c_void;
    use std::io;

    type Handle = *mut c_void;

    unsafe extern "system" {
        fn CreateNamedPipeW(name: *const u16, open_mode: u32, pipe_mode: u32,
            max_instances: u32, out_buf: u32, in_buf: u32, timeout: u32,
            sec: *mut c_void) -> Handle;
        fn ConnectNamedPipe(h: Handle, ov: *mut c_void) -> i32;
        fn ReadFile(h: Handle, buf: *mut u8, n: u32, got: *mut u32, ov: *mut c_void) -> i32;
        fn WriteFile(h: Handle, buf: *const u8, n: u32, written: *mut u32, ov: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h: Handle) -> i32;
        fn CloseHandle(h: Handle) -> i32;
        fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
            disp: u32, flags: u32, template: Handle) -> Handle;
        fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    }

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

    fn invalid(h: Handle) -> bool { h as isize == -1 }

    pub struct Server { name: Vec<u16>, guard: Option<Handle> }
    pub struct Client { h: Handle, buf: Vec<u8> }

    unsafe impl Send for Client {}

    fn first_instance(name: &[u16]) -> Option<Handle> {
        let h = unsafe {
            CreateNamedPipeW(name.as_ptr(), 3 | 0x00080000, 0, 16, 65536, 65536, 0,
                std::ptr::null_mut())
        };
        if invalid(h) { None } else { Some(h) }
    }

    pub fn server(path: &str) -> Result<Server> {
        let name = pipe_name(path);
        let guard = first_instance(&name).ok_or_else(|| {
            AppError::new("INTERNAL", "本地通道已被占用，不接管")
        })?;
        Ok(Server { name, guard: Some(guard) })
    }

    impl Drop for Server {
        fn drop(&mut self) {
            if let Some(h) = self.guard.take() {
                unsafe { CloseHandle(h); }
            }
        }
    }

    impl Listen for Server {
        fn accept(&mut self) -> io::Result<Box<dyn Conn>> {
            let h = match self.guard.take() {
                Some(h) => h,
                None => {
                    let h = unsafe {
                        CreateNamedPipeW(self.name.as_ptr(), 3, 0, 16, 65536, 65536, 0,
                            std::ptr::null_mut())
                    };
                    if invalid(h) { return Err(io::Error::last_os_error()); }
                    h
                }
            };
            let ok = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) };
            if ok == 0 && io::Error::last_os_error().raw_os_error() != Some(535) {
                let e = io::Error::last_os_error();
                unsafe { CloseHandle(h); }
                return Err(e);
            }
            Ok(Box::new(Client { h, buf: Vec::new() }))
        }
    }

    pub fn client(path: &str) -> Result<Client> {
        let name = pipe_name(path);
        unsafe { WaitNamedPipeW(name.as_ptr(), 2000); }
        let h = unsafe {
            CreateFileW(name.as_ptr(), 0x80000000 | 0x40000000, 0,
                std::ptr::null_mut(), 3, 0x80, std::ptr::null_mut())
        };
        if invalid(h) {
            return Err(AppError::new(
                "SERVICE_NOT_RUNNING",
                "连不上常驻服务，不会退回旧快照",
            ));
        }
        Ok(Client { h, buf: Vec::new() })
    }

    impl Conn for Client {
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
        fn drop(&mut self) {
            unsafe {
                DisconnectNamedPipe(self.h);
                CloseHandle(self.h);
            }
        }
    }
}
