//! dock 和窗口预览的右键菜单，画在单独的弹出窗口里，从点击的地方长出来。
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
use crate::win::{
    monitor::Monitor,
    shell::{Action, Event},
    surface,
};

const WIDTH: f32 = 168.0;
const ROW: f32 = 32.0;
/// 两组之间的空隙，分隔线画在正中
const DIVIDER: f32 = 9.0;
const PADDING: f32 = 5.0;
const FONT: f32 = 13.0;
/// 按着右键打开菜单后，移动超过这么多像素再松开才算选中，否则就是普通的一次点击
const TRAVEL: f64 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Item {
    Settings,
    Quit,
    /// 对这个窗口做一个操作
    Act(isize, Action),
}

impl Item {
    /// dock 自己的菜单。
    pub const DOCK: [Self; 2] = [Self::Settings, Self::Quit];

    fn label(self) -> &'static str {
        match self {
            Self::Settings => "设置…",
            Self::Quit => "退出 mini-dock",
            Self::Act(_, Action::Restore) => "还原",
            Self::Act(_, Action::Minimize) => "最小化",
            Self::Act(_, Action::Maximize) => "最大化",
            Self::Act(_, Action::Close) => "关闭窗口",
        }
    }

    /// 和上面的项隔开：点错了代价最大的单独放。
    fn divided(self) -> bool {
        matches!(self, Self::Quit | Self::Act(_, Action::Close))
    }
}

pub struct MenuView {
    core: Core,
    /// 在哪块屏幕上打开的（HMONITOR）
    monitor: isize,
    list: List,
    rows: Vec<Touch>,
    selected: Option<usize>,
    /// 在菜单里按着鼠标
    pressed: bool,
    /// 现在松开鼠标算不算选中
    armed: bool,
}

