#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod config;
mod dock;
mod layout;
mod motion;
mod order;
mod settings;
mod win;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result};
use flume::{Receiver, Sender};
use gpui::{AppContext as _, AsyncApp, QuitMode, WindowHandle};
use windows::Win32::Foundation::{POINT, RECT};

use config::{Config, Monitors};
use dock::{
    DockView, Raised, SINK_LIMIT,
    flyout::{self, Flyout as _, Host, Opened},
    menu::{self, Item},
    preview::{self, PreviewView},
};
use order::Order;
use settings::SettingsView;
use win::{
    edge::{self, Edge},
    live,
    media::{Media, Player},
    monitor::{self, Monitor},
    popup::Popup,
    shell::{self, Action, Event, Shell},
    surface::{self, Frame, Layers, LayersHandle},
    system::{Status, System},
    taskbar::{Taskbar, guard},
    tray::{Marks, Tray, TrayIcon},
};

/// 等这么久没有新的变化，就当停下来了
const SETTLE: Duration = Duration::from_millis(300);
/// 自动隐藏的 dock 出来之后，隔多久看一次鼠标还在不在。连着 [`MISSES`] 次不在就收回去：手抖滑出去一下不算
const WATCH: Duration = Duration::from_millis(120);
const MISSES: i32 = 3;
/// 鼠标停在图标上弹出来的预览，同样这样看着。收得快一些，但要容得下鼠标从图标走到预览的途中绕出去一点
const LINGER: Duration = Duration::from_millis(50);
const STRAYS: u32 = 5;
/// 不是鼠标叫出来的（刚启动、正在改设置），多留这么多次，让人看得清
const SHOWCASE: i32 = 10;
/// 刚启动时最多等这么久就让 dock 升上来，见 [`Docks::ready`]
const PATIENCE: Duration = Duration::from_millis(800);

fn main() -> Result<()> {
    let dir = config::dir()?;
    if let Some(guard) = guard::Role::from_args() {
        init_logging(&dir, true)?;
        return guard.run();
    }
    let config_path = dir.join("config.toml");
    init_logging(&dir, false)?;

    let Some(_instance) = win::single_instance()? else {
        log::warn!("已有一个 mini-dock 在运行，本次退出");
        return Ok(());
    };
    let config = Config::load(&config_path).unwrap_or_else(|error| {
        log::error!("使用默认配置：{error:#}");
        // 之后改任何设置都会覆盖这个文件，先留一份
        let _ = std::fs::copy(&config_path, config_path.with_extension("toml.bak"));
        Config::default()
    });

    let order = Order::load(dir.join("order.txt"));

    let (events, inbox) = flume::unbounded();
    let mut taskbar = Taskbar::new()?;
    taskbar.set_hidden(config.dock.hide_taskbar);
    let shell = Shell::start(events.clone())?;
    let tray = Tray::start(events.clone())?;
    let system = System::start(events.clone())?;
    let player = Player::start(events.clone())?;

    gpui::application()
        .with_assets(gpui::assets::Assets)
        // 重建窗口时会有一瞬间一个窗口都没有，不能因此退出
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            cx.spawn(async move |cx| {
                let mut docks = Docks {
                    shell,
                    tray,
                    system,
                    player,
                    taskbar,
                    config,
                    config_path,
                    revision: 0,
                    relayouts: 0,
                    saved: 0,
                    events,
                    order,
                    apps: Vec::new(),
                    foreground: 0,
                    tray_icons: Vec::new(),
                    marks: Marks::new(),
                    media: Vec::new(),
                    status: Status::default(),
                    start_menu: false,
                    ready: false,
                    fullscreen: Vec::new(),
                    edges: Vec::new(),
                    revealed: Vec::new(),
                    open: Vec::new(),
                    flyout: None,
                    submenu: None,
                    lingering: false,
                    strays: 0,
                    settings: None,
                };
                docks.rebuild(cx);
                // 任务栏让出地方如果正好赶在窗口建好之前，窗口收不到通知，所以建好后再核对一次
                let _ = docks.events.send(Event::Relayout);
                docks.remind(PATIENCE, Event::Waited, cx);
                docks.run(&inbox, cx).await;
                docks.save();
                docks.leave(&inbox, cx).await;
                docks.close(cx);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    Ok(())
}

/// release 版没有控制台，日志写到配置目录的 `mini-dock.log`，每次启动重新开始。守护进程接在主进程后面写。
fn init_logging(dir: &Path, append: bool) -> Result<()> {
    let path = dir.join("mini-dock.log");
    if !append {
        std::fs::File::create(&path).with_context(|| format!("创建 {} 失败", path.display()))?;
    }
    let file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("打开 {} 失败", path.display()))?;
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,mini_dock=info"),
    )
    .target(env_logger::Target::Pipe(Box::new(file)))
    .init();
    Ok(())
}

