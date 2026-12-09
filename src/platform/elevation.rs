use std::ffi::c_void;

type Handle = *mut c_void;

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_ELEVATION: u32 = 20;

#[repr(C)]
struct TokenElevation {
    token_is_elevated: u32,
}

unsafe extern "system" {
    /// 取得当前进程句柄。
    fn GetCurrentProcess() -> Handle;
    fn OpenProcessToken(h: Handle, access: u32, out: *mut Handle) -> i32;
    /// 读取令牌提升信息。
    fn GetTokenInformation(h: Handle, class: u32, info: *mut c_void,
        len: u32, ret: *mut u32) -> i32;
    /// 关闭句柄。
    fn CloseHandle(h: Handle) -> i32;
    fn GetModuleFileNameW(h: Handle, buf: *mut u16, len: u32) -> u32;
    /// 以指定谓词启动进程。
    fn ShellExecuteW(hwnd: Handle, op: *const u16, file: *const u16,
        params: *const u16, dir: *const u16, show: i32) -> Handle;
}

/// 把字符串转成 UTF-16 并补结尾零。
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 判断当前进程是否已提权。
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: Handle = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut info = TokenElevation { token_is_elevated: 0 };
        let mut ret: u32 = 0;
        let ok = GetTokenInformation(
            token, TOKEN_ELEVATION,
            &mut info as *mut TokenElevation as *mut c_void,
            std::mem::size_of::<TokenElevation>() as u32, &mut ret,
        );
        CloseHandle(token);
        ok != 0 && info.token_is_elevated != 0
    }
}

/// 读取当前可执行文件路径。
fn module_path() -> String {
    let mut buf = vec![0u16; 32768];
    let n = unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    String::from_utf16_lossy(&buf[..n as usize])
}

/// 构造重新启动用的命令行。
fn command_line() -> String {
    let parts: Vec<String> = std::env::args().skip(1).collect();
    let mut out = Vec::new();
    for p in parts {
        if p.contains('"') {
            out.push(p);
        } else if p.contains(char::is_whitespace) {
            out.push(format!("\"{}\"", p));
        } else {
            out.push(p);
        }
    }
    out.push("--elevated".into());
    out.join(" ")
}

// 尽量申请最高权限：成功时当前进程退出、由提权后的新进程接管；失败返回 false。
/// 在需要时以更高权限重新启动自身。
pub fn ensure(skip: bool) -> bool {
    if is_elevated() {
        return true;
    }
    if skip {
        return false;
    }
    let exe = wide(&module_path());
    let params = wide(&command_line());
    let op = wide("runas");
    let result = unsafe {
        ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), exe.as_ptr(),
            params.as_ptr(), std::ptr::null(), 5)
    };
    if result as isize > 32 {
        eprintln!("已申请最高权限，由提权后的新进程继续");
        std::process::exit(0);
    }
    false
}
