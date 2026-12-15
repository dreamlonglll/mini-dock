//! 原生任务栏藏起来之后要补上的系统功能：时钟、网络、音量、电量，以及打开开始菜单等系统面板。
//!
//! 全部由系统通知驱动，没有轮询，只有时钟每到整分醒一次。通知和指令都只记下“什么变了”，回到主循环再查：查询
//! 途中会派发消息，直接在窗口过程里查会重入。

mod battery;
mod clock;
mod launcher;
mod network;
mod panel;
mod volume;

use std::cell::Cell;

use anyhow::{Context as _, Result};
use flume::{Receiver, Sender};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            Threading::INFINITE,
        },
        UI::WindowsAndMessaging::{
            DefWindowProcW, KillTimer, PostMessageW, SetTimer, WM_APP, WM_POWERBROADCAST,
            WM_SETTINGCHANGE, WM_TIMECHANGE, WM_TIMER,
        },
    },
    core::w,
};

use super::{listen, shell::Event, taskbar_created};
use clock::Clock;
use launcher::Launcher;
use volume::Speaker;

/// 要显示在 dock 上的系统状态。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Status {
    /// 按用户的区域格式写好的时间和日期，直接显示
    pub time: String,
    pub date: String,
    pub network: Network,
    /// 没有播放设备时为空
    pub volume: Option<Volume>,
    /// 没有电池时为空
    pub battery: Option<Battery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    #[default]
    Offline,
    Wired,
    /// 信号强度 0~3
    Wifi(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    /// 0~100
    pub percent: u8,
    pub muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    /// 0~100
    pub percent: u8,
    /// 接着电源。充到上限停下来也算：用户关心的是会不会没电
    pub plugged: bool,
}

/// 系统自己的面板。已经开着时再开一次就是关掉。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    /// 开始菜单
    Start,
    /// 开始按钮的右键菜单（Win+X）
    PowerUser,
    /// 快速设置：网络、音量、电量（Win+A）
    QuickSettings,
    /// 通知和日历（Win+N）
    Notifications,
}

/// 给系统线程发指令的句柄。
#[derive(Clone)]
pub struct System {
    waker: Waker,
    panels: Sender<Panel>,
}

impl System {
    /// 开始跟踪。状态有变化就发 [`Event::Status`]，开始菜单开关时发 [`Event::StartMenu`]。
    pub fn start(events: Sender<Event>) -> Result<Self> {
        let (panels, inbox) = flume::unbounded();
        let (ready, started) = flume::bounded(1);
        std::thread::Builder::new()
            .name("system".into())
            .spawn(move || run(events, &inbox, &ready))?;
        Ok(Self {
            waker: started.recv().context("系统线程启动失败")??,
            panels,
        })
    }

    pub fn open(&self, panel: Panel) {
        let _ = self.panels.send(panel);
        self.waker.wake(Change::Panel);
    }
}

/// 变了的东西，各占一位。
#[derive(Debug, Clone, Copy)]
enum Change {
    Time,
    /// 到整分了
    Minute,
    Volume,
    /// 换了默认播放设备
    Device,
    Network,
    Battery,
    StartMenu,
    /// Explorer 重启了
    Explorer,
    /// 上次没连上它，再试一次
    Reconnect,
    /// 要打开面板
    Panel,
}

/// 发给自己的窗口：wParam 是 [`Change`]
const CHANGED: u32 = WM_APP + 1;
/// 连上或断开网络时会连着来好几个通知，等它停下再查
const SETTLE: u32 = 300;

/// 在系统回调里叫醒系统线程。回调可能在任何线程上，除此之外什么都不要做。
#[derive(Clone, Copy)]
struct Waker(isize);

impl Waker {
    fn wake(self, change: Change) {
        // SAFETY: 只是投递消息
        let posted = unsafe {
            PostMessageW(
                Some(HWND(self.0 as _)),
                CHANGED,
                WPARAM(change as usize),
                LPARAM(0),
            )
        };
        if let Err(error) = posted {
            log::error!("系统线程没有响应：{error}");
        }
    }

    /// 过 `delay` 毫秒再叫醒，已经约好的重新计时。只能在系统线程上用。
    fn wake_after(self, change: Change, delay: u32) {
        // SAFETY: 是自己的窗口
        unsafe { SetTimer(Some(HWND(self.0 as _)), change as usize, delay, None) };
    }
}

thread_local! {
    /// 还没处理的 [`Change`]
    static CHANGES: Cell<u32> = const { Cell::new(0) };
}

fn mark(change: usize) {
    // 别的程序也能给我们的窗口发消息，编号不一定对
    let bit = 1u32.checked_shl(change as u32).unwrap_or(0);
    CHANGES.set(CHANGES.get() | bit);
}

