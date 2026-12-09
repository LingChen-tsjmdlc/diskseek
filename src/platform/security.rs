use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;

type Handle = *mut c_void;

#[repr(C)]
pub struct Attributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

unsafe extern "system" {
    /// 取得当前进程句柄。
    fn GetCurrentProcess() -> Handle;
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    /// 读取令牌信息。
    fn GetTokenInformation(token: Handle, class: u32, data: *mut c_void, len: u32, needed: *mut u32) -> i32;
    fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
    /// 把 SDDL 文本转成安全描述符。
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(text: *const u16, rev: u32,
        descriptor: *mut *mut c_void, size: *mut u32) -> i32;
    /// 读取安全描述符的 DACL。
    fn GetSecurityDescriptorDacl(descriptor: *mut c_void, present: *mut i32,
        acl: *mut *mut c_void, defaulted: *mut i32) -> i32;
    #[cfg(test)]
    /// 读取对象安全信息。
    fn GetSecurityInfo(handle: Handle, kind: u32, info: u32, owner: *mut *mut c_void,
        group: *mut *mut c_void, dacl: *mut *mut c_void, sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void) -> u32;
    #[cfg(test)]
    /// 把安全描述符转成 SDDL 文本。
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor: *mut c_void,
        rev: u32, info: u32, text: *mut *mut u16, len: *mut u32) -> i32;
    /// 设置对象安全信息。
    fn SetSecurityInfo(handle: Handle, kind: u32, info: u32, owner: *mut c_void,
        group: *mut c_void, dacl: *mut c_void, sacl: *mut c_void) -> u32;
    /// 创建或打开文件。
    fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void,
        disp: u32, flags: u32, template: Handle) -> Handle;
    /// 创建目录。
    fn CreateDirectoryW(path: *const u16, sec: *mut Attributes) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    /// 释放本地内存。
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

/// 读取当前用户的 SID 文本。
fn current_sid() -> io::Result<String> {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), 0x0008, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut needed = 0;
        GetTokenInformation(token, 1, null_mut(), 0, &mut needed);
        let mut data = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        let ok = GetTokenInformation(token, 1, data.as_mut_ptr().cast(), needed, &mut needed);
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 { return Err(error); }
        let mut text = null_mut();
        if ConvertSidToStringSidW(data[0] as Handle, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = (0..).position(|i| *text.add(i) == 0).unwrap();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub struct Security(*mut c_void);

impl Security {
    /// 生成「当前用户 + 系统账户」可完全访问、且不继承上级的权限表。
    /// inherit 为真时子对象自动继承这份权限。
    /// # Errors
    /// 安全描述符或访问控制设置失败时返回 `PERMISSION_DENIED`。
    pub fn owner_and_system(inherit: bool) -> io::Result<Self> {
        let sid = current_sid()?;
        let flags = if inherit { "OICI" } else { "" };
        let sddl: Vec<u16> = format!("D:P(A;{flags};GA;;;{sid})(A;{flags};GA;;;SY)")
            .encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1,
            &mut descriptor, null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    /// 读取文件属性。
    pub fn attributes(&self) -> Attributes {
        Attributes { length: size_of::<Attributes>() as u32, descriptor: self.0, inherit: 0 }
    }

    /// 收紧已有路径的访问权限。
    /// # Errors
    /// 安全描述符或访问控制设置失败时返回 `PERMISSION_DENIED`。
    pub fn protect_path(&self, path: &Path) -> io::Result<()> {
        let name = path_wide(path);
        unsafe {
            let mut present = 0;
            let mut defaulted = 0;
            let mut acl = null_mut();
            if GetSecurityDescriptorDacl(self.0, &mut present, &mut acl, &mut defaulted) == 0 {
                return Err(io::Error::last_os_error());
            }
            if present == 0 || acl.is_null() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "系统没有返回访问控制列表"));
            }
            let handle = CreateFileW(name.as_ptr(), 0x0006_0000, 7, null_mut(), 3,
                0x0220_0000, null_mut());
            if handle as isize == -1 { return Err(io::Error::last_os_error()); }
            let code = SetSecurityInfo(handle, 1, 0x8000_0004, null_mut(), null_mut(), acl, null_mut());
            CloseHandle(handle);
            if code != 0 { return Err(io::Error::from_raw_os_error(code as i32)); }
        }
        Ok(())
    }

    /// 以受限权限新建目录。
    /// # Errors
    /// 安全描述符或访问控制设置失败时返回 `PERMISSION_DENIED`。
    pub(crate) fn create_new_dir(&self, path: &Path) -> io::Result<()> {
        let name = path_wide(path);
        let mut attrs = self.attributes();
        if unsafe { CreateDirectoryW(name.as_ptr(), &mut attrs) } == 0 {
            Err(io::Error::last_os_error())
        } else { Ok(()) }
    }

    /// 按描述符创建目录。
    /// # Errors
    /// 安全描述符或访问控制设置失败时返回 `PERMISSION_DENIED`。
    pub fn create_dir(&self, path: &Path) -> io::Result<()> {
        let error = match self.create_new_dir(path) { Ok(()) => return Ok(()), Err(e) => e };
        if error.kind() != io::ErrorKind::AlreadyExists { return Err(error); }
        let meta = std::fs::symlink_metadata(path)?;
        use std::os::windows::fs::MetadataExt;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "数据目录不能指向链接"));
        }
        self.protect_path(path)
    }
}

