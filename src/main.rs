//! 给 Windows 11 原生任务栏换皮肤：裁成悬浮的圆角小岛，加上描边、投影和底色。
//!
//! 不注入资源管理器，任务栏的功能全是系统自己的，退出就恢复原样。被强行结束时由守护进程恢复。

#![windows_subsystem = "windows"]

mod bars;
mod config;
mod layout;
mod menu;
mod motion;
mod scan;
mod skin;

use std::{
    cell::RefCell,
    io::Write as _,
    os::windows::process::CommandExt as _,
    sync::OnceLock,
    time::{Duration, Instant},
};

use windows::{
    UI::{
        Color,
        Composition::Compositor,
        ViewManagement::{UIColorType, UISettings},
    },
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Dwm::DwmFlush,
        System::{
            LibraryLoader::GetModuleHandleW,
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            Threading::{
                CreateMutexW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
            },
            WinRT::{
                CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
                DispatcherQueueOptions,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook},
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, Result, w},
};

use config::{Base, Config};
use menu::{Choice, TrayIcon};
use scan::Scanner;
use skin::{Look, Skin};

const HOST: PCWSTR = w!("MiniDockSkinHost");
/// 任务栏上的按钮有变化
const SCANNED: u32 = WM_APP + 1;
/// 托盘图标上的鼠标操作
const TRAY: u32 = WM_APP + 2;
/// 退出时张开回到整条，最多等这么久
const FAREWELL: Duration = Duration::from_millis(600);

/// 窗口过程和系统回调只往这里放，由主循环来做：处理的途中可能又收到消息，直接做会重入。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    Scanned,
    /// 窗口有开关或移动，次序可能变了
    Stirred,
    /// 系统的明暗或强调色变了
    Themed,
    /// 资源管理器重启了
    Reborn,
    Menu,
    Quit,
}

thread_local! {
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

fn push(event: Event) {
    EVENTS.with_borrow_mut(|events| {
        if !events.contains(&event) {
            events.push(event);
        }
    });
}

/// 设了 `MINI_DOCK_LOG` 才记，写到配置目录的 `skin.log`。
pub fn log(message: std::fmt::Arguments) {
    static FILE: OnceLock<Option<std::fs::File>> = OnceLock::new();
    static BEGAN: OnceLock<Instant> = OnceLock::new();
    let open = || {
        std::env::var_os("MINI_DOCK_LOG")?;
        std::fs::File::create(config::dir()?.join("skin.log")).ok()
    };
    if let Some(mut file) = FILE.get_or_init(open).as_ref() {
        let at = BEGAN.get_or_init(Instant::now).elapsed().as_secs_f32();
        let _ = writeln!(file, "{at:8.3} {message}");
    }
}

fn main() -> Result<()> {
    // SAFETY: 在创建任何窗口之前
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["--guard", id] => {
            guard(id.parse().unwrap_or(0));
            Ok(())
        }
        ["--quit"] => {
            quit_running();
            Ok(())
        }
        _ => run(),
    }
}

/// 等主进程结束，不管它是怎么结束的，都确保任务栏是完整的。
fn guard(id: u32) {
    // SAFETY: 句柄在进程结束时由系统回收
    unsafe {
        if let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, id) {
            WaitForSingleObject(process, INFINITE);
        }
    }
    bars::find().into_iter().for_each(bars::restore);
}

