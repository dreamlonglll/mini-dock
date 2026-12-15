//! 把收到的消息转给真正的 Explorer 任务栏。气泡通知照旧由它弹；我们退出或崩溃后，它那边的托盘也是完整的。

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};

use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::DataExchange::COPYDATASTRUCT,
    UI::{
        Shell::{NIM_DELETE, NIM_MODIFY, NOTIFY_ICON_MESSAGE},
        WindowsAndMessaging::{
            CopyIcon, DestroyIcon, HICON, ISMEX_NOSEND, ISMEX_SEND, InSendMessageEx, PostMessageW,
            SEND_MESSAGE_TIMEOUT_FLAGS, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_NORMAL,
            SendMessageTimeoutW, SendNotifyMessageW, WM_COPYDATA, WM_NULL,
        },
    },
};

use super::wire::{self, Name};
use crate::win::taskbar;

/// 等 Explorer 答复的时限（毫秒）。它正常时几毫秒就回，发消息的程序还在等我们，不能陪它一直等
const PATIENCE: u32 = 1000;
/// 最多攒多少条没送到的消息。每条都占着图标句柄，那是有上限的
const CAPACITY: usize = 500;
/// 同一条最多试几次
const TRIES: u32 = 3;

thread_local! {
    static BACKLOG: RefCell<Backlog> = RefCell::default();
}

/// 一条 `Shell_NotifyIcon` 消息，内容原样留着。
pub struct Parcel {
    sender: WPARAM,
    data: Vec<u8>,
    /// 内容里的图标若是我们自己复制的，记在这里，用完销毁
    icons: Vec<HICON>,
    /// 发过几次没等到答复
    tries: Cell<u32>,
}

