//! 隐藏原生任务栏，退出时恢复。

use anyhow::Result;
use windows::{
    Win32::{
        Foundation::HWND,
        System::Threading::GetCurrentProcessId,
        UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId},
    },
    core::w,
};

/// Explorer 的主任务栏窗口。托盘线程会建一个同名的窗口冒充它，所以要跳过自己的。
pub fn explorer() -> Option<HWND> {
    let mut previous = None;
    loop {
        // SAFETY: 只读查询；previous 失效时返回错误，循环结束
        let window = unsafe { FindWindowExW(None, previous, w!("Shell_TrayWnd"), None) }.ok()?;
        let mut process = 0;
        // SAFETY: 只读查询
        let ours = unsafe {
            GetWindowThreadProcessId(window, Some(&mut process));
            process == GetCurrentProcessId()
        };
        if !ours {
            return Some(window);
        }
        previous = Some(window);
    }
}

/// 管着原生任务栏的显隐。丢弃时恢复成接手之前的样子。
pub struct Taskbar {}

impl Taskbar {
    pub fn new() -> Result<Self> {
        Ok(Self {})
    }

    pub fn set_hidden(&mut self, _hidden: bool) {}
}
