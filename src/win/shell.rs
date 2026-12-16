//! Shell 线程：枚举窗口、跟踪前台和全屏、提取图标、切换窗口。
//!
//! 全部由 WinEvent 驱动，没有轮询。耗时的 Shell/COM 调用都留在这个线程，不会卡住动画。

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result};
use flume::Sender;
use gpui::RenderImage;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::{MONITOR_DEFAULTTONEAREST, MapWindowPoints, MonitorFromWindow},
        },
        Storage::{
            EnhancedStorage::PKEY_AppUserModel_ID, Packaging::Appx::GetApplicationUserModelId,
        },
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            Threading::{
                GetCurrentProcessId, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Shell::{
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PWSTR, w},
};

use super::{
    icons, live,
    monitor::{self, Monitor},
    system::Status,
    tray::{Marks, TrayIcon},
};
use crate::config::Config;

/// 各个后台线程和窗口过程发给主循环的事件。
#[derive(Debug)]
pub enum Event {
    /// 正在运行的应用有变化
    Apps(Vec<App>),
    /// 前台窗口变了
    Foreground(isize),
    /// 这些屏幕正被全屏程序占着（HMONITOR）
    Fullscreen(Vec<isize>),
    /// 托盘图标有变化，按显示顺序排好
    Tray(Vec<TrayIcon>),
    /// 角标或请求注意有变化
    Marks(Marks),
    /// 时钟、网络、音量或电量有变化
    Status(Status),
    /// 开始菜单打开或关上了
    StartMenu(bool),
    /// 桌面上的窗口变了，玻璃背后的画面要跟上
    Backdrop,
    /// 窗口层的状态变了（鼠标离开、系统外观改变），需要重画
    Redraw,
    /// 刚启动时等第一批图标等够了，不再等
    Waited,
    /// 有的 dock 滑出了屏幕，或者等得太久，该藏窗口了
    Sunk,
    /// dock 藏着的时候，鼠标碰到了这块屏幕（HMONITOR）的底边
    Touched(isize),
    /// 自动隐藏的 dock 出来了，该看看鼠标还在不在
    Watch,
    /// 屏幕或工作区变了，需要重新摆放
    Relayout,
    /// 第几次 [`Event::Relayout`] 之后等够了，没有更新的就该摆了
    Relaid(u32),
    /// Windows 的“动画效果”开关变了
    SystemAnimation,
    /// 设置窗口里改了选项
    Config(Config),
    /// 这个版本的配置之后没有再变，可以落盘了
    Settled(u32),
    /// 用户把图标 `moved` 拖到了别处，`apps` 是现在从左到右的应用
    Reordered {
        apps: Vec<String>,
        moved: String,
    },
    /// 在 dock 上按了鼠标，开着的右键菜单或窗口预览该收起来
    Pressed,
    /// 展开应用 `app` 的各个窗口，`icon` 是它的图标在屏幕上的位置（物理像素）
    OpenPreview {
        app: String,
        icon: RECT,
    },
    /// 鼠标在应用 `app` 的图标上停了一会儿，弹出它的窗口预览
    Browse {
        app: String,
        icon: RECT,
    },
    /// 有这样的预览开着，该看看鼠标还在不在
    Linger,
    /// 在屏幕上这个位置（物理像素）弹出右键菜单
    OpenMenu(POINT),
    /// 在窗口预览上右键点了窗口 `window`，在 `at` 弹出它的菜单
    OpenWindowMenu {
        at: POINT,
        window: isize,
    },
    /// 在窗口的菜单里选了一项
    Act(isize, Action),
    /// 右键菜单或窗口预览收起来了
    FlyoutClosed,
    /// 打开设置窗口，放在这块屏幕上（HMONITOR）
    OpenSettings(isize),
    Quit,
}

/// 对窗口做的操作，和它自己的系统菜单一致。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Restore,
    Minimize,
    Maximize,
    Close,
}

impl Action {
    const ALL: [Self; 4] = [Self::Restore, Self::Minimize, Self::Maximize, Self::Close];