/// 所有屏幕上的 dock，以及它们共用的状态。
struct Docks {
    shell: Shell,
    tray: Tray,
    system: System,
    player: Player,
    taskbar: Taskbar,
    config: Config,
    config_path: PathBuf,
    /// 配置每改一次加一，`saved` 是已经落盘的那一版
    revision: u32,
    saved: u32,
    /// 收到过几次 [`Event::Relayout`]
    relayouts: u32,
    events: Sender<Event>,
    order: Order,
    /// 按 `order` 排好的
    apps: Vec<shell::App>,
    foreground: isize,
    tray_icons: Vec<TrayIcon>,
    marks: Marks,
    media: Vec<Media>,
    status: Status,
    start_menu: bool,
    /// 第一批应用、托盘图标和系统状态到齐了，或者等够了。在这之前 dock 留在屏幕外：早早升上来的话，
    /// 途中会忽然变宽
    ready: bool,
    fullscreen: Vec<isize>,
    /// 各屏的底边，自动隐藏时等鼠标来碰
    edges: Vec<Edge>,
    /// 自动隐藏时，哪些屏幕（HMONITOR）上的 dock 出来了，以及还能容忍几次鼠标不在
    revealed: Vec<(isize, i32)>,
    open: Vec<(Monitor, WindowHandle<DockView>)>,
    /// 最近一次弹出的右键菜单或窗口预览，和它所在的屏幕（HMONITOR）。可能已经关了
    flyout: Option<(isize, Opened)>,
    /// 从窗口预览上弹出的菜单，可能已经关了
    submenu: Option<Opened>,
    /// 已经排了一次 [`Event::Linger`]，还没处理到
    lingering: bool,
    /// 鼠标连着几次不在弹出来的预览上了
    strays: u32,
    settings: Option<WindowHandle<gpui::component::Root>>,
}

impl Docks {
    async fn run(&mut self, inbox: &Receiver<Event>, cx: &AsyncApp) {
        while let Ok(event) = inbox.recv_async().await {
            match event {
                Event::Apps(apps) => {
                    self.apps = apps;
                    self.show_apps(cx);
                    self.sync_preview(cx);
                    self.get_ready(false, cx);
                }
                Event::Reordered { apps, moved } => {
                    self.order.record(&apps, &moved);
                    self.show_apps(cx);
                }
                Event::Foreground(window) => {
                    self.foreground = window;
                    // 弹出来的窗口自己到前台不会报告，所以一定是切到了别处。没占着前台的不受影响：在那上面关掉
                    // 一个窗口，前台就会换
                    if self.browsing(cx).is_none() {
                        self.close_flyout(cx);
                    }
                    self.each(cx, |view, docks, cx| {
                        view.set_foreground(docks.foreground, cx);
                    });
                }
                Event::Fullscreen(monitors) => {
                    self.fullscreen = monitors;
                    if self.browsing(cx).is_some() {
                        self.close_flyout(cx);
                    }
                    self.update_visibility(true, cx);
                }
                Event::Tray(icons) => {
                    self.tray_icons = icons;
                    self.each(cx, |view, docks, cx| view.set_tray(&docks.tray_icons, cx));
                    self.get_ready(false, cx);
                }
                Event::Marks(marks) => {
                    self.marks = marks;
                    self.each(cx, |view, docks, cx| view.set_marks(&docks.marks, cx));
                }
                Event::Media(media) => {
                    self.media = media;
                    if let Some((_, Opened::Preview(window))) = &self.flyout {
                        // 已经关了的更新会失败
                        let _ = cx.update(|cx| {
                            window.update(cx, |view, _, cx| view.set_media(&self.media, cx))
                        });
                    }
                }
                Event::Control(media, control) => self.player.press(&media, control),
                Event::Status(status) => {
                    self.status = status;
                    self.each(cx, |view, docks, cx| view.set_status(&docks.status, cx));
                    self.get_ready(false, cx);
                }
                Event::StartMenu(open) => {
                    self.start_menu = open;
                    self.each(cx, |view, docks, cx| {
                        view.set_start_menu(docks.start_menu, cx);
                    });
                }
                Event::Backdrop => live::refresh(),
                Event::Redraw => self.each(cx, |_, _, cx| cx.notify()),
                Event::Waited => self.get_ready(true, cx),
                Event::Sunk => _ = self.hide_gone(cx),
                Event::Touched(monitor) => self.reveal(&[monitor], MISSES, cx),
                Event::Watch => self.watch(cx),
                Event::Relayout => {
                    // 一次改动会从每块底板各来一份通知，等系统摆完再处理，并去掉多余的
                    self.relayouts += 1;
                    self.remind(SETTLE, Event::Relaid(self.relayouts), cx);
                }
                Event::Relaid(count) => {
                    if count == self.relayouts {
                        self.relayout(cx);
                    }
                }
                Event::SystemAnimation => {
                    self.refresh_docks(cx);
                    // 设置窗口里写着系统开关的当前状态
                    cx.update(|cx| cx.refresh_windows());
                }
                Event::Config(config) => self.apply(config, cx),
                Event::Settled(revision) => {
                    if revision == self.revision {
                        self.save();
                        self.request_icons();
                    }
                }
                Event::Pressed => self.close_flyout(cx),
                Event::OpenPreview { app, icon } => {
                    if let Err(error) = self.open_preview(&app, icon, cx) {
                        log::error!("展开 {app} 的窗口失败：{error:#}");
                    }
                    self.hold_docks(cx);
                }
                Event::Browse { app, icon } => {
                    if let Err(error) = self.browse(&app, icon, cx) {
                        log::error!("弹出 {app} 的窗口失败：{error:#}");
                    }
                    self.hold_docks(cx);
                }
                Event::Linger => {
                    self.lingering = false;
                    self.check_browsing(cx);
                }
                Event::OpenMenu(at) => {
                    if let Err(error) = self.open_menu(at, cx) {
                        log::error!("弹出菜单失败：{error:#}");
                    }
                    self.hold_docks(cx);
                }
                Event::OpenWindowMenu { at, window } => {
                    if let Err(error) = self.open_window_menu(at, window, cx) {
                        log::error!("弹出窗口的菜单失败：{error:#}");
                    }
                }
                Event::Act(window, action) => self.act(window, action, cx),
                Event::FlyoutClosed => {
                    self.check_submenu(cx);
                    self.hold_docks(cx);
                }
                Event::OpenSettings(monitor) => {
                    if let Err(error) = self.open_settings(monitor, cx) {
                        log::error!("打开设置窗口失败：{error:#}");
                    }
                }
                Event::Quit => return,
            }
        }
    }

