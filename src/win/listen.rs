//! 后台线程收系统通知用的隐藏窗口和消息循环。

use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, WAIT_ABANDONED_0, WAIT_OBJECT_0},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::PCWSTR,
};

use super::taskbar_created;

/// 建一个不显示的顶层窗口。只收消息的窗口（`HWND_MESSAGE`）收不到系统广播。
pub fn window(class: PCWSTR, proc: WNDPROC) -> windows::core::Result<HWND> {
    // SAFETY: 类名是常量，窗口过程和进程一样长命
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        });
        let window = CreateWindowExW(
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
        )?;
        // 以管理员身份运行时，默认收不到 Explorer 发来的消息
        let _ = ChangeWindowMessageFilterEx(window, taskbar_created(), MSGFLT_ALLOW, None);
        Ok(window)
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