    /// 窗口现在做得了哪些。
    pub fn available(window: isize) -> Vec<Self> {
        let window = HWND(window as *mut _);
        // SAFETY: 全是只读查询
        let (minimized, maximized, style) = unsafe {
            (
                IsIconic(window).as_bool(),
                IsZoomed(window).as_bool(),
                WINDOW_STYLE(GetWindowLongPtrW(window, GWL_STYLE) as u32),
            )
        };
        let mut actions = Self::ALL.to_vec();
        actions.retain(|action| match action {
            Self::Restore => minimized || maximized,
            Self::Minimize => !minimized && style.contains(WS_MINIMIZEBOX),
            Self::Maximize => !maximized && style.contains(WS_MAXIMIZEBOX),
            Self::Close => true,
        });
        actions
    }
}

impl App {
    /// 尺寸最接近的图标。改图标大小时新尺寸还没取到，先拿现有的顶上。
    pub fn icon(&self, px: u32) -> Option<&Arc<RenderImage>> {
        let nearest = self.icons.iter().min_by_key(|(size, _)| size.abs_diff(px));
        nearest.map(|(_, icon)| icon)
    }
}

/// 一个正在运行的应用，同一应用的窗口归在一起。
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub id: String,
    /// 按 Z 序，最近用过的在前
    pub windows: Vec<isize>,
    /// 各个像素尺寸的图标
    pub icons: HashMap<u32, Arc<RenderImage>>,
}

const REFRESH: u32 = WM_APP + 1;
const ACTIVATE: u32 = WM_APP + 2;
/// wParam 是 [`Action`] 在 `ALL` 里排第几
const ACT: u32 = WM_APP + 3;
const BACKDROP: u32 = WM_APP + 4;

/// 合并一串窗口事件的等待时间（毫秒）
const DEBOUNCE: u32 = 60;

thread_local! {
    static TIMER: Cell<usize> = const { Cell::new(0) };
    /// 已经排了一次 `BACKDROP`，还没处理到
    static BACKDROP_QUEUED: Cell<bool> = const { Cell::new(false) };
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
}

/// 给 Shell 线程发指令的句柄。
#[derive(Clone)]
pub struct Shell {
    thread: u32,
    icon_sizes: Arc<Mutex<Vec<u32>>>,
}

impl Shell {
    pub fn start(events: Sender<Event>) -> Result<Self> {
        let icon_sizes = Arc::new(Mutex::new(Vec::new()));
        let worker_sizes = icon_sizes.clone();
        let (ready, thread) = flume::bounded(1);
        std::thread::Builder::new()
            .name("shell".into())
            .spawn(move || run(events, worker_sizes, ready))?;
        Ok(Self {
            thread: thread.recv().context("Shell 线程启动失败")?,
            icon_sizes,
        })
    }

    /// 设定需要哪些像素尺寸的图标，并触发一次刷新。
    pub fn set_icon_sizes(&self, sizes: Vec<u32>) {
        *self.icon_sizes.lock().unwrap() = sizes;
        self.post(REFRESH, 0, 0);
    }

    pub fn activate(&self, window: isize) {
        self.post(ACTIVATE, 0, window);
    }

    pub fn act(&self, window: isize, action: Action) {
        self.post(ACT, action as usize, window);
    }

    fn post(&self, message: u32, param: usize, window: isize) {
        let (param, window) = (WPARAM(param), LPARAM(window));
        // SAFETY: 只是投递消息，线程已退出时返回错误
        let posted = unsafe { PostThreadMessageW(self.thread, message, param, window) };
        if let Err(error) = posted {
            log::error!("Shell 线程没有响应：{error}");
        }
    }
}

struct Worker {
    events: Sender<Event>,
    icon_sizes: Arc<Mutex<Vec<u32>>>,
    /// 图标缓存。取不到的也记下来，免得每次刷新都重试
    icons: HashMap<(String, u32), Option<Arc<RenderImage>>>,
    apps: Vec<App>,
    fullscreen: Vec<isize>,
    foreground: isize,
    /// 只盯前台线程的位置变化，用来发现 F11 这类不换前台的全屏
    location_hook: HWINEVENTHOOK,
}