    /// 应用设置窗口里的改动。拖滑块时会连续调用，所以除了换屏幕，其余都原地生效，不重建窗口。
    fn apply(&mut self, config: Config, cx: &AsyncApp) {
        let rebuild = config.dock.monitors != self.config.dock.monitors;
        self.config = config;
        self.taskbar.set_hidden(self.config.dock.hide_taskbar);
        if rebuild {
            self.rebuild(cx);
        } else {
            self.place(cx);
            self.refresh_docks(cx);
        }
        if self.config.dock.auto_hide {
            // 出来亮个相：看得到刚改的效果，也看得到它会收到哪里去
            self.showcase(cx);
        } else {
            self.update_visibility(true, cx);
        }

        // 停手一会儿再落盘和重取图标
        self.revision += 1;
        let settled = Event::Settled(self.revision);
        self.remind(SETTLE, settled, cx);
    }

    /// 过一会儿给自己发一个事件。
    fn remind(&self, after: Duration, event: Event, cx: &AsyncApp) {
        let events = self.events.clone();
        let pause = cx.background_executor().timer(after);
        cx.background_executor()
            .spawn(async move {
                pause.await;
                let _ = events.send(event);
            })
            .detach();
    }

    fn save(&mut self) {
        if self.saved == self.revision {
            return;
        }
        match self.config.save(&self.config_path) {
            Ok(()) => {
                self.saved = self.revision;
                log::info!("已保存 {:?}", self.config);
            }
            Err(error) => log::error!("{error:#}"),
        }
    }

    /// 动画是否播放。设置窗口里的控件也跟着这个结果走。
    fn plays(&self, cx: &AsyncApp) -> bool {
        let plays = self
            .config
            .animation
            .mode
            .plays(win::system_animations_enabled());
        cx.update(|cx| cx.set_reduce_motion(!plays));
        plays
    }

    fn refresh_docks(&self, cx: &AsyncApp) {
        let plays = self.plays(cx);
        self.each(cx, |view, docks, cx| {
            view.set_config(docks.config.clone(), plays, cx);
        });
    }

