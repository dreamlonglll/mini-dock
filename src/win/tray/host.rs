//! 托盘线程：建一个和任务栏同名的窗口抢在 Explorer 前面，收下程序发来的消息，再转给 Explorer。角标和“请求
//! 注意”也是发给任务栏的，顺路留一份。
//!
//! 程序都在同步等我们答复，这里不能做会卡住的事。转发时要等 Explorer，等待期间可能还会收到别的消息，也就是
//! 会重入，所以不能在 [`with`] 里转发。

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    mem, ptr,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use flume::{Receiver, Sender};
use gpui::RenderImage;
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM},
        System::{
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleHandleW,
            Threading::{
                GetCurrentThread, GetCurrentThreadId, INFINITE, SetThreadPriority,
                THREAD_PRIORITY_ABOVE_NORMAL,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Shell::{
                IsUserAnAdmin, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
                NIN_POPUPCLOSE, NIN_POPUPOPEN,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::{
    Button, Mark, Marks, TrayIcon, TrayInput,
    area::{self, Area},
    flash::Flashes,
    front::{self, NOTIFY_CLASS, Pace, TRAY_CLASS},
    lapse::Lapse,
    mouse::{self, Contact},
    relay::{self, Parcel},
    settings::{Settings, Store},
    wire::{self, Locate, Notify},
};
use crate::win::{
    icons,
    shell::{self, Event},
    taskbar, taskbar_created,
};

/// 一次鼠标操作：图标编号、做了什么、图标此刻的位置。
pub type Input = (u32, TrayInput, RECT);

/// 发给托盘线程：来了新的 [`Input`]
pub const INPUT: u32 = WM_APP + 1;

/// `ITaskbarList3::SetOverlayIcon` 发给任务带窗口的消息：wParam 是窗口，lParam 是图标，空的表示去掉
const SET_OVERLAY: u32 = WM_USER + 79;
/// 角标只是换了张图的话，至少隔这么久才告诉界面一次。有的程序拿角标播动画，一秒换几十张；dock 每重画一次，系统都要把
/// 玻璃重新合成一遍，换得太勤会拖慢整个桌面
const BADGE_PACE: Duration = Duration::from_millis(100);
const HSHELL_FLASH: u32 = HSHELL_REDRAW | HSHELL_HIGHBIT;
const HSHELL_RUDEAPPACTIVATED: u32 = HSHELL_WINDOWACTIVATED | HSHELL_HIGHBIT;

/// 一次性的定时器，编号是 `WM_TIMER` 的 wParam。另外，闪着的窗口灭了之后各有一个定时器，编号是窗口句柄，
/// 比这些都大。
#[derive(Debug, Clone, Copy)]
enum Timer {
    /// 把攒下的变化告诉主循环
    Publish = 1,
    /// 重新读图标的设置
    Reload,
    /// 看看是不是在最前面，不在就抢
    Raise,
    /// 真任务栏可能才挪好地方，再跟一次
    Follow,
    /// 补上漏掉的登记
    Recover,
    /// 补完又等了一会儿，看看哪些图标一直没动静
    Review,
    /// 删掉的图标没有加回来，不留了
    Linger,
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
    pace: Pace,
    /// 没守住最前面，或者刚守住、漏掉的还没补
    lapse: Option<Lapse>,
    /// 什么时候补完的，之后还要再看一眼
    review: Option<(Instant, Lapse)>,
    /// 已经让所有程序登记过一遍了
    announced: bool,
    area: Area,
    store: Option<Store>,
    settings: Settings,
    /// 鼠标停在哪个图标上，它的提示面板弹出来没有
    hover: Option<(Contact, bool)>,
    /// 各窗口的角标
    badges: HashMap<isize, Arc<RenderImage>>,
    flashes: Flashes,
    /// 有窗口在请求注意时才装的钩子，盯着哪个窗口改了标题
    renames: Option<HWINEVENTHOOK>,
    /// 前台窗口。它自己弹的对话框也算它
    foreground: HWND,
    /// 上次发出去的
    sent_icons: Vec<TrayIcon>,
    sent_marks: Marks,
    marked: Instant,
}

/// 线程的主体。窗口建好之后才从 `ready` 报告，失败也从那里说。
pub fn run(events: Sender<Event>, inbox: Receiver<Input>, ready: Sender<Result<u32>>) {
    // 所有程序都同步等这个线程，机器忙的时候也得尽快答复。Explorer 的任务栏线程同样调高了一级
    // SAFETY: 只影响当前线程
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    let store = Store::open()
        .inspect_err(|error| log::warn!("读不到托盘图标的设置：{error}"))
        .ok();
    let settings = store.as_ref().map(Store::read).unwrap_or_default();
    let changed = store.as_ref().map(Store::changed);
    HOST.set(Some(Host {
        events,
        pace: Pace::default(),
        lapse: None,
        review: None,
        announced: false,
        area: Area::default(),
        store,
        settings,
        hover: None,
        badges: HashMap::new(),
        flashes: Flashes::new(blink_time()),
        renames: None,
        foreground: HWND::default(),
        sent_icons: Vec::new(),
        sent_marks: Marks::new(),
        marked: Instant::now(),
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
        hook(event);
    }
    on_foreground(HWND::default());
    front::place(TRAY.get());
    raise(Cue::Reorder);
    // SAFETY: 只读查询
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    recover();
    pump(&inbox, changed.as_slice());
}

fn hook(event: u32) -> HWINEVENTHOOK {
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
    hook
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

/// 程序更新图标常常是删掉再加回来，或者连着改几次，攒一下再发出去。
fn publish_soon() {
    Timer::Publish.start(40);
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

    /// 正在计时的话重新计时。
    fn restart(self, delay: u32) {
        self.stop();
        self.start(delay);
    }

    fn stop(self) {
        TIMERS.set(TIMERS.get() & !(1 << self as u32));
        // SAFETY: 没在计时就返回错误
        let _ = unsafe { KillTimer(Some(TRAY.get()), self as usize) };
    }

    fn from_id(id: usize) -> Option<Self> {
        use Timer::*;
        let all = [
            Publish, Reload, Raise, Follow, Recover, Review, Linger, Resend, Hover,
        ];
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
        if !RegisterShellHookWindow(tray).as_bool() {
            log::error!("收不到窗口闪烁的通知");
        }
        // 以管理员身份运行时，默认收不到普通程序发来的消息。平时不放开：收到的都会转给 Explorer，它自己都
        // 不收沙盒里的程序的，不能让它们借我们绕过去
        if IsUserAnAdmin().as_bool() {
            let _ = ChangeWindowMessageFilterEx(tray, WM_COPYDATA, MSGFLT_ALLOW, None);
            for message in (WM_USER + 50..=WM_USER + 85).chain([shell_hook()]) {
                let _ = ChangeWindowMessageFilterEx(band, message, MSGFLT_ALLOW, None);
            }
        }
    }
    Ok(())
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

/// 冒充 Explorer 刚给这些窗口建好任务栏按钮，守规矩的程序会把角标重新设一遍。
fn greet(windows: impl Iterator<Item = HWND>) {
    // SAFETY: 参数是常量字符串
    let message = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
    for window in windows.filter(|&window| is_app_window(window)) {
        // SAFETY: 只是发消息，不等对方处理；窗口没了就返回错误
        let _ = unsafe { SendNotifyMessageW(window, message, WPARAM(0), LPARAM(0)) };
    }
}

/// 为什么要看一眼是不是还在最前面。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Cue {
    /// 有窗口换了上下顺序
    Reorder,
    /// 换了前台窗口
    Foreground,
    /// 真任务栏可能挪了地方
    Moved,
    /// 约好的时间到了
    Timer,
}

/// 保证在最前面，不在就抢。
fn raise(cue: Cue) {
    let tray = TRAY.get();
    if front::is_first(tray) {
        match cue {
            Cue::Moved => front::place(tray),
            Cue::Timer => {
                // 抢到之后过了一阵还没丢，安稳下来了
                with(|host| host.pace = Pace::default());
                recover();
            }
            Cue::Reorder | Cue::Foreground => {}
        }
        return;
    }
    let now = with(|host| {
        if host.lapse.is_none() {
            log::debug!("没守住最前面");
            // 上一段还没看完的接着算，不然那时漏掉的就没人管了
            let unfinished = host.review.take().map(|(_, lapse)| lapse);
            host.lapse = unfinished.or_else(|| Some(Lapse::begin(host.area.owners())));
        }
        host.area.doubt_recent(Duration::from_secs(1));
        host.area.unverify();
        cue == Cue::Timer || host.pace.stir(cue == Cue::Foreground)
    });
    if now {
        front::place(tray);
        let won = front::is_first(tray);
        Timer::Raise.restart(with(|host| host.pace.tried(won)));
    }
}

/// 没守住最前面的那段时间里，程序的消息直接进了 Explorer。安稳之后把漏掉的补上。
///
/// 漏了哪些没处问：Explorer 只肯说某个图标在不在，不说它有哪些图标、回调消息是什么，只能请程序重新登记。但不能
/// 每次都像启动时那样广播，否则开一次开始菜单，所有图标都要重来一遍。所以只请这几种：看得出消息没收全的图标的主人；
/// 这段时间里新开了窗口、我们却没见过它的图标的程序；过一会儿再看，图标可能变了却一直没动静的，见
/// [`Area::doubt_missed`]。
fn recover() {
    let tray = TRAY.get();
    // 这时程序来登记也到不了这里，或者问不了 Explorer。抢回来、补发完之后会再来
    if !front::is_first(tray) || relay::is_behind() {
        return;
    }
    if !with(|host| mem::replace(&mut host.announced, true)) {
        with(|host| host.lapse = None);
        // 各个程序有快有慢，第一批多攒一会儿，界面好一次摆齐。之后的变化按平常的节奏发
        Timer::Publish.start(300);
        announce();
        return greet(front::windows().into_iter());
    }
    let explorer = taskbar::explorer();
    // 先去掉已经删了的，免得白请。没问完也接着往下做，它答得慢不该耽误新来的程序
    if let Some(pause) = explorer.and_then(forget_deleted) {
        Timer::Recover.start(pause);
    }
    // 问的途中可能又没守住，等抢回来再说
    if !front::is_first(tray) {
        return;
    }
    let mut owners = with(|host| host.area.take_doubtful());
    if let Some(lapse) = with(|host| host.lapse.take()) {
        let windows = front::windows();
        let is_new = |window: &&HWND| lapse.is_new(**window);
        // 有图标的不用再问。Explorer 自己的图标在它启动时就登记过了
        let icons = with(|host| host.area.owners().collect::<Vec<_>>()).into_iter();
        let known = icons.chain([tray]).chain(explorer);
        let known: HashSet<u32> = known.map(taskbar::process).collect();
        let newcomers = windows.iter().filter(is_new).copied();
        let newcomers: HashSet<u32> = newcomers.map(taskbar::process).collect();
        // 不知道它用哪个窗口收，所以和广播一样，每个顶层窗口都发
        owners.extend(windows.iter().filter(|window| {
            let process = taskbar::process(**window);
            newcomers.contains(&process) && !known.contains(&process)
        }));
        // 任务栏对象也可能正好在这时连到了 Explorer，那样角标就一直到不了我们这里
        greet(windows.iter().filter(is_new).copied());
        // 一直在变的图标，用不了多久就会自己再来更新
        with(|host| host.review = Some((Instant::now(), lapse)));
        Timer::Review.restart(2000);
    }
    for owner in owners {
        log::debug!("请窗口 {owner:?} 重新登记图标");
        // SAFETY: 只是发消息，不等对方处理；窗口没了就返回错误
        let _ = unsafe { SendNotifyMessageW(owner, taskbar_created(), WPARAM(0), LPARAM(0)) };
    }
}

/// 挨个问 Explorer 图标还在不在，不在的就是刚才删了。没问完的话，返回歇多久（毫秒）再接着问。
fn forget_deleted(explorer: HWND) -> Option<u32> {
    let started = Instant::now();
    while let Some((name, show_tip)) = with(|host| host.area.unverified(explorer)) {
        // 它答得慢的时候不能一口气问完，点图标的操作都在后面等着
        if started.elapsed() > Duration::from_millis(100) {
            return Some(20);
        }
        match relay::holds(explorer, &name, show_tip, false) {
            Some(true) => with(|host| host.area.hold(&name, explorer)),
            // 等答复时程序可能又把它加了回来，那就已经确认过了，这个答复不算数
            Some(false) => {
                if with(|host| host.area.remove_unverified(&name)) {
                    log::debug!("{name:?} 已经不在了");
                    publish_soon();
                }
            }
            // 卡住了
            None => return Some(1000),
        }
    }
    None
}

/// 真任务栏可能挪了地方，跟过去。它也是刚收到同样的通知，也许还没挪好，所以过一会儿再跟一次。
fn follow() {
    raise(Cue::Moved);
    Timer::Follow.restart(1000);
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
            match Timer::from_id(wparam.0) {
                Some(timer) => {
                    timer.stop();
                    on_timer(timer);
                }
                None => on_still_dark(HWND(wparam.0 as _)),
            }
            LRESULT(0)
        }
        // 程序可能想关掉或显示任务栏，我们只是个替身，不能跟着没了或露出来
        WM_CLOSE => LRESULT(0),
        WM_WINDOWPOSCHANGING => {
            // SAFETY: 这条消息的 lparam 是系统给的 WINDOWPOS，别的程序发来的也由系统复制过来
            if let Some(position) = unsafe { (lparam.0 as *mut WINDOWPOS).as_mut() } {
                position.flags &= !SWP_SHOWWINDOW;
            }
            LRESULT(0)
        }
        _ if message == taskbar_created() => {
            if !ANNOUNCING.get() {
                log::info!("任务栏重新创建了，程序会重新登记图标");
                relay::forget();
                // 不一定是重启，主屏换了缩放比例也会这样广播
                follow();
            }
            LRESULT(0)
        }
        // 换了分辨率或主屏，任务栏换了边或高度
        WM_DISPLAYCHANGE => {
            follow();
            LRESULT(0)
        }
        WM_SETTINGCHANGE if wparam.0 as u32 == SPI_SETWORKAREA.0 => {
            follow();
            LRESULT(0)
        }
        _ if message == shell_hook() => {
            on_shell_hook(wparam.0 as u32, HWND(lparam.0 as _));
            LRESULT(0)
        }
        // 有的程序用这些消息让任务栏干活，比如最小化所有窗口
        WM_COMMAND | WM_USER..=0xBFFF => {
            let explorer = taskbar::explorer();
            if message == WM_COMMAND
                && let Some(explorer) = explorer
            {
                // 系统投递命令之前，先允许了任务栏切到前台，也就是我们。不转给 Explorer 的话，它弹出的“运行”等
                // 对话框会被别的窗口挡住
                mouse::yield_foreground(explorer);
            }
            relay::pass(explorer, message, wparam, lparam)
        }
        _ => default_proc(window, message, wparam, lparam),
    }
}

/// `ITaskbarList` 的消息发到这里，全部转给 Explorer，只把角标留一份。
extern "system" fn band_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message < WM_USER {
        return default_proc(window, message, wparam, lparam);
    }
    if message == SET_OVERLAY {
        // 程序一拿到答复就会销毁图标，先取出来再转
        set_badge(HWND(wparam.0 as _), HICON(lparam.0 as _));
    }
    // SAFETY: 只读查询
    let band = taskbar::explorer().map(|tray| unsafe { GetPropW(tray, w!("TaskbandHWND")) });
    let band = band
        .filter(|band| !band.is_invalid())
        .map(|band| HWND(band.0));
    relay::pass(band, message, wparam, lparam)
}

fn on_copy_data(sender: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: 系统保证 lparam 指向一份有效的 COPYDATASTRUCT，其中的长度和指针相符，到我们答复为止
    let (kind, data): (_, &[u8]) = unsafe {
        let Some(copied) = (lparam.0 as *const COPYDATASTRUCT).as_ref() else {
            return LRESULT(0);
        };
        let data = if copied.lpData.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(copied.lpData.cast(), copied.cbData as usize)
        };
        (copied.dwData, data)
    };
    match kind {
        wire::NOTIFY => LRESULT(on_notify(Parcel::new(sender, data.to_vec())) as isize),
        wire::LOCATE if let Some(answer) = on_locate(data) => answer,
        // 停靠栏（AppBar）等，都归 Explorer 管
        _ => relay::pass(taskbar::explorer(), WM_COPYDATA, sender, lparam),
    }
}

/// `Shell_NotifyIcon`。返回收没收，程序会当作函数的返回值。
fn on_notify(mut parcel: Parcel) -> bool {
    let explorer = taskbar::explorer();
    let Some(notify) = Notify::parse(parcel.data()) else {
        return relay::relay(explorer, &parcel, true) == Some(true);
    };
    let name = notify.name;
    let (known, complete) = with(|host| (host.area.contains(&name), host.area.is_complete(&name)));
    log::debug!("托盘消息 {:?} {name:?}，已有={known}", notify.action);
    if notify.action == NIM_SETFOCUS {
        // Explorer 收到后会按类名找任务栏窗口切到前台，找到的却是我们。反正它的任务栏藏着，不转了
        return known;
    }
    // 程序一拿到答复就可能销毁图标，先取出来
    let image = notify.icon.and_then(icons::from_handle);
    let built_in = area::is_built_in(&name);
    let mut awaited = true;
    if explorer.is_some_and(|tray| taskbar::process(tray) == taskbar::process(name.owner)) {
        // Explorer 自己的图标。它等我们答复时不处理别的消息，转回去就互相卡住了，所以先答复再转
        parcel = parcel.with_own_icons();
        // SAFETY: 正在处理的就是它发来的消息
        let _ = unsafe { ReplyMessage(LRESULT(!built_in as isize)) };
        awaited = false;
    }
    let mut accepted = relay::relay(explorer, &parcel, awaited);
    if notify.action == NIM_ADD && accepted == Some(false) && !complete {
        // 我们没赶上的时候它就在 Explorer 那里了，重复添加会被拒绝。改成更新再问一次，才知道是不是真的不合规矩
        accepted = relay::relay(explorer, &parcel.with_action(NIM_MODIFY), awaited);
    }
    if relay::is_behind() {
        Timer::Resend.start(1000);
    }
    if built_in {
        return accepted == Some(true);
    }
    if notify.action == NIM_MODIFY
        && accepted == Some(false)
        && let Some(explorer) = explorer
        && let Some(show_tip) = with(|host| host.area.held(&name, explorer))
    {
        // 图标本来在它那里，却不让改：要么是没守住的时候删掉了，要么是这次给的内容不合规矩，问一声才分得清。两种都
        // 不能照着改，还要让程序知道没成，它才会重新添加
        if relay::holds(explorer, &name, show_tip, awaited) == Some(false)
            && with(|host| host.area.remove(&name))
        {
            publish_soon();
        }
        return false;
    }
    // SAFETY: 只读查询
    let exists = unsafe { IsWindow(Some(name.owner)) }.as_bool();
    let (changed, doubtful) = with(|host| {
        if !known && accepted == Some(true) && matches!(notify.action, NIM_MODIFY | NIM_SETVERSION)
        {
            // 第一次见到它不是在添加：添加那一次漏掉了，或者程序没理会我们启动时的广播
            host.area.add(&notify, None);
        }
        let changed = match notify.action {
            NIM_ADD if accepted.unwrap_or(exists) => {
                host.area.add(&notify, image);
                true
            }
            NIM_MODIFY => host.area.modify(&notify, image),
            NIM_DELETE => host.area.remove(&name),
            // 版本号不合规矩会被拒绝，图标照旧
            NIM_SETVERSION if accepted != Some(false) => {
                host.area.set_version(&name, notify.version)
            }
            _ => false,
        };
        // 拒绝重复添加，也说明它在那里
        let repeated = notify.action == NIM_ADD && complete && accepted == Some(false);
        if let Some(explorer) = explorer
            && (accepted == Some(true) || repeated)
        {
            host.area.hold(&name, explorer);
        }
        (changed, host.area.is_doubtful())
    });
    if changed {
        publish_soon();
    }
    if doubtful {
        Timer::Recover.start(500);
    }
    changed || accepted == Some(true)
}

/// `Shell_NotifyIconGetRect`。不知道图标在哪时返回 `None`。
fn on_locate(data: &[u8]) -> Option<LRESULT> {
    let locate = Locate::parse(data)?;
    let anchor = with(|host| host.area.anchor(&locate.name))?;
    Some(locate.reply(anchor))
}

fn set_badge(window: HWND, icon: HICON) {
    let image = icons::from_handle(icon);
    log::debug!("角标 {window:?} {icon:?}");
    with(|host| {
        let old = host.badges.remove(&(window.0 as isize));
        if let Some(image) = image {
            let badge = area::renew(old, image);
            host.badges.insert(window.0 as isize, badge);
        }
    });
    publish_soon();
}

/// 系统通知任务栏的事：窗口闪了、到前台了。
fn on_shell_hook(code: u32, window: HWND) {
    // SAFETY: 取的是正在处理的这条消息投递的时刻
    let time = unsafe { GetMessageTime() } as u32;
    match code {
        HSHELL_FLASH => {
            let is_new = with(|host| {
                // 用户正看着它，不用提醒
                if main_window(window) == host.foreground {
                    return false;
                }
                let is_new = host.flashes.lit(window, time);
                if is_new {
                    host.renames
                        .get_or_insert_with(|| hook(EVENT_OBJECT_NAMECHANGE));
                }
                is_new
            });
            // SAFETY: 没有约就返回错误
            let _ = unsafe { KillTimer(Some(TRAY.get()), window.0 as usize) };
            if is_new {
                ask_icon(window, false);
                publish_soon();
            }
        }
        HSHELL_REDRAW => {
            let patience = with(|host| {
                let wait = host.flashes.redrawn(window, time);
                wait.then(|| host.flashes.patience())
            });
            if let Some(patience) = patience {
                // SAFETY: 窗口是本线程的，和线程一样长命
                unsafe { SetTimer(Some(TRAY.get()), window.0 as usize, patience, None) };
            }
        }
        HSHELL_WINDOWACTIVATED | HSHELL_RUDEAPPACTIVATED => on_foreground(window),
        _ => {}
    }
}

/// 窗口灭了之后一直没再亮。
fn on_still_dark(window: HWND) {
    // SAFETY: 是自己的定时器
    let _ = unsafe { KillTimer(Some(TRAY.get()), window.0 as usize) };
    if with(|host| host.flashes.is_suspicious(window)) {
        ask_icon(window, true);
    }
}

/// 问窗口现在用的小图标，答复交给 [`on_icon`]。不能等：它可能正忙。
fn ask_icon(window: HWND, settling: bool) {
    // SAFETY: 回调由本线程的消息循环派发，不带指针
    let asked = unsafe {
        SendMessageCallbackW(
            window,
            WM_GETICON,
            WPARAM(ICON_SMALL as usize),
            LPARAM(0),
            Some(on_icon),
            settling as usize,
        )
    };
    if let Err(error) = asked {
        log::debug!("问不到窗口 {window:?} 的图标：{error}");
    }
}

extern "system" fn on_icon(window: HWND, _: u32, settling: usize, icon: LRESULT) {
    let stopped = with(|host| {
        if settling != 0 {
            return host.flashes.settle(window, icon.0);
        }
        host.flashes.remember_icon(window, icon.0);
        false
    });
    if stopped {
        publish_soon();
    }
}

/// 到了前台的窗口不用再提醒。`reported` 是事件里说的；切换途中系统有一瞬间没有前台窗口，这时以它为准。
fn on_foreground(reported: HWND) {
    // SAFETY: 只读查询
    let current = unsafe { GetForegroundWindow() };
    let window = if current.is_invalid() {
        reported
    } else {
        current
    };
    let main = main_window(window);
    let cleared = with(|host| {
        host.foreground = main;
        host.flashes.clear(window) | host.flashes.clear(main)
    });
    if cleared {
        publish_soon();
    }
}

/// 对话框归到它的主窗口。
fn main_window(window: HWND) -> HWND {
    // SAFETY: 只读查询；窗口无效时返回空
    unsafe { GetAncestor(window, GA_ROOTOWNER) }
}

/// 窗口闪烁时亮和灭的间隔（毫秒），系统让它和光标闪得一样快。用户不让光标闪时按默认值算。
fn blink_time() -> u32 {
    // SAFETY: 只读查询
    match unsafe { GetCaretBlinkTime() } {
        0 | INFINITE => 530,
        time => time,
    }
}

fn on_timer(timer: Timer) {
    match timer {
        Timer::Publish => with(Host::publish),
        Timer::Reload => with(|host| {
            host.settings = host.store.as_ref().map(Store::read).unwrap_or_default();
            host.publish();
        }),
        Timer::Raise => raise(Cue::Timer),
        Timer::Follow => raise(Cue::Moved),
        Timer::Recover => recover(),
        Timer::Review => {
            with(|host| {
                // 又没守住的话已经并到新的一段里了，等补完再看
                if let Some((since, lapse)) = host.review.take() {
                    host.area.doubt_missed(since, |owner| lapse.spent(owner));
                }
            });
            recover();
        }
        Timer::Linger => with(Host::publish),
        Timer::Resend => {
            relay::resend();
            if relay::is_behind() {
                return Timer::Resend.start(1000);
            }
            for name in relay::take_dropped() {
                with(|host| host.area.doubt(&name));
            }
            recover();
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
    let is_window = object == OBJID_WINDOW.0 && child == 0;
    match event {
        EVENT_OBJECT_DESTROY if is_window => {
            let changed = with(|host| {
                host.area.retain_owners(|owner| owner != window)
                    | host.badges.remove(&(window.0 as isize)).is_some()
                    | host.flashes.clear(window)
            });
            if changed {
                publish_soon();
            }
        }
        EVENT_OBJECT_NAMECHANGE if is_window => with(|host| host.flashes.renamed(window)),
        // 顶层窗口换了上下顺序。前台变化也看一眼：任务栏从更高的层级放下来时没有换序的事件
        // SAFETY: 只读查询
        EVENT_OBJECT_REORDER if window != unsafe { GetDesktopWindow() } => {}
        EVENT_OBJECT_REORDER => raise(Cue::Reorder),
        EVENT_SYSTEM_FOREGROUND => {
            on_foreground(window);
            raise(Cue::Foreground);
        }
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
        return publish_soon();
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
            Timer::Hover.start(mouse::hover_time());
        }
    }
    if !matches!(input, TrayInput::Enter | TrayInput::Move | TrayInput::Leave) {
        // 不然程序弹出的菜单点别处关不掉。鼠标点的是 dock，这个权利在我们手上，每点一次都要重新给
        mouse::yield_foreground(contact.owner);
    }
    for message in mouse::messages(input, contact.version) {
        contact.tell(message);
    }
    if contact.callback.is_none() && input == TrayInput::Up(Button::Left) {
        // 漏掉了它的登记，又没能请来重新登记，比如是管理员权限的程序。不知道怎么告诉它，至少把它的窗口叫出来
        if let Some(window) = visible_window(contact.owner) {
            shell::activate(window);
        }
    }
}

/// 图标主人看得见的主窗口。主人常常是个专门收消息的隐藏窗口，这时从同一个程序里找。
fn visible_window(owner: HWND) -> Option<HWND> {
    let process = taskbar::process(owner);
    let mut windows = [owner].into_iter().chain(front::windows());
    windows.find(|&window| taskbar::process(window) == process && is_app_window(window))
}

/// 会出现在任务栏上的窗口。别的虚拟桌面上的也算，所以不用 shell 里那份“看得见的窗口”。
fn is_app_window(window: HWND) -> bool {
    // SAFETY: 只读查询
    unsafe { IsWindowVisible(window) }.as_bool() && shell::is_app_window(window)
}

impl Host {
    fn publish(&mut self) {
        // 窗口销毁的事件偶尔会漏，这里再确认一遍
        // SAFETY: 只读查询
        let exists = |window| unsafe { IsWindow(Some(window)) }.as_bool();
        self.area.retain_owners(exists);
        self.badges.retain(|window, _| exists(HWND(*window as _)));
        self.flashes.retain(exists);

        let icons = self.area.list(&self.settings);
        if let Some(wait) = self.area.lingering() {
            Timer::Linger.start(wait.as_millis() as u32 + 1);
        }
        if icons != self.sent_icons {
            self.sent_icons.clone_from(&icons);
            // 主循环退出后没人收，忽略
            let _ = self.events.send(Event::Tray(icons));
        }

        let badges = self.badges.iter().map(|(window, badge)| {
            let mark = Mark {
                badge: Some(badge.clone()),
                alert: 0,
            };
            (*window, mark)
        });
        let mut marks: Marks = badges.collect();
        for (window, alert) in self.flashes.alerts() {
            marks.entry(window).or_default().alert = alert;
        }
        if marks != self.sent_marks {
            let wait = BADGE_PACE.saturating_sub(self.marked.elapsed());
            if !wait.is_zero() && is_repaint(&self.sent_marks, &marks) {
                // 到时候发的是那一刻最新的图，中间几张跳过
                Timer::Publish.start(wait.as_millis() as u32 + 1);
            } else {
                self.marked = Instant::now();
                self.sent_marks.clone_from(&marks);
                let _ = self.events.send(Event::Marks(marks));
            }
        }
        if self.flashes.is_empty()
            && let Some(hook) = self.renames.take()
        {
            // SAFETY: 是本线程装的
            let _ = unsafe { UnhookWinEvent(hook) };
        }
    }
}

/// 除了角标的图案，别的都没变：没有哪个窗口多了或少了角标，也没有新的请求。
fn is_repaint(old: &Marks, new: &Marks) -> bool {
    let same = |(window, mark): (&isize, &Mark)| {
        new.get(window).is_some_and(|new| {
            new.alert == mark.alert && new.badge.is_some() == mark.badge.is_some()
        })
    };
    old.len() == new.len() && old.iter().all(same)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 只有换图才算重画() {
        let badge = || Some(area::renew(None, image::RgbaImage::new(1, 1)));
        let marks = |list: &[(isize, bool, u32)]| -> Marks {
            let mark = |&(window, badged, alert): &(isize, bool, u32)| {
                let badge = badged.then(badge).flatten();
                (window, Mark { badge, alert })
            };
            list.iter().map(mark).collect()
        };
        let old = marks(&[(1, true, 0), (2, false, 3)]);
        assert!(is_repaint(&old, &marks(&[(1, true, 0), (2, false, 3)])));
        for new in [
            marks(&[(1, true, 0)]),
            marks(&[(1, true, 0), (3, false, 3)]),
            marks(&[(1, true, 0), (2, false, 4)]),
            marks(&[(1, true, 0), (2, true, 3)]),
        ] {
            assert!(!is_repaint(&old, &new));
            assert!(!is_repaint(&new, &old));
        }
    }
}
