//! 应用开着几个窗口时，点它的图标就在上方展开每个窗口的实时画面，点哪个切到哪个。
//!
//! 面板从图标那里长出来，卡片离图标近的先到，远的跟上；收起时整体一起走，不再排队。键盘选择直接跳过去，不做动画。
//! 画面由 [`Stage`] 摆在面板上面，每一帧都和卡片用同一个 [`Form`]。怎么弹出来、怎么收起见 [`super::flyout`]。

use std::sync::Arc;

use anyhow::Result;
use gpui::{
    AppContext as _, AsyncApp, Bounds, Context, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point,
    Render, RenderImage, Role, Size, StatefulInteractiveElement as _, Styled as _, Window,
    WindowHandle, canvas, div, point, prelude::FluentBuilder as _, px, size,
};
use windows::Win32::Foundation::{RECT, SIZE};

use super::{
    flyout::{self, Core, Flyout, Host, Place, Pose},
    paint,
    tail::Touch,
};
use crate::{
    motion::{self, Spring},
    win::{
        monitor::Monitor,
        shell::{self, App, Shell},
        stage::Stage,
        surface,
        tray::Marks,
    },
};

/// 画面最高多少。一排放不下时缩小，缩到 [`SNUG`] 以下就换成多排，实在太多也不小于 [`TINY`]
const PICTURE: f32 = 132.0;
const SNUG: f32 = 100.0;
const TINY: f32 = 40.0;
/// 画面那一格的宽高比。窗口比这更窄或更宽的，在格子里居中
const NARROW: f32 = 0.9;
const WIDE: f32 = 2.0;
/// 卡片四周留的空白，和画面上方标题那一截的高度（含上面的空白）
const PAD: f32 = 8.0;
const HEAD: f32 = 32.0;
const ICON: f32 = 16.0;
const FONT: f32 = 12.0;
/// 卡片之间，和面板四周
const GAP: f32 = 4.0;
const PADDING: f32 = 6.0;
/// 面板离图标多远，离屏幕边缘至少多远
const ABOVE: f32 = 10.0;
const ASIDE: f32 = 8.0;

const PANEL_RADIUS: f32 = 14.0;
const CARD_RADIUS: f32 = 8.0;
const PICTURE_RADIUS: f32 = 6.0;

/// 卡片刚冒出来时的大小，和离自己位置还差多远（从图标那边来，所以在下面）
const SMALL: f32 = 0.94;
const RISE: f32 = 12.0;

struct Card {
    window: isize,
    title: String,
    /// 窗口正在请求注意
    alert: bool,
    touch: Touch,
    /// 还要等多久才轮到它出现（秒）
    wait: f32,
    /// 1 就位，0 还没出现
    entrance: Spring,
}

pub struct PreviewView {
    core: Core,
    shell: Shell,
    app: App,
    /// 屏幕缩放
    scale: f32,
    grid: Grid,
    cards: Vec<Card>,
    /// 各窗口的画面。取不到时卡片上只有应用图标
    stage: Option<Stage>,
    selected: Option<usize>,
    /// `selected` 是鼠标指着的，不是键盘选的
    by_mouse: bool,
    /// 在哪张卡片上按下了鼠标
    pressed: Option<usize>,
}

