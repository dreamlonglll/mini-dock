//! 把鼠标操作排成程序认得的回调消息。

use windows::Win32::{
    Foundation::{LPARAM, POINT, WPARAM},
    UI::{
        Shell::{NIN_SELECT, NOTIFYICON_VERSION, NOTIFYICON_VERSION_4},
        WindowsAndMessaging::{
            WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK,
            WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
            WM_RBUTTONUP,
        },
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
