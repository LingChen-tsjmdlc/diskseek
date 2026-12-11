#![allow(unused_imports)]
use super::*;
use crate::ui::{
    appearance,
    client::{Client, Failure, Kind, Page, Row, Status},
    engine::{Connection, Engine},
};
use gpui_kit::{base::Disableable as _, prelude::FluentBuilder as _};
use gpui_kit::{
    component::{
        ActiveTheme, Icon, IconName, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        menu::{DropdownMenu, PopupMenu, PopupMenuItem},
        progress::Progress,
        table::{Column, DataTable, TableDelegate, TableEvent, TableState},
    },
    *,
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// 按视口宽度计算四列宽度。
pub(crate) fn result_widths(viewport: Pixels) -> [Pixels; 4] {
    let available = (viewport.as_f32() - 2. * GUTTER - 2.).max(380.);
    let fractions = [1.1, 1.72, 0.40, 0.79];
    let mut widths = fractions.map(|weight| available * weight / 4.01);
    if widths[2] < 63. {
        let remainder = available - 63.;
        for i in [0, 1, 3] {
            widths[i] = remainder * fractions[i] / 3.61;
        }
        widths[2] = 63.;
    }
    widths.map(px)
}

actions!(
    diskseek_ui,
    [
        FocusSearch,
        OpenResult,
        RevealResult,
        CopyPath,
        RetrySearch,
        ClearSearch,
        ClearFilter,
        QuitWindow
    ]
);

/// 绑定全局键盘动作。
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl+f", FocusSearch, Some("Diskseek")),
        KeyBinding::new("enter", OpenResult, Some("Diskseek && DataTable")),
        KeyBinding::new("f5", RetrySearch, Some("Diskseek")),
    ]);
}

/// 把选中路径写入剪贴板。
pub(crate) fn copy_path(path: &str, cx: &App) {
    cx.write_to_clipboard(ClipboardItem::new_string(path.replace('/', "\\")));
}

/// 打开选中的文件或目录。
pub(crate) fn open_item(path: &str, window: &mut Window, cx: &mut App) {
    if let Err(error) = open_path(path) {
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title("无法打开").child(error.clone())
        });
    }
}

#[cfg(windows)]
/// 按系统方式打开路径。
/// # Errors
/// 路径打开或剪贴板操作失败时返回错误。
pub(crate) fn open_path(path: &str) -> Result<(), String> {
    use std::ffi::c_void;
    unsafe extern "system" {
        /// 调用系统外壳打开路径。
        fn ShellExecuteW(
            hwnd: *mut c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }
    let path = path.replace('/', "\\");
    if !Path::new(&path).is_absolute() || path.contains('\0') {
        return Err("结果不是有效的绝对路径。".into());
    }
    let encode = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
    let (operation, file) = (encode("open"), encode(&path));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    if result <= 32 {
        Err(format!(
            "Windows 无法打开此项（错误 {result}）。文件可能已移动，或没有关联的程序。"
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
/// 按系统方式打开路径。
/// # Errors
/// 路径打开或剪贴板操作失败时返回错误。
pub(crate) fn open_path(_: &str) -> Result<(), String> {
    Err("此版本仅在 Windows 上支持打开文件。".into())
}

/// 把字节数格式化成可读文本。
pub(crate) fn format_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value < 1024. || unit == "TB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.;
    }
    unreachable!()
}

/// 给数字加千位分隔。
pub(crate) fn group_digits(value: u64) -> String {
    let value = value.to_string();
    let mut result = String::new();
    for (i, c) in value.chars().enumerate() {
        if i != 0 && (value.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}
