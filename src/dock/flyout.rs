//! 从 dock 上弹出来的窗口共同的部分：右键菜单和窗口预览。
//!
//! 点出来的占着前台，点别处、Esc 和切到别的窗口都立即生效，窗口只是留着淡出。鼠标停在图标上弹出来的不动前台，由主循环
//! 看着鼠标，走开了就收；这时再点一下图标，就当作是点出来的。

use std::time::Instant;

use anyhow::{Context as _, Result};
use flume::Sender;
use gpui::{
    AsyncApp, BoxShadow, Canvas, Context, FocusHandle, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, Subscription, Window, WindowAppearance, WindowHandle,
    canvas, point, px,
};
use windows::Win32::Foundation::{HWND, RECT};

use super::{
    menu::MenuView,
    paint::{Palette, Sheet},
    preview::PreviewView,
};
use crate::{
    motion::{self, Spring, Tick},
    win::{monitor::Monitor, popup::Popup, shell::Event, surface},
};

/// 窗口比面板大一圈，放得下投影
const MARGIN: f32 = 20.0;
/// 刚冒出来和快要消失时的大小
const SMALL: f32 = 0.9;

/// 弹在哪里，怎么弹。
pub struct Host<'a> {
    pub monitor: &'a Monitor,
    pub plays: bool,
    pub speed: f32,
    /// 被它顶替的那一个
    pub after: Option<Popup>,
    /// 鼠标停在图标上弹出来的，不动前台
    pub quiet: bool,
    /// 一出来就在原位，不放动画：接连看几个应用时，每次都重放只会碍事
    pub settled: bool,
    pub events: Sender<Event>,
}

/// 两种窗口都有的状态。
pub struct Core {
    pub events: Sender<Event>,
    pub focus: FocusHandle,
    /// 面板左上角，和它从哪里长出来，在窗口里的位置
    corner: Point<Pixels>,
    origin: Point<Pixels>,
    popup: Option<Popup>,
    plays: bool,
    speed: f32,
    /// 1 完全展开，0 看不见
    shown: Spring,
    last_frame: Option<Instant>,
    /// 从它上面又弹出了菜单，这期间前台在菜单那里，不能因此收起来
    pub pinned: bool,
    /// 没占着前台，见 [`Host::quiet`]
    pub quiet: bool,
    _activation: Subscription,
}

impl Core {
    /// `origin` 是面板从屏幕上的哪里长出来（物理像素）。
    pub fn new<V: Flyout>(
        place: &Place,
        origin: (i32, i32),
        host: &Host,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let activation = cx.observe_window_activation(window, |view: &mut V, window, cx| {
            let core = view.core();
            if !window.is_window_active() && !core.pinned && !core.quiet {
                view.close(cx);
            }
        });
        // Alt+F4 和别的关法一样，也要把前台还回去
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            view.update(cx, |view, cx| view.close(cx)).is_err()
        });
        let Place { frame, panel } = place;
        let local = |x: i32, y: i32| {
            let logical = |v: i32| px(v as f32 / host.monitor.scale);
            point(logical(x - frame.left), logical(y - frame.top))
        };
        let mut shown = Spring::at(if host.settled { 1.0 } else { 0.0 });
        shown.set_target(1.0);
        Self {
            events: host.events.clone(),
            focus,
            corner: local(panel.left, panel.top),
            origin: local(origin.0, origin.1),
            popup: None,
            plays: host.plays,
            speed: host.speed,
            shown,
            last_frame: None,
            pinned: false,
            quiet: host.quiet,
            _activation: activation,
        }
    }

    pub fn is_open(&self) -> bool {
        self.shown.target() == 1.0
    }

    /// 窗口里的 `position` 离面板左上角多远，按完全展开后的位置算：长出来的途中也点得准。
    pub fn within(&self, position: Point<Pixels>) -> Point<Pixels> {
        position - self.corner
    }

    /// 窗口里的 `position` 离长出来的地方多远。
    pub fn travel(&self, position: Point<Pixels>) -> f64 {
        (position - self.origin).magnitude()
    }

    /// 推进展开和收起。返回还在不在动，以及这一帧别的动画该走多少。
    pub fn advance(&mut self) -> (bool, Tick) {
        let now = Instant::now();
        let elapsed = self.last_frame.map(|last| now - last);
        let tick = Tick::after(elapsed, self.speed, self.plays);
        self.last_frame = Some(now);
        let token = if self.is_open() {
            motion::MENU_IN
        } else {
            motion::MENU_OUT
        };
        (self.shown.tick(token, 0.01, tick), tick)
    }

    /// 按 `moving` 决定要不要下一帧。收完了就关掉窗口，返回真。
    pub fn proceed(&mut self, moving: bool, window: &mut Window) -> bool {
        if moving {
            window.request_animation_frame();
            return false;
        }
        // 停下来之后再动，不能把中间这一段也算进去
        self.last_frame = None;
        if !self.is_open() {
            window.remove_window();
        }
        !self.is_open()
    }

    pub fn pose(&self) -> Pose {
        let alpha = self.shown.value();
        Pose {
            corner: self.corner,
            origin: self.origin,
            scale: SMALL + (1.0 - SMALL) * alpha,
            alpha,
        }
    }
}

