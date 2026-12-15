//! 托盘线程：建一个和任务栏同名的窗口抢在 Explorer 前面，收下程序发来的消息，再转给 Explorer。
//!
//! 程序都在同步等我们答复，这里不能做会卡住的事。转发时要等 Explorer，等待期间照样会收到别的消息，也就是
//! 会重入，所以不能在 [`with`] 里转发。

use std::{
    cell::{Cell, RefCell},
    ptr,
    sync::OnceLock,
};

use anyhow::{Context as _, Result};
use flume::{Receiver, Sender};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM},
        System::{
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleHandleW,
            Threading::{GetCurrentThreadId, INFINITE},
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook},
            Shell::{
                NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION, NIN_POPUPCLOSE,
                NIN_POPUPOPEN,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::{
    TrayIcon, TrayInput,
    area::{self, Area, Contact},
    mouse,
    relay::{self, Parcel},
    settings::{Settings, Store},
    wire::{self, Locate, Notify},
};
use crate::win::{icons, shell::Event, taskbar};

/// 一次鼠标操作：图标编号、做了什么、图标此刻的位置。
pub type Input = (u32, TrayInput, RECT);

/// 发给托盘线程：来了新的 [`Input`]
pub const INPUT: u32 = WM_APP + 1;

const TRAY_CLASS: PCWSTR = w!("Shell_TrayWnd");
const NOTIFY_CLASS: PCWSTR = w!("TrayNotifyWnd");

/// 一次性的定时器，编号是 `WM_TIMER` 的 wParam。
#[derive(Debug, Clone, Copy)]
enum Timer {
    /// 把攒下的变化告诉主循环
    Publish = 1,
    /// 重新读图标的设置
    Reload,
    /// 再试一次抢到最前面
    Raise,
    /// 补发 Explorer 没收到的消息
    Resend,
    /// 鼠标在图标上停够了
    Hover,
}

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
    /// 冒充任务栏的窗口
    static TRAY: Cell<HWND> = const { Cell::new(HWND(ptr::null_mut())) };
    /// 正在计时的 [`Timer`]，各占一位
    static TIMERS: Cell<u32> = const { Cell::new(0) };
    /// 正在广播我们自己的 `TaskbarCreated`
    static ANNOUNCING: Cell<bool> = const { Cell::new(false) };
}

struct Host {
    events: Sender<Event>,
    area: Area,
    store: Option<Store>,
    settings: Settings,
    /// 上次发出去的图标
    sent: Vec<TrayIcon>,
    /// 鼠标停在哪个图标上，它的提示面板弹出来没有
    hover: Option<(Contact, bool)>,
}