    fn open_settings(&mut self, monitor: isize, cx: &AsyncApp) -> Result<()> {
        if let Some(window) = &self.settings {
            let activated =
                cx.update(|cx| window.update(cx, |_, window, _| window.activate_window()));
            // 已经关掉的窗口会更新失败，往下重新打开
            if activated.is_ok() {
                return Ok(());
            }
        } else {
            // 组件库只有设置窗口用，第一次打开时才初始化
            cx.update(gpui::component::init);
        }
        // 初始化会按系统开关改写动画开关，改回我们自己的
        self.plays(cx);

        let dock = self.open.iter().find(|(m, _)| m.handle == monitor);
        let (config, events) = (self.config.clone(), self.events.clone());
        let options = cx.update(|cx| {
            let display = dock.and_then(|(_, dock)| {
                let display = dock.update(cx, |_, window, cx| window.display(cx));
                Some(display.ok()??.id())
            });
            settings::window_options(display, cx)
        });
        self.settings = Some(cx.open_window(options, move |window, cx| {
            SettingsView::build(config, events, window, cx)
        })?);
        Ok(())
    }

    fn open_menu(&mut self, at: POINT, cx: &AsyncApp) -> Result<()> {
        self.open_flyout(at, cx, |host, cx| {
            Ok(Opened::Menu(menu::open(at, &Item::DOCK, host, cx)?))
        })
    }

    /// 点了应用 `id` 的图标 `icon`，在上方展开它的各个窗口。
    fn open_preview(&mut self, id: &str, icon: RECT, cx: &AsyncApp) -> Result<()> {
        if let Some((_, window, app)) = self.browsing(cx)
            && app == id
        {
            return flyout::promote(&window, cx);
        }
        self.expand(id, icon, (false, false), cx)
    }

    /// 鼠标在应用 `id` 的图标 `icon` 上停了一会儿，弹出它的各个窗口，不动前台。
    fn browse(&mut self, id: &str, icon: RECT, cx: &AsyncApp) -> Result<()> {
        let browsing = self.browsing(cx).is_some();
        // 点出来的不能被顶掉，从预览上弹出的菜单也是点出来的
        let menu = self.submenu.as_ref().is_some_and(|menu| menu.is_open(cx));
        if menu || !browsing && self.shown_flyout(cx).is_some() {
            return Ok(());
        }
        self.expand(id, icon, (true, browsing), cx)?;
        self.strays = 0;
        self.linger(cx);
        Ok(())
    }

    /// 正开着的、鼠标停在图标上弹出来的预览：在哪块屏幕上，是哪个应用的。
    fn browsing(&self, cx: &AsyncApp) -> Option<(isize, WindowHandle<PreviewView>, String)> {
        let Some((monitor, Opened::Preview(window))) = self.shown_flyout(cx) else {
            return None;
        };
        let app = cx.update(|cx| {
            let view = window.read(cx).ok()?;
            view.core().quiet.then(|| view.app().to_owned())
        })?;
        Some((*monitor, *window, app))
    }

    fn linger(&mut self, cx: &AsyncApp) {
        if !self.lingering {
            self.lingering = true;
            self.remind(LINGER, Event::Linger, cx);
        }
    }

    /// 看看鼠标还在不在弹出来的预览或它的图标上，走开了就收。只在有这样的预览时才反复地看。
    fn check_browsing(&mut self, cx: &AsyncApp) {
        let Some((monitor, window, app)) = self.browsing(cx) else {
            return;
        };
        let on_icon = self.open.iter().any(|(m, dock)| {
            let points = cx.update(|cx| dock.read(cx).is_ok_and(|view| view.points_at(&app)));
            m.handle == monitor && points
        });
        let at = edge::cursor();
        let on_preview = cx.update(|cx| {
            window.read(cx).is_ok_and(|view| {
                // 菜单开着的时候，鼠标在菜单那里
                view.core().pinned || at.is_some_and(|at| view.reaches(at))
            })
        });
        self.strays = if on_icon || on_preview {
            0
        } else {
            self.strays + 1
        };
        if self.strays < STRAYS {
            self.linger(cx);
        } else {
            self.close_flyout(cx);
        }
    }

    /// 在图标 `icon` 上方展开应用 `id` 的各个窗口。`quiet` 和 `settled` 见 [`Host`]。
    fn expand(
        &mut self,
        id: &str,
        icon: RECT,
        (quiet, settled): (bool, bool),
        cx: &AsyncApp,
    ) -> Result<()> {
        // 可能刚好在这时全关了
        let Some(app) = self.apps.iter().find(|app| app.id == id).cloned() else {
            return Ok(());
        };
        let at = POINT {
            x: (icon.left + icon.right) / 2,
            y: (icon.top + icon.bottom) / 2,
        };
        let (marks, shell) = (self.marks.clone(), self.shell.clone());
        let media = Media::of(&app, &self.media).filter(|media| !media.enabled.is_empty());
        let media = media.cloned();
        self.open_flyout(at, cx, |host, cx| {
            let host = Host {
                quiet,
                settled,
                ..host
            };
            let window = preview::open(&app, &marks, media, icon, shell, host, cx)?;
            Ok(Opened::Preview(window))
        })
    }