/// 这一帧面板画成什么样。
#[derive(Clone, Copy)]
pub struct Pose {
    corner: Point<Pixels>,
    origin: Point<Pixels>,
    pub scale: f32,
    pub alpha: f32,
}

impl Pose {
    /// 面板里的一点 `at`（以左上角为原点）现在画在窗口的哪里：长出来的地方不动，其余的朝它缩。
    pub fn at(&self, at: Point<Pixels>) -> Point<Pixels> {
        self.origin + (self.corner + at - self.origin) * self.scale
    }

    pub fn size(&self, length: f32) -> Pixels {
        px(length * self.scale)
    }
}

pub trait Flyout: Render + Sized {
    fn core(&self) -> &Core;
    fn core_mut(&mut self) -> &mut Core;

    /// 刚开始淡出。
    fn folded(&mut self) {}

    /// 不再响应操作，开始淡出。返回的窗口要由调用方在 gpui 的 update 之外交还前台。
    fn fold(&mut self, cx: &mut Context<Self>) -> Option<Popup> {
        let core = self.core_mut();
        if core.is_open() {
            core.shown.set_target(0.0);
            // 主循环退出后没人收，忽略
            let _ = core.events.send(Event::FlyoutClosed);
            self.folded();
            cx.notify();
        }
        self.core_mut().popup.take()
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Some(popup) = self.fold(cx) {
            cx.spawn(async move |_, _| popup.dismiss()).detach();
        }
    }
}

/// 让刚建好的窗口出现在 `place`。不能在 gpui 的 update 里调用。
pub fn show<V: Flyout>(
    window: &WindowHandle<V>,
    place: &Place,
    after: Option<Popup>,
    cx: &AsyncApp,
) -> Result<HWND> {
    let (hwnd, quiet) = cx.update(|cx| {
        window.update(cx, |view, window, cx| {
            let core = view.core_mut();
            // 创建窗口时已经画过一帧，出现的动画从现在算起。一开始就在原位的没有动画
            if core.shown.value() < 1.0 {
                core.shown.jump(0.0);
            }
            core.last_frame = None;
            cx.notify();
            (surface::hwnd(window), core.quiet)
        })
    })?;
    let hwnd = hwnd.context("取不到窗口句柄")?;
    let popup = Popup::show(hwnd, place.frame, place.panel, after, quiet);
    cx.update(|cx| {
        window.update(cx, |view, window, _| match &popup {
            Ok(popup) => view.core_mut().popup = Some(*popup),
            Err(_) => window.remove_window(),
        })
    })?;
    popup?;
    Ok(hwnd)
}