/// 线程的主体。窗口建好之后才从 `ready` 报告，失败也从那里说。
pub fn run(events: Sender<Event>, inbox: Receiver<Input>, ready: Sender<Result<u32>>) {
    let store = Store::open()
        .inspect_err(|error| log::warn!("读不到托盘图标的设置：{error}"))
        .ok();
    let settings = store.as_ref().map(Store::read).unwrap_or_default();
    let changed = store.as_ref().map(Store::changed);
    HOST.set(Some(Host {
        events,
        area: Area::default(),
        store,
        settings,
        sent: Vec::new(),
        hover: None,
    }));
    if let Err(error) = create_windows() {
        let _ = ready.send(Err(error).context("创建托盘窗口失败"));
        return;
    }
    for event in [
        EVENT_OBJECT_DESTROY,
        EVENT_OBJECT_REORDER,
        EVENT_SYSTEM_FOREGROUND,
    ] {
        // SAFETY: 进程外钩子，回调由本线程的消息循环派发
        let hook = unsafe {
            SetWinEventHook(
                event,
                event,
                None,
                Some(on_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.is_invalid() {
            log::error!("安装 WinEvent 钩子 {event:#x} 失败");
        }
    }
    place();
    raise();
    // SAFETY: 只读查询
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    announce();
    pump(&inbox, changed.as_slice());
}

/// 消息循环，到进程退出为止。别的程序能往这里投 `WM_QUIT`，不理它。
fn pump(inbox: &Receiver<Input>, changed: &[HANDLE]) -> ! {
    let mut message = MSG::default();
    loop {
        // SAFETY: 等的句柄由 HOST 里的 Store 拿着，一直有效
        let woken = unsafe {
            let handles = (!changed.is_empty()).then_some(changed);
            MsgWaitForMultipleObjectsEx(handles, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if woken == WAIT_OBJECT_0 && !changed.is_empty() {
            // Explorer 添加一个图标会连写好几个值
            Timer::Reload.start(300);
        }
        // SAFETY: 标准的消息循环
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.hwnd.is_invalid() && message.message == INPUT {
                while let Ok((icon, input, anchor)) = inbox.try_recv() {
                    on_input(icon, input, anchor);
                }
            } else {
                // SAFETY: 同上
                unsafe { DispatchMessageW(&message) };
            }
        }
    }
}

/// `f` 里不能发会等答复的消息，见模块说明。真重入了就跳过这一次，总比崩掉好。
fn with<R: Default>(f: impl FnOnce(&mut Host) -> R) -> R {
    HOST.with(|host| match host.try_borrow_mut() {
        Ok(mut host) => host.as_mut().map(f).unwrap_or_default(),
        Err(_) => {
            log::error!("托盘线程重入，漏了一次处理");
            R::default()
        }
    })
}

impl Timer {
    /// 已经在计时的不重来：变化一直来的话会永远不到点。
    fn start(self, delay: u32) {
        let bit = 1 << self as u32;
        if TIMERS.get() & bit == 0 {
            // SAFETY: 窗口是本线程的，和线程一样长命
            let started = unsafe { SetTimer(Some(TRAY.get()), self as usize, delay, None) };
            if started != 0 {
                TIMERS.set(TIMERS.get() | bit);
            }
        }
    }

    fn stop(self) {
        TIMERS.set(TIMERS.get() & !(1 << self as u32));
        // SAFETY: 没在计时就返回错误
        let _ = unsafe { KillTimer(Some(TRAY.get()), self as usize) };
    }

    fn from_id(id: usize) -> Option<Self> {
        use Timer::*;
        let all = [Publish, Reload, Raise, Resend, Hover];
        all.into_iter().find(|timer| *timer as usize == id)
    }
}

fn create_windows() -> windows::core::Result<()> {
    // SAFETY: 类名是常量，窗口过程和线程一样长命
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let create = |class: PCWSTR, proc: WNDPROC, parent: Option<HWND>| {
            let registered = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: proc,
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
            if registered == 0 {
                return Err(windows::core::Error::from_thread());
            }
            let (extended, style) = match parent {
                None => (
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    WS_POPUP,
                ),
                Some(_) => (WINDOW_EX_STYLE(0), WS_CHILD),
            };
            CreateWindowExW(
                extended,
                class,
                None,
                style,
                0,
                0,
                0,
                0,
                parent,
                None,
                Some(instance),
                None,
            )
        };
        let tray = create(TRAY_CLASS, Some(tray_proc), None)?;
        TRAY.set(tray);
        create(NOTIFY_CLASS, Some(default_proc), Some(tray))?;
        // `ITaskbarList` 的各种操作发到这个属性指的窗口
        let band = create(w!("MSTaskSwWClass"), Some(band_proc), Some(tray))?;
        SetPropW(tray, w!("TaskbandHWND"), Some(HANDLE(band.0)))?;
        // 默认收不到权限更低的程序发来的消息
        let _ = ChangeWindowMessageFilterEx(tray, WM_COPYDATA, MSGFLT_ALLOW, None);
        for message in (WM_USER + 50..=WM_USER + 85).chain([shell_hook()]) {
            let _ = ChangeWindowMessageFilterEx(band, message, MSGFLT_ALLOW, None);
        }
    }
    Ok(())
}

/// Explorer 启动、换缩放比例时广播的消息，程序收到后会重新登记图标。
fn taskbar_created() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: 参数是常量字符串
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

fn shell_hook() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: 参数是常量字符串
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("SHELLHOOK")) })
}