fn run(events: Sender<Event>, icon_sizes: Arc<Mutex<Vec<u32>>>, ready: Sender<u32>) {
    // SAFETY: 本线程自己的 COM 初始化、钩子和消息循环，均持续到进程退出
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // 先让系统建好消息队列，别的线程才能投递
        let mut message = MSG::default();
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        let _ = ready.send(GetCurrentThreadId());

        WORKER.set(Some(Worker {
            events,
            icon_sizes,
            icons: HashMap::new(),
            apps: Vec::new(),
            fullscreen: Vec::new(),
            foreground: 0,
            location_hook: HWINEVENTHOOK::default(),
        }));
        for (first, last) in [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ] {
            if hook(first, last, 0, 0).is_invalid() {
                log::error!("安装 WinEvent 钩子 {first:#x} 失败");
            }
        }
        with_worker(|worker| worker.foreground_changed(HWND::default()));

        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let window = HWND(message.lParam.0 as *mut _);
            match message.message {
                WM_TIMER if message.wParam.0 == TIMER.get() => {
                    let _ = KillTimer(None, TIMER.take());
                    with_worker(Worker::refresh);
                }
                REFRESH if message.hwnd.is_invalid() => with_worker(Worker::refresh),
                BACKDROP if message.hwnd.is_invalid() => {
                    BACKDROP_QUEUED.set(false);
                    with_worker(|worker| worker.survey());
                }
                ACTIVATE if message.hwnd.is_invalid() => activate(window),
                ACT if message.hwnd.is_invalid() => {
                    if let Some(action) = Action::ALL.get(message.wParam.0) {
                        act(window, *action);
                    }
                }
                _ => {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

fn with_worker(f: impl FnOnce(&mut Worker)) {
    WORKER.with(|worker| match worker.try_borrow_mut() {
        Ok(mut worker) => {
            if let Some(worker) = worker.as_mut() {
                f(worker);
            }
        }
        // 刷新中的 COM 调用会派发消息，钩子回调可能在这时重入。稍后再刷新一次补上
        Err(_) => schedule_refresh(),
    });
}

fn schedule_refresh() {
    // SAFETY: 不带窗口的线程定时器；传入旧编号表示重新计时
    TIMER.set(unsafe { SetTimer(None, TIMER.get(), DEBOUNCE, None) });
}

/// 尽快让玻璃跟上窗口的变化，不等 `DEBOUNCE`：拖动窗口时事件一直来，会等到松手。
/// 排在已经到达的事件后面，所以一串移动只处理最后的位置。
fn schedule_backdrop() {
    if !BACKDROP_QUEUED.replace(true) {
        // SAFETY: 只是给本线程投递消息
        let posted =
            unsafe { PostThreadMessageW(GetCurrentThreadId(), BACKDROP, WPARAM(0), LPARAM(0)) };
        BACKDROP_QUEUED.set(posted.is_ok());
    }
}

fn hook(first: u32, last: u32, process: u32, thread: u32) -> HWINEVENTHOOK {
    // SAFETY: 进程外钩子，回调由本线程的消息循环派发
    unsafe {
        SetWinEventHook(
            first,
            last,
            None,
            Some(on_event),
            process,
            thread,
            WINEVENT_OUTOFCONTEXT,
        )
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
    if object != OBJID_WINDOW.0 || child != 0 || window.is_invalid() {
        return;
    }
    if event == EVENT_SYSTEM_FOREGROUND {
        with_worker(|worker| worker.foreground_changed(window));
    }
    // SAFETY: 只读查询；子窗口的显隐与我们无关。已销毁的窗口查不到父级，放过去由刷新判断
    let is_child = unsafe { GetAncestor(window, GA_PARENT) != GetDesktopWindow() }
        && event != EVENT_OBJECT_DESTROY;
    if is_child {
        return;
    }
    schedule_backdrop();
    schedule_refresh();
}

impl Worker {
    fn send(&self, event: Event) {
        // 主循环退出后没人收，忽略
        let _ = self.events.send(event);
    }

    /// `reported` 是事件里说的新前台，没有就传空。切换途中系统会有一瞬间没有前台窗口，这时以它为准；
    /// 两边都没有就维持原样。
    fn foreground_changed(&mut self, reported: HWND) {
        // SAFETY: 只读查询；location_hook 是本线程装的
        unsafe {
            let current = GetForegroundWindow();
            let window = if current.is_invalid() {
                reported
            } else {
                current
            };
            if window.is_invalid() {
                return;
            }
            let window = GetAncestor(window, GA_ROOTOWNER);
            if window.0 as isize == self.foreground || is_own_popup(window) {
                return;
            }
            self.foreground = window.0 as isize;
            if !self.location_hook.is_invalid() {
                let _ = UnhookWinEvent(self.location_hook);
                self.location_hook = HWINEVENTHOOK::default();
            }
            let mut process = 0;
            let thread = GetWindowThreadProcessId(window, Some(&mut process));
            if thread != 0 && process != GetCurrentProcessId() {
                self.location_hook = hook(
                    EVENT_OBJECT_LOCATIONCHANGE,
                    EVENT_OBJECT_LOCATIONCHANGE,
                    process,
                    thread,
                );
            }
        }
        self.send(Event::Foreground(self.foreground));
    }

    /// 窗口有变化时让玻璃跟上。
    fn survey(&self) {
        if live::survey() {
            self.send(Event::Backdrop);
        }
    }

    fn refresh(&mut self) {
        self.foreground_changed(HWND::default());
        // 窗口刚出现时位置可能还没定，安静下来再看一次
        self.survey();
        let windows = visible_windows();

        let fullscreen = fullscreen_monitors(&windows);
        if fullscreen != self.fullscreen {
            log::debug!("被全屏占着的屏幕：{fullscreen:x?}");
            self.fullscreen.clone_from(&fullscreen);
            self.send(Event::Fullscreen(fullscreen));
        }

        let sizes = self.icon_sizes.lock().unwrap().clone();
        if sizes.is_empty() {
            return;
        }
        self.icons.retain(|(_, px), _| sizes.contains(px));
        let mut apps: Vec<App> = Vec::new();
        for window in windows {
            if !is_app_window(window) || is_off_taskbar(window) {
                continue;
            }
            let Some(identity) = identify(window) else {
                continue;
            };
            let window = window.0 as isize;
            if let Some(app) = apps.iter_mut().find(|app| app.id == identity.id) {
                app.windows.push(window);
                continue;
            }
            let icons = sizes
                .iter()
                .filter_map(|&px| {
                    let icon = self
                        .icons
                        .entry((identity.id.clone(), px))
                        .or_insert_with(|| icons::load(&identity.sources, px));
                    Some((px, icon.clone()?))
                })
                .collect();
            apps.push(App {
                id: identity.id,
                windows: vec![window],
                icons,
            });
        }
        // 顺序固定为先来后到：已有的保持原位，新来的排在后面。用户拖出来的顺序由主循环套用
        let position = |app: &App| self.apps.iter().position(|old| old.id == app.id);
        apps.sort_by_key(|app| position(app).unwrap_or(usize::MAX));
        if apps != self.apps {
            self.apps.clone_from(&apps);
            self.send(Event::Apps(apps));
        }
    }
}

/// 右键菜单和窗口预览：它们到前台只是暂时的，关掉就还回去，不算前台变化。设置窗口是正常窗口，要算。
fn is_own_popup(window: HWND) -> bool {
    let mut process = 0;
    // SAFETY: 只读查询
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        process == GetCurrentProcessId() && ex_style(window).contains(WS_EX_TOOLWINDOW)
    }
}

struct Identity {
    id: String,
    /// 取图标时依次尝试的 Shell 解析名
    sources: Vec<String>,
}

/// 窗口属于哪个应用：先看窗口自己声明的 AUMID，再看进程的，最后用 exe 路径。
fn identify(window: HWND) -> Option<Identity> {
    let mut process = 0;
    // SAFETY: 只读查询，句柄用完即关
    let (process_id, path) = unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let path = program_path(handle);
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        let id = GetApplicationUserModelId(handle, &mut length, Some(PWSTR(buffer.as_mut_ptr())))
            .is_ok()
            .then(|| String::from_utf16_lossy(&buffer[..length.saturating_sub(1) as usize]));
        let _ = CloseHandle(handle);
        (id, path)
    };
    let app_id = window_app_id(window)
        .or(process_id)
        .filter(|id| !id.is_empty());

    let mut sources = Vec::new();
    sources.extend(app_id.as_ref().map(|id| format!("shell:AppsFolder\\{id}")));
    sources.extend(path.clone());
    Some(Identity {
        id: app_id.or(path)?.to_lowercase(),
        sources,
    })
}

/// 窗口所属程序的 exe 路径。
pub(super) fn program(window: HWND) -> Option<String> {
    let mut process = 0;
    // SAFETY: 只读查询，句柄用完即关
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let path = program_path(handle);
        let _ = CloseHandle(handle);
        path
    }
}

pub(super) fn program_path(process: HANDLE) -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as u32;
    let buffer_start = PWSTR(buffer.as_mut_ptr());
    // SAFETY: 缓冲区大小随参数带过去
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buffer_start, &mut length) }
        .ok()?;
    Some(String::from_utf16_lossy(&buffer[..length as usize]))
}

