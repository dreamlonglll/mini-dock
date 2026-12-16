//! 所有直接碰 Win32 的代码。

pub mod edge;
mod glass;
pub mod icons;
mod listen;
pub mod live;
pub mod media;
pub mod monitor;
pub mod peek;
pub mod popup;
pub mod shell;
pub mod stage;
pub mod surface;
pub mod system;
pub mod taskbar;
pub mod tray;

use std::{
    ffi::c_void,
    hash::{DefaultHasher, Hash as _, Hasher as _},
    sync::OnceLock,
};

use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Threading::{CreateMutexW, GetCurrentProcessId},
        },
        UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongPtrW, GetWindowThreadProcessId, RegisterWindowMessageW,
            SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
            WINDOW_EX_STYLE, WS_EX_TOOLWINDOW,
        },
    },
    core::{BOOL, HSTRING, PCSTR, s, w},
};

/// Windows“设置 > 辅助功能 > 视觉效果 > 动画效果”的当前值。读不到按开启处理。
pub fn system_animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    // SAFETY: SPI_GETCLIENTAREAANIMATION 往 pvParam 写一个 BOOL
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_err() || enabled.as_bool()
}

/// 抢到单实例锁时返回句柄（进程存活期间不能释放），已有实例在跑时返回 `None`。
pub fn single_instance() -> windows::core::Result<Option<HANDLE>> {
    // SAFETY: 名字在调用期间有效；GetLastError 紧跟在 CreateMutexW 之后
    unsafe {
        let mutex = CreateMutexW(None, false, &instance_name("mini-dock"))?;
        Ok((GetLastError() != ERROR_ALREADY_EXISTS).then_some(mutex))
    }
}

/// 命名对象的名字。用 `MINI_DOCK_CONFIG_DIR` 隔离出来的测试实例各用各的，不和用户正在用的那个抢。
fn instance_name(kind: &str) -> HSTRING {
    let mut name = format!("Local\\{kind}");
    if let Some(dir) = std::env::var_os("MINI_DOCK_CONFIG_DIR") {
        let mut hasher = DefaultHasher::new();
        dir.hash(&mut hasher);
        name += &format!("-{:x}", hasher.finish());
    }
    name.into()
}

/// Explorer 重启后广播给所有窗口的消息。
fn taskbar_created() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: 参数是常量字符串
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

/// 设置一项没有公开头文件的窗口合成属性。函数只能按名字取；系统不支持就维持原样。
fn set_composition_attribute<T>(hwnd: HWND, attribute: u32, mut value: T) {
    #[repr(C)]
    struct Data {
        attribute: u32,
        value: *mut c_void,
        size: usize,
    }
    type Set = unsafe extern "system" fn(HWND, *mut Data) -> BOOL;

    let mut data = Data {
        attribute,
        value: (&raw mut value).cast(),
        size: size_of::<T>(),
    };
    // SAFETY: user32 早已加载；函数签名与 gpui_windows 里的用法一致，data 指向的值在调用期间有效
    let done = unsafe {
        GetModuleHandleW(w!("user32.dll"))
            .ok()
            .and_then(|user32| GetProcAddress(user32, s!("SetWindowCompositionAttribute")))
            .is_some_and(|set| {
                let set: Set = std::mem::transmute(set);
                set(hwnd, &mut data).as_bool()
            })
    };
    if !done {
        log::warn!("窗口合成属性 {attribute} 设置失败");
    }
}

/// `dwmapi.dll` 里只有序号的导出。
fn dwm_export(ordinal: u16) -> Option<*const c_void> {
    // SAFETY: dwmapi 早已加载；指针的低 16 位是序号，高位为零，不会被当成名字去读
    unsafe {
        let dwm = GetModuleHandleW(w!("dwmapi.dll")).ok()?;
        let export = GetProcAddress(dwm, PCSTR(std::ptr::without_provenance(ordinal.into())))?;
        Some(export as *const c_void)
    }
}

fn ex_style(window: HWND) -> WINDOW_EX_STYLE {
    // SAFETY: 只读查询
    WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32)
}

/// 窗口是不是本进程的。
fn is_ours(window: HWND) -> bool {
    let mut process = 0;
    // SAFETY: 只读查询
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        process == GetCurrentProcessId()
    }
}

/// dock 自己的各层窗口，右键菜单和窗口预览也算。设置窗口是正常窗口，不算。
fn is_dock(window: HWND) -> bool {
    is_ours(window) && ex_style(window).contains(WS_EX_TOOLWINDOW)
}

/// 挂起的 UWP 和其他虚拟桌面上的窗口“可见”但不显示。
fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: 写入的是一个 u32
    let queried = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    queried.is_ok() && cloaked != 0
}