/// 在图标 `icon`（屏幕上的物理像素）上方展开 `app` 的各个窗口。不能在 gpui 的 update 里调用。
pub fn open(
    app: &App,
    marks: &Marks,
    icon: RECT,
    shell: Shell,
    host: Host,
    cx: &AsyncApp,
) -> Result<WindowHandle<PreviewView>> {
    let (monitor, scale) = (host.monitor, host.monitor.scale);
    // 按窗口编号排，每次打开都在老位置；最近用过的排前面的话，每次都要重新找
    let mut windows = app.windows.clone();
    windows.sort_unstable();
    let ratios: Vec<f32> = windows
        .iter()
        .map(|window| shell::size(*window).map_or(16.0 / 9.0, |(w, h)| w as f32 / h as f32))
        .collect();
    let grid = Grid::new(&ratios, room(icon, monitor));
    let place = place(grid.size, icon, monitor);
    let middle = (icon.left + icon.right) / 2;
    let origin = (middle.clamp(place.panel.left, place.panel.right), icon.top);

    let near = (origin.0 - place.panel.left) as f32 / scale;
    let waits = waits(&grid.slots, near);
    let cards = windows.iter().zip(waits).map(|(window, wait)| {
        let mut entrance = Spring::at(0.0);
        entrance.set_target(1.0);
        Card {
            window: *window,
            title: shell::title(*window),
            alert: marks.get(window).is_some_and(|mark| mark.alert != 0),
            touch: Touch::new(),
            wait,
            entrance,
        }
    });
    let cards: Vec<Card> = cards.collect();
    let sources: Vec<(isize, SIZE)> = windows
        .into_iter()
        .zip(&grid.slots)
        .map(|(window, slot)| {
            let physical = |v: Pixels| (f32::from(v) * scale).round() as i32;
            let Size { width, height } = slot.picture.size;
            let size = SIZE {
                cx: physical(width),
                cy: physical(height),
            };
            (window, size)
        })
        .collect();

    let after = host.after;
    let app = app.clone();
    let window = cx.open_window(surface::window_options(), |window, cx| {
        cx.new(|cx| PreviewView {
            core: Core::new(&place, origin, &host, window, cx),
            shell,
            app,
            scale,
            grid,
            cards,
            stage: None,
            selected: None,
            by_mouse: false,
            pressed: None,
        })
    })?;
    // 取画面要花点时间，赶在面板出现之前做完，动画才是一气呵成的
    let stage = Stage::new(place.frame, &sources, PICTURE_RADIUS * scale)
        .inspect_err(|error| log::warn!("取不到窗口的画面，只显示标题：{error}"))
        .ok();
    let below = flyout::show(&window, &place, after, cx)?;
    if let Some(stage) = stage {
        stage.show(below);
        cx.update(|cx| {
            window.update(cx, |view, _, cx| {
                view.stage = Some(stage);
                cx.notify();
            })
        })?;
    }
    Ok(window)
}

impl Flyout for PreviewView {
    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }
}

impl PreviewView {
    pub fn app(&self) -> &str {
        &self.app.id
    }

    /// 展开的还是不是 `apps` 里这个应用现在的窗口。先后次序变了不算。
    pub fn is_current(&self, apps: &[App]) -> bool {
        let shown = self.cards.iter().map(|card| card.window);
        apps.iter().any(|app| {
            let mut windows = app.windows.clone();
            windows.sort_unstable();
            app.id == self.app.id && windows.into_iter().eq(shown.clone())
        })
    }

    fn choose(&mut self, index: usize, cx: &mut Context<Self>) {
        let window = self.cards[index].window;
        log::debug!("从预览切到 {window:#x}");
        // 前台直接交给选中的窗口，不先还给原来的，免得闪一下
        if let Some(popup) = self.fold(cx) {
            cx.spawn(async move |_, _| popup.let_through()).detach();
        }
        self.shell.activate(window);
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.core.is_open() {
            self.point_at(event.position);
            cx.notify();
        }
    }