impl Parcel {
    pub fn new(sender: WPARAM, data: Vec<u8>) -> Self {
        Self {
            sender,
            data,
            icons: Vec::new(),
            tries: Cell::new(0),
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
        own.tries.set(self.tries.get());
        let icons = &mut own.icons;
        wire::replace_icons(&mut own.data, |icon| {
            // SAFETY: 句柄无效时返回错误；副本由 Drop 销毁
            let copy = unsafe { CopyIcon(icon) }.ok()?;
            icons.push(copy);
            Some(copy)
        });
        own
    }

    /// 返回 Explorer 收没收。`how` 见 [`send`]。
    fn deliver(&self, target: HWND, how: SEND_MESSAGE_TIMEOUT_FLAGS) -> Option<bool> {
        let mut content = Cow::Borrowed(&self.data);
        if self.tries.get() > 0 {
            // 上次没等到答复，但它可能已经在处理了，过后照样生效。别的内容重来一遍没有影响，气泡却会弹两次
            wire::drop_balloon(content.to_mut());
        }
        let data = COPYDATASTRUCT {
            dwData: wire::NOTIFY,
            cbData: content.len() as u32,
            lpData: content.as_ptr().cast_mut().cast(),
        };
        let lparam = LPARAM(&raw const data as isize);
        let answer = send(target, WM_COPYDATA, self.sender, lparam, how);
        if answer.is_none() {
            self.tries.set(self.tries.get() + 1);
        }
        answer.map(|answer| answer == LRESULT(1))
    }

    /// 把后一次更新并进来，返回并没并。
    fn absorb(&mut self, newer: &mut Parcel) -> bool {
        // 发过的不知道生效没有，不再往里加东西
        if self.tries.get() > 0 || !wire::merge(&mut self.data, &newer.data) {
            return false;
        }
        self.icons.append(&mut newer.icons);
        let mut used = Vec::new();
        wire::replace_icons(&mut self.data, |icon| {
            used.push(icon);
            None
        });
        let spare = self.icons.extract_if(.., |icon| !used.contains(icon));
        destroy(spare);
        true
    }
}

impl Drop for Parcel {
    fn drop(&mut self) {
        destroy(self.icons.drain(..));
    }
}

/// 销毁我们自己复制的图标。
fn destroy(icons: impl Iterator<Item = HICON>) {
    for icon in icons {
        // SAFETY: 是自己复制的，没有别人在用
        let _ = unsafe { DestroyIcon(icon) };
    }
}

/// Explorer 卡住时没送到的消息。
#[derive(Default)]
struct Backlog {
    /// 按先后排好
    parcels: VecDeque<Rc<Parcel>>,
    /// 攒满了没记下的消息，是关于哪些图标的
    dropped: Vec<Name>,
}

impl Backlog {
    /// 排到最后。同一个图标的更新会先合并，不然一个每秒都在变的图标就能把队列占满。
    fn push(&mut self, mut parcel: Parcel) {
        // 看不懂的不留，Explorer 也不会收
        let Some((action, name)) = wire::subject(&parcel.data) else {
            return;
        };
        let is_same = |earlier: &Parcel| {
            wire::subject(&earlier.data).is_some_and(|(_, theirs)| name.refers_to(&theirs))
        };
        if action == NIM_DELETE {
            // 图标都不要了，之前的也就不用送了。删除本身一定留着，不然 Explorer 那边会剩下假的
            self.parcels.retain(|earlier| !is_same(earlier));
        } else if action == NIM_MODIFY
            && let Some(last) = self.parcels.iter_mut().rfind(|earlier| is_same(earlier))
            // 正在发的那条拿不到，动不了
            && let Some(last) = Rc::get_mut(last)
            && last.absorb(&mut parcel)
        {
            return;
        } else if self.parcels.len() >= CAPACITY {
            if !self.dropped.contains(&name) {
                self.dropped.push(name);
            }
            return;
        }
        self.parcels.push_back(Rc::new(parcel));
    }
}

/// 转发一条托盘消息，返回 Explorer 收没收。它不在，或者卡住了没答复时返回 `None`；卡住的会先记下来，
/// 等它缓过来由 [`resend`] 补上。`awaited` 表示发消息的程序还在等我们答复。
pub fn relay(explorer: Option<HWND>, parcel: &Parcel, awaited: bool) -> Option<bool> {
    // 它不在就算了：它重新起来时，所有程序都会重新登记
    let target = explorer?;
    let how = how(awaited);
    // 前面还有没送到的就得排队，先后不能乱。气泡只有一次机会，先问一声，没空就留到它有空的时候
    if !is_behind()
        && (!wire::has_balloon(&parcel.data) || is_free(target, how))
        && let Some(answer) = parcel.deliver(target, how)
    {
        return Some(answer);
    }
    BACKLOG.with_borrow_mut(|backlog| backlog.push(parcel.with_own_icons()));
    None
}

/// 有程序在等答复的话，等 Explorer 时先搁着别的消息：途中每处理一条，时限都会重新算，Explorer 卡住时几个程序接连发来
/// 消息，先来的就得等上好几倍。别的程序排在后面也不会更久，第一条等不到，之后的就不再等了。
fn how(awaited: bool) -> SEND_MESSAGE_TIMEOUT_FLAGS {
    if awaited { SMTO_BLOCK } else { SMTO_NORMAL }
}

/// Explorer 还有没有这个图标。卡住了没答复时返回 `None`。`awaited` 同 [`relay`]。
pub fn holds(explorer: HWND, name: &Name, show_tip: bool, awaited: bool) -> Option<bool> {
    let sender = WPARAM(name.owner.0 as usize);
    Parcel::new(sender, wire::probe(name, show_tip)).deliver(explorer, how(awaited))
}

/// 还有没送到的消息。
pub fn is_behind() -> bool {
    BACKLOG.with_borrow(|backlog| !backlog.parcels.is_empty())
}

/// 按原来的顺序补发，Explorer 还没空就下次再来。发送期间可能有新的消息排进来。
pub fn resend() {
    while let Some(parcel) = BACKLOG.with_borrow(|backlog| backlog.parcels.front().cloned()) {
        let Some(target) = taskbar::explorer() else {
            return forget();
        };
        // 先问一声再发。没空的时候硬发，就弄不清生效没有了
        if !is_free(target, SMTO_NORMAL) {
            return;
        }
        if parcel.deliver(target, SMTO_NORMAL).is_none() {
            if parcel.tries.get() < TRIES {
                return;
            }
            log::warn!("有一条托盘消息 Explorer 总是处理不完，不再重发");
        }
        BACKLOG.with_borrow_mut(|backlog| {
            // 等答复时它可能已经不在队列里了
            if let Some(front) = backlog.parcels.front()
                && Rc::ptr_eq(front, &parcel)
            {
                backlog.parcels.pop_front();
            }
        });
    }
}

/// Explorer 重启了，旧消息作废：所有程序都会重新登记。
pub fn forget() {
    BACKLOG.take();
}

/// 有哪些图标的消息没记下。它们在 Explorer 那边的样子已经不对了，要请程序重新登记。
pub fn take_dropped() -> Vec<Name> {
    BACKLOG.with_borrow_mut(|backlog| std::mem::take(&mut backlog.dropped))
}

/// Explorer 现在有没有空处理消息。
fn is_free(explorer: HWND, how: SEND_MESSAGE_TIMEOUT_FLAGS) -> bool {
    send(explorer, WM_NULL, WPARAM(0), LPARAM(0), how).is_some()
}

/// 发给 Explorer 的窗口并等它答复。`None` 表示它没在时限内答复：要么根本没收到，要么还在处理。
///
/// 等待期间别人发来的消息，`SMTO_NORMAL` 照常处理，`SMTO_BLOCK` 先搁着。Explorer 这时可能正好来找我们的，就不能搁着，
/// 否则两边互相等：比如停靠栏改了工作区，它要挨个通知所有窗口；又比如它自己正连着登记几个图标。
fn send(
    target: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    how: SEND_MESSAGE_TIMEOUT_FLAGS,
) -> Option<LRESULT> {
    let mut answer = 0;
    // SAFETY: lparam 里若是指针，调用期间一直有效
    let done = unsafe {
        SendMessageTimeoutW(
            target,
            message,
            wparam,
            lparam,
            how | SMTO_ABORTIFHUNG,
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
                return send(target, message, wparam, lparam, SMTO_NORMAL).unwrap_or_default();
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

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Shell::{
        NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_SETVERSION, NOTIFY_ICON_DATA_FLAGS,
    };

    use super::{super::wire::tests::Packet, *};

    const NONE: NOTIFY_ICON_DATA_FLAGS = NOTIFY_ICON_DATA_FLAGS(0);

    fn parcel(action: NOTIFY_ICON_MESSAGE, uid: u32, flags: NOTIFY_ICON_DATA_FLAGS) -> Parcel {
        let packet = Packet::notify(action, flags)
            .u32(0x0C, 0x1234)
            .u32(0x10, uid);
        Parcel::new(WPARAM(0), packet.text(0x20, "提示").0)
    }

    /// 队列里依次是对哪个图标做什么。
    fn summary(backlog: &Backlog) -> Vec<(NOTIFY_ICON_MESSAGE, u32)> {
        let subjects = backlog.parcels.iter().map(|parcel| &parcel.data);
        let subjects = subjects.map(|data| wire::subject(data).unwrap());
        subjects.map(|(action, name)| (action, name.uid)).collect()
    }

    #[test]
    fn 同一个图标的更新合并() {
        let mut backlog = Backlog::default();
        backlog.push(parcel(NIM_ADD, 1, NIF_TIP));
        for _ in 0..CAPACITY {
            backlog.push(parcel(NIM_MODIFY, 1, NIF_TIP));
            backlog.push(parcel(NIM_MODIFY, 2, NIF_MESSAGE));
        }
        let expected = [(NIM_ADD, 1), (NIM_MODIFY, 1), (NIM_MODIFY, 2)];
        assert_eq!(summary(&backlog), expected);
        // 中间隔着别的操作就不能并到前面去
        backlog.push(parcel(NIM_SETVERSION, 1, NONE));
        backlog.push(parcel(NIM_MODIFY, 1, NIF_TIP));
        assert_eq!(summary(&backlog).len(), 5);
        assert!(backlog.dropped.is_empty());
    }

    #[test]
    fn 删掉之后前面的不用送() {
        let mut backlog = Backlog::default();
        for uid in [1, 2] {
            backlog.push(parcel(NIM_ADD, uid, NIF_TIP));
            backlog.push(parcel(NIM_SETVERSION, uid, NONE));
            backlog.push(parcel(NIM_MODIFY, uid, NIF_INFO));
        }
        backlog.push(parcel(NIM_DELETE, 1, NONE));
        backlog.push(parcel(NIM_ADD, 1, NIF_TIP));
        let left = [
            (NIM_ADD, 2),
            (NIM_SETVERSION, 2),
            (NIM_MODIFY, 2),
            (NIM_DELETE, 1),
            (NIM_ADD, 1),
        ];
        assert_eq!(summary(&backlog), left);
    }

    #[test]
    fn 发过的和正在发的不动() {
        let mut backlog = Backlog::default();
        backlog.push(parcel(NIM_MODIFY, 1, NIF_TIP));
        let sending = backlog.parcels[0].clone();
        backlog.push(parcel(NIM_MODIFY, 1, NIF_MESSAGE));
        assert_eq!(summary(&backlog).len(), 2);
        // 发完了没等到答复：后来的只并进还没发过的那条
        sending.tries.set(1);
        drop(sending);
        backlog.push(parcel(NIM_MODIFY, 1, NIF_TIP));
        assert_eq!(summary(&backlog).len(), 2);
        let flags = NIF_MESSAGE | NIF_TIP;
        let expected = parcel(NIM_MODIFY, 1, flags);
        assert_eq!(backlog.parcels[1].data, expected.data);
    }

    #[test]
    fn 攒满了() {
        let mut backlog = Backlog::default();
        for _ in 0..CAPACITY {
            backlog.push(parcel(NIM_MODIFY, 1, NIF_INFO));
        }
        assert_eq!(backlog.parcels.len(), CAPACITY);
        // 没记下的要知道是谁的
        for action in [NIM_ADD, NIM_SETVERSION] {
            backlog.push(parcel(action, 2, NONE));
        }
        let dropped: Vec<_> = backlog.dropped.iter().map(|name| name.uid).collect();
        assert_eq!(dropped, [2]);
        backlog.push(parcel(NIM_DELETE, 3, NONE));
        assert_eq!(backlog.parcels.len(), CAPACITY + 1);
        assert_eq!(summary(&backlog).last(), Some(&(NIM_DELETE, 3)));
    }

    #[test]
    fn 看不懂的不留() {
        let mut backlog = Backlog::default();
        for data in [vec![], vec![1, 2, 3], vec![0xFF; 0x5CC]] {
            backlog.push(Parcel::new(WPARAM(0), data));
        }
        assert!(backlog.parcels.is_empty() && backlog.dropped.is_empty());
    }
}