    /// 在 `at` 所在的屏幕上弹出菜单或窗口预览，顶替开着的那个。
    fn open_flyout(
        &mut self,
        at: POINT,
        cx: &AsyncApp,
        open: impl FnOnce(Host, &AsyncApp) -> Result<Opened>,
    ) -> Result<()> {
        let covers = |bounds: &RECT| {
            (bounds.left..bounds.right).contains(&at.x)
                && (bounds.top..bounds.bottom).contains(&at.y)
        };
        let dock = self.open.iter().find(|(m, _)| covers(&m.bounds));
        let (monitor, _) = dock.context("点的地方没有 dock")?;
        let monitor = *monitor;
        let old = self.fold_flyout(cx);
        let host = self.host(&monitor, old, cx);
        let opened = open(host, cx);
        if let (Err(_), Some(old)) = (&opened, old) {
            old.dismiss();
        }
        self.flyout = Some((monitor.handle, opened?));
        Ok(())
    }

    fn host<'a>(&self, monitor: &'a Monitor, after: Option<Popup>, cx: &AsyncApp) -> Host<'a> {
        Host {
            monitor,
            plays: self.plays(cx),
            speed: self.config.animation.speed,
            after,
            quiet: false,
            settled: false,
            events: self.events.clone(),
        }
    }

    /// 在窗口预览上弹出窗口 `window` 的菜单，预览留着。
    fn open_window_menu(&mut self, at: POINT, window: isize, cx: &AsyncApp) -> Result<()> {
        let Some((monitor, Opened::Preview(preview))) = self.shown_flyout(cx) else {
            return Ok(());
        };
        let dock = self.open.iter().find(|(m, _)| m.handle == *monitor);
        let (monitor, _) = dock.context("点的地方没有 dock")?;
        let pin = |pinned: bool| {
            cx.update(|cx| preview.update(cx, |view, _, _| view.core_mut().pinned = pinned))
        };
        pin(true)?;
        let items: Vec<Item> = Action::available(window)
            .into_iter()
            .map(|action| Item::Act(window, action))
            .collect();
        match menu::open(at, &items, self.host(monitor, None, cx), cx) {
            Ok(menu) => self.submenu = Some(Opened::Menu(menu)),
            Err(error) => {
                pin(false)?;
                return Err(error);
            }
        }
        Ok(())
    }

    /// 预览上的菜单关了的话，让预览恢复原样。
    fn check_submenu(&mut self, cx: &AsyncApp) {
        if self.submenu.take_if(|menu| !menu.is_open(cx)).is_none() {
            return;
        }
        if let Some((_, Opened::Preview(window))) = &self.flyout {
            // 预览可能也已经关了
            let _ = cx.update(|cx| window.update(cx, |view, window, cx| view.release(window, cx)));
        }
    }

    /// 窗口的菜单里选了一项。
    fn act(&mut self, window: isize, action: Action, cx: &AsyncApp) {
        match action {
            Action::Close => {
                if let Some((_, Opened::Preview(preview))) = &self.flyout {
                    let _ = cx.update(|cx| preview.update(cx, |view, _, cx| view.shut(window, cx)));
                }
                return;
            }
            Action::Minimize => {}
            Action::Restore | Action::Maximize => {
                // 窗口要到前台来，预览直接让给它
                if let Some(popup) = self.fold_flyout(cx) {
                    popup.let_through();
                }
            }
        }
        self.shell.act(window, action);
    }

    fn close_flyout(&mut self, cx: &AsyncApp) {
        if let Some(popup) = self.fold_flyout(cx) {
            popup.dismiss();
        }
    }

    /// 让开着的菜单或窗口预览开始淡出，它占着的前台由调用方处理。
    fn fold_flyout(&mut self, cx: &AsyncApp) -> Option<Popup> {
        if let Some(popup) = self.submenu.take().and_then(|menu| menu.fold(cx)) {
            popup.dismiss();
        }
        let (_, flyout) = self.flyout.as_ref()?;
        flyout.fold(cx)
    }

    /// 展开着的应用关了窗口，预览里也撤掉。
    fn sync_preview(&self, cx: &AsyncApp) {
        if let Some((_, Opened::Preview(window))) = &self.flyout {
            // 已经关了的更新会失败
            let _ = cx.update(|cx| window.update(cx, |view, _, cx| view.sync(&self.apps, cx)));
        }
    }

    /// 告诉各个 dock 从自己这里弹出来、正开着的是什么。
    fn hold_docks(&self, cx: &AsyncApp) {
        let shown = self.shown_flyout(cx);
        let raised = shown.and_then(|(_, flyout)| match flyout {
            Opened::Menu(_) => Some(Raised::Menu),
            Opened::Preview(window) => cx.update(|cx| {
                let view = window.read(cx).ok()?;
                let app = view.app().to_owned();
                Some(if view.core().quiet {
                    Raised::Browse(app)
                } else {
                    Raised::Preview(app)
                })
            }),
        });
        self.each_on(cx, |monitor, view, cx| {
            let here = shown.is_some_and(|(shown, _)| *shown == monitor.handle);
            view.set_raised(raised.clone().filter(|_| here), cx);
        });
    }

    /// 正开着的菜单或窗口预览。
    fn shown_flyout(&self, cx: &AsyncApp) -> Option<&(isize, Opened)> {
        self.flyout
            .as_ref()
            .filter(|(_, flyout)| flyout.is_open(cx))
    }

    fn show_apps(&mut self, cx: &AsyncApp) {
        self.order.arrange(&mut self.apps);
        self.each(cx, |view, docks, cx| view.set_apps(&docks.apps, cx));
    }

    fn each(&self, cx: &AsyncApp, f: impl Fn(&mut DockView, &Self, &mut gpui::Context<DockView>)) {
        self.each_on(cx, |_, view, cx| f(view, self, cx));
    }

    /// 同 [`Self::each`]，还给出每个 dock 在哪块屏幕上。
    fn each_on(
        &self,
        cx: &AsyncApp,
        f: impl Fn(&Monitor, &mut DockView, &mut gpui::Context<DockView>),
    ) {
        cx.update(|cx| {
            for (monitor, window) in &self.open {
                let updated = window.update(cx, |view, window, cx| {
                    f(monitor, view, cx);
                    view.tidy(window);
                });
                if let Err(error) = updated {
                    log::error!("更新 dock 失败：{error:#}");
                }
            }
        });
    }

    fn wanted_monitors(&self) -> Vec<Monitor> {
        let mut monitors = monitor::all();
        if self.config.dock.monitors == Monitors::Primary {
            monitors.retain(|monitor| monitor.primary);
        }
        monitors
    }

    fn monitors(&self) -> Vec<Monitor> {
        self.open.iter().map(|(monitor, _)| *monitor).collect()
    }

    fn close(&mut self, cx: &AsyncApp) {
        self.edges.clear();
        for (_, window) in self.open.drain(..) {
            // 底板要在 gpui 的 update 之外销毁，所以先取出来
            let layers = cx.update(|cx| {
                window.update(cx, |view, window, _| {
                    window.remove_window();
                    view.detach()
                })
            });
            drop(layers);
        }
    }

    /// 按屏幕现在的样子重新摆放。只是工作区变了（任务栏藏起来或者回来了）就原地挪过去：重建窗口的话
    /// dock 会消失一下，展开的托盘也会收起来。
    fn relayout(&mut self, cx: &AsyncApp) {
        let wanted = self.wanted_monitors();
        let current = self.monitors();
        if wanted == current {
            return;
        }
        let kept = |(old, new): (&Monitor, &Monitor)| {
            Monitor {
                work: new.work,
                ..*old
            } == *new
        };
        if wanted.len() != current.len() || !current.iter().zip(&wanted).all(kept) {
            return self.rebuild(cx);
        }
        self.close_flyout(cx);
        for ((monitor, _), wanted) in self.open.iter_mut().zip(wanted) {
            *monitor = wanted;
        }
        self.place(cx);
        self.each(cx, |_, _, cx| cx.notify());
    }

    /// 让各个窗口到自己该在的位置。
    fn place(&self, cx: &AsyncApp) {
        for (monitor, layers) in self.layers(cx) {
            layers.set_frame(window_frame(&monitor, &self.config));
        }
    }

    fn rebuild(&mut self, cx: &AsyncApp) {
        self.close_flyout(cx);
        self.close(cx);
        let plays = self.plays(cx);
        for monitor in self.wanted_monitors() {
            match Edge::new(&monitor, self.events.clone()) {
                Ok(edge) => self.edges.push(edge),
                Err(error) => log::error!("在 {monitor:?} 上创建底边窗口失败：{error}"),
            }
            match self.open_dock(monitor, plays, cx) {
                Ok(window) => self.open.push((monitor, window)),
                Err(error) => log::error!("在 {monitor:?} 上创建 dock 失败：{error:#}"),
            }
        }
        self.each(cx, |view, docks, cx| {
            view.set_foreground(docks.foreground, cx);
            view.set_tray(&docks.tray_icons, cx);
            view.set_marks(&docks.marks, cx);
            view.set_status(&docks.status, cx);
            view.set_start_menu(docks.start_menu, cx);
            if !docks.apps.is_empty() {
                view.set_apps(&docks.apps, cx);
            }
        });
        // 换屏幕时本来就在的直接就位，不重新升上来
        self.update_visibility(false, cx);
        self.request_icons();
    }

    /// 让 Shell 线程按当前的图标大小和各屏缩放准备图标。
    fn request_icons(&self) {
        let mut sizes: Vec<u32> = self
            .open
            .iter()
            .map(|(monitor, _)| dock::icon_px(&self.config, monitor.scale))
            .collect();
        sizes.sort_unstable();
        sizes.dedup();
        self.shell.set_icon_sizes(sizes);
    }

    fn open_dock(
        &self,
        monitor: Monitor,
        plays: bool,
        cx: &AsyncApp,
    ) -> Result<WindowHandle<DockView>> {
        let view = DockView::new(
            self.shell.clone(),
            self.tray.clone(),
            self.system.clone(),
            self.events.clone(),
            self.config.clone(),
            plays,
            monitor.scale,
        );
        let window = cx.open_window(surface::window_options(), move |_, cx| cx.new(|_| view))?;

        let hwnd = cx.update(|cx| window.update(cx, |_, window, _| surface::hwnd(window)))?;
        let layers = Layers::new(
            hwnd.context("取不到窗口句柄")?,
            window_frame(&monitor, &self.config),
            monitor.scale,
            self.events.clone(),
        )?;
        cx.update(|cx| window.update(cx, |view, _, cx| view.attach(layers, cx)))?;
        Ok(window)
    }

    /// 各屏的窗口句柄。显隐和移动会同步进入 gpui 的窗口过程，必须在 update 之外做，所以先取出来。
    fn layers(&self, cx: &AsyncApp) -> Vec<(Monitor, LayersHandle)> {
        cx.update(|cx| {
            let handles = self.open.iter().filter_map(|(monitor, window)| {
                let view = window.read(cx).ok()?;
                Some((*monitor, view.layers()?.handle()))
            });
            handles.collect()
        })
    }

    /// 头一次让 dock 出现。`waited` 为真时不管东西有没有到齐。
    fn get_ready(&mut self, waited: bool, cx: &AsyncApp) {
        let missing =
            self.apps.is_empty() || self.tray_icons.is_empty() || self.status == Status::default();
        if !self.ready && (waited || !missing) {
            self.ready = true;
            self.update_visibility(true, cx);
            self.showcase(cx);
        }
    }

    /// 给全屏程序让位，或者回来。`animate` 为真时从屏幕底边滑进滑出，为假时直接就位。
    fn update_visibility(&self, animate: bool, cx: &AsyncApp) {
        let free = |monitor: isize| self.ready && !self.fullscreen.contains(&monitor);
        let shown = |monitor: isize| {
            !self.config.dock.auto_hide || self.revealed.iter().any(|(m, _)| *m == monitor)
        };
        let visible = |monitor: &Monitor| free(monitor.handle) && shown(monitor.handle);
        for edge in &self.edges {
            edge.set_active(free(edge.monitor) && !shown(edge.monitor));
        }
        self.each_on(cx, |monitor, view, cx| {
            view.set_visible(visible(monitor), animate, cx);
        });
        for (monitor, layers) in self.layers(cx) {
            if visible(&monitor) {
                layers.show();
            } else {
                layers.release_mouse();
            }
        }
        if !self.hide_gone(cx) {
            let limit = SINK_LIMIT.div_f32(self.config.animation.speed);
            self.remind(limit, Event::Sunk, cx);
        }
    }

    /// 自动隐藏时让这些屏幕上的 dock 出来，鼠标连着 `patience` 次不在就收回去。已经出来的重新算。
    fn reveal(&mut self, monitors: &[isize], patience: i32, cx: &AsyncApp) {
        let idle = self.revealed.is_empty();
        self.revealed.retain(|(m, _)| !monitors.contains(m));
        self.revealed
            .extend(monitors.iter().map(|m| (*m, patience)));
        self.update_visibility(true, cx);
        if idle && !self.revealed.is_empty() {
            self.remind(WATCH, Event::Watch, cx);
        }
    }

    /// 让所有 dock 出来亮个相再收回去。没开自动隐藏时本来就在。
    fn showcase(&mut self, cx: &AsyncApp) {
        if self.config.dock.auto_hide && self.ready {
            let monitors: Vec<isize> = self.open.iter().map(|(m, _)| m.handle).collect();
            self.reveal(&monitors, MISSES + SHOWCASE, cx);
        }
    }

    /// 看看鼠标还在不在，不在了就收回去。只在有 dock 出来时才反复地看。
    fn watch(&mut self, cx: &AsyncApp) {
        if !self.config.dock.auto_hide {
            self.revealed.clear();
            return;
        }
        let at = edge::cursor();
        let wanted: Vec<isize> = self
            .layers(cx)
            .into_iter()
            .filter(|(monitor, layers)| {
                let plate = layers.plate().unwrap_or_default();
                self.is_busy(monitor.handle, cx) || at.is_some_and(|at| attends(at, monitor, plate))
            })
            .map(|(monitor, _)| monitor.handle)
            .collect();
        let before = self.revealed.len();
        self.revealed.retain_mut(|(monitor, patience)| {
            *patience = if wanted.contains(monitor) {
                MISSES.max(*patience)
            } else {
                *patience - 1
            };
            *patience > 0
        });
        if self.revealed.len() != before {
            self.update_visibility(true, cx);
        }
        if !self.revealed.is_empty() {
            self.remind(WATCH, Event::Watch, cx);
        }
    }

    /// 这块屏幕上的 dock 正在用，鼠标走开了也不能收：开着菜单或窗口预览，或者正按着鼠标。
    fn is_busy(&self, monitor: isize, cx: &AsyncApp) -> bool {
        let pressed = |(m, window): &(Monitor, WindowHandle<DockView>)| {
            m.handle == monitor && cx.update(|cx| window.read(cx).is_ok_and(DockView::is_pressed))
        };
        let flyout = self.shown_flyout(cx);
        flyout.is_some_and(|(shown, _)| *shown == monitor) || self.open.iter().any(pressed)
    }

    /// 滑出屏幕的窗口真正藏起来，之后不再出帧。返回是不是都藏好了。
    fn hide_gone(&self, cx: &AsyncApp) -> bool {
        let leaving: Vec<(bool, LayersHandle)> = cx.update(|cx| {
            let views = self.open.iter().filter_map(|(_, window)| {
                let leaving = window.update(cx, |view, _, _| {
                    let gone = view.gone()?;
                    Some((gone, view.layers()?.handle()))
                });
                leaving.ok()?
            });
            views.collect()
        });
        for (_, layers) in leaving.iter().filter(|(gone, _)| *gone) {
            layers.hide();
        }
        leaving.iter().all(|(gone, _)| *gone)
    }

    /// 退出前滑出屏幕。原生任务栏不等它，先回来。
    async fn leave(&mut self, inbox: &Receiver<Event>, cx: &AsyncApp) {
        self.taskbar.set_hidden(false);
        self.ready = false;
        self.update_visibility(true, cx);
        // 滑完了或者等够了都会来一份 `Sunk`
        while !self.hide_gone(cx) && inbox.recv_async().await.is_ok() {}
    }
}