fn run(
    events: Sender<Event>,
    panels: &Receiver<Panel>,
    ready: &Sender<windows::core::Result<Waker>>,
) {
    let window = match listen::window(w!("MiniDockSystem"), Some(window_proc)) {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let waker = Waker(window.0 as isize);
    let _ = ready.send(Ok(waker));
    // SAFETY: 本线程自己的 COM，持续到进程退出
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let clock = match Clock::new() {
        Ok(clock) => clock,
        Err(error) => return log::error!("系统线程启动失败：{error}"),
    };
    network::watch(window);
    battery::watch(window);
    let mut tracker = Tracker {
        waker,
        clock,
        speaker: None,
        launcher: Launcher::new(waker),
        reporter: Reporter {
            events,
            status: Status::default(),
            start_menu: false,
        },
    };
    use Change::*;
    for change in [Time, Device, Network, Battery, StartMenu] {
        mark(change as usize);
    }
    loop {
        tracker.update(CHANGES.take());
        // Explorer 卡住时会积下好几个，只有最后一个还是用户想要的：开始菜单开了又关只会让人更糊涂
        if let Some(panel) = panels.try_iter().last() {
            panel::open(panel, window);
        }
        // 刚才查询的途中可能又有通知进来
        let timeout = if CHANGES.get() == 0 { INFINITE } else { 0 };
        if listen::wait(Some(tracker.clock.timer()), timeout) {
            mark(Minute as usize);
        }
    }
}

struct Tracker {
    waker: Waker,
    clock: Clock,
    /// 音频服务不在时为空
    speaker: Option<Speaker>,
    launcher: Launcher,
    reporter: Reporter,
}

impl Tracker {
    fn update(&mut self, changes: u32) {
        let has = |wanted: &[Change]| {
            let mut wanted = wanted.iter();
            wanted.any(|&change| changes & (1 << change as u32) != 0)
        };
        let minute = has(&[Change::Minute]);
        let mut status = self.reporter.status.clone();
        if has(&[Change::Time, Change::Minute]) {
            (status.time, status.date) = self.clock.read();
        }
        if has(&[Change::Device]) {
            self.speaker = None;
        }
        // 音频服务重启时没有通知，之后也收不到音量变化了，所以每分钟顺便读一次
        if has(&[Change::Device, Change::Volume, Change::Minute]) {
            status.volume = self.volume();
        }
        // 信号强弱没有通知可用，见 network::signal
        let wireless = matches!(status.network, Network::Wifi(_));
        if has(&[Change::Network]) || minute && wireless {
            status.network = network::read();
        }
        if has(&[Change::Battery]) {
            status.battery = battery::read();
        }
        self.reporter.report(status);

        if has(&[Change::Explorer]) {
            self.launcher.renew();
        }
        if has(&[Change::Explorer, Change::Reconnect]) || minute && self.launcher.is_lost() {
            self.launcher.reconnect();
        }
        self.reporter.report_start_menu(self.launcher.is_open());
    }

    fn volume(&mut self) -> Option<Volume> {
        let volume = self.speaker.as_ref().and_then(Speaker::read);
        if volume.is_some() {
            return volume;
        }
        // 没有播放设备，或者音频服务重启过：那样旧的对象全都不管用了，连同设备通知一起重来
        self.speaker = None;
        self.speaker = Speaker::new(self.waker)
            .inspect_err(|error| log::debug!("用不了音频接口：{error}"))
            .ok();
        self.speaker.as_ref()?.read()
    }
}

/// 把状态告诉主循环，没变就不发。
struct Reporter {
    events: Sender<Event>,
    /// 上次发出去的
    status: Status,
    start_menu: bool,
}

impl Reporter {
    fn report(&mut self, status: Status) {
        if status != self.status {
            log::debug!("系统状态 {status:?}");
            self.status.clone_from(&status);
            // 主循环退出后没人收，忽略
            let _ = self.events.send(Event::Status(status));
        }
    }

    fn report_start_menu(&mut self, open: bool) {
        if open != self.start_menu {
            log::debug!("开始菜单打开={open}");
            self.start_menu = open;
            let _ = self.events.send(Event::StartMenu(open));
        }
    }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        CHANGED if wparam.0 == Change::Network as usize => {
            Waker(window.0 as isize).wake_after(Change::Network, SETTLE);
        }
        CHANGED => mark(wparam.0),
        WM_TIMER => {
            // SAFETY: 是 `wake_after` 的定时器
            let _ = unsafe { KillTimer(Some(window), wparam.0) };
            mark(wparam.0);
        }
        // 改时间和时区；改区域格式是 WM_SETTINGCHANGE
        WM_TIMECHANGE | WM_SETTINGCHANGE => mark(Change::Time as usize),
        // 插拔电源、电量变化、睡眠唤醒
        WM_POWERBROADCAST => {
            mark(Change::Battery as usize);
            mark(Change::Time as usize);
        }
        _ if message == taskbar_created() => mark(Change::Explorer as usize),
        _ => {}
    }
    // SAFETY: 原样交给系统
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 编号不对的变化不理会() {
        for change in [32, 64, usize::MAX, Change::Volume as usize] {
            mark(change);
        }
        assert_eq!(CHANGES.take(), 1 << Change::Volume as u32);
    }

    #[test]
    fn 没变化不发() {
        let (events, inbox) = flume::unbounded();
        let mut reporter = Reporter {
            events,
            status: Status::default(),
            start_menu: false,
        };
        let status = Status {
            time: "9:41".into(),
            network: Network::Wifi(2),
            ..Default::default()
        };
        reporter.report(status.clone());
        reporter.report(status.clone());
        reporter.report_start_menu(false);
        let sent: Vec<Event> = inbox.drain().collect();
        assert!(matches!(&sent[..], [Event::Status(sent)] if *sent == status));

        reporter.report(Status {
            network: Network::Wifi(3),
            ..status
        });
        for open in [true, true, false] {
            reporter.report_start_menu(open);
        }
        let sent: Vec<Event> = inbox.drain().collect();
        assert!(matches!(
            &sent[..],
            [
                Event::Status(_),
                Event::StartMenu(true),
                Event::StartMenu(false)
            ]
        ));
    }
}