fn window_app_id(window: HWND) -> Option<String> {
    // SAFETY: 标准的 COM 调用，本线程已初始化 COM
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(window).ok()?;
        let value = store.GetValue(&PKEY_AppUserModel_ID).ok()?;
        (!value.is_empty()).then(|| value.to_string())
    }
}

/// 别的程序显示在屏幕上的顶层窗口，按 Z 序从上到下。
fn visible_windows() -> Vec<HWND> {
    extern "system" fn collect(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: param 是下面传入的 &mut Vec，EnumWindows 返回前一直有效
        let windows = unsafe { &mut *(param.0 as *mut Vec<HWND>) };
        let mut process = 0;
        // SAFETY: 只读查询
        let theirs = unsafe {
            GetWindowThreadProcessId(window, Some(&mut process));
            process != GetCurrentProcessId() && IsWindowVisible(window).as_bool()
        };
        if theirs && !super::is_cloaked(window) && !is_system_ui(window) {
            windows.push(window);
        }
        BOOL(1)
    }

    let mut windows = Vec::new();
    // SAFETY: 回调同步执行
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut windows as isize)) };
    windows
}

/// 系统自己的界面：桌面、Alt+Tab 和任务视图，还有开始菜单、输入法、表情面板。最后一类显示时
/// 是一整块屏幕那么大，样式和全屏游戏一样，只能按类名认；UWP 应用的窗口另有外框，不是这个类。
fn is_system_ui(window: HWND) -> bool {
    matches!(
        class_name(window).as_str(),
        "Progman"
            | "WorkerW"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
            | "Windows.UI.Core.CoreWindow"
    )
}

