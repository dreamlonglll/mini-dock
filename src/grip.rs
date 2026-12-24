//! 接鼠标的那一层。看不见，只盖住插件的格子，其他地方的点击照样落到任务栏上。
//!
//! 画插件的那层窗口不接鼠标：它盖住了整条任务栏，一接就谁也点不到了。

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, RGN_OR, SetWindowRgn},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, Result, w},
};

use crate::{Event, push};

const CLASS: PCWSTR = w!("MiniDockGrip");

/// 横坐标以任务栏左边为原点。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mouse {
    Down(i32),
    Move(i32),
    Up(i32),
    /// 被别的窗口抢走了，等不到松手
    Lost,
}

pub struct Grip {
    pub window: HWND,
    spots: Vec<RECT>,
}

impl Grip {
    pub fn new() -> Result<Self> {
        // SAFETY: 窗口类只注册一次（重复注册会失败，忽略即可），其余参数都有效
        let window = unsafe {
            let instance = GetModuleHandleW(None)?.into();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: CLASS,
                ..Default::default()
            });
            // 没有画面的窗口照样接得到鼠标；有画面的话，要么看得见，要么得一直重画
            let style =
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
            let (zero, none) = (0, None);
            CreateWindowExW(
                style,
                CLASS,
                none,
                WS_POPUP,
                zero,
                zero,
                zero,
                zero,
                None,
                None,
                Some(instance),
                None,
            )?
        };
        let mut grip = Self {
            window,
            spots: vec![RECT::default()],
        };
        grip.cover(Vec::new());
        Ok(grip)
    }

    /// 只在这几块接鼠标，坐标以窗口左上角为原点。
    pub fn cover(&mut self, spots: Vec<RECT>) {
        if self.spots == spots {
            return;
        }
        // SAFETY: 都是自己建的区域；交给系统之后归系统所有
        unsafe {
            let whole = CreateRectRgn(0, 0, 0, 0);
            for spot in &spots {
                let part = CreateRectRgn(spot.left, spot.top, spot.right, spot.bottom);
                CombineRgn(Some(whole), Some(whole), Some(part), RGN_OR);
                let _ = DeleteObject(part.into());
            }
            SetWindowRgn(self.window, Some(whole), false);
        }
        self.spots = spots;
    }
}

impl Drop for Grip {
    fn drop(&mut self) {
        // SAFETY: 自己的窗口，只销毁一次
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tell = |action| push(Event::Mouse(window.0 as isize, action));
    // 按住时会跑到窗口外面去，坐标可能是负的
    let x = i32::from(lparam.0 as i16);
    // SAFETY: 只在本线程的窗口上抓放鼠标，其余原样交给系统
    unsafe {
        match message {
            WM_LBUTTONDOWN => {
                SetCapture(window);
                tell(Mouse::Down(x));
            }
            WM_MOUSEMOVE if GetCapture() == window => tell(Mouse::Move(x)),
            WM_LBUTTONUP => {
                // 先记下松手，放开鼠标时还会来一次“被抢走”
                tell(Mouse::Up(x));
                let _ = ReleaseCapture();
            }
            WM_CAPTURECHANGED => tell(Mouse::Lost),
            WM_RBUTTONUP => push(Event::Menu),
            // 点它不能抢走别的窗口的输入焦点
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            _ => return DefWindowProcW(window, message, wparam, lparam),
        }
    }
    LRESULT(0)
}