/// 冒充 Explorer 启动，让已经在运行的程序把图标重新登记一遍。
fn announce() {
    ANNOUNCING.set(true);
    // SAFETY: 只是广播，不等别的线程处理
    let sent =
        unsafe { SendNotifyMessageW(HWND_BROADCAST, taskbar_created(), WPARAM(0), LPARAM(0)) };
    ANNOUNCING.set(false);
    if let Err(error) = sent {
        log::error!("没能让程序重新登记托盘图标：{error}");
    }
}

/// 保证按类名找任务栏窗口时先找到我们：找到的是 Z 序靠上的那个。
fn raise() {
    let is_first = || {
        // SAFETY: 只读查询
        unsafe { FindWindowW(TRAY_CLASS, None) }.is_ok_and(|first| first == TRAY.get())
    };
    if is_first() {
        return;
    }
    place();
    if !is_first() {
        // 开始菜单打开时，Explorer 会把任务栏提到普通窗口够不着的层级。它放下来时不一定有事件，只能隔一会儿
        // 看一眼，抢回最前就停
        log::debug!("暂时抢不到最前面");
        Timer::Raise.start(500);
    }
}

/// 放到最上面，并和真任务栏占同一块地方：有的程序按任务栏和托盘的位置决定自己弹在哪。
fn place() {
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
    let (tray, explorer) = (TRAY.get(), taskbar::explorer());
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
}

extern "system" fn default_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: 原样交给系统
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

extern "system" fn tray_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_COPYDATA => on_copy_data(wparam, lparam),
        WM_TIMER => {
            if let Some(timer) = Timer::from_id(wparam.0) {
                timer.stop();
                on_timer(timer);
            }
            LRESULT(0)
        }
        // 程序可能想关掉或显示任务栏，我们只是个替身，不能跟着没了或露出来
        WM_CLOSE => LRESULT(0),
        WM_WINDOWPOSCHANGING => {
            // SAFETY: 这条消息的 lparam 是系统给的 WINDOWPOS
            unsafe { (*(lparam.0 as *mut WINDOWPOS)).flags &= !SWP_SHOWWINDOW };
            LRESULT(0)
        }
        _ if message == taskbar_created() => {
            if !ANNOUNCING.get() {
                log::info!("任务栏重新创建了，程序会重新登记图标");
                relay::forget();
                raise();
            }
            LRESULT(0)
        }
        // 有的程序用这些消息让任务栏干活，比如最小化所有窗口
        WM_COMMAND | WM_USER..=0xBFFF => relay::pass(taskbar::explorer(), message, wparam, lparam),
        _ => default_proc(window, message, wparam, lparam),
    }
}

/// `ITaskbarList` 的消息发到这里，全部转给 Explorer。
extern "system" fn band_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message < WM_USER {
        return default_proc(window, message, wparam, lparam);
    }
    // SAFETY: 只读查询
    let band = taskbar::explorer().map(|tray| unsafe { GetPropW(tray, w!("TaskbandHWND")) });
    let band = band
        .filter(|band| !band.is_invalid())
        .map(|band| HWND(band.0));
    relay::pass(band, message, wparam, lparam)
}