/// 让正在运行的那个退出，等它收拾完。
fn quit_running() {
    // SAFETY: 只是查找和投递消息
    unsafe {
        let Ok(window) = FindWindowW(HOST, None) else {
            return;
        };
        let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
        let deadline = Instant::now() + Duration::from_secs(3);
        while IsWindow(Some(window)).as_bool() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

fn run() -> Result<()> {
    // SAFETY: 名字是常量；句柄和进程一样长命
    let _instance = unsafe {
        let mutex = CreateMutexW(None, false, w!("Local\\mini-dock-skin"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
        mutex
    };
    // 界面线程要有调度队列，合成器才会提交改动
    // SAFETY: options.dwSize 已设好；控制器活到主循环结束
    let _queue = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        })?
    };
    let window = create_host()?;
    let guard = std::env::current_exe().and_then(|exe| {
        const NO_WINDOW: u32 = 0x0800_0000;
        let id = std::process::id().to_string();
        std::process::Command::new(exe)
            .args(["--guard", &id])
            .creation_flags(NO_WINDOW)
            .spawn()
    });
    if let Err(error) = guard {
        // 没人兜底就不动任务栏：万一出事，用户的任务栏会一直缺一块
        log(format_args!("守护进程起不来，退出：{error}"));
        return Ok(());
    }

    let host = window.0 as isize;
    let config = Config::load();
    let mut app = App {
        window,
        look: look(config),
        compositor: Compositor::new()?,
        scanner: Scanner::start(move || {
            // SAFETY: 只是投递消息，窗口没了就失败
            let _ = unsafe { PostMessageW(Some(HWND(host as _)), SCANNED, WPARAM(0), LPARAM(0)) };
        }),
        skins: Vec::new(),
        tray: TrayIcon::new(window, TRAY)?,
    };
    hook();
    app.run();
    Ok(())
}

struct App {
    window: HWND,
    look: Look,
    compositor: Compositor,
    scanner: Scanner,
    skins: Vec<Skin>,
    tray: TrayIcon,
}

impl App {
    fn run(&mut self) {
        let mut last = None;
        loop {
            pump();
            for event in EVENTS.take() {
                if event == Event::Quit || !self.handle(event) {
                    return self.farewell();
                }
            }
            if self.skins.iter().any(Skin::is_moving) {
                self.frame(&mut last);
            } else {
                last = None;
                // SAFETY: 等到有消息为止
                let _ = unsafe { WaitMessage() };
            }
        }
    }

    /// 走一帧，然后等到下一次屏幕刷新。
    fn frame(&mut self, last: &mut Option<Instant>) {
        let now = Instant::now();
        let elapsed = last
            .replace(now)
            .map_or(1.0 / 60.0, |last| (now - last).as_secs_f32());
        for skin in &mut self.skins {
            report("推进动画", skin.step(elapsed.min(motion::MAX_FRAME)));
        }
        // 合成器的改动要回到消息循环才提交
        pump();
        // SAFETY: 没有参数
        if unsafe { DwmFlush() }.is_err() {
            std::thread::sleep(Duration::from_millis(16));
        }
    }

    /// 返回是否继续运行。
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Scanned => self.follow(),
            Event::Stirred => {
                self.scanner.nudge();
                self.check();
            }
            Event::Themed => self.restyle(self.look.config),
            Event::Reborn => {
                self.skins.clear();
                self.tray.show();
                self.scanner.nudge();
            }
            Event::Menu => match menu::ask(self.window, self.look.config) {
                Ok(Some(Choice::Config(config))) => {
                    config.save();
                    self.restyle(config);
                }
                Ok(Some(Choice::Startup)) => report("设置开机启动", menu::toggle_startup()),
                Ok(Some(Choice::Quit)) => return false,
                Ok(None) => {}
                Err(error) => log(format_args!("弹不出菜单：{error}")),
            },
            Event::Quit => return false,
        }
        true
    }

    /// 让各条任务栏的皮肤跟上最新读到的位置。
    fn follow(&mut self) {
        let scans = self.scanner.latest();
        self.skins
            .retain(|skin| scans.iter().any(|scan| scan.bar == skin.bar.0 as isize));
        for scan in &scans {
            let known = self
                .skins
                .iter_mut()
                .find(|skin| skin.bar.0 as isize == scan.bar);
            if let Some(skin) = known {
                report("跟上任务栏", skin.follow(scan));
            } else if !scan.buttons.is_empty() {
                match Skin::new(scan, self.look.clone(), &self.compositor) {
                    Ok(skin) => self.skins.push(skin),
                    Err(error) => log(format_args!("给任务栏换皮肤失败：{error}")),
                }
            }
        }
        self.check();
    }

    fn check(&mut self) {
        for skin in &mut self.skins {
            report("核对任务栏", skin.check());
        }
    }

    fn restyle(&mut self, config: Config) {
        self.look = look(config);
        let scans = self.scanner.latest();
        for skin in &mut self.skins {
            let scan = scans.iter().find(|scan| scan.bar == skin.bar.0 as isize);
            report("换样式", skin.restyle(self.look.clone(), scan));
        }
        self.check();
    }

    /// 张开回到整条再走。
    fn farewell(&mut self) {
        self.skins.iter_mut().for_each(Skin::leave);
        let (deadline, mut last) = (Instant::now() + FAREWELL, None);
        while self.skins.iter().any(Skin::is_moving) && Instant::now() < deadline {
            self.frame(&mut last);
        }
        self.skins.clear();
        // SAFETY: 自己的窗口
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

fn report(what: &str, result: Result<()>) {
    if let Err(error) = result {
        log(format_args!("{what}失败：{error}"));
    }
}

/// 处理完积压的消息。
fn pump() {
    let mut message = MSG::default();
    // SAFETY: 标准的消息循环
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn look(config: Config) -> Look {
    let tone = |rgb: u32| Color {
        A: 255,
        R: (rgb >> 16) as u8,
        G: (rgb >> 8) as u8,
        B: rgb as u8,
    };
    let base = match config.base {
        Base::Plain => Vec::new(),
        Base::Accent => UISettings::new()
            .and_then(|settings| settings.GetColorValue(UIColorType::Accent))
            .map_or_else(|_| Vec::new(), |color| vec![color, color]),
        Base::Aurora => [0x00D4A0, 0x2F7BFF, 0xA24BFF].map(tone).to_vec(),
        Base::Sunset => [0xFFB03A, 0xFF5B5B, 0xC33BD6].map(tone).to_vec(),
        Base::Ocean => [0x00C2FF, 0x0A6CFF, 0x2430C8].map(tone).to_vec(),
    };
    Look {
        config,
        dark: taskbar_is_dark(),
        base,
    }
}

/// 任务栏跟的是“Windows 模式”，和应用的明暗是两个开关。
fn taskbar_is_dark() -> bool {
    let (mut light, mut size) = (1u32, 4u32);
    // SAFETY: 只写入一个 u32，读不到时保持原值
    let _ = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut light).cast()),
            Some(&mut size),
        )
    };
    light == 0
}

