//! dock 的右键菜单，画在单独的弹出窗口里，从点击的地方长出来。
//!
//! 键盘选择直接跳过去，不做动画。怎么弹出来、怎么收起见 [`super::flyout`]。

use anyhow::Result;
use gpui::{
    AppContext as _, AsyncApp, Context, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point,
    Render, Role, StatefulInteractiveElement as _, Styled as _, Window, WindowHandle, div,
    prelude::FluentBuilder as _, px,
};
use windows::Win32::Foundation::{POINT, RECT};

use super::{
    flyout::{self, Core, Flyout, Host, Place},
    tail::Touch,
};
use crate::win::{monitor::Monitor, shell::Event, surface};

const ITEMS: [(Item, &str); 2] = [(Item::Settings, "设置…"), (Item::Quit, "退出 mini-dock")];

const WIDTH: f32 = 168.0;
const ROW: f32 = 32.0;
/// 两项之间的空隙，分隔线画在正中
const DIVIDER: f32 = 9.0;
const PADDING: f32 = 5.0;
const HEIGHT: f32 = PADDING * 2.0 + (ROW + DIVIDER) * ITEMS.len() as f32 - DIVIDER;
const FONT: f32 = 13.0;
/// 按着右键打开菜单后，移动超过这么多像素再松开才算选中，否则就是普通的一次点击
const TRAVEL: f64 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    Settings,
    Quit,
}

pub struct MenuView {
    core: Core,
    /// 在哪块屏幕上打开的（HMONITOR）
    monitor: isize,
    rows: [Touch; ITEMS.len()],
    selected: Option<usize>,
    /// 在菜单里按着鼠标
    pressed: bool,
    /// 现在松开鼠标算不算选中
    armed: bool,
}

/// 在光标 `at` 处（屏幕上的物理像素）弹出菜单。不能在 gpui 的 update 里调用。
pub fn open(at: POINT, host: Host, cx: &AsyncApp) -> Result<WindowHandle<MenuView>> {
    let place = place(at, host.monitor);
    // 靠边时菜单会挪开，光标可能落在它外面
    let panel = place.panel;
    let origin = (
        at.x.clamp(panel.left, panel.right),
        at.y.clamp(panel.top, panel.bottom),
    );
    let window = cx.open_window(surface::window_options(), |window, cx| {
        cx.new(|cx| MenuView {
            core: Core::new(&place, origin, &host, window, cx),
            monitor: host.monitor.handle,
            rows: std::array::from_fn(|_| Touch::new()),
            selected: None,
            pressed: false,
            armed: false,
        })
    })?;
    flyout::show(&window, &place, host.after, cx)?;
    Ok(window)
}

impl Flyout for MenuView {
    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }
}

impl MenuView {
    fn choose(&mut self, index: usize, cx: &mut Context<Self>) {
        self.close(cx);
        let _ = self.core.events.send(match ITEMS[index].0 {
            Item::Settings => Event::OpenSettings(self.monitor),
            Item::Quit => Event::Quit,
        });
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.core.is_open() {
            self.point_at(event.position);
            cx.notify();
        }
    }

    fn point_at(&mut self, position: Point<Pixels>) {
        self.selected = row_at(self.core.within(position));
        self.armed |= self.core.travel(position) > TRAVEL;
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.core.is_open() {
            return;
        }
        if !inside(self.core.within(event.position)) {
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
        if !(self.core.is_open() && self.armed && selects) {
            return;
        }
        // 没落在哪一项上就接着开着，等下一次点击
        if let Some(index) = row_at(self.core.within(event.position)) {
            self.choose(index, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.core.is_open() {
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
        let (mut moving, tick) = self.core.advance();
        for (row, touch) in self.rows.iter_mut().enumerate() {
            moving |= touch.tick(self.selected == Some(row), self.pressed, tick);
        }
        moving
    }
}

impl Render for MenuView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let moving = self.advance();
        self.core.proceed(moving, window);
        let sheet = flyout::palette(window).sheet();
        let pose = self.core.pose();
        let corner = pose.at(Point::default());
        let size = |v: f32| pose.size(v);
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
            .shadow(flyout::shadow(&sheet))
            .opacity(pose.alpha)
            .text_size(size(FONT))
            .text_color(sheet.ink)
            .children(dividers)
            .children(rows);

        let mouse = flyout::mouse(Self::mouse_moved, Self::mouse_down, Self::mouse_up, cx);
        div()
            .id("root")
            .track_focus(&self.core.focus)
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .child(mouse.absolute().size_full())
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

/// 左右以光标居中，底边贴着光标，放不下时往里挪。
fn place(at: POINT, monitor: &Monitor) -> Place {
    let work = monitor.work;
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
    Place::new(panel, monitor)
}

#[cfg(test)]
mod tests {
    use gpui::point;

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
        let Place { frame, panel } = place(POINT { x: -1000, y: 1100 }, &MONITOR);
        assert_eq!(panel, rect(-1105, 996, -895, 1100));
        assert_eq!(frame, rect(-1130, 971, -870, 1125));
    }

    #[test]
    fn 菜单和投影都不出屏幕() {
        for (x, y) in [(-2560, 1139), (-1, 1139), (-2560, -240), (-1, -240)] {
            let Place { frame, panel } = place(POINT { x, y }, &MONITOR);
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
