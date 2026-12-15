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
use gpui::{
    AppContext as _, AsyncApp, QuitMode, WindowBackgroundAppearance, WindowHandle, WindowKind,
    WindowOptions,
};
use windows::Win32::Foundation::RECT;

use config::{Config, Monitors};
use dock::DockView;
use order::Order;
use settings::SettingsView;
use win::{
    monitor::{self, Monitor},
    shell::{self, Event, Shell},
    surface::{self, Frame, Layers, LayersHandle},
    system::{Status, System},
    taskbar::{Taskbar, guard},
    tray::{Marks, Tray, TrayIcon},
};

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
                    taskbar,
                    config,
                    config_path,
                    revision: 0,
                    saved: 0,
                    events,
                    order,
                    apps: Vec::new(),
                    foreground: 0,
                    tray_icons: Vec::new(),
                    marks: Marks::new(),
                    status: Status::default(),
                    start_menu: false,
                    fullscreen: Vec::new(),
                    open: Vec::new(),
                    settings: None,
                };
                docks.rebuild(cx);
                // 任务栏让出地方如果正好赶在窗口建好之前，窗口收不到通知，所以建好后再核对一次
                let _ = docks.events.send(Event::Relayout);
                docks.run(inbox, cx).await;
                docks.save();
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
    taskbar: Taskbar,
    config: Config,
    config_path: PathBuf,
    /// 配置每改一次加一，`saved` 是已经落盘的那一版
    revision: u32,
    saved: u32,
    events: Sender<Event>,
    order: Order,
    /// 按 `order` 排好的
    apps: Vec<shell::App>,
    foreground: isize,
    tray_icons: Vec<TrayIcon>,
    marks: Marks,
    status: Status,
    start_menu: bool,
    fullscreen: Vec<isize>,
    open: Vec<(Monitor, WindowHandle<DockView>)>,
    settings: Option<WindowHandle<gpui::component::Root>>,
}

impl Docks {
    async fn run(&mut self, inbox: Receiver<Event>, cx: &AsyncApp) {
        while let Ok(event) = inbox.recv_async().await {
            match event {
                Event::Apps(apps) => {
                    self.apps = apps;
                    self.show_apps(cx);
                }
                Event::Reordered { apps, moved } => {
                    self.order.record(&apps, &moved);
                    self.show_apps(cx);
                }
                Event::Foreground(window) => {
                    self.foreground = window;
                    self.each(cx, |view, docks, cx| {
                        view.set_foreground(docks.foreground, cx);
                    });
                }
                Event::Fullscreen(monitors) => {
                    self.fullscreen = monitors;
                    self.update_visibility(cx);
                }
                Event::Tray(icons) => {
                    self.tray_icons = icons;
                    self.each(cx, |view, docks, cx| view.set_tray(&docks.tray_icons, cx));
                }
                Event::Marks(marks) => {
                    self.marks = marks;
                    self.each(cx, |view, docks, cx| view.set_marks(&docks.marks, cx));
                }
                Event::Status(status) => {
                    self.status = status;
                    self.each(cx, |view, docks, cx| view.set_status(&docks.status, cx));
                }
                Event::StartMenu(open) => {
                    self.start_menu = open;
                    self.each(cx, |view, docks, cx| {
                        view.set_start_menu(docks.start_menu, cx);
                    });
                }
                Event::Redraw => self.each(cx, |_, _, cx| cx.notify()),
                Event::Relayout => {
                    // 一次改动会从每块底板各来一份通知，等系统摆完再处理，并去掉多余的
                    cx.background_executor()
                        .timer(Duration::from_millis(300))
                        .await;
                    if self.wanted_monitors() != self.monitors() {
                        self.rebuild(cx);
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
            for (monitor, layers) in self.layers(cx) {
                layers.set_frame(window_frame(&monitor, &self.config));
            }
            self.refresh_docks(cx);
        }

        // 停手一会儿再落盘和重取图标
        self.revision += 1;
        let (revision, events) = (self.revision, self.events.clone());
        let pause = cx.background_executor().timer(Duration::from_millis(300));
        cx.background_executor()
            .spawn(async move {
                pause.await;
                let _ = events.send(Event::Settled(revision));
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

    fn show_apps(&mut self, cx: &AsyncApp) {
        self.order.arrange(&mut self.apps);
        self.each(cx, |view, docks, cx| view.set_apps(&docks.apps, cx));
    }

    fn each(&self, cx: &AsyncApp, f: impl Fn(&mut DockView, &Self, &mut gpui::Context<DockView>)) {
        cx.update(|cx| {
            for (_, window) in &self.open {
                if let Err(error) = window.update(cx, |view, _, cx| f(view, self, cx)) {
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

    fn rebuild(&mut self, cx: &AsyncApp) {
        self.close(cx);
        let plays = self.plays(cx);
        for monitor in self.wanted_monitors() {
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
        self.update_visibility(cx);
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
        let options = WindowOptions {
            titlebar: None,
            focus: false,
            // 显示之前要先改样式和位置，由 Layers 负责显示
            show: false,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            // dock 从不激活，默认的失焦限帧会把动画压到 30fps
            inactive_frame_interval: None,
            ..Default::default()
        };
        let window = cx.open_window(options, move |_, cx| cx.new(|_| view))?;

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

    fn update_visibility(&self, cx: &AsyncApp) {
        for (monitor, layers) in self.layers(cx) {
            layers.set_visible(!self.fullscreen.contains(&monitor.handle));
        }
    }
}

/// 图标层横贯工作区，底边离工作区底部 `gap`；玻璃窗口由它推算。
fn window_frame(monitor: &Monitor, config: &Config) -> Frame {
    let metrics = dock::metrics(config);
    let bottom = monitor.work.bottom - (config.dock.gap * monitor.scale).round() as i32;
    let above = |height: f32| bottom - (height * monitor.scale).round() as i32;
    let icons = RECT {
        left: monitor.work.left,
        right: monitor.work.right,
        top: above(metrics.surface_height()),
        bottom,
    };
    let bar = above(metrics.bar_height());
    Frame::new(icons, bar, monitor.work, monitor.scale)
}