/// 在光标 `at` 处（屏幕上的物理像素）弹出菜单。不能在 gpui 的 update 里调用。
pub fn open(
    at: POINT,
    items: &[Item],
    host: Host,
    cx: &AsyncApp,
) -> Result<WindowHandle<MenuView>> {
    let list = List::new(items);
    let place = place(at, list.height, host.monitor);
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
            rows: list.rows.iter().map(|_| Touch::new()).collect(),
            list,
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
        let _ = self.core.events.send(match self.list.rows[index].0 {
            Item::Settings => Event::OpenSettings(self.monitor),
            Item::Quit => Event::Quit,
            Item::Act(window, action) => Event::Act(window, action),
        });
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.core.is_open() {
            self.point_at(event.position);
            cx.notify();
        }
    }

    fn point_at(&mut self, position: Point<Pixels>) {
        self.selected = self.list.row_at(self.core.within(position));
        self.armed |= self.core.travel(position) > TRAVEL;
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.core.is_open() {
            return;
        }
        if !self.list.contains(self.core.within(event.position)) {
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
        if let Some(index) = self.list.row_at(self.core.within(event.position)) {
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
        let index = neighbor(self.rows.len(), self.selected, by);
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
        let rows = self.list.rows.iter().enumerate();
        let rows = rows.map(|(index, (item, top))| {
            div()
                .id(index)
                .role(Role::MenuItem)
                .aria_label(item.label())
                .when(self.selected == Some(index), |row| {
                    row.aria_active_descendant()
                })
                .absolute()
                .left(size(PADDING))
                .right(size(PADDING))
                .top(size(*top))
                .h(size(ROW))
                .px(size(12.0))
                .flex()
                .items_center()
                .rounded(size(5.0))
                .bg(sheet.ink.opacity(self.rows[index].tint()))
                .child(item.label())
        });
        let dividers = self.list.dividers().map(|middle| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(size(middle) - px(0.5))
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
            .h(size(self.list.height))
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
fn neighbor(count: usize, selected: Option<usize>, by: isize) -> usize {
    let from = selected.map_or(if by > 0 { -1 } else { 0 }, |index| index as isize);
    (from + by).rem_euclid(count as isize) as usize
}

/// 各项摆在哪里，以菜单左上角为原点。
struct List {
    /// 每一项和它的上沿
    rows: Vec<(Item, f32)>,
    height: f32,
}

impl List {
    fn new(items: &[Item]) -> Self {
        let mut bottom = PADDING;
        let rows = items.iter().enumerate().map(|(index, item)| {
            if index > 0 && item.divided() {
                bottom += DIVIDER;
            }
            let top = bottom;
            bottom += ROW;
            (*item, top)
        });
        let rows = rows.collect();
        Self {
            rows,
            height: bottom + PADDING,
        }
    }

    /// 各条分隔线的位置。
    fn dividers(&self) -> impl Iterator<Item = f32> {
        let rows = self.rows.iter().skip(1);
        rows.filter(|(item, _)| item.divided())
            .map(|(_, top)| top - DIVIDER * 0.5)
    }

    fn contains(&self, at: Point<Pixels>) -> bool {
        (0.0..WIDTH).contains(&f32::from(at.x)) && (0.0..self.height).contains(&f32::from(at.y))
    }

    fn row_at(&self, at: Point<Pixels>) -> Option<usize> {
        let over = |(_, top): &(Item, f32)| (*top..top + ROW).contains(&f32::from(at.y));
        let index = || self.rows.iter().position(over);
        self.contains(at).then(index).flatten()
    }
}

/// 左右以光标居中，底边贴着光标，放不下时往里挪。
fn place(at: POINT, height: f32, monitor: &Monitor) -> Place {
    let work = monitor.work;
    let physical = |v: f32| (v * monitor.scale).round() as i32;
    let (width, height) = (physical(WIDTH), physical(height));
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

    fn dock() -> List {
        List::new(&Item::DOCK)
    }

    #[test]
    fn 菜单底边贴着光标且左右居中() {
        let at = POINT { x: -1000, y: 1100 };
        let Place { frame, panel } = place(at, dock().height, &MONITOR);
        assert_eq!(panel, rect(-1105, 996, -895, 1100));
        assert_eq!(frame, rect(-1130, 971, -870, 1125));
    }

    #[test]
    fn 菜单和投影都不出屏幕() {
        for (x, y) in [(-2560, 1139), (-1, 1139), (-2560, -240), (-1, -240)] {
            let Place { frame, panel } = place(POINT { x, y }, dock().height, &MONITOR);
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
        assert_eq!(neighbor(4, None, 1), 0);
        assert_eq!(neighbor(4, None, -1), 3);
        assert_eq!(neighbor(4, Some(0), 1), 1);
        assert_eq!(neighbor(4, Some(3), 1), 0);
        assert_eq!(neighbor(4, Some(0), -1), 3);
    }

    #[test]
    fn 指到哪一项() {
        let list = dock();
        let at = |y: f32| list.row_at(point(px(WIDTH * 0.5), px(y)));
        assert_eq!(at(PADDING - 1.0), None);
        assert_eq!(at(PADDING + 1.0), Some(0));
        assert_eq!(at(PADDING + ROW + 1.0), None);
        assert_eq!(at(list.height - PADDING - 1.0), Some(1));
        assert_eq!(at(list.height - PADDING + 1.0), None);
        assert_eq!(list.row_at(point(px(-1.0), px(PADDING + 1.0))), None);
    }

    #[test]
    fn 只有关闭和退出单独隔开() {
        let items = [Action::Restore, Action::Minimize, Action::Close];
        let list = List::new(&items.map(|action| Item::Act(1, action)));
        assert_eq!(list.dividers().count(), 1);
        assert_eq!(list.height, PADDING * 2.0 + ROW * 3.0 + DIVIDER);
        // 只剩一项时上面没东西可隔
        let alone = List::new(&[Item::Act(1, Action::Close)]);
        assert_eq!(alone.dividers().count(), 0);
        assert_eq!(alone.height, PADDING * 2.0 + ROW);
    }
}
