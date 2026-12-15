//! 打开系统自己的面板。
//!
//! 尽量走系统留的入口：不受用户正按着的键影响，前台是管理员权限的程序时也好使。没有入口的才模拟快捷键。
//!
//! 下面这些入口会作用在用户眼前的桌面上，哪怕我们跑在别的桌面上（测试就是这样），所以动手前先看看自己在不在。

use anyhow::Context as _;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND},
        Security::TOKEN_QUERY,
        System::{
            StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_IO},
            Threading::{
                GetCurrentThreadId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{AccessibleObjectFromWindow, IAccessible},
            Input::KeyboardAndMouse::*,
            Shell::{SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, HSTRING, Interface as _, PWSTR, Result, w},
};

use super::Panel;
use crate::win::{is_cloaked, shell, taskbar};

/// `window` 是本线程的隐藏窗口，需要时拿它占一下前台。
pub fn open(panel: Panel, window: HWND) {
    log::debug!("打开 {panel:?}");
    if is_on_screen() {
        // 用户刚点过我们，把切到前台的权利转给系统
        // SAFETY: 只影响前台权限
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    }
    match panel {
        Panel::Start => {
            if let Err(error) = press_start_button() {
                log::warn!("按不了开始按钮，改为模拟 Win 键：{error:#}");
                press(None, window);
            }
        }
        // 没有别的入口
        Panel::PowerUser => press(Some(VK_X), window),
        Panel::QuickSettings => {
            if !close_quick_settings() {
                launch("ms-controlcenter:", VK_A, window);
            }
        }
        Panel::Notifications => {
            if is_notification_center(foreground()) {
                // 它没有关闭的入口，但再按一次快捷键就会关
                press(Some(VK_N), window);
            } else {
                launch("ms-actioncenter:", VK_N, window);
            }
        }
    }
}

/// 本线程所在的桌面是不是用户眼前的那个。
fn is_on_screen() -> bool {
    let mut shown = BOOL(0);
    // SAFETY: UOI_IO 往里写一个 BOOL
    let queried = unsafe {
        GetThreadDesktop(GetCurrentThreadId()).and_then(|desktop| {
            GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_IO,
                Some((&raw mut shown).cast()),
                size_of::<BOOL>() as u32,
                None,
            )
        })
    };
    queried.is_ok() && shown.as_bool()
}

/// 原生任务栏上的开始按钮给读屏软件留的“按下”。任务栏藏着也能用；开始菜单开着时会关上。
fn press_start_button() -> anyhow::Result<()> {
    let taskbar = taskbar::explorer().context("Explorer 不在")?;
    let mut object = std::ptr::null_mut();
    // SAFETY: 标准的 COM 调用，本线程已初始化 COM；成功时 object 是一份归我们的引用
    unsafe {
        let button = FindWindowExW(Some(taskbar), None, w!("Start"), None)?;
        AccessibleObjectFromWindow(
            button,
            OBJID_CLIENT.0 as u32,
            &IAccessible::IID,
            &mut object,
        )?;
        IAccessible::from_raw(object).accDoDefaultAction(&VARIANT::from(CHILDID_SELF as i32))?;
    }
    Ok(())
}

/// 快速设置开着就关上。返回它是不是开着。
fn close_quick_settings() -> bool {
    // SAFETY: 查询，以及请窗口自己关掉：它只是藏起来，不会真的销毁
    unsafe {
        let Ok(panel) = FindWindowW(w!("ControlCenterWindow"), None) else {
            return false;
        };
        let open = IsWindowVisible(panel).as_bool() && !is_cloaked(panel);
        open && PostMessageW(
            Some(panel),
            WM_CLOSE,
            Default::default(),
            Default::default(),
        )
        .is_ok()
    }
}

/// 打开系统面板的地址，这个版本的 Windows 没有它的话就模拟 Win+`key`。
fn launch(address: &str, key: VIRTUAL_KEY, window: HWND) {
    if !is_on_screen() {
        return log::warn!("不在用户的桌面上，没有打开 {address}");
    }
    let file = HSTRING::from(address);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpFile: windows::core::PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: info.cbSize 已设好，file 在调用期间有效
    if let Err(error) = unsafe { ShellExecuteExW(&mut info) } {
        log::warn!("打不开 {address}，改为模拟快捷键：{error}");
        press(Some(key), window);
    }
}

