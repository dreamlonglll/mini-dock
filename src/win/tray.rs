//! 接管系统托盘，顺带收下程序发给任务栏的角标和“请求注意”。

mod area;
mod flash;
mod front;
mod host;
mod lapse;
mod mouse;
mod relay;
mod settings;
mod wire;

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context as _, Result};
use flume::Sender;
use gpui::RenderImage;
use windows::Win32::{
    Foundation::{LPARAM, RECT, WPARAM},
    UI::WindowsAndMessaging::PostThreadMessageW,
};

use super::shell::Event;

/// 一个托盘图标。
#[derive(Debug, Clone, PartialEq)]
pub struct TrayIcon {
    /// 图标存在期间不变，也不会分给别的图标
    pub id: u32,
    pub image: Option<Arc<RenderImage>>,
    /// 程序给的提示文字，可能有多行，也可能为空
    pub tip: String,
    /// 一直显示；为假的平时收起来，展开后才看得到
    pub pinned: bool,
}

/// 一个窗口要在它的应用图标上显示的东西。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Mark {
    /// 角标，程序用 `ITaskbarList3::SetOverlayIcon` 设置的小图
    pub badge: Option<Arc<RenderImage>>,
    /// 0 表示没有请求注意。每来一次新的请求就换一个数，界面据此重新闪一轮；闪完保持常亮，
    /// 直到回到 0（窗口被激活，或程序自己取消）
    pub alert: u32,
}

/// 各窗口的 [`Mark`]，只含有内容的。
pub type Marks = HashMap<isize, Mark>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// 鼠标对托盘图标做了什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayInput {
    Enter,
    Move,
    Leave,
    Down(Button),
    Up(Button),
    /// 代替双击时的第二次 `Down`，之后照常有一次 `Up`
    Double(Button),
}

/// 给托盘线程发指令的句柄。
#[derive(Clone)]
pub struct Tray {
    thread: u32,
    inputs: Sender<host::Input>,
}

impl Tray {
    /// 开始接管。之后图标有变化就发 [`Event::Tray`]，角标和请求注意有变化就发 [`Event::Marks`]，
    /// 都是完整的一份。
    ///
    /// 之后按类名找任务栏窗口，找到的是我们的替身，真的用 [`explorer`](super::taskbar::explorer) 找。本进程
    /// 调 `SHAppBarMessage` 也会绕到替身这里，其中查位置和摆放位置的几种（2、3、5）拿不到结果：它们靠一块
    /// 共享内存传结果，同一进程里那只是个指针，Explorer 打不开。
    pub fn start(events: Sender<Event>) -> Result<Self> {
        let (inputs, inbox) = flume::unbounded();
        let (ready, started) = flume::bounded(1);
        std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || host::run(events, inbox, ready))?;
        let thread = started.recv().context("托盘线程启动失败")??;
        Ok(Self { thread, inputs })
    }

    /// 把鼠标操作转给图标的主人。`anchor` 是图标此刻在屏幕上的位置（物理像素），程序会拿它摆放自己的
    /// 菜单和面板。
    pub fn input(&self, icon: u32, input: TrayInput, anchor: RECT) {
        let _ = self.inputs.send((icon, input, anchor));
        // SAFETY: 只是投递消息，线程已退出时返回错误
        let posted = unsafe { PostThreadMessageW(self.thread, host::INPUT, WPARAM(0), LPARAM(0)) };
        if let Err(error) = posted {
            log::error!("托盘线程没有响应：{error}");
        }
    }
}
