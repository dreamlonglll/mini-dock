//! 右键菜单和窗口预览的弹出窗口：摆好、拿走前台，用完再还回去。
//!
//! 点出来的要在前台才收得到键盘，也靠它知道用户点了别处：前台一换就该关，系统自己的菜单也是这样。鼠标停在图标上
//! 弹出来的不动前台，用户可能正打着字。

use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::{
        Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND},
        Gdi::PtInRect,
    },
    System::Threading::GetCurrentProcessId,
    UI::{
        Input::KeyboardAndMouse::{
            GetCapture, GetKeyState, ReleaseCapture, SetCapture, VK_RBUTTON,
        },
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

use super::surface::{clear_accent, point, set_attribute};

/// 已经弹出来的菜单窗口。
#[derive(Clone, Copy)]
pub struct Popup {
    window: HWND,
    /// 关掉之后前台还给谁。没拿过前台的为空
    previous: HWND,
}

impl Popup {
    /// 把一个刚创建、尚未显示的 gpui 窗口摆到 `frame`，拿到前台，`quiet` 为真时不动前台。`panel` 是其中菜单本身的
    /// 部分，外面一圈是投影，单位都是屏幕上的物理像素。`after` 是被它顶替的菜单。不能在 gpui 的 update 里调用。
    pub fn show(
        window: HWND,
        frame: RECT,
        panel: RECT,
        after: Option<Self>,
        quiet: bool,
    ) -> windows::core::Result<Self> {
        // SAFETY: window 是本线程的 gpui 窗口；子类持有 panel 的一份拷贝，WM_NCDESTROY 时释放
        unsafe {
            // 和 dock 的图标层一样去掉系统的圆角、边框和底色。分层样式留给 `let_through`
            SetWindowLongPtrW(window, GWL_STYLE, WS_POPUP.0 as isize);
            let mut added = WS_EX_LAYERED;
            if quiet {
                added |= WS_EX_NOACTIVATE;
            }
            let ex_style = GetWindowLongPtrW(window, GWL_EXSTYLE) | added.0 as isize;
            SetWindowLongPtrW(window, GWL_EXSTYLE, ex_style);
            SetLayeredWindowAttributes(window, COLORREF(0), 255, LWA_ALPHA)?;
            set_attribute(window, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND);
            set_attribute(window, DWMWA_TRANSITIONS_FORCEDISABLED, 1i32);
            clear_accent(window);

            let data = Box::into_raw(Box::new(panel));
            if !SetWindowSubclass(window, Some(popup_proc), 1, data as usize).as_bool() {
                drop(Box::from_raw(data));
                return Err(windows::core::Error::from_thread());
            }
            // 换到缩放不同的屏幕时，第一次移动会连带改掉尺寸，要再摆一次
            for _ in 0..2 {
                SetWindowPos(
                    window,
                    Some(HWND_TOPMOST),
                    frame.left,
                    frame.top,
                    frame.right - frame.left,
                    frame.bottom - frame.top,
                    SWP_NOACTIVATE | SWP_FRAMECHANGED,
                )?;
            }

            let mut popup = Self {
                window,
                previous: HWND::default(),
            };
            if let Some(old) = after {
                old.let_through();
                popup.previous = old.previous;
            }
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            if quiet {
                return Ok(popup);
            }
            popup.take_foreground();
            // 右键还按着：接过鼠标，直接拖到某一项上松开也能选中
            if GetKeyState(VK_RBUTTON.0.into()) < 0 {
                SetCapture(window);
            }
            Ok(popup)
        }
    }

    /// 拿到前台，从此收得到键盘。弹出来时没动前台的，也可以之后再拿。不能在 gpui 的 update 里调用。
    pub fn take_foreground(&mut self) {
        // SAFETY: 窗口可能已经没了，各调用会返回错误
        unsafe {
            if self.previous.is_invalid() {
                self.previous = GetForegroundWindow();
            }
            let ex_style = GetWindowLongPtrW(self.window, GWL_EXSTYLE);
            let ex_style = ex_style & !(WS_EX_NOACTIVATE.0 as isize);
            SetWindowLongPtrW(self.window, GWL_EXSTYLE, ex_style);
            if !SetForegroundWindow(self.window).as_bool() {
                log::warn!("系统不让菜单到前台，键盘用不了");
            }
        }
    }

    /// 菜单不再有用：交还鼠标和前台，窗口留着慢慢淡出。不能在 gpui 的 update 里调用。
    pub fn dismiss(self) {
        // SAFETY: 窗口可能已经没了，各调用会返回错误
        unsafe {
            if GetCapture() == self.window {
                let _ = ReleaseCapture();
            }
            // 没点到别的窗口才要还
            if GetForegroundWindow() == self.window {
                let _ = SetForegroundWindow(self.previous);
            }
        }
        self.let_through();
    }

    /// 让鼠标穿过去，淡出的途中不挡着下面。前台要换给别的窗口时只做这一步，不还给原来的。
    pub fn let_through(self) {
        // SAFETY: 窗口可能已经没了，各调用会返回错误
        unsafe {
            let ex_style = GetWindowLongPtrW(self.window, GWL_EXSTYLE);
            SetWindowLongPtrW(
                self.window,
                GWL_EXSTYLE,
                ex_style | WS_EX_TRANSPARENT.0 as isize,
            );
        }
    }
}

extern "system" fn popup_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let panel = data as *mut RECT;
    // SAFETY: data 来自 Popup::show 的 Box::into_raw，直到 WM_NCDESTROY 才释放
    unsafe {
        match message {
            WM_NCDESTROY => drop(Box::from_raw(panel)),
            WM_MOUSEACTIVATE if has_ex_style(hwnd, WS_EX_NOACTIVATE) => {
                return LRESULT(MA_NOACTIVATE as isize);
            }
            // 投影盖着一截 dock，那里的点击要落到 dock 上。系统只肯把它让给同一个线程的窗口，
            // 所以下面是别的程序时自己接着，当作点了菜单外面
            WM_NCHITTEST => {
                let at = point(lparam);
                if !PtInRect(panel, at).as_bool() && ours_below(hwnd, at) {
                    return LRESULT(HTTRANSPARENT as isize);
                }
            }
            _ => {}
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

fn has_ex_style(window: HWND, style: WINDOW_EX_STYLE) -> bool {
    // SAFETY: 只读查询
    WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32).contains(style)
}

/// `at` 处压在 `window` 下面的是不是我们自己的窗口。
fn ours_below(window: HWND, at: POINT) -> bool {
    let mut next = window;
    // SAFETY: 全是只读查询
    unsafe {
        while let Ok(below) = GetWindow(next, GW_HWNDNEXT) {
            let mut rect = RECT::default();
            if IsWindowVisible(below).as_bool()
                && !has_ex_style(below, WS_EX_TRANSPARENT)
                && GetWindowRect(below, &mut rect).is_ok()
                && PtInRect(&rect, at).as_bool()
            {
                let mut process = 0;
                GetWindowThreadProcessId(below, Some(&mut process));
                return process == GetCurrentProcessId();
            }
            next = below;
        }
    }
    false
}