/// 鼠标在 `at` 算不算还在用这块屏幕上的 dock：在底板上，在底板和屏幕底边之间，或者还贴着底边。
fn attends(at: POINT, monitor: &Monitor, plate: RECT) -> bool {
    let RECT {
        left,
        right,
        bottom,
        ..
    } = monitor.bounds;
    let on_screen = (left..right).contains(&at.x) && at.y < bottom;
    let on_plate = (plate.left..plate.right).contains(&at.x) && at.y >= plate.top;
    on_screen && (on_plate || at.y >= bottom - edge::THICKNESS)
}

/// 图标层横贯工作区，底边就是工作区的底边，dock 在里面往上 `gap`；玻璃窗口由它推算。
fn window_frame(monitor: &Monitor, config: &Config) -> Frame {
    let metrics = dock::metrics(config);
    let bottom = monitor.work.bottom - (config.dock.gap * monitor.scale).round() as i32;
    let above = |height: f32| bottom - (height * monitor.scale).round() as i32;
    let icons = RECT {
        top: above(metrics.surface_height()),
        ..monitor.work
    };
    Frame::new(icons, above(metrics.bar_height()), monitor.scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 鼠标还在不在() {
        let monitor = Monitor {
            handle: 1,
            bounds: RECT {
                left: -2560,
                top: -240,
                right: 0,
                bottom: 1360,
            },
            work: RECT::default(),
            scale: 1.25,
            primary: false,
        };
        let plate = RECT {
            left: -1700,
            top: 1272,
            right: -850,
            bottom: 1350,
        };
        let at = |x, y| attends(POINT { x, y }, &monitor, plate);
        assert!(at(-1000, 1300));
        // 底板下面的空隙，和整条底边
        assert!(at(-1000, 1355) && at(-2560, 1359) && at(-1, 1358));
        assert!(!at(-1000, 1271) && !at(-800, 1300) && !at(-2000, 1357));
        // 别的屏幕
        assert!(!at(0, 1359) && !at(-1000, 1360));
        // 底板还没摆过
        assert!(!attends(
            POINT { x: -1000, y: 900 },
            &monitor,
            RECT::default()
        ));
    }
}