    fn point_at(&mut self, position: Point<Pixels>) {
        self.selected = self.grid.card_at(self.core.within(position));
        self.by_mouse = true;
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.core.is_open() {
            return;
        }
        if !self.grid.contains(self.core.within(event.position)) {
            return self.close(cx);
        }
        self.point_at(event.position);
        self.pressed = self.selected.filter(|_| event.button == MouseButton::Left);
        cx.notify();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let pressed = self.pressed.take();
        cx.notify();
        let over = self.grid.card_at(self.core.within(event.position));
        // 按下之后滑到别处再松开，是反悔了
        if let Some(index) = pressed.filter(|_| pressed == over)
            && event.button == MouseButton::Left
            && self.core.is_open()
        {
            self.choose(index, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.core.is_open() {
            return;
        }
        match event.keystroke.key.as_str() {
            "enter" | "space" => {
                if let Some(index) = self.selected {
                    self.choose(index, cx);
                }
            }
            "escape" => self.close(cx),
            "tab" if event.keystroke.modifiers.shift => self.step("left"),
            "tab" => self.step("right"),
            key @ ("left" | "right" | "up" | "down") => self.step(key),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// 按键很密，底色直接跳过去。
    fn step(&mut self, key: &str) {
        self.selected = self.grid.neighbor(self.selected, key);
        self.by_mouse = false;
        for (index, card) in self.cards.iter_mut().enumerate() {
            let hot = self.selected == Some(index);
            card.touch.hover.jump(if hot { 1.0 } else { 0.0 });
        }
    }

    /// 推进所有动画，返回是否还需要下一帧。
    fn advance(&mut self) -> bool {
        let (mut moving, tick) = self.core.advance();
        for (index, card) in self.cards.iter_mut().enumerate() {
            let hot = self.selected == Some(index);
            moving |= card.touch.tick(hot, self.pressed == Some(index), tick);
            if tick.plays && card.wait > 0.0 {
                card.wait -= tick.dt;
                moving = true;
            } else {
                moving |= card.entrance.tick(motion::MENU_IN, 0.01, tick);
            }
        }
        moving
    }

    /// 第 `index` 张卡片这一帧的样子。
    fn form(&self, index: usize, pose: &Pose) -> Form {
        Form::new(
            self.grid.slots[index].card,
            self.cards[index].entrance.value(),
            pose,
        )
    }

    /// 让画面跟上卡片。
    fn place_pictures(&self, pose: &Pose) {
        let Some(stage) = &self.stage else {
            return;
        };
        let place = |index: usize, slot: &Slot| {
            let form = self.form(index, pose);
            let corner = form.corner + slot.picture.origin * form.scale;
            let physical = |v: Pixels| {
                let v = f32::from(v) * self.scale;
                // 停下来之后对齐像素，画面才不发虚
                if form.scale == 1.0 { v.round() } else { v }
            };
            let (left, top) = (physical(corner.x), physical(corner.y));
            stage.place(index, left, top, form.scale, form.alpha)
        };
        let mut slots = self.grid.slots.iter().enumerate();
        let placed = slots.try_for_each(|(index, slot)| place(index, slot));
        if let Err(error) = placed.and_then(|()| stage.commit()) {
            log::warn!("移动窗口画面失败：{error}");
        }
    }

    fn icon(&self, side: f32) -> Option<Arc<RenderImage>> {
        // 贴图取显示尺寸的两倍，见 `super::icon_px`
        let px = (side * self.scale * 2.0).round() as u32;
        self.app.icon(px).cloned()
    }

    fn render_card(&self, index: usize, pose: &Pose, palette: paint::Palette) -> impl IntoElement {
        let (slot, card, form) = (
            &self.grid.slots[index],
            &self.cards[index],
            self.form(index, pose),
        );
        let sheet = palette.sheet();
        let size = |v: f32| px(v * form.scale);
        let tint = if card.alert {
            palette.alert().opacity(0.45)
        } else {
            sheet.ink.opacity(0.0)
        };
        let picture = |side: f32| {
            let image = self.icon(side);
            canvas(
                |_, _, _| {},
                move |bounds, (), window, cx| {
                    if image.is_some() {
                        paint::picture(image.as_ref(), bounds, 1.0, window, cx);
                    }
                },
            )
            .size(size(side))
            .flex_none()
        };
        let box_ = slot.picture;
        let pictured = self.stage.as_ref().is_some_and(|stage| stage.has(index));
        div()
            .id(index)
            .role(Role::ListBoxOption)
            .aria_label(card.title.clone())
            .when(self.selected == Some(index), |card| {
                card.aria_active_descendant()
            })
            .absolute()
            .left(form.corner.x)
            .top(form.corner.y)
            .w(slot.card.size.width * form.scale)
            .h(slot.card.size.height * form.scale)
            .rounded(size(CARD_RADIUS))
            .bg(tint)
            .opacity(form.alpha)
            .child(
                div()
                    .absolute()
                    .size_full()
                    .rounded(size(CARD_RADIUS))
                    .bg(sheet.ink.opacity(card.touch.tint())),
            )
            .child(
                div()
                    .absolute()
                    .left(size(PAD))
                    .right(size(PAD))
                    .top_0()
                    .h(size(HEAD))
                    .flex()
                    .items_center()
                    .gap(size(6.0))
                    .child(picture(ICON))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(card.title.clone()),
                    ),
            )
            .when(!pictured, |card| {
                let side = (f32::from(box_.size.height) * 0.4).min(48.0);
                card.child(
                    div()
                        .absolute()
                        .left(box_.origin.x * form.scale)
                        .top(box_.origin.y * form.scale)
                        .w(box_.size.width * form.scale)
                        .h(box_.size.height * form.scale)
                        .rounded(size(PICTURE_RADIUS))
                        .bg(sheet.ink.opacity(0.06))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(picture(side)),
                )
            })
    }
}

impl Render for PreviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 鼠标走得快的话，离开窗口之前最后报告的位置还在卡片上
        if self.by_mouse && !window.is_window_hovered() {
            self.selected = None;
        }
        let moving = self.advance();
        if self.core.proceed(moving, window) {
            self.stage = None;
        }
        let pose = self.core.pose();
        self.place_pictures(&pose);

        let palette = flyout::palette(window);
        let sheet = palette.sheet();
        let corner = pose.at(Point::default());
        let panel = div()
            .absolute()
            .left(corner.x)
            .top(corner.y)
            .w(self.grid.size.width * pose.scale)
            .h(self.grid.size.height * pose.scale)
            .rounded(pose.size(PANEL_RADIUS))
            .bg(sheet.paper)
            .shadow(flyout::shadow(&sheet))
            .opacity(pose.alpha);
        let cards = (0..self.cards.len()).map(|index| self.render_card(index, &pose, palette));
        let cards: Vec<_> = cards.collect();

        let mouse = flyout::mouse(Self::mouse_moved, Self::mouse_down, Self::mouse_up, cx);
        div()
            .id("root")
            .role(Role::ListBox)
            .track_focus(&self.core.focus)
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .text_size(pose.size(FONT))
            .text_color(sheet.ink)
            .child(mouse.absolute().size_full())
            .child(panel)
            .children(cards)
    }
}

/// 卡片这一帧画成什么样：先绕自己的中心放大、从下面升上来，再跟着面板走。
struct Form {
    /// 左上角在窗口里的位置
    corner: Point<Pixels>,
    scale: f32,
    alpha: f32,
}

impl Form {
    /// `entered` 是卡片自己出现了多少，`pose` 是整个面板的样子。
    fn new(card: Bounds<Pixels>, entered: f32, pose: &Pose) -> Self {
        let own = SMALL + (1.0 - SMALL) * entered;
        let center = card.center();
        let rise = point(px(0.0), px(RISE * (1.0 - entered)));
        let corner = center + (card.origin - center) * own + rise;
        Self {
            corner: pose.at(corner),
            scale: own * pose.scale,
            alpha: pose.alpha * entered,
        }
    }
}

/// 一张卡片摆在哪里，逻辑像素。
#[derive(Debug, Clone, PartialEq)]
struct Slot {
    /// 以面板左上角为原点
    card: Bounds<Pixels>,
    /// 以卡片左上角为原点
    picture: Bounds<Pixels>,
    row: usize,
}

#[derive(Debug, Clone, PartialEq)]
struct Grid {
    size: Size<Pixels>,
    slots: Vec<Slot>,
}

impl Grid {
    /// 把宽高比为 `ratios` 的几个窗口摆进 `room` 这么大的地方。
    fn new(ratios: &[f32], room: Size<Pixels>) -> Self {
        let cells: Vec<f32> = ratios.iter().map(|r| r.clamp(NARROW, WIDE)).collect();
        let width = |row: &[f32], height: f32| {
            let cards = row.iter().map(|cell| cell * height + PAD * 2.0 + GAP);
            cards.sum::<f32>() - GAP + PADDING * 2.0
        };
        // 每排 `per` 张时，画面最高能有多高
        let fitting = |per: usize| {
            let rows = cells.len().div_ceil(per) as f32;
            let tall = (f32::from(room.height) - PADDING * 2.0 + GAP) / rows - GAP - HEAD - PAD;
            let wide = cells.chunks(per).map(|row| {
                let fixed = width(row, 0.0);
                (f32::from(room.width) - fixed) / row.iter().sum::<f32>()
            });
            wide.fold(tall.min(PICTURE), f32::min)
        };
        // 排数少的优先，看着整齐，鼠标也走得近
        let mut best = (cells.len().max(1), 0.0);
        for per in (1..=cells.len()).rev() {
            let height = fitting(per);
            if height > best.1 {
                best = (per, height);
            }
            if best.1 >= SNUG {
                break;
            }
        }
        let (per, height) = (best.0, best.1.max(TINY).floor());

        let widest = cells.chunks(per).map(|row| width(row, height));
        let widest = widest.fold(0.0, f32::max);
        let mut slots = Vec::with_capacity(cells.len());
        for (row, chunk) in cells.chunks(per).enumerate() {
            let mut left = (widest - width(chunk, height)) * 0.5 + PADDING;
            let top = PADDING + (HEAD + height + PAD + GAP) * row as f32;
            for cell in chunk {
                let cell = size(px(cell * height), px(height));
                let ratio = ratios[slots.len()];
                let (w, h) = (f32::from(cell.width), f32::from(cell.height));
                let fitted = size(px(w.min(h * ratio)), px(h.min(w / ratio)));
                let center = point(px(PAD + w * 0.5), px(HEAD + h * 0.5));
                let card = size(cell.width + px(PAD * 2.0), px(HEAD + height + PAD));
                slots.push(Slot {
                    card: Bounds::new(point(px(left), px(top)), card),
                    picture: Bounds::centered_at(center, fitted),
                    row,
                });
                left += f32::from(card.width) + GAP;
            }
        }
        let rows = cells.len().div_ceil(per) as f32;
        Self {
            size: size(
                px(widest),
                px(PADDING * 2.0 + (HEAD + height + PAD + GAP) * rows - GAP),
            ),
            slots,
        }
    }

