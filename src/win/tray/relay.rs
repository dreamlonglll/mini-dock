//! 把收到的消息转给真正的 Explorer 任务栏。气泡通知照旧由它弹；我们退出或崩溃后，它那边的托盘也是完整的。

use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::DataExchange::COPYDATASTRUCT,
    UI::{
        Shell::NOTIFY_ICON_MESSAGE,
        WindowsAndMessaging::{
            CopyIcon, DestroyIcon, HICON, ISMEX_NOSEND, ISMEX_SEND, InSendMessageEx, PostMessageW,
            SMTO_ABORTIFHUNG, SendMessageTimeoutW, SendNotifyMessageW, WM_COPYDATA,
        },
    },
};

use super::wire;
use crate::win::taskbar;

/// 等 Explorer 答复的时限（毫秒）。它正常时几毫秒就回，发消息的程序还在等我们，不能陪它一直等
const PATIENCE: u32 = 1000;
/// 最多攒多少条没送到的消息。每条都占着图标句柄，那是有上限的
const BACKLOG: usize = 500;

thread_local! {
    /// Explorer 卡住时没送到的消息，按先后排好
    static MISSED: RefCell<VecDeque<Rc<Parcel>>> = const { RefCell::new(VecDeque::new()) };
}

/// 一条 `Shell_NotifyIcon` 消息，内容原样留着。
pub struct Parcel {
    sender: WPARAM,
    data: Vec<u8>,
    /// 内容里的图标若是我们自己复制的，记在这里，用完销毁
    icons: Vec<HICON>,
}

impl Parcel {
    pub fn new(sender: WPARAM, data: Vec<u8>) -> Self {
        Self {
            sender,
            data,
            icons: Vec::new(),
        }
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// 换一种操作，其余照旧。
    pub fn with_action(&self, action: NOTIFY_ICON_MESSAGE) -> Self {
        let mut data = self.data.clone();
        wire::set_action(&mut data, action);
        Self::new(self.sender, data)
    }

    /// 图标换成我们自己的副本。程序一拿到答复就可能销毁原来的，答复之后才转发的要先换。
    pub fn with_own_icons(&self) -> Self {
        let mut own = Self::new(self.sender, self.data.clone());
        let icons = &mut own.icons;
        wire::replace_icons(&mut own.data, |icon| {
            // SAFETY: 句柄无效时返回错误；副本由 Drop 销毁
            let copy = unsafe { CopyIcon(icon) }.ok()?;
            icons.push(copy);
            Some(copy)
        });
        own
    }

    /// 返回 Explorer 收没收。
    fn deliver(&self, target: HWND) -> Option<bool> {
        let data = COPYDATASTRUCT {
            dwData: wire::NOTIFY,
            cbData: self.data.len() as u32,
            lpData: self.data.as_ptr().cast_mut().cast(),
        };
        let lparam = LPARAM(&raw const data as isize);
        let answer = send(target, WM_COPYDATA, self.sender, lparam)?;
        Some(answer == LRESULT(1))
    }
}

impl Drop for Parcel {
    fn drop(&mut self) {
        for &icon in &self.icons {
            // SAFETY: 是我们自己复制的，没有别人在用
            let _ = unsafe { DestroyIcon(icon) };
        }
    }
}

/// 转发一条托盘消息，返回 Explorer 收没收。它不在，或者卡住了没答复时返回 `None`；卡住的会先记下来，
/// 等它缓过来由 [`resend`] 补上。
pub fn relay(parcel: &Parcel) -> Option<bool> {
    // 它不在就算了：它重新起来时，所有程序都会重新登记
    let target = taskbar::explorer()?;
    // 前面还有没送到的就得排队，先后不能乱
    if !is_behind()
        && let Some(answer) = parcel.deliver(target)
    {
        return Some(answer);
    }
    MISSED.with_borrow_mut(|missed| {
        if missed.len() < BACKLOG {
            missed.push_back(Rc::new(parcel.with_own_icons()));
        }
    });
    None
}

/// 还有没送到的消息。
pub fn is_behind() -> bool {
    MISSED.with_borrow(|missed| !missed.is_empty())
}

/// 按原来的顺序补发，又没人答复就停下。发送期间可能有新的消息排进来。
pub fn resend() {
    while let Some(parcel) = MISSED.with_borrow(|missed| missed.front().cloned()) {
        let Some(target) = taskbar::explorer() else {
            return forget();
        };
        if parcel.deliver(target).is_none() {
            return;
        }
        MISSED.with_borrow_mut(|missed| {
            // 等答复时队列可能已经被清空
            if missed
                .front()
                .is_some_and(|front| Rc::ptr_eq(front, &parcel))
            {
                missed.pop_front();
            }
        });
    }
}

/// Explorer 重启了，旧消息作废：所有程序都会重新登记。
pub fn forget() {
    MISSED.take();
}

/// 发给 Explorer 的窗口并等它答复。`None` 表示它没在时限内答复，这条消息等于没发。
fn send(target: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    let mut answer = 0;
    // 不带 SMTO_BLOCK：等待期间照样处理别人发来的消息，其中可能就有 Explorer 的
    // SAFETY: lparam 里若是指针，调用期间一直有效
    let done = unsafe {
        SendMessageTimeoutW(
            target,
            message,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG,
            PATIENCE,
            Some(&mut answer),
        )
    };
    (done.0 != 0).then_some(LRESULT(answer as isize))
}

/// 把正在处理的消息原样转给 `target`，对方怎么发来的就怎么发过去。
pub fn pass(target: Option<HWND>, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(target) = target else {
        return LRESULT(0);
    };
    // SAFETY: 参数只是转手，我们不解读
    let passed = unsafe {
        match InSendMessageEx(None) {
            ISMEX_NOSEND => PostMessageW(Some(target), message, wparam, lparam),
            how if how & ISMEX_SEND != 0 => {
                return send(target, message, wparam, lparam).unwrap_or_default();
            }
            // 对方没在等答复
            _ => SendNotifyMessageW(target, message, wparam, lparam),
        }
    };
    if let Err(error) = passed {
        log::debug!("消息 {message:#x} 没能转给 Explorer：{error}");
    }
    LRESULT(0)
}
