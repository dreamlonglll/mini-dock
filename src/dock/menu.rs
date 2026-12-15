//! dock 的右键菜单，画在单独的弹出窗口里，从点击的地方长出来。
//!
//! 选中、点别处、Esc 和切到别的窗口都立即生效，窗口只是留着淡出。键盘选择直接跳过去，不做动画。

use std::time::Instant;

use anyhow::{Context as _, Result};
use flume::Sender;
use gpui::{
    AppContext as _, AsyncApp, BoxShadow, Context, FocusHandle, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement as _, Pixels, Point, Render, Role, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, WindowAppearance, WindowHandle, canvas, div, point,
    prelude::FluentBuilder as _, px,
};
use windows::Win32::Foundation::{POINT, RECT};

use super::{paint::Palette, tail::Touch};
use crate::{
    motion::{self, Spring, Tick},
    win::{monitor::Monitor, popup::Popup, shell::Event, surface},
};

const ITEMS: [(Item, &str); 2] = [(Item::Settings, "设置…"), (Item::Quit, "退出 mini-dock")];

const WIDTH: f32 = 168.0;
const ROW: f32 = 32.0;
/// 两项之间的空隙，分隔线画在正中
const DIVIDER: f32 = 9.0;
const PADDING: f32 = 5.0;
const HEIGHT: f32 = PADDING * 2.0 + (ROW + DIVIDER) * ITEMS.len() as f32 - DIVIDER;
const FONT: f32 = 13.0;
/// 窗口比菜单大一圈，放得下投影
const MARGIN: f32 = 20.0;
/// 刚冒出来和快要消失时的大小
const SMALL: f32 = 0.9;
/// 按着右键打开菜单后，移动超过这么多像素再松开才算选中，否则就是普通的一次点击
const TRAVEL: f64 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    Settings,
    Quit,
}

pub struct MenuView {
    events: Sender<Event>,
    /// 在哪块屏幕上打开的（HMONITOR）
    monitor: isize,
    popup: Option<Popup>,
    /// 菜单左上角和点击的地方，在窗口里的位置
    corner: Point<Pixels>,
    origin: Point<Pixels>,
    plays: bool,
    speed: f32,
    /// 1 完全展开，0 看不见
    shown: Spring,
    rows: [Touch; ITEMS.len()],
    selected: Option<usize>,
    /// 在菜单里按着鼠标
    pressed: bool,
    /// 现在松开鼠标算不算选中
    armed: bool,
    last_frame: Option<Instant>,
    focus: FocusHandle,
    _activation: Subscription,
}

/// 在光标 `at` 处（屏幕上的物理像素）弹出菜单。`after` 是被它顶替的菜单。不能在 gpui 的 update 里调用。
pub fn open(
    at: POINT,
    monitor: &Monitor,
    plays: bool,
    speed: f32,
    after: Option<Popup>,
    events: Sender<Event>,
    cx: &AsyncApp,
) -> Result<WindowHandle<MenuView>> {
    let Place { frame, panel } = Place::new(at, monitor);
    let local = |x: i32, y: i32| {
        let logical = |v: i32| px(v as f32 / monitor.scale);
        point(logical(x - frame.left), logical(y - frame.top))
    };
    // 靠边时菜单会挪开，光标可能落在它外面
    let origin = local(
        at.x.clamp(panel.left, panel.right),
        at.y.clamp(panel.top, panel.bottom),
    );
    let (corner, monitor) = (local(panel.left, panel.top), monitor.handle);
    let window = cx.open_window(surface::window_options(), move |window, cx| {
        cx.new(|cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            let activation =
                cx.observe_window_activation(window, |menu: &mut MenuView, window, cx| {
                    if !window.is_window_active() {
                        menu.close(cx);
                    }
                });
            // Alt+F4 和别的关法一样，也要把前台还回去
            let menu = cx.weak_entity();
            window.on_window_should_close(cx, move |_, cx| {
                menu.update(cx, |menu, cx| menu.close(cx)).is_err()
            });
            let mut shown = Spring::at(0.0);
            shown.set_target(1.0);
            MenuView {
                events,
                monitor,
                popup: None,
                corner,
                origin,
                plays,
                speed,
                shown,
                rows: std::array::from_fn(|_| Touch::new()),
                selected: None,
                pressed: false,
                armed: false,
                last_frame: None,
                focus,
                _activation: activation,
            }
        })
    })?;
    // 创建窗口时已经画过一帧，出现的动画从现在算起
    let hwnd = cx.update(|cx| {
        window.update(cx, |menu, window, cx| {
            menu.shown.jump(0.0);
            menu.last_frame = None;
            cx.notify();
            surface::hwnd(window)
        })
    })?;
    let popup = Popup::show(hwnd.context("取不到窗口句柄")?, frame, panel, after);
    cx.update(|cx| {
        window.update(cx, |menu, window, _| match &popup {
            Ok(popup) => menu.popup = Some(*popup),
            Err(_) => window.remove_window(),
        })
    })?;
    popup?;
    Ok(window)
}