/// 看不见的顶层窗口，用来收系统广播。只收消息的窗口收不到广播，所以不能用那种。
fn create_host() -> Result<HWND> {
    // SAFETY: 窗口类只注册一次，参数都有效
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: HOST,
            ..Default::default()
        });
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            HOST,
            w!("mini-dock"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    static REBORN: OnceLock<u32> = OnceLock::new();
    // SAFETY: 名字是常量
    let reborn = *REBORN.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
    match message {
        SCANNED => push(Event::Scanned),
        TRAY => {
            let action = lparam.0 as u32 & 0xFFFF;
            if action == WM_CONTEXTMENU || action == WM_LBUTTONUP {
                push(Event::Menu);
            }
        }
        WM_DISPLAYCHANGE => push(Event::Stirred),
        WM_SETTINGCHANGE | WM_DWMCOLORIZATIONCOLORCHANGED => {
            push(Event::Themed);
            push(Event::Stirred);
        }
        WM_CLOSE => {
            push(Event::Quit);
            return LRESULT(0);
        }
        _ if message == reborn => push(Event::Reborn),
        _ => {}
    }
    // SAFETY: 原样交给系统
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// 留意窗口的开关和切换：应用图标会增减，前后次序也会变。
fn hook() {
    const FLAGS: u32 = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    // SAFETY: 回调由本线程的消息循环派发，和进程一样长命
    unsafe {
        for (first, last, process) in [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, 0),
            (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE, 0),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED, 0),
        ] {
            SetWinEventHook(first, last, None, Some(stirred), process, 0, FLAGS);
        }
    }
}

extern "system" fn stirred(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if object != OBJID_WINDOW.0 || child != 0 {
        return;
    }
    // 提示气泡、菜单之类的小窗口开关很频繁，和任务栏上有什么无关
    // SAFETY: 只读查询，窗口可能已经没了
    let counts = event == EVENT_SYSTEM_FOREGROUND
        || unsafe {
            let style = WINDOW_EX_STYLE(GetWindowLongPtrW(window, GWL_EXSTYLE) as u32);
            GetAncestor(window, GA_ROOT) == window && !style.contains(WS_EX_TOOLWINDOW)
        };
    if counts {
        push(Event::Stirred);
    }
}
