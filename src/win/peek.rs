//! 透视：屏幕上只留一个窗口，别的都变成透明的框，和系统任务栏指着预览时一样。画面和淡入淡出都由 DWM 做。
//!
//! 这个功能没有公开，只有 dwmapi 的 113 号导出，系统自己的 `Taskbar.dll` 也用它。参数是对着系统文件核实的。

use std::{ffi::c_void, sync::OnceLock};

use windows::{
    Win32::{
        Foundation::{E_NOTIMPL, HWND},
        UI::WindowsAndMessaging::{GW_HWNDNEXT, GetWindow, IsWindowVisible, WS_EX_TOPMOST},
    },
    core::{BOOL, HRESULT, Result},
};

use super::{dwm_export, ex_style, is_ours, set_composition_attribute};

/// 依次是开还是关、留下的窗口、它排在哪个窗口下面、从哪里触发的、用不到的附加数据。
type Activate = unsafe extern "system" fn(BOOL, HWND, HWND, u32, *const c_void) -> HRESULT;

/// 从窗口预览触发的。别的取值是“显示桌面”和 Alt+Tab
const FROM_PREVIEW: u32 = 3;

/// 正透视着，丢弃时结束。
pub struct Peek(());

impl Peek {
    /// 只留下 `window`。`above` 和压在它下面的 dock 各层照常显示。
    pub fn new(window: isize, above: HWND) -> Result<Self> {
        let peek = Self(());
        peek.switch(window, above)?;
        Ok(peek)
    }

    /// 改成留下 `window`。
    pub fn switch(&self, window: isize, above: HWND) -> Result<()> {
        log::debug!("透视 {window:#x}");
        activate(Some((HWND(window as *mut _), lowest(above))))
    }
}

impl Drop for Peek {
    fn drop(&mut self) {
        log::debug!("结束透视");
        if let Err(error) = stop() {
            log::warn!("结束透视失败：{error}");
        }
    }
}

/// 结束透视，没在透视时什么也不做。
pub fn stop() -> Result<()> {
    activate(None)
}

/// 透视别的窗口时，让 `window` 照常显示。
pub fn exclude(window: HWND) {
    const WCA_EXCLUDED_FROM_LIVEPREVIEW: u32 = 13;
    set_composition_attribute(window, WCA_EXCLUDED_FROM_LIVEPREVIEW, 1u32);
}

fn activate(target: Option<(HWND, HWND)>) -> Result<()> {
    static LOADED: OnceLock<Option<Activate>> = OnceLock::new();
    let load = || {
        let export = dwm_export(113)?;
        // SAFETY: 签名对应 Windows 11 各版本
        Some(unsafe { std::mem::transmute::<*const c_void, Activate>(export) })
    };
    let call = (*LOADED.get_or_init(load)).ok_or(E_NOTIMPL)?;
    let (window, below) = target.unwrap_or_default();
    // SAFETY: 窗口没了的话会返回错误；附加数据可以不给
    unsafe {
        call(
            target.is_some().into(),
            window,
            below,
            FROM_PREVIEW,
            std::ptr::null(),
        )
    }
    .ok()
}

/// 从 `top` 往下，我们自己的置顶窗口里排在最后的那个。要留下的窗口得排在它下面，才不会盖住 dock。
fn lowest(top: HWND) -> HWND {
    let (mut found, mut next) = (top, top);
    // SAFETY: 全是只读查询
    unsafe {
        while let Ok(below) = GetWindow(next, GW_HWNDNEXT) {
            // 置顶的都排在前面
            if !ex_style(below).contains(WS_EX_TOPMOST) {
                break;
            }
            if IsWindowVisible(below).as_bool() && is_ours(below) {
                found = below;
            }
            next = below;
        }
    }
    found
}