impl MenuView {
    pub fn is_open(&self) -> bool {
        self.shown.target() == 1.0
    }

    /// 不再响应操作，开始淡出。返回的窗口要由调用方在 gpui 的 update 之外交还前台。
    pub fn fold(&mut self, cx: &mut Context<Self>) -> Option<Popup> {
        if self.is_open() {
            self.shown.set_target(0.0);
            // 主循环退出后没人收，忽略
            let _ = self.events.send(Event::MenuClosed);
            cx.notify();
        }
        self.popup.take()
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Some(popup) = self.fold(cx) {
            cx.spawn(async move |_, _| popup.dismiss()).detach();
        }
    }

    fn choose(&mut self, index: usize, cx: &mut Context<Self>) {
        self.close(cx);
        let _ = self.events.send(match ITEMS[index].0 {
            Item::Settings => Event::OpenSettings(self.monitor),
            Item::Quit => Event::Quit,
        });
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_open() {
            self.point_at(event.position);
            cx.notify();
        }
    }

    fn point_at(&mut self, position: Point<Pixels>) {
        self.selected = row_at(position - self.corner);
        self.armed |= (position - self.origin).magnitude() > TRAVEL;
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_open() {
            return;
        }
        if !inside(event.position - self.corner) {
            return self.close(cx);
        }
        self.point_at(event.position);
        (self.pressed, self.armed) = (true, true);
        cx.notify();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.pressed = false;
        cx.notify();
        let selects = matches!(event.button, MouseButton::Left | MouseButton::Right);
        if !(self.is_open() && self.armed && selects) {
            return;
        }
        // 没落在哪一项上就接着开着，等下一次点击
        if let Some(index) = row_at(event.position - self.corner) {
            self.choose(index, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_open() {
            return;
        }
        match event.keystroke.key.as_str() {
            "down" => self.step(1),
            "up" => self.step(-1),
            "enter" => {
                if let Some(index) = self.selected {
                    self.choose(index, cx);
                }
            }
            "escape" => self.close(cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// 选下一项（1）或上一项（-1）。按键很密，底色直接跳过去。
    fn step(&mut self, by: isize) {
        let index = neighbor(self.selected, by);
        self.selected = Some(index);
        for (row, touch) in self.rows.iter_mut().enumerate() {
            touch.hover.jump(if row == index { 1.0 } else { 0.0 });
        }
    }

    /// 推进所有动画，返回是否还需要下一帧。
    fn advance(&mut self) -> bool {
        let now = Instant::now();
        let tick = Tick::after(
            self.last_frame.map(|last| now - last),
            self.speed,
            self.plays,
        );
        let token = if self.is_open() {
            motion::MENU_IN
        } else {
            motion::MENU_OUT
        };
        let mut moving = self.shown.tick(token, 0.01, tick);
        for (row, touch) in self.rows.iter_mut().enumerate() {
            moving |= touch.tick(self.selected == Some(row), self.pressed, tick);
        }
        self.last_frame = moving.then_some(now);
        moving
    }
}

impl Render for MenuView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.advance() {
            window.request_animation_frame();
        } else if !self.is_open() {
            window.remove_window();
        }
        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let sheet = Palette::new(dark).sheet();

        let shown = self.shown.value();
        let scale = SMALL + (1.0 - SMALL) * shown;
        // 点击的地方不动，其余的朝它缩
        let corner = self.origin + (self.corner - self.origin) * scale;
        let size = |v: f32| px(v * scale);
        let rows = ITEMS.iter().enumerate().map(|(index, (_, label))| {
            div()
                .id(index)
                .role(Role::MenuItem)
                .aria_label(*label)
                .when(self.selected == Some(index), |row| {
                    row.aria_active_descendant()
                })
                .absolute()
                .left(size(PADDING))
                .right(size(PADDING))
                .top(size(row_top(index)))
                .h(size(ROW))
                .px(size(12.0))
                .flex()
                .items_center()
                .rounded(size(5.0))
                .bg(sheet.ink.opacity(self.rows[index].tint()))
                .child(*label)
        });
        let dividers = (1..ITEMS.len()).map(|index| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(size(row_top(index) - DIVIDER * 0.5) - px(0.5))
                .h(px(1.0))
                .bg(sheet.edge)
        });
        let panel = div()
            .id("menu")
            .role(Role::Menu)
            .absolute()
            .left(corner.x)
            .top(corner.y)
            .w(size(WIDTH))
            .h(size(HEIGHT))
            .rounded(size(8.0))
            .bg(sheet.paper)
            .shadow(vec![
                BoxShadow {
                    color: sheet.edge,
                    offset: Point::default(),
                    blur_radius: px(0.0),
                    spread_radius: px(1.0),
                    inset: false,
                },
                BoxShadow {
                    color: sheet.shade,
                    offset: point(px(0.0), px(3.0)),
                    blur_radius: px(6.0),
                    spread_radius: px(0.0),
                    inset: false,
                },
            ])
            .opacity(shown)
            .text_size(size(FONT))
            .text_color(sheet.ink)
            .children(dividers)
            .children(rows);

        let moved = cx.listener(Self::mouse_moved);
        let pressed = cx.listener(Self::mouse_down);
        let released = cx.listener(Self::mouse_up);
        div()
            .id("root")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, (), window, _| {
                        // 按着右键拖进来时鼠标由窗口捕获，元素自己的监听收不到外面的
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
                .absolute()
                .size_full(),
            )
            .child(panel)
    }
}

/// 到头就绕回来。还没有选中时，往下是第一项，往上是最后一项。
fn neighbor(selected: Option<usize>, by: isize) -> usize {
    let from = selected.map_or(if by > 0 { -1 } else { 0 }, |index| index as isize);
    (from + by).rem_euclid(ITEMS.len() as isize) as usize
}

fn row_top(index: usize) -> f32 {
    PADDING + (ROW + DIVIDER) * index as f32
}

/// `at` 以菜单左上角为原点。
fn inside(at: Point<Pixels>) -> bool {
    (0.0..WIDTH).contains(&f32::from(at.x)) && (0.0..HEIGHT).contains(&f32::from(at.y))
}

/// 指针在哪一项上。按完全展开后的位置算，长出来的途中也点得准。
fn row_at(at: Point<Pixels>) -> Option<usize> {
    let over = |index: &usize| {
        let top = row_top(*index);
        (top..top + ROW).contains(&f32::from(at.y))
    };
    inside(at).then(|| (0..ITEMS.len()).find(over)).flatten()
}

/// 菜单在屏幕上的位置，物理像素。
#[derive(Debug, PartialEq)]
struct Place {
    /// 整个窗口，包括投影
    frame: RECT,
    /// 菜单本身
    panel: RECT,
}

impl Place {
    /// 左右以光标居中，底边贴着光标，放不下时往里挪。
    fn new(at: POINT, monitor: &Monitor) -> Self {
        let Monitor { bounds, work, .. } = *monitor;
        let physical = |v: f32| (v * monitor.scale).round() as i32;
        let (width, height) = (physical(WIDTH), physical(HEIGHT));
        let left = (at.x - width / 2).min(work.right - width).max(work.left);
        let top = (at.y - height).min(work.bottom - height).max(work.top);
        let panel = RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        };
        let margin = physical(MARGIN);
        // 投影也不画到隔壁屏幕上
        let frame = RECT {
            left: (left - margin).max(bounds.left),
            top: (top - margin).max(bounds.top),
            right: (panel.right + margin).min(bounds.right),
            bottom: (panel.bottom + margin).min(bounds.bottom),
        };
        Self { frame, panel }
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

    const MONITOR: Monitor = Monitor {
        handle: 0,
        bounds: rect(-2560, -240, 0, 1200),
        work: rect(-2560, -240, 0, 1140),
        scale: 1.25,
        primary: false,
    };

    #[test]
    fn 菜单底边贴着光标且左右居中() {
        let Place { frame, panel } = Place::new(POINT { x: -1000, y: 1100 }, &MONITOR);
        assert_eq!(panel, rect(-1105, 996, -895, 1100));
        assert_eq!(frame, rect(-1130, 971, -870, 1125));
    }

    #[test]
    fn 菜单和投影都不出屏幕() {
        for (x, y) in [(-2560, 1139), (-1, 1139), (-2560, -240), (-1, -240)] {
            let Place { frame, panel } = Place::new(POINT { x, y }, &MONITOR);
            let Monitor { bounds, work, .. } = MONITOR;
            assert!(panel.left >= work.left && panel.right <= work.right);
            assert!(panel.top >= work.top && panel.bottom <= work.bottom);
            assert!(frame.left >= bounds.left && frame.right <= bounds.right);
            assert!(frame.top >= bounds.top && frame.bottom <= bounds.bottom);
            assert_eq!(
                (panel.right - panel.left, panel.bottom - panel.top),
                (210, 104)
            );
        }
    }

    #[test]
    fn 上下键绕着走() {
        let last = ITEMS.len() - 1;
        assert_eq!(neighbor(None, 1), 0);
        assert_eq!(neighbor(None, -1), last);
        assert_eq!(neighbor(Some(0), 1), 1);
        assert_eq!(neighbor(Some(last), 1), 0);
        assert_eq!(neighbor(Some(0), -1), last);
    }

    #[test]
    fn 指到哪一项() {
        let at = |y: f32| row_at(point(px(WIDTH * 0.5), px(y)));
        assert_eq!(at(PADDING - 1.0), None);
        assert_eq!(at(PADDING + 1.0), Some(0));
        assert_eq!(at(PADDING + ROW + 1.0), None);
        assert_eq!(at(HEIGHT - PADDING - 1.0), Some(1));
        assert_eq!(at(HEIGHT - PADDING + 1.0), None);
        assert_eq!(row_at(point(px(-1.0), px(PADDING + 1.0))), None);
    }
}