/// 模拟 Win+`key`，没有 `key` 就是单按一下 Win。
fn press(key: Option<VIRTUAL_KEY>, window: HWND) {
    if !is_on_screen() {
        return log::warn!("不在用户的桌面上，没有模拟按键");
    }
    if outranks_us(foreground()) {
        // 前台程序的权限比我们高时，系统会把模拟的按键丢掉。先把前台占过来
        // SAFETY: 是自己的窗口
        let taken = unsafe { SetForegroundWindow(window) };
        log::debug!("前台程序权限更高，先占住前台：{}", taken.as_bool());
    }
    let modifiers = [
        VK_LCONTROL,
        VK_RCONTROL,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_LMENU,
        VK_RMENU,
    ];
    // SAFETY: 只读查询
    let is_held = |key: &VIRTUAL_KEY| unsafe { GetAsyncKeyState(key.0.into()) } < 0;
    let held: Vec<_> = modifiers.into_iter().filter(is_held).collect();
    let inputs: Vec<_> = strokes(&held, key)
        .into_iter()
        .map(|(key, up)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    dwFlags: if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    ..Default::default()
                },
            },
        })
        .collect();
    // 一次发完，中间插不进用户的按键
    // SAFETY: 大小是 INPUT 的大小
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        log::warn!("模拟按键没有发出去");
    }
}

/// 依次要按下（假）和松开（真）的键。用户正按着的 `held` 要先松开，否则会变成别的快捷键。
///
/// 先按 Win 再松：单独松开 Alt 会打开程序的菜单，单独松开 Ctrl+Shift 会切换输入法。之后不重新按下：用户可能已经
/// 松手，那样键就卡住了；还按着的话，键盘会自己重复。
fn strokes(held: &[VIRTUAL_KEY], key: Option<VIRTUAL_KEY>) -> Vec<(VIRTUAL_KEY, bool)> {
    let mut strokes = vec![(VK_LWIN, false)];
    strokes.extend(held.iter().map(|&key| (key, true)));
    strokes.extend(key.into_iter().flat_map(|key| [(key, false), (key, true)]));
    strokes.push((VK_LWIN, true));
    strokes
}

fn foreground() -> HWND {
    // SAFETY: 只读查询
    unsafe { GetForegroundWindow() }
}

/// 窗口所属程序的权限是不是比我们高，比如我们是普通权限，它是管理员权限。
fn outranks_us(window: HWND) -> bool {
    let mut token = HANDLE::default();
    // 打不开它的令牌就是权限更高
    !window.is_invalid()
        && with_process(window, |process| {
            // SAFETY: 句柄有效，令牌用完即关
            unsafe {
                OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
                CloseHandle(token)
            }
        })
        .is_err()
}

/// 通知中心开着时一定在前台，它一失去前台就会关。
fn is_notification_center(window: HWND) -> bool {
    let path = with_process(window, |process| {
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        let start = PWSTR(buffer.as_mut_ptr());
        // SAFETY: 缓冲区大小随参数带过去
        unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, start, &mut length) }?;
        Ok(String::from_utf16_lossy(&buffer[..length as usize]))
    });
    shell::class_name(window) == "Windows.UI.Core.CoreWindow"
        && path.is_ok_and(|path| path.ends_with("\\ShellExperienceHost.exe"))
}

/// 打开窗口所属的进程用一下。
fn with_process<T>(window: HWND, f: impl FnOnce(HANDLE) -> Result<T>) -> Result<T> {
    let process = taskbar::process(window);
    // SAFETY: 句柄用完即关
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process)?;
        let result = f(process);
        let _ = CloseHandle(process);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 按着修饰键也不会组合出别的快捷键() {
        let (down, up) = (false, true);
        assert_eq!(
            strokes(&[], Some(VK_X)),
            [(VK_LWIN, down), (VK_X, down), (VK_X, up), (VK_LWIN, up)]
        );
        assert_eq!(strokes(&[], None), [(VK_LWIN, down), (VK_LWIN, up)]);
        let strokes = strokes(&[VK_LCONTROL, VK_RMENU], Some(VK_A));
        let pressed = strokes.iter().position(|stroke| *stroke == (VK_A, down));
        for held in [VK_LCONTROL, VK_RMENU] {
            let released = strokes.iter().position(|stroke| *stroke == (held, up));
            assert!(released.is_some() && released < pressed);
            assert!(!strokes.contains(&(held, down)));
        }
        // 每个按下的都会松开
        for (key, _) in strokes.iter().filter(|(_, up)| !up) {
            assert!(strokes.contains(&(*key, up)));
        }
    }
}