/// 会出现在任务栏上的窗口。参数取自 [`visible_windows`]。
pub(super) fn is_app_window(window: HWND) -> bool {
    // SAFETY: 全是只读查询
    unsafe {
        let style = ex_style(window);
        let owned = GetWindow(window, GW_OWNER).is_ok_and(|owner| !owner.is_invalid());
        GetWindowTextLengthW(window) != 0
            && !style.contains(WS_EX_TOOLWINDOW)
            && (style.contains(WS_EX_APPWINDOW) || !(owned || style.contains(WS_EX_NOACTIVATE)))
    }
}

fn ex_style(window: HWND) -> WINDOW_EX_STYLE {
    // SAFETY: 只读查询
    WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32)
}

/// 程序自己用 `ITaskbarList::DeleteTab` 把窗口从任务栏上撤掉了，比如 Electron 的 `skipTaskbar`。
/// 窗口样式看不出来，系统会在窗口上留这个属性。它盖在全屏程序上面时仍然算切出来了，所以不并进
/// [`is_app_window`]。
fn is_off_taskbar(window: HWND) -> bool {
    // SAFETY: 只读查询
    !unsafe { GetPropW(window, w!("ITaskList_Deleted")) }.is_invalid()
}

pub(super) fn class_name(window: HWND) -> String {
    let mut buffer = [0u16; 64];
    // SAFETY: 缓冲区长度由切片带过去
    let length = unsafe { GetClassNameW(window, &mut buffer) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
}

/// 被全屏程序占着的屏幕（HMONITOR）。
///
/// 每块屏幕从最上面的窗口往下找：先碰到全屏窗口就是被占着，先碰到普通窗口就不是。
/// 不只看前台窗口：在副屏干活时，主屏上的无边框游戏仍然是全屏。
fn fullscreen_monitors(windows: &[HWND]) -> Vec<isize> {
    let exclusive = exclusive_monitor();
    let mut monitors = monitor::all();
    monitors.retain(|monitor| {
        let mut verdicts = windows
            .iter()
            .filter_map(|&window| occupies(window, monitor));
        exclusive == Some(monitor.handle) || verdicts.next() == Some(true)
    });
    monitors.iter().map(|monitor| monitor.handle).collect()
}

/// 这块屏幕是不是被这个窗口全屏占着。不能说明问题的窗口返回 `None`。
fn occupies(window: HWND, monitor: &Monitor) -> Option<bool> {
    // SAFETY: 只读查询
    let (minimized, nearest) = unsafe {
        (
            IsIconic(window).as_bool(),
            MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
        )
    };
    if minimized {
        return None;
    }
    if is_fullscreen(window, monitor.bounds) {
        return Some(true);
    }
    // 歌词、性能监视这类置顶小窗飘在游戏上面，不代表已经从游戏切出来
    let ordinary = is_app_window(window) && !ex_style(window).contains(WS_EX_TOPMOST);
    (ordinary && nearest.0 as isize == monitor.handle).then_some(false)
}

fn is_fullscreen(window: HWND, screen: RECT) -> bool {
    // 录屏、游戏工具的透明浮层也铺满屏幕，但鼠标会穿过去，或者不能激活
    const OVERLAY: WINDOW_EX_STYLE =
        WINDOW_EX_STYLE(WS_EX_TRANSPARENT.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0);
    // SAFETY: 全是只读查询；取不到时矩形为空，不会算全屏
    unsafe {
        // 程序用 NonRudeHWND 属性声明自己不算全屏，任务栏也认它
        if (ex_style(window) & OVERLAY).0 != 0 || !GetPropW(window, w!("NonRudeHWND")).is_invalid()
        {
            return false;
        }
        let style = WINDOW_STYLE(GetWindowLongPtrW(window, GWL_STYLE) as u32);
        let mut rect = RECT::default();
        if style.contains(WS_CAPTION) {
            // 老式的无边框全屏留着标题栏样式，把边框挤到屏幕外面，要看客户区
            let _ = GetClientRect(window, &mut rect);
            let mut corners = [
                POINT::default(),
                POINT {
                    x: rect.right,
                    y: rect.bottom,
                },
            ];
            MapWindowPoints(Some(window), None, &mut corners);
            let [start, end] = corners;
            rect = RECT {
                left: start.x,
                top: start.y,
                right: end.x,
                bottom: end.y,
            };
        } else {
            let _ = GetWindowRect(window, &mut rect);
        }
        let resizable = (style & (WS_CAPTION | WS_THICKFRAME)).0 != 0;
        covers(rect, screen, resizable && IsZoomed(window).as_bool())
    }
}

/// 任务栏自动隐藏时，自绘标题栏的程序最大化后也会铺满屏幕，但那不是全屏。
fn covers(window: RECT, screen: RECT, maximized: bool) -> bool {
    !maximized
        && window.left <= screen.left
        && window.top <= screen.top
        && window.right >= screen.right
        && window.bottom >= screen.bottom
}

/// 有程序用 D3D 独占全屏时，它所在的屏幕。这种窗口的样式和大小不一定看得出来，由系统直接报告。
fn exclusive_monitor() -> Option<isize> {
    // SAFETY: 只读查询
    unsafe {
        let window = GetForegroundWindow();
        let exclusive =
            SHQueryUserNotificationState().is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN);
        (exclusive && !window.is_invalid())
            .then(|| MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST).0 as isize)
    }
}