    /// `at` 以面板左上角为原点。
    fn contains(&self, at: Point<Pixels>) -> bool {
        Bounds::new(Point::default(), self.size).contains(&at)
    }

    fn card_at(&self, at: Point<Pixels>) -> Option<usize> {
        self.slots.iter().position(|slot| slot.card.contains(&at))
    }

    /// 按一下方向键之后选中谁。左右挨个走，到头绕回来；上下到隔壁一排里离得最近的，没有就不动。
    fn neighbor(&self, selected: Option<usize>, key: &str) -> Option<usize> {
        let count = self.slots.len();
        let last = count.checked_sub(1)?;
        let Some(from) = selected else {
            return Some(if matches!(key, "left" | "up") {
                last
            } else {
                0
            });
        };
        let here = &self.slots[from];
        let row = match key {
            "left" => return Some((from + last) % count),
            "right" => return Some((from + 1) % count),
            "up" => here.row.checked_sub(1),
            _ => Some(here.row + 1),
        };
        let distance = |slot: &Slot| f32::from(slot.card.center().x - here.card.center().x).abs();
        let others = self.slots.iter().enumerate();
        others
            .filter(|(_, slot)| Some(slot.row) == row)
            .min_by(|(_, a), (_, b)| distance(a).total_cmp(&distance(b)))
            .map_or(selected, |(index, _)| Some(index))
    }
}

/// 每张卡片等多久（秒）才出现：按离 `near`（面板里的横坐标，图标就在那下面）的远近排队。
fn waits(slots: &[Slot], near: f32) -> Vec<f32> {
    let distance = |slot: &Slot| (f32::from(slot.card.center().x) - near).abs();
    let mut order: Vec<usize> = (0..slots.len()).collect();
    order.sort_by(|a, b| distance(&slots[*a]).total_cmp(&distance(&slots[*b])));
    let mut waits = vec![0.0; slots.len()];
    for (rank, index) in order.into_iter().enumerate() {
        waits[index] = motion::STAGGER * rank.min(motion::STAGGERED) as f32;
    }
    waits
}

/// 图标上方有多大地方放面板。
fn room(icon: RECT, monitor: &Monitor) -> Size<Pixels> {
    let logical = |v: i32| v as f32 / monitor.scale;
    let work = monitor.work;
    size(
        px(logical(work.right - work.left) - ASIDE * 2.0),
        px(logical(icon.top - work.top) - ABOVE - ASIDE),
    )
}

/// 左右以图标居中，悬在它上方，放不下时往里挪。
fn place(size: Size<Pixels>, icon: RECT, monitor: &Monitor) -> Place {
    let work = monitor.work;
    let physical = |v: f32| (v * monitor.scale).round() as i32;
    let (width, height) = (
        physical(f32::from(size.width)),
        physical(f32::from(size.height)),
    );
    let aside = physical(ASIDE);
    let left = ((icon.left + icon.right - width) / 2)
        .min(work.right - aside - width)
        .max(work.left + aside);
    let bottom = icon.top - physical(ABOVE);
    let panel = RECT {
        left,
        top: bottom - height,
        right: left + width,
        bottom,
    };
    Place::new(panel, monitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDESCREEN: f32 = 16.0 / 9.0;

    const MONITOR: Monitor = Monitor {
        handle: 0,
        bounds: RECT {
            left: -2560,
            top: -240,
            right: 0,
            bottom: 1200,
        },
        work: RECT {
            left: -2560,
            top: -240,
            right: 0,
            bottom: 1140,
        },
        scale: 1.25,
        primary: false,
    };

    fn icon(left: i32) -> RECT {
        RECT {
            left,
            top: 1130,
            right: left + 60,
            bottom: 1195,
        }
    }

    fn grid(ratios: &[f32]) -> Grid {
        Grid::new(ratios, room(icon(-1280), &MONITOR))
    }

    fn rows(grid: &Grid) -> usize {
        grid.slots.last().map_or(0, |slot| slot.row + 1)
    }

    /// 卡片都在面板里，互不重叠，画面都在卡片里且保持比例。
    fn check(grid: &Grid, ratios: &[f32]) {
        assert_eq!(grid.slots.len(), ratios.len());
        let panel = Bounds::new(Point::default(), grid.size);
        for (index, (slot, ratio)) in grid.slots.iter().zip(ratios).enumerate() {
            let near = px(0.01);
            assert!(slot.card.left() >= px(PADDING) - near);
            assert!(slot.card.right() <= panel.right() - px(PADDING) + near);
            assert!(slot.card.bottom() <= panel.bottom() - px(PADDING) + near);
            for other in &grid.slots[..index] {
                assert!(!other.card.intersects(&slot.card), "{other:?} {slot:?}");
            }
            let picture = slot.picture;
            assert!(picture.left() >= px(PAD) - near && picture.top() >= px(HEAD) - near);
            assert!(picture.right() <= slot.card.size.width - px(PAD) + near);
            assert!(picture.bottom() <= slot.card.size.height - px(PAD) + near);
            let shown = picture.size.width / picture.size.height;
            assert!((shown / ratio - 1.0).abs() < 0.01, "{shown} {ratio}");
        }
    }

    #[test]
    fn 放得下就一排原大() {
        let ratios = [WIDESCREEN; 3];
        let grid = grid(&ratios);
        check(&grid, &ratios);
        assert_eq!(rows(&grid), 1);
        assert_eq!(grid.slots[0].picture.size.height, px(PICTURE));
    }

    #[test]
    fn 窗口多了先缩小再分排且不超出屏幕() {
        let room = room(icon(-1280), &MONITOR);
        for count in 1..=40 {
            let ratios = vec![WIDESCREEN; count];
            let grid = grid(&ratios);
            check(&grid, &ratios);
            assert!(grid.size.width <= room.width && grid.size.height <= room.height);
            let height = grid.slots[0].picture.size.height;
            assert!(
                height >= px(SNUG) || rows(&grid) > 1,
                "{count} 个只有 {height}"
            );
        }
        assert!(rows(&grid(&[WIDESCREEN; 12])) > 1);
    }

    #[test]
    fn 特别宽和特别窄的窗口在格子里居中() {
        let ratios = [4.0, 0.3, WIDESCREEN];
        let grid = grid(&ratios);
        check(&grid, &ratios);
        for slot in &grid.slots {
            let middle = slot.card.size.width * 0.5;
            assert!((slot.picture.center().x - middle).abs() < px(0.01));
        }
    }

    #[test]
    fn 面板悬在图标上方且不出屏幕() {
        let size = grid(&[WIDESCREEN; 2]).size;
        for left in [-2560, -1280, -60] {
            let icon = icon(left);
            let Place { frame, panel } = place(size, icon, &MONITOR);
            assert_eq!(panel.bottom, icon.top - 13);
            assert!(panel.left >= MONITOR.work.left + 10 && panel.right <= MONITOR.work.right - 10);
            assert!(frame.left >= MONITOR.bounds.left && frame.right <= MONITOR.bounds.right);
        }
        let middle = place(size, icon(-1280), &MONITOR).panel;
        assert!((middle.left + middle.right - (-1280 + -1220)).abs() <= 1);
    }

    #[test]
    fn 近的先出现且不会等太久() {
        let grid = grid(&[WIDESCREEN; 6]);
        let waits = waits(&grid.slots, f32::from(grid.slots[2].card.center().x));
        assert_eq!(waits[2], 0.0);
        assert!(waits[1] > 0.0 && waits[0] > waits[1] && waits[5] >= waits[4]);
        let limit = motion::STAGGER * motion::STAGGERED as f32;
        assert!(limit < 0.1 && waits.iter().all(|wait| *wait <= limit));
    }

    #[test]
    fn 方向键() {
        // 两排，第二排少一张，居中摆
        let grid = grid(&[WIDESCREEN; 13]);
        assert_eq!(rows(&grid), 2);
        let second = grid.slots.iter().position(|slot| slot.row == 1).unwrap();
        let go = |from, key| grid.neighbor(from, key);
        assert_eq!(go(None, "right"), Some(0));
        assert_eq!(go(None, "left"), Some(12));
        assert_eq!(go(Some(12), "right"), Some(0));
        assert_eq!(go(Some(0), "left"), Some(12));
        assert_eq!(go(Some(0), "down"), Some(second));
        assert_eq!(go(Some(second), "down"), Some(second));
        assert_eq!(go(Some(0), "up"), Some(0));
        assert!(go(Some(second), "up").is_some_and(|index| index < second));
    }
}