fn on_copy_data(sender: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: 系统保证 lparam 指向一份有效的 COPYDATASTRUCT，其中的长度和指针相符
    let (kind, data) = unsafe {
        let Some(copied) = (lparam.0 as *const COPYDATASTRUCT).as_ref() else {
            return LRESULT(0);
        };
        let data = if copied.lpData.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(copied.lpData.cast(), copied.cbData as usize).to_vec()
        };
        (copied.dwData, data)
    };
    match kind {
        wire::NOTIFY => LRESULT(on_notify(sender, data) as isize),
        wire::LOCATE if let Some(answer) = on_locate(&data) => answer,
        // 停靠栏（AppBar）等，都归 Explorer 管
        _ => relay::pass(taskbar::explorer(), WM_COPYDATA, sender, lparam),
    }
}

/// `Shell_NotifyIcon`。返回收没收，程序会当作函数的返回值。
fn on_notify(sender: WPARAM, data: Vec<u8>) -> bool {
    let Some(notify) = Notify::parse(&data) else {
        return relay::relay(&Parcel::new(sender, data)) == Some(true);
    };
    let name = notify.name;
    let known = with(|host| host.area.contains(&name));
    log::debug!("托盘消息 {:?} {name:?}，已有={known}", notify.action);
    if notify.action == NIM_SETFOCUS {
        // Explorer 收到后会按类名找任务栏窗口切到前台，找到的却是我们。反正它的任务栏藏着，不转了
        return known;
    }
    // 程序一拿到答复就可能销毁图标，先取出来
    let image = notify.icon.and_then(icons::from_handle);
    let mut parcel = Parcel::new(sender, data);
    let built_in = area::is_built_in(&name);
    if is_explorer(name.owner) {
        // Explorer 自己的图标。它等我们答复时不处理别的消息，转回去就互相卡住了，所以先答复再转
        parcel = parcel.with_own_icons();
        // SAFETY: 正在处理的就是它发来的消息
        let _ = unsafe { ReplyMessage(LRESULT(!built_in as isize)) };
    }
    let mut accepted = relay::relay(&parcel);
    if notify.action == NIM_ADD && accepted == Some(false) && !known {
        // 我们接手之前它就在 Explorer 那里，重复添加会被拒绝。改成更新再问一次，才知道是不是真的不合规矩
        accepted = relay::relay(&parcel.with_action(NIM_MODIFY));
    }
    if relay::is_behind() {
        Timer::Resend.start(1000);
    }
    if built_in {
        return accepted == Some(true);
    }
    // SAFETY: 只读查询
    let exists = unsafe { IsWindow(Some(name.owner)) }.as_bool();
    let changed = with(|host| match notify.action {
        NIM_ADD => {
            let accepted = accepted.unwrap_or(exists);
            if accepted {
                host.area.add(&notify, image);
            }
            accepted
        }
        NIM_MODIFY => {
            let known = host.area.modify(&notify, image.clone());
            // 有的程序不理会 `TaskbarCreated`，第一次见到它就是在更新图标
            let newcomer = !known && accepted == Some(true) && exists;
            if newcomer {
                host.area.add(&notify, image);
            }
            known || newcomer
        }
        NIM_DELETE => host.area.remove(&name),
        NIM_SETVERSION => host.area.set_version(&name, notify.version),
        _ => false,
    });
    if changed {
        // 更新图标常常是删掉再加回来，或者连着改几次，攒一下再说
        Timer::Publish.start(40);
    }
    changed || accepted == Some(true)
}

/// 窗口是不是 Explorer 的。
fn is_explorer(window: HWND) -> bool {
    let process = |window| {
        let mut process = 0;
        // SAFETY: 只读查询；窗口无效时留在 0
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        process
    };
    taskbar::explorer().is_some_and(|tray| process(tray) == process(window))
}

/// `Shell_NotifyIconGetRect`。不知道图标在哪时返回 `None`。
fn on_locate(data: &[u8]) -> Option<LRESULT> {
    let locate = Locate::parse(data)?;
    let anchor = with(|host| host.area.anchor(&locate.name))?;
    Some(locate.reply(anchor))
}