/// 鼠标停在图标上弹出来的，从此当作点出来的：拿到前台，鼠标走开也不收。不能在 gpui 的 update 里调用。
pub fn promote<V: Flyout>(window: &WindowHandle<V>, cx: &AsyncApp) -> Result<()> {
    let popup = cx.update(|cx| window.read(cx).map(|view| view.core().popup))?;
    let mut popup = popup.context("已经收起来了")?;
    popup.take_foreground();
    cx.update(|cx| {
        window.update(cx, |view, _, _| {
            let core = view.core_mut();
            core.quiet = false;
            // 拿前台的途中可能正好收起来了
            if let Some(old) = &mut core.popup {
                *old = popup;
            }
        })
    })
}

/// 弹出来的是哪一种。可能已经关了。
pub enum Opened {
    Menu(WindowHandle<MenuView>),
    Preview(WindowHandle<PreviewView>),
}

impl Opened {
    pub fn is_open(&self, cx: &AsyncApp) -> bool {
        fn check<V: Flyout>(window: &WindowHandle<V>, cx: &AsyncApp) -> bool {
            cx.update(|cx| window.read(cx).is_ok_and(|view| view.core().is_open()))
        }
        match self {
            Self::Menu(window) => check(window, cx),
            Self::Preview(window) => check(window, cx),
        }
    }

    /// 见 [`Flyout::fold`]。
    pub fn fold(&self, cx: &AsyncApp) -> Option<Popup> {
        fn fold<V: Flyout>(window: &WindowHandle<V>, cx: &AsyncApp) -> Option<Popup> {
            // 淡出完的窗口已经没了，更新会失败
            let folded = cx.update(|cx| window.update(cx, |view, _, cx| view.fold(cx)));
            folded.ok()?
        }
        match self {
            Self::Menu(window) => fold(window, cx),
            Self::Preview(window) => fold(window, cx),
        }
    }
}

/// 在屏幕上的位置，物理像素。
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    /// 整个窗口，包括投影
    pub frame: RECT,
    pub panel: RECT,
}

impl Place {
    pub fn new(panel: RECT, monitor: &Monitor) -> Self {
        let bounds = monitor.bounds;
        let margin = (MARGIN * monitor.scale).round() as i32;
        // 投影也不画到隔壁屏幕上
        let frame = RECT {
            left: (panel.left - margin).max(bounds.left),
            top: (panel.top - margin).max(bounds.top),
            right: (panel.right + margin).min(bounds.right),
            bottom: (panel.bottom + margin).min(bounds.bottom),
        };
        Self { frame, panel }
    }
}

/// 面板四周的细边和投影。
pub fn shadow(sheet: &Sheet) -> Vec<BoxShadow> {
    let layer = |color, down: f32, blur: f32, spread: f32| BoxShadow {
        color,
        offset: point(px(0.0), px(down)),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset: false,
    };
    vec![
        layer(sheet.edge, 0.0, 0.0, 1.0),
        layer(sheet.shade, 3.0, 6.0, 0.0),
    ]
}

pub fn palette(window: &Window) -> Palette {
    Palette::new(matches!(
        window.appearance(),
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    ))
}

type Handler<E, V> = fn(&mut V, &E, &mut Window, &mut Context<V>);

/// 铺满窗口、只管收鼠标的一层。鼠标由窗口捕获时，元素自己的监听收不到外面的，所以直接挂在窗口上。
pub fn mouse<V: Flyout>(
    moved: Handler<MouseMoveEvent, V>,
    pressed: Handler<MouseDownEvent, V>,
    released: Handler<MouseUpEvent, V>,
    cx: &mut Context<V>,
) -> Canvas<()> {
    let moved = cx.listener(moved);
    let pressed = cx.listener(pressed);
    let released = cx.listener(released);
    canvas(
        |_, _, _| {},
        move |_, (), window, _| {
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase.capture() {
                    moved(event, window, cx);
                }
            });
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase.capture() {
                    pressed(event, window, cx);
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase.capture() {
                    released(event, window, cx);
                }
            });
        },
    )
}
