//! 让替身排在真任务栏前面：按类名找窗口时，找到的是 Z 序靠上的那个。
//!
//! 开始菜单、搜索、任务视图、快速设置开着时，Explorer 会把任务栏提到普通窗口够不着的层级，怎么抬都没用。它放下来
//! 时没有换序的事件，只知道和前台窗口的变化差不了多久，所以一有动静就密集地试一小会儿，试不出来再放慢。

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCWSTR, w},
};

use crate::win::taskbar;

pub const TRAY_CLASS: PCWSTR = w!("Shell_TrayWnd");
pub const NOTIFY_CLASS: PCWSTR = w!("TrayNotifyWnd");

/// 抢的节奏：一有动静就密集地试，但次数有限，用完了就慢下来。
#[derive(Debug, Clone, Copy, Default)]
pub struct Pace {
    /// 这一轮已经试了几次
    tries: u32,
    /// 上次没抢到，正等着再试
    waiting: bool,
}

impl Pace {
    /// 密集地试时隔多久一次（毫秒）
    const SOON: u32 = 15;
    /// 一轮最多密集地试几次，抢不到的话大约是一秒
    const BURST: u32 = 60;
    /// 慢下来之后隔多久试一次。抢到之后过了这么久还没丢，也才算安稳下来
    const LATER: u32 = 500;

    /// 不在最前面时有了动静。返回要不要马上抢，不要的话等约好的时间到。
    ///
    /// 只有换了前台窗口才重新算一轮，多半是开始菜单要收起了。别的窗口换了上下顺序不算：也许正是另一个同样要
    /// 占最前面的程序抢了回去，每次都奉陪的话，两边会没完没了。
    pub fn stir(&mut self, foreground: bool) -> bool {
        if foreground {
            self.tries = 0;
        }
        foreground || !self.waiting && self.tries < Self::BURST
    }

    /// 抢了一次。返回隔多久再来看（毫秒）。
    pub fn tried(&mut self, won: bool) -> u32 {
        self.tries += 1;
        self.waiting = !won;
        if won || self.tries >= Self::BURST {
            Self::LATER
        } else {
            Self::SOON
        }
    }
}

pub fn is_first(tray: HWND) -> bool {
    // SAFETY: 只读查询
    unsafe { FindWindowW(TRAY_CLASS, None) }.is_ok_and(|first| first == tray)
}

/// 抬到最上面，并照着真任务栏的样子摆好：有的程序按任务栏和托盘的位置决定自己弹在哪。
pub fn place(tray: HWND) {
    let notify = |tray| {
        // SAFETY: 只读查询
        unsafe { FindWindowExW(Some(tray), None, NOTIFY_CLASS, None) }.ok()
    };
    let rect = |window: Option<HWND>| {
        let mut rect = RECT::default();
        if let Some(window) = window {
            // SAFETY: 只读查询；失败时矩形为空
            let _ = unsafe { GetWindowRect(window, &mut rect) };
        }
        rect
    };
    let explorer = taskbar::explorer();
    let outer = rect(explorer);
    let inner = rect(explorer.and_then(notify));
    for (window, order, rect, left, top) in [
        (Some(tray), HWND_TOPMOST, outer, 0, 0),
        // 子窗口的坐标从父窗口算起
        (notify(tray), HWND_TOP, inner, outer.left, outer.top),
    ] {
        // SAFETY: 两个都是自己的窗口
        let moved = unsafe {
            SetWindowPos(
                window.unwrap_or_default(),
                Some(order),
                rect.left - left,
                rect.top - top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )
        };
        if let Err(error) = moved {
            log::error!("摆放托盘窗口失败：{error}");
        }
    }
    // 开始菜单和搜索面板从找到的任务栏上读这两项，据此摆放自己：真假，和屏幕句柄。另外两项不能抄
    // （LastAutoHideBarStuckMonitor 和 WindowOnEdge），有了它们，停靠栏的查询就不会发过来了
    for name in [w!("IsAutoHideEnabled"), w!("TaskbarMonitor")] {
        // SAFETY: 读 Explorer 的窗口，写自己的；值只是转手，没有就是空的
        unsafe {
            let value = explorer.map(|explorer| GetPropW(explorer, name));
            let _ = SetPropW(tray, name, Some(value.unwrap_or_default()));
        }
    }
}

/// 现有的顶层窗口，包括藏着的。
pub fn windows() -> Vec<HWND> {
    extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: 参数就是下面的 windows，枚举期间一直有效
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(window) };
        BOOL(1)
    }
    let mut windows = Vec::new();
    // SAFETY: 回调在本线程同步执行
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut windows as isize)) };
    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 抢不到就先密后疏() {
        let mut pace = Pace::default();
        assert!(pace.stir(false));
        for _ in 1..Pace::BURST {
            assert_eq!(pace.tried(false), Pace::SOON);
            // 马上就会再试，不用每个事件都跟着试
            assert!(!pace.stir(false));
        }
        for _ in 0..100 {
            assert_eq!(pace.tried(false), Pace::LATER);
            assert!(!pace.stir(false));
        }
        // 换了前台窗口，重新密集地试
        assert!(pace.stir(true));
        assert_eq!(pace.tried(false), Pace::SOON);
        assert_eq!(pace.tried(true), Pace::LATER);
        // 抢到又丢了，马上再抢
        assert!(pace.stir(false));
    }

    #[test]
    fn 别人也在抢就不奉陪() {
        // 抢到又丢，或者还没看清就丢了，次数都有限
        for won in [true, false] {
            let mut pace = Pace::default();
            let mut quick = 0;
            while pace.stir(false) || pace.waiting && pace.tries < Pace::BURST {
                pace.tried(won);
                quick += 1;
            }
            assert_eq!(quick, Pace::BURST);
            assert_eq!(pace.tried(won), Pace::LATER);
            assert!(!pace.stir(false));
        }
    }
}