/// 窗口的标题。
pub fn title(window: isize) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: 缓冲区长度由切片带过去。标题由系统存着，对方卡住也不会拖住我们
    let length = unsafe { GetWindowTextW(HWND(window as *mut _), &mut buffer) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
}

/// 窗口在屏幕上的位置，不含看不见的缩放边框。DWM 给的画面就是这么大。
pub(super) fn frame(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: 全是只读查询，大小和结构体一致
    unsafe {
        let queried = DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        );
        queried.or_else(|_| GetWindowRect(window, &mut rect)).ok()?;
    }
    Some(rect)
}

/// 窗口的宽和高，物理像素。最小化的按还原之后的算。
pub fn size(window: isize) -> Option<(i32, i32)> {
    let window = HWND(window as *mut _);
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: 全是只读查询，结构体的大小已设好
    let rect = unsafe {
        if !IsIconic(window).as_bool() {
            frame(window)?
        } else {
            GetWindowPlacement(window, &mut placement).ok()?;
            if placement.flags.contains(WPF_RESTORETOMAXIMIZED) {
                let screen = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
                monitor::describe(screen)?.work
            } else {
                placement.rcNormalPosition
            }
        }
    };
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    (width > 0 && height > 0).then_some((width, height))
}

fn act(window: HWND, action: Action) {
    log::debug!("对 {:?} {action:?}", window.0);
    // SAFETY: 对别的进程的窗口只投递，对方卡死也不会拖住我们
    unsafe {
        match action {
            Action::Restore => {
                let _ = ShowWindowAsync(window, SW_RESTORE);
                focus(window);
            }
            Action::Minimize => _ = ShowWindowAsync(window, SW_MINIMIZE),
            Action::Maximize => {
                let _ = ShowWindowAsync(window, SW_MAXIMIZE);
                focus(window);
            }
            Action::Close => {
                // 还有没保存的东西时，让它能把询问的对话框弹到前面来
                let mut process = 0;
                GetWindowThreadProcessId(window, Some(&mut process));
                let _ = AllowSetForegroundWindow(process);
                let close = WPARAM(SC_CLOSE as usize);
                if let Err(error) =
                    PostMessageW(Some(window), WM_SYSCOMMAND, close, LPARAM::default())
                {
                    log::warn!("关不掉窗口 {:?}：{error}", window.0);
                }
            }
        }
    }
}

pub(super) fn activate(window: HWND) {
    // SAFETY: 对别的进程的窗口只用异步版本，对方卡死也不会拖住我们
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindowAsync(window, SW_RESTORE);
        }
    }
    focus(window);
}

fn focus(window: HWND) {
    // SAFETY: 窗口可能已经没了，各调用会返回错误
    unsafe {
        let accepted = SetForegroundWindow(window).as_bool();
        log::debug!(
            "切到 {:?}：接受={accepted}，现在的前台 {:?}",
            window.0,
            GetForegroundWindow().0
        );
        if !accepted {
            log::warn!("系统拒绝把窗口 {:?} 切到前台", window.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn 全屏判定() {
        let screen = rect(-2560, -240, 0, 1360);
        assert!(covers(screen, screen, false));
        // 边框挤到屏幕外面的全屏窗口，和任务栏自动隐藏时的普通最大化窗口一样大
        let oversized = rect(-2568, -248, 8, 1368);
        assert!(covers(oversized, screen, false));
        assert!(!covers(oversized, screen, true));
        assert!(!covers(rect(-2560, -240, 0, 1300), screen, false));
        assert!(!covers(RECT::default(), screen, false));
    }
}
