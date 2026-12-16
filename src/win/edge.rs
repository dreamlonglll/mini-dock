//! 屏幕底边上一条看不见的窗口。dock 自动隐藏时，鼠标碰到它就该出来了。
//!
//! 不用低级鼠标钩子：那样全系统的每一次鼠标移动都要先经过我们。鼠标被别的窗口捕获时（拖动窗口、拖选文字）消息不会
//! 到这里，正好不会误触。

use flume::Sender;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, w},
};

use super::{monitor::Monitor, shell::Event};

const EDGE_CLASS: PCWSTR = w!("MiniDockEdge");
/// 有多厚，物理像素。只占一行的话，下面还有别的屏幕时鼠标容易一步跨过去
pub const THICKNESS: i32 = 2;

struct Shared {
    monitor: isize,
    events: Sender<Event>,
}

/// 丢弃时销毁窗口。
pub struct Edge {
    pub monitor: isize,
    window: HWND,
    /// 窗口过程拿着它的指针，窗口销毁之后才能释放
    _shared: Box<Shared>,
}

impl Edge {
    /// 先不显示，见 [`Self::set_active`]。
    pub fn new(monitor: &Monitor, events: Sender<Event>) -> windows::core::Result<Self> {
        let shared = Box::new(Shared {
            monitor: monitor.handle,
            events,
        });
        let RECT {
            left,
            right,
            bottom,
            ..
        } = monitor.bounds;
        // SAFETY: 窗口类只注册一次（重复注册会失败，忽略即可）；shared 在窗口销毁前一直有效
        let window = unsafe {
            let instance = GetModuleHandleW(None)?.into();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(edge_proc),
                hInstance: instance,
                lpszClassName: EDGE_CLASS,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            });
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                EDGE_CLASS,
                w!("mini-dock"),
                WS_POPUP,
                left,
                bottom - THICKNESS,
                right - left,
                THICKNESS,
                None,
                None,
                Some(instance),
                Some((&raw const *shared).cast()),
            )?
        };
        Ok(Self {
            monitor: monitor.handle,
            window,
            _shared: shared,
        })
    }

    /// 要不要等着鼠标来碰。dock 已经出来，或者有全屏程序时不用，免得挡住最下面两行。
    pub fn set_active(&self, active: bool) {
        // SAFETY: 窗口属于本线程，它的窗口过程不会进入 gpui
        unsafe {
            if IsWindowVisible(self.window).as_bool() == active {
                return;
            }
            let command = if active { SW_SHOWNOACTIVATE } else { SW_HIDE };
            let _ = ShowWindow(self.window, command);
            if active {
                // 藏着的这段时间里，别的置顶窗口可能排到了前面
                let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                let _ = SetWindowPos(self.window, Some(HWND_TOPMOST), 0, 0, 0, 0, keep);
            }
        }
    }
}

impl Drop for Edge {
    fn drop(&mut self) {
        // SAFETY: 窗口由本线程创建，只销毁这一次
        if let Err(error) = unsafe { DestroyWindow(self.window) } {
            log::warn!("销毁底边窗口失败：{error}");
        }
    }
}

/// 鼠标现在的位置，物理像素。锁屏等情况下查不到。
pub fn cursor() -> Option<POINT> {
    let mut at = POINT::default();
    // SAFETY: 只写入一个 POINT
    unsafe { GetCursorPos(&mut at) }.ok()?;
    Some(at)
}

extern "system" fn edge_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: WM_NCCREATE 的 lparam 是 CREATESTRUCTW，其中带着 Shared 的指针；Edge 销毁窗口之后才释放它
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
        match message {
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
            WM_MOUSEMOVE => {
                if let Some(shared) = shared.as_ref() {
                    // 主循环退出后没人收，忽略
                    let _ = shared.events.send(Event::Touched(shared.monitor));
                }
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}
