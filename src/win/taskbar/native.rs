//! 原生任务栏本身：查和改自动隐藏、显隐、恢复，以及原始状态的落盘。主进程和守护进程共用。

use std::{path::PathBuf, time::Duration};

use anyhow::Result;
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, WAIT_ABANDONED_0, WAIT_OBJECT_0, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentProcessId},
        UI::{
            Shell::{ABM_GETSTATE, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use crate::config;

const PRIMARY: PCWSTR = w!("Shell_TrayWnd");
/// 副屏上的任务栏，每块屏幕一个
const SECONDARY: PCWSTR = w!("Shell_SecondaryTrayWnd");

/// 恢复时一次最多试多久：30 次，每次间隔 [`PAUSE`]
const TRIES: u32 = 30;
const PAUSE: Duration = Duration::from_millis(30);

/// Explorer 的主任务栏窗口。托盘线程会建一个同名的窗口冒充它，别的桌面美化工具也可能这么做。
pub fn explorer() -> Option<HWND> {
    // SAFETY: 只读查询
    let (ours, shell) = unsafe { (GetCurrentProcessId(), process(GetShellWindow())) };
    windows(PRIMARY).find(|&window| {
        let owner = process(window);
        // 桌面和任务栏同属一个 Explorer。它刚起来时还没有桌面，这时只要不是自己的就认
        owner != ours && (shell == 0 || owner == shell)
    })
}

/// Explorer 在各块屏幕上的任务栏。
pub fn all() -> Vec<HWND> {
    let Some(primary) = explorer() else {
        return Vec::new();
    };
    let secondary = windows(SECONDARY).filter(|&window| process(window) == process(primary));
    [primary].into_iter().chain(secondary).collect()
}

fn windows(class: PCWSTR) -> impl Iterator<Item = HWND> {
    let mut previous = None;
    // 找的途中窗口换了上下顺序的话可能绕回去，所以限个数
    let next = move || {
        // SAFETY: 只读查询；previous 失效时返回错误，循环结束
        previous = unsafe { FindWindowExW(None, previous, class, None) }.ok();
        previous
    };
    std::iter::from_fn(next).take(32)
}

/// 窗口属于哪个进程，窗口无效时是 0。
pub fn process(window: HWND) -> u32 {
    let mut process = 0;
    // SAFETY: 只读查询
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    process
}

/// 是不是任务栏。参数只会是 Explorer 的窗口。
pub fn is_taskbar(window: HWND) -> bool {
    let class = crate::win::shell::class_name(window);
    class == "Shell_TrayWnd" || class == "Shell_SecondaryTrayWnd"
}

/// Explorer 现在有没有空理我们。卡住时 [`auto_hide`] 问不出真话，也别去打扰它。
pub fn responds(taskbar: HWND) -> bool {
    // SAFETY: WM_NULL 没有任何作用
    let answered = unsafe {
        SendMessageTimeoutW(
            taskbar,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            1000,
            None,
        )
    };
    answered.0 != 0
}

/// 任务栏现在是不是自动隐藏。
pub fn auto_hide() -> bool {
    state() & ABS_AUTOHIDE != 0
}

pub fn set_auto_hide(enabled: bool) {
    let others = state() & !ABS_AUTOHIDE;
    send(
        ABM_SETSTATE,
        others | if enabled { ABS_AUTOHIDE } else { 0 },
    );
}

fn state() -> u32 {
    send(ABM_GETSTATE, 0)
}

/// 任务栏没有别的公开接口能改自动隐藏。托盘接管之后，这条消息先到我们的替身，由它原样转给 Explorer。
fn send(message: u32, state: u32) -> u32 {
    let mut data = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: explorer().unwrap_or_default(),
        lParam: LPARAM(state as isize),
        ..Default::default()
    };
    // SAFETY: data.cbSize 已设好
    unsafe { SHAppBarMessage(message, &mut data) as u32 }
}

pub fn hide(window: HWND) {
    set_visible(window, false);
}

fn set_visible(window: HWND, visible: bool) {
    // SAFETY: 异步版本，Explorer 卡住也不会拖住我们
    unsafe {
        if IsWindowVisible(window).as_bool() != visible {
            let _ = ShowWindowAsync(window, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

/// 让任务栏露出来，并把自动隐藏改回 `original`。返回是不是确实恢复了；Explorer 不在或者卡住时返回假。
pub fn restore(original: bool) -> bool {
    for _ in 0..TRIES {
        let taskbars = all();
        // SAFETY: 只读查询
        let shown = |window: &HWND| unsafe { IsWindowVisible(*window) }.as_bool();
        if taskbars.is_empty() {
            return false;
        }
        for &window in &taskbars {
            set_visible(window, true);
        }
        if !responds(taskbars[0]) {
            return false;
        }
        if auto_hide() != original {
            set_auto_hide(original);
        }
        if taskbars.iter().all(shown) && auto_hide() == original {
            return true;
        }
        std::thread::sleep(PAUSE);
    }
    false
}

/// 接手之前任务栏是不是自动隐藏，存在配置目录里。文件在，就说明任务栏现在归我们管、还没恢复。
pub struct Record {
    path: PathBuf,
}

const AUTO_HIDE: &str = "auto-hide";
const ALWAYS_SHOWN: &str = "always-shown";

impl Record {
    pub fn open() -> Result<Self> {
        Ok(Self {
            path: config::dir()?.join("taskbar.txt"),
        })
    }

    pub fn load(&self) -> Option<bool> {
        // 内容坏了按没有自动隐藏处理：恢复错了最多是任务栏多露出来，不会找不到
        let text = std::fs::read(&self.path).ok()?;
        Some(text.trim_ascii() == AUTO_HIDE.as_bytes())
    }

    pub fn save(&self, original: bool) -> Result<()> {
        config::write(&self.path, if original { AUTO_HIDE } else { ALWAYS_SHOWN })
    }

    pub fn clear(&self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::error!("删除 {} 失败：{error}", self.path.display());
        }
    }
}

/// 用户自己要不要自动隐藏。`recorded` 是之前记下的，`current` 是现在的状态。
///
/// 我们只会打开自动隐藏，所以现在没开的话，一定是用户的意思；开着就分不清，以记下的为准。
pub fn original(recorded: Option<bool>, current: bool) -> bool {
    current && recorded.unwrap_or(true)
}

/// 建一个不显示的顶层窗口。只收消息的窗口（`HWND_MESSAGE`）收不到系统广播。
pub fn listener(class: PCWSTR, proc: WNDPROC) -> windows::core::Result<HWND> {
    // SAFETY: 类名是常量，窗口过程和进程一样长命
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        });
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            None,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

/// 等句柄有动静，或者来了消息就处理完。返回是不是句柄有了动静，这时还没处理消息。
pub fn wait(handle: Option<HANDLE>, timeout: u32) -> bool {
    let mut message = MSG::default();
    // SAFETY: 标准的消息循环；句柄由调用方保证有效
    unsafe {
        let woken = MsgWaitForMultipleObjectsEx(
            handle.as_ref().map(std::slice::from_ref),
            timeout,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        );
        if handle.is_some() && (woken == WAIT_OBJECT_0 || woken == WAIT_ABANDONED_0) {
            return true;
        }
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&message);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 认出用户自己的设置() {
        // 第一次接手，现在是什么样就记什么样
        assert!(!original(None, false));
        assert!(original(None, true));
        // 上次没来得及恢复：自动隐藏是我们打开的，不能当成用户的
        assert!(!original(Some(false), true));
        assert!(original(Some(true), true));
        // 没恢复的这段时间里，用户自己把它关了
        assert!(!original(Some(true), false));
        assert!(!original(Some(false), false));
    }

    #[test]
    fn 原始状态存取() {
        let name = format!("mini-dock-taskbar-{}.txt", std::process::id());
        let record = Record {
            path: std::env::temp_dir().join(name),
        };
        assert_eq!(record.load(), None);
        for auto_hide in [true, false] {
            record.save(auto_hide).unwrap();
            assert_eq!(record.load(), Some(auto_hide));
        }
        // 断电可能留下空文件
        std::fs::write(&record.path, "").unwrap();
        assert_eq!(record.load(), Some(false));
        record.clear();
        assert_eq!(record.load(), None);
        record.clear();
    }
}
