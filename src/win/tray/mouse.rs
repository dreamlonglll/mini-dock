//! 把鼠标操作排成程序认得的回调消息，发给图标的主人。

use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    UI::{
        Shell::{NIN_SELECT, NOTIFYICON_VERSION, NOTIFYICON_VERSION_4},
        WindowsAndMessaging::*,
    },
};

use super::{Button, TrayInput, wire::words};

/// 一次操作要告诉程序的消息，按顺序发。
pub fn messages(input: TrayInput, version: u32) -> Vec<u32> {
    use Button::*;
    let (message, summary) = match input {
        TrayInput::Enter | TrayInput::Move => (WM_MOUSEMOVE, None),
        TrayInput::Leave => return Vec::new(),
        TrayInput::Down(Left) => (WM_LBUTTONDOWN, None),
        TrayInput::Down(Right) => (WM_RBUTTONDOWN, None),
        TrayInput::Down(Middle) => (WM_MBUTTONDOWN, None),
        TrayInput::Up(Left) => (WM_LBUTTONUP, Some(NIN_SELECT)),
        TrayInput::Up(Right) => (WM_RBUTTONUP, Some(WM_CONTEXTMENU)),
        TrayInput::Up(Middle) => (WM_MBUTTONUP, None),
        TrayInput::Double(Left) => (WM_LBUTTONDBLCLK, None),
        TrayInput::Double(Right) => (WM_RBUTTONDBLCLK, None),
        TrayInput::Double(Middle) => (WM_MBUTTONDBLCLK, None),
    };
    let mut messages = vec![message];
    // 概括性的消息是版本 3 加的，老程序不认识
    messages.extend(summary.filter(|_| version >= NOTIFYICON_VERSION));
    messages
}

/// 消息的两个参数。版本 4 把坐标放进 wParam，图标编号挪到了 lParam 的高半截。
pub fn parameters(message: u32, version: u32, uid: u32, at: POINT) -> (WPARAM, LPARAM) {
    if version >= NOTIFYICON_VERSION_4 {
        (
            WPARAM(words(at.x, at.y) as usize),
            LPARAM(words(message as i32, uid as i32) as isize),
        )
    } else {
        (WPARAM(uid as usize), LPARAM(message as isize))
    }
}

/// 怎么把消息送到图标的主人那里。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Contact {
    pub owner: HWND,
    pub uid: u32,
    pub callback: u32,
    pub version: u32,
    /// 图标上次被操作时在屏幕上的位置
    pub anchor: RECT,
    /// 程序自己画提示，要告诉它什么时候该出现
    pub draws_tip: bool,
}

/// 鼠标停多久算悬停（毫秒），用户可以在系统里改。
pub fn hover_time() -> u32 {
    let mut time = 400u32;
    // SAFETY: 写入的是一个 u32；失败时用默认值
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEHOVERTIME,
            0,
            Some((&raw mut time).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    time
}

impl Contact {
    /// 不等程序处理完：它可能正忙，也可能就此弹出菜单、很久才返回。
    pub fn tell(&self, message: u32) {
        if self.callback == 0 {
            return;
        }
        let at = cursor_in(self.anchor);
        let (wparam, lparam) = parameters(message, self.version, self.uid, at);
        // SAFETY: 只是发消息，窗口没了就返回错误
        let sent = unsafe { SendNotifyMessageW(self.owner, self.callback, wparam, lparam) };
        if let Err(error) = sent {
            log::debug!("消息 {message:#x} 没能发给 {:?}：{error}", self.owner);
        }
    }

    /// 允许程序把自己切到前台，否则它弹出的菜单点别处关不掉。鼠标点的是 dock，这个权利在我们手上，每点一次
    /// 都要重新给。
    pub fn yield_foreground(&self) {
        let mut process = 0;
        // SAFETY: 只读查询；放弃的只是本进程的权利
        let allowed = unsafe {
            GetWindowThreadProcessId(self.owner, Some(&mut process));
            AllowSetForegroundWindow(process)
        };
        if let Err(error) = allowed {
            log::debug!("没能把前台让给进程 {process}：{error}");
        }
    }
}

/// 光标的位置，限制在图标范围内：图标会放大、挪动，处理到这里时光标也可能已经移开。
fn cursor_in(rect: RECT) -> POINT {
    let mut at = POINT {
        x: i32::midpoint(rect.left, rect.right),
        y: i32::midpoint(rect.top, rect.bottom),
    };
    // SAFETY: 写入的是一个 POINT；取不到就用图标正中
    let _ = unsafe { GetCursorPos(&mut at) };
    POINT {
        x: at.x.min(rect.right - 1).max(rect.left),
        y: at.y.min(rect.bottom - 1).max(rect.top),
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Shell::NIN_POPUPOPEN;

    use super::*;

    const OLD: [u32; 2] = [0, 3];

    #[test]
    fn 单击() {
        let click = |button, version| {
            let mut sent = messages(TrayInput::Down(button), version);
            sent.extend(messages(TrayInput::Up(button), version));
            sent
        };
        assert_eq!(click(Button::Left, 0), [0x201, 0x202]);
        assert_eq!(click(Button::Right, 0), [0x204, 0x205]);
        for version in [3, 4] {
            assert_eq!(click(Button::Left, version), [0x201, 0x202, 0x400]);
            assert_eq!(click(Button::Right, version), [0x204, 0x205, 0x7B]);
            assert_eq!(click(Button::Middle, version), [0x207, 0x208]);
        }
    }

    #[test]
    fn 双击代替第二次按下() {
        assert_eq!(messages(TrayInput::Double(Button::Left), 4), [0x203]);
        assert_eq!(messages(TrayInput::Double(Button::Right), 0), [0x206]);
        assert_eq!(messages(TrayInput::Double(Button::Middle), 3), [0x209]);
    }

    #[test]
    fn 移动和离开() {
        assert_eq!(messages(TrayInput::Enter, 4), [0x200]);
        assert_eq!(messages(TrayInput::Move, 0), [0x200]);
        assert!(messages(TrayInput::Leave, 4).is_empty());
    }

    #[test]
    fn 老版本的参数() {
        for version in OLD {
            let packed = parameters(WM_LBUTTONUP, version, 0x1_0007, POINT { x: 5, y: 6 });
            assert_eq!(packed, (WPARAM(0x1_0007), LPARAM(0x202)));
        }
    }

    #[test]
    fn 版本四的参数() {
        let at = POINT { x: -20, y: 1400 };
        let (wparam, lparam) = parameters(NIN_POPUPOPEN, 4, 0x1_0007, at);
        assert_eq!(wparam, WPARAM(0x0578_FFEC));
        // 编号只放得下低 16 位
        assert_eq!(lparam, LPARAM(0x0007_0406));
    }
}