fn on_timer(timer: Timer) {
    match timer {
        Timer::Publish => with(Host::publish),
        Timer::Reload => with(|host| {
            host.settings = host.store.as_ref().map(Store::read).unwrap_or_default();
            host.publish();
        }),
        Timer::Raise => raise(),
        Timer::Resend => {
            relay::resend();
            if relay::is_behind() {
                Timer::Resend.start(1000);
            }
        }
        Timer::Hover => {
            let hovered = with(|host| {
                let (contact, opened) = host.hover.as_mut()?;
                *opened = contact.draws_tip;
                opened.then_some(*contact)
            });
            if let Some(contact) = hovered {
                contact.tell(NIN_POPUPOPEN);
            }
        }
    }
}

extern "system" fn on_event(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    match event {
        EVENT_OBJECT_DESTROY if object == OBJID_WINDOW.0 && child == 0 => {
            let changed = with(|host| host.area.retain_owners(|owner| owner != window));
            if changed {
                Timer::Publish.start(40);
            }
        }
        // 顶层窗口换了上下顺序。前台变化也看一眼：任务栏从更高的层级放下来时没有换序的事件
        // SAFETY: 只读查询
        EVENT_OBJECT_REORDER if window != unsafe { GetDesktopWindow() } => {}
        EVENT_OBJECT_REORDER | EVENT_SYSTEM_FOREGROUND => raise(),
        _ => {}
    }
}

fn on_input(id: u32, input: TrayInput, anchor: RECT) {
    let Some(contact) = with(|host| host.area.touch(id, anchor)) else {
        return;
    };
    log::debug!("图标 {id} {input:?}，{contact:?}");
    // SAFETY: 只读查询
    if !unsafe { IsWindow(Some(contact.owner)) }.as_bool() {
        with(|host| host.area.retain_owners(|owner| owner != contact.owner));
        return Timer::Publish.start(40);
    }
    if input != TrayInput::Move && !matches!(input, TrayInput::Up(_)) {
        Timer::Hover.stop();
        let before = with(|host| {
            let entered = input == TrayInput::Enter;
            std::mem::replace(&mut host.hover, entered.then_some((contact, false)))
        });
        if let Some((before, true)) = before {
            before.tell(NIN_POPUPCLOSE);
        }
        if input == TrayInput::Enter {
            Timer::Hover.start(hover_time());
        }
    }
    if !matches!(input, TrayInput::Enter | TrayInput::Move | TrayInput::Leave) {
        contact.yield_foreground();
    }
    for message in mouse::messages(input, contact.version) {
        contact.tell(message);
    }
}

/// 鼠标停多久算悬停（毫秒），用户可以在系统里改。
fn hover_time() -> u32 {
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
    fn tell(&self, message: u32) {
        if self.callback == 0 {
            return;
        }
        let at = cursor_in(self.anchor);
        let (wparam, lparam) = mouse::parameters(message, self.version, self.uid, at);
        // SAFETY: 只是发消息，窗口没了就返回错误
        let sent = unsafe { SendNotifyMessageW(self.owner, self.callback, wparam, lparam) };
        if let Err(error) = sent {
            log::debug!("消息 {message:#x} 没能发给 {:?}：{error}", self.owner);
        }
    }

    /// 允许程序把自己切到前台，否则它弹出的菜单点别处关不掉。鼠标点的是 dock，这个权利在我们手上，每点一次
    /// 都要重新给。
    fn yield_foreground(&self) {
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

impl Host {
    fn publish(&mut self) {
        // 窗口销毁的事件偶尔会漏，这里再确认一遍
        // SAFETY: 只读查询
        self.area
            .retain_owners(|owner| unsafe { IsWindow(Some(owner)) }.as_bool());
        let icons = self.area.list(&self.settings);
        if icons != self.sent {
            self.sent.clone_from(&icons);
            // 主循环退出后没人收，忽略
            let _ = self.events.send(Event::Tray(icons));
        }
    }
}