impl Drop for Security {
    /// 释放安全描述符或模拟令牌。
    fn drop(&mut self) { unsafe { LocalFree(self.0); } }
}

#[cfg(test)]
/// 临时以匿名令牌身份执行回调。
pub fn as_anonymous<T>(action: impl FnOnce() -> T) -> T {
    unsafe extern "system" {
        /// 取得当前线程句柄。
        fn GetCurrentThread() -> Handle;
        fn ImpersonateAnonymousToken(thread: Handle) -> i32;
        /// 恢复原令牌。
        fn RevertToSelf() -> i32;
    }
    struct Revert;
    impl Drop for Revert {
        /// 释放安全描述符或模拟令牌。
        fn drop(&mut self) { assert_ne!(unsafe { RevertToSelf() }, 0); }
    }
    assert_ne!(unsafe { ImpersonateAnonymousToken(GetCurrentThread()) }, 0);
    let _revert = Revert;
    action()
}

/// 把路径转成 UTF-16 宽字符串。
fn path_wide(path: &Path) -> Vec<u16> {
    let normalized = path.as_os_str().encode_wide().map(|c| if c == 47 { 92 } else { c });
    normalized.chain([0]).collect()
}

/// 读出路径实际的访问控制规则，写成可读字符串；只在测试里用来核对。
#[cfg(test)]
/// # Errors
/// 安全描述符或访问控制设置失败时返回 `PERMISSION_DENIED`。
pub fn describe(path: &Path) -> io::Result<String> {
    let name = path_wide(path);
    unsafe {
        let handle = CreateFileW(name.as_ptr(), 0x0002_0000, 7, null_mut(), 3,
            0x0220_0000, null_mut());
        if handle as isize == -1 { return Err(io::Error::last_os_error()); }
        let mut descriptor = null_mut();
        let code = GetSecurityInfo(handle, 1, 0x4, null_mut(), null_mut(),
            null_mut(), null_mut(), &mut descriptor);
        CloseHandle(handle);
        if code != 0 { return Err(io::Error::from_raw_os_error(code as i32)); }
        let mut text = null_mut();
        let mut len = 0;
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor,
            1, 0x4, &mut text, &mut len);
        LocalFree(descriptor);
        if ok == 0 { return Err(io::Error::last_os_error()); }
        let slice = std::slice::from_raw_parts(text, len as usize);
        let s = String::from_utf16_lossy(slice).trim_end_matches('\0').to_string();
        LocalFree(text.cast());
        Ok(s)
    }
}
