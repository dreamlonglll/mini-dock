//! 鼠标在应用的图标上停一会儿，或者它开着几个窗口时点一下图标，就在上方展开每个窗口的实时画面，点哪个切到哪个。
//!
//! 操作和系统任务栏的预览一样：指着卡片时右上角有关闭按钮，中键也能关，右键弹出窗口的菜单。关掉一个，其余的
//! 滑过去补位，预览接着开着。应用正在放音乐或视频的话，下面还有一排播放按钮。鼠标在一张卡片上多停一会儿，屏幕上就只留那个窗口，见 [`Peek`]。
//!
//! 面板从图标那里长出来，卡片离图标近的先到，远的跟上；收起时整体一起走，不再排队。键盘选择直接跳过去，不做动画。
//! 画面由 [`Stage`] 摆在面板上面，每一帧都和卡片用同一个 [`Form`]。怎么弹出来、怎么收起见 [`super::flyout`]。

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use gpui::{
    AppContext as _, AsyncApp, Bounds, Context, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point,
    Render, RenderImage, Role, Size, StatefulInteractiveElement as _, Styled as _, Task, Window,
    WindowHandle, canvas, div, point, prelude::FluentBuilder as _, px, size, white,
};
use windows::Win32::Foundation::{POINT, RECT, SIZE};

use super::{
    flyout::{self, Core, Flyout, Host, Place, Pose},
    glyphs, paint,
    tail::Touch,
};
use crate::{
    motion::{self, Spring, Tick},
    win::{
        media::{Control, Media},
        monitor::Monitor,
        peek::Peek,
        shell::{self, Action, App, Event, Shell},
        stage::{self, Stage},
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
/// 关闭按钮的边长，离卡片上边和右边多远，以及叉有多大
const CLOSE: f32 = 24.0;
const CLOSE_INSET: f32 = 4.0;
const CROSS: f32 = 4.0;
/// 播放按钮的边长
const BUTTON: f32 = 32.0;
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
/// 让窗口关闭之后、它真的关掉之前，卡片变到多淡。等这么久还没关，多半是在问要不要保存，卡片恢复原样
const DIM: f32 = 0.45;
const PATIENCE: Duration = Duration::from_millis(1500);

/// 在卡片上停多久开始透视。已经在透视时，换一张卡片只要停一下；离开所有卡片这么久才结束，从一张滑到另一张时不闪
const GAZE: Duration = Duration::from_millis(500);
const TURN: Duration = Duration::from_millis(60);
const LOOK_AWAY: Duration = Duration::from_millis(120);
/// 选中一个窗口之后，等它真到了前台再结束透视，免得别的窗口先冒出来盖住它
const HANDOVER: Duration = Duration::from_millis(100);

struct Card {
    window: isize,
    title: String,
    /// 窗口的宽高比
    ratio: f32,
    /// 窗口正在请求注意
    alert: bool,
    /// 在 [`Stage`] 里排第几
    picture: usize,
    touch: Touch,
    close: Touch,
    /// 还要等多久才轮到它出现（秒）
    wait: f32,
    /// 1 就位，0 还没出现，或者已经离开
    entrance: Spring,
    /// 补位时离自己的位置还差多远
    shift: [Spring; 2],
    /// 什么时候让它关的
    closing: Option<Instant>,
    dim: Spring,
}

impl Card {
    /// 推进自己的动画，`hot` 是指着它的哪里，`down` 是不是按着。返回还在不在动。
    fn tick(&mut self, hot: Option<Part>, down: bool, tick: Tick) -> bool {
        let on_close = hot == Some(Part::Close);
        let mut moving = self.touch.tick(hot.is_some(), down && !on_close, tick);
        moving |= self.close.tick(on_close, down, tick);
        let dim = if self.closing.is_some() { DIM } else { 1.0 };
        self.dim.set_target(dim);
        moving |= self.dim.tick(motion::TINT, 0.01, tick);
        for shift in &mut self.shift {
            moving |= shift.tick(motion::SHIFT, 0.1, tick);
        }
        if tick.plays && self.wait > 0.0 {
            self.wait -= tick.dt;
            return true;
        }
        let token = if self.entrance.target() > 0.5 {
            motion::MENU_IN
        } else {
            motion::MENU_OUT
        };
        moving | self.entrance.tick(token, 0.01, tick)
    }
}

/// 卡片上能点的地方。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Part {
    Body,
    Close,
}

/// 面板上能点的地方。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Spot {
    Card(usize, Part),
    Control(Control),
}

/// 按下后还没松开。
struct Press {
    button: MouseButton,
    spot: Spot,
}

pub struct PreviewView {
    core: Core,
    shell: Shell,
    app: App,
    monitor: Monitor,
    /// 从哪个图标展开的
    icon: RECT,
    /// 整个窗口，和刚展开时的面板。之后的位置都以这个面板的左上角为原点，窗口不跟着变小
    place: Place,
    grid: Grid,
    /// 和 `grid.slots` 一一对应
    cards: Vec<Card>,
    /// 窗口已经关了，正在淡出的
    leaving: Vec<(Card, Slot)>,
    /// 应用的播放状态，打开时没在放的为空
    media: Option<Media>,
    /// 各个播放按钮，顺序同 [`Control::ALL`]
    controls: [Touch; 3],
    /// 面板的左、上、右三条边离自己的位置还差多远
    edges: [Spring; 3],
    /// 各窗口的画面。取不到时卡片上只有应用图标
    stage: Option<Stage>,
    hot: Option<Spot>,
    /// 鼠标在面板里的位置。改用键盘选之后为空，直到鼠标再动
    pointer: Option<Point<Pixels>>,
    press: Option<Press>,
    /// 最近一次按在哪个窗口的卡片上
    pressed: isize,
    /// 鼠标正看着哪个窗口，过一会儿就透视它
    gazed: Option<isize>,
    /// 等着开始、换一个或结束透视，丢弃就是取消
    gaze: Option<Task<()>>,
    peek: Option<Peek>,
}

/// 在图标 `icon`（屏幕上的物理像素）上方展开 `app` 的各个窗口。不能在 gpui 的 update 里调用。
pub fn open(
    app: &App,
    marks: &Marks,
    media: Option<Media>,
    icon: RECT,
    shell: Shell,
    host: Host,
    cx: &AsyncApp,
) -> Result<WindowHandle<PreviewView>> {
    let (monitor, scale) = (*host.monitor, host.monitor.scale);
    // 按窗口编号排，每次打开都在老位置；最近用过的排前面的话，每次都要重新找
    let mut windows = app.windows.clone();
    windows.sort_unstable();
    let ratio = |window: &isize| {
        shell::size(*window).map_or(16.0 / 9.0, |(width, height)| width as f32 / height as f32)
    };
    let ratios: Vec<f32> = windows.iter().map(ratio).collect();
    let bar = if media.is_some() { GAP + BUTTON } else { 0.0 };
    let grid = Grid::new(&ratios, room(icon, &monitor), bar);
    let place = place(grid.panel.size, icon, &monitor);
    let middle = (icon.left + icon.right) / 2;
    let origin = (middle.clamp(place.panel.left, place.panel.right), icon.top);

    let near = (origin.0 - place.panel.left) as f32 / scale;
    let waits = waits(&grid.slots, near);
    let cards = windows.iter().zip(waits).enumerate();
    let cards = cards.map(|(picture, (window, wait))| {
        let mut entrance = Spring::at(if host.settled { 1.0 } else { 0.0 });
        entrance.set_target(1.0);
        Card {
            window: *window,
            title: shell::title(*window),
            ratio: ratios[picture],
            alert: marks.get(window).is_some_and(|mark| mark.alert != 0),
            picture,
            touch: Touch::new(),
            close: Touch::new(),
            wait: if host.settled { 0.0 } else { wait },
            entrance,
            shift: [Spring::at(0.0); 2],
            closing: None,
            dim: Spring::at(1.0),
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
            monitor,
            icon,
            place: place.clone(),
            grid,
            cards,
            leaving: Vec::new(),
            media,
            controls: [Touch::new(), Touch::new(), Touch::new()],
            edges: [Spring::at(0.0); 3],
            stage: None,
            hot: None,
            pointer: None,
            press: None,
            pressed: 0,
            gazed: None,
            gaze: None,
            peek: None,
        })
    })?;
    // 取画面要花点时间，赶在面板出现之前做完，动画才是一气呵成的
    let stage = Stage::new(place.frame, &sources, PICTURE_RADIUS * scale)
        .inspect_err(|error| log::warn!("取不到窗口的画面，只显示标题：{error}"))
        .ok();
    let pictures = stage.as_ref().map(Stage::window);
    cx.update(|cx| window.update(cx, |view, _, _| view.stage = stage))?;
    let below = flyout::show(&window, &place, after, cx)?;
    if let Some(pictures) = pictures {
        stage::show(pictures, below);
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

    fn folded(&mut self) {
        self.gaze = None;
        self.peek = None;
    }
}

impl PreviewView {
    pub fn app(&self) -> &str {
        &self.app.id
    }

    /// 鼠标在屏幕上的 `at`（物理像素）算不算还在看。
    pub fn reaches(&self, at: POINT) -> bool {
        let physical = |v: Pixels| (f32::from(v) * self.monitor.scale).round() as i32;
        let (home, panel) = (self.place.panel, self.grid.panel);
        let panel = RECT {
            left: home.left + physical(panel.left()),
            top: home.top + physical(panel.top()),
            right: home.left + physical(panel.right()),
            bottom: home.top + physical(panel.bottom()),
        };
        reaches(at, panel, self.icon)
    }

    /// 播放状态变了。打开时没有按钮的不再加上，免得面板忽然变高。
    pub fn set_media(&mut self, all: &[Media], cx: &mut Context<Self>) {
        if let Some(media) = &mut self.media {
            match Media::of(&self.app, all) {
                Some(now) => media.clone_from(now),
                // 播放器退出了，按钮留着，只是都按不了
                None => media.enabled.clear(),
            }
            cx.notify();
        }
    }

    /// 指着或者用键盘选中的卡片。
    fn selected(&self) -> Option<usize> {
        match self.hot {
            Some(Spot::Card(index, _)) => Some(index),
            _ => None,
        }
    }

    /// 应用的窗口变了：关掉的撤下来，其余的补位，一个都不剩就收起。新开的不管，下次展开再显示。
    pub fn sync(&mut self, apps: &[App], cx: &mut Context<Self>) {
        let app = apps.iter().find(|app| app.id == self.app.id);
        let windows: &[isize] = app.map_or(&[], |app| &app.windows);
        let stays = |card: &Card| windows.contains(&card.window);
        if !self.core.is_open() || self.cards.iter().all(stays) {
            return;
        }
        if !self.cards.iter().any(stays) {
            return self.close(cx);
        }
        let selected = self.selected().map(|index| self.cards[index].window);
        let cards = std::mem::take(&mut self.cards);
        let slots = std::mem::take(&mut self.grid.slots);
        let mut before = Vec::new();
        for (mut card, slot) in cards.into_iter().zip(slots) {
            if stays(&card) {
                before.push(slot.card.origin);
                self.cards.push(card);
            } else {
                card.entrance.set_target(0.0);
                card.wait = 0.0;
                self.fade_backing(card.picture, true);
                self.leaving.push((card, slot));
            }
        }
        let old = self.grid.panel;
        let ratios: Vec<f32> = self.cards.iter().map(|card| card.ratio).collect();
        let grid = self.grid.without(&ratios);
        let panel = place(grid.panel.size, self.icon, &self.monitor).panel;
        let logical = |v: i32| px(v as f32 / self.monitor.scale);
        let home = self.place.panel;
        self.grid = grid.moved_to(point(
            logical(panel.left - home.left),
            logical(panel.top - home.top),
        ));

        let new = self.grid.panel;
        let moved = [
            old.left() - new.left(),
            old.top() - new.top(),
            old.right() - new.right(),
        ];
        for (edge, by) in self.edges.iter_mut().zip(moved) {
            edge.nudge(by.into());
        }
        for ((card, slot), old) in self.cards.iter_mut().zip(&self.grid.slots).zip(before) {
            let by = old - slot.card.origin;
            card.shift[0].nudge(by.x.into());
            card.shift[1].nudge(by.y.into());
        }
        self.press = None;
        if let Some(window) = selected {
            let index = self.cards.iter().position(|card| card.window == window);
            self.hot = index.map(|index| Spot::Card(index, Part::Body));
        }
        cx.notify();
    }

    fn choose(&mut self, index: usize, cx: &mut Context<Self>) {
        let window = self.cards[index].window;
        log::debug!("从预览切到 {window:#x}");
        if let Some(peek) = self.peek.take() {
            cx.spawn(async move |_, cx| {
                cx.background_executor().timer(HANDOVER).await;
                drop(peek);
            })
            .detach();
        }
        // 前台直接交给选中的窗口，不先还给原来的，免得闪一下
        if let Some(popup) = self.fold(cx) {
            cx.spawn(async move |_, _| popup.let_through()).detach();
        }
        self.shell.activate(window);
    }

    /// 让窗口关闭。卡片先变淡，等它真的关了才撤下来：它可能要问保不保存，也可能不肯关。
    pub fn shut(&mut self, window: isize, cx: &mut Context<Self>) {
        let card = self.cards.iter_mut().find(|card| card.window == window);
        let Some(card) = card.filter(|card| card.closing.is_none()) else {
            return;
        };
        card.closing = Some(Instant::now());
        let picture = card.picture;
        self.fade_backing(picture, true);
        self.shell.act(window, Action::Close);
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(PATIENCE).await;
            // 预览可能已经收了
            let _ = view.update(cx, |view, cx| view.give_up(window, cx));
        })
        .detach();
        cx.notify();
    }

    /// 等够了窗口还在，卡片恢复原样。
    fn give_up(&mut self, window: isize, cx: &mut Context<Self>) {
        if let Some(card) = self.cards.iter_mut().find(|card| card.window == window) {
            card.closing = None;
            let picture = card.picture;
            self.fade_backing(picture, false);
            cx.notify();
        }
    }

    fn fade_backing(&self, picture: usize, fading: bool) {
        let done = self.stage.as_ref().map(|s| s.set_fading(picture, fading));
        if let Some(Err(error)) = done {
            log::warn!("改不了窗口画面的底色：{error}");
        }
    }

    /// 从卡片上弹出的菜单关了。前台没回到这里的话，说明用户点了别处，跟着收起来。本来就没占着前台的，只看鼠标在不在。
    pub fn release(&mut self, window: &Window, cx: &mut Context<Self>) {
        const RETURN: Duration = Duration::from_millis(60);
        self.core.pinned = false;
        cx.notify();
        if self.core.quiet {
            return;
        }
        cx.spawn_in(window, async move |view, cx| {
            cx.background_executor().timer(RETURN).await;
            let _ = view.update_in(cx, |view, window, cx| {
                if !view.core.pinned && !window.is_window_active() {
                    view.close(cx);
                }
            });
        })
        .detach();
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.core.is_open() {
            self.pointer = Some(self.core.within(event.position));
            self.aim(true);
            cx.notify();
        }
    }

    /// 看看鼠标指着什么。鼠标不动，卡片也可能从它下面经过。`inside` 是鼠标还在不在窗口里。
    fn aim(&mut self, inside: bool) {
        // 开着菜单的时候，一直亮着菜单所属的那张
        if let Some(pointer) = self.pointer.filter(|_| !self.core.pinned) {
            self.hot = inside.then(|| self.spot_at(pointer)).flatten();
        }
    }

    /// 面板里的 `at` 处是什么，现在按不了的播放按钮不算。
    fn spot_at(&self, at: Point<Pixels>) -> Option<Spot> {
        if let Some((index, part)) = self.grid.part_at(at) {
            return Some(Spot::Card(index, part));
        }
        let mut enabled = self.media.iter().flat_map(|media| &media.enabled);
        let control = enabled.find(|control| button(self.grid.panel, **control).contains(&at));
        control.map(|control| Spot::Control(*control))
    }

    /// 鼠标看着的窗口换了的话，过一会儿跟着透视它。用键盘选的不算，按得快时整个屏幕会一直闪。
    fn gaze(&mut self, window: &Window, cx: &mut Context<Self>) {
        let looks = self.core.is_open() && !self.core.pinned && self.pointer.is_some();
        let card = self.selected().filter(|_| looks);
        let card = card.map(|index| &self.cards[index]);
        let card = card.filter(|card| card.closing.is_none());
        let gazed = card.map(|card| card.window);
        if self.gazed == gazed {
            return;
        }
        self.gazed = gazed;
        let wait = match (self.peek.is_some(), gazed.is_some()) {
            (false, true) => GAZE,
            (true, true) => TURN,
            (true, false) => LOOK_AWAY,
            (false, false) => {
                self.gaze = None;
                return;
            }
        };
        self.gaze = Some(cx.spawn_in(window, async move |view, cx| {
            cx.background_executor().timer(wait).await;
            // 预览可能已经收了
            let _ = view.update_in(cx, |view, window, _| view.look(window));
        }));
    }

    /// 透视 `gazed`，没有就结束透视。
    fn look(&mut self, window: &Window) {
        let (Some(target), Some(above)) = (self.gazed, surface::hwnd(window)) else {
            self.peek = None;
            return;
        };
        let looked = match &self.peek {
            Some(peek) => peek.switch(target, above),
            None => Peek::new(target, above).map(|peek| self.peek = Some(peek)),
        };
        if let Err(error) = looked {
            log::warn!("透视不了窗口 {target:#x}：{error}");
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // 菜单开着时点这里，只是把菜单关掉
        if !self.core.is_open() || self.core.pinned {
            return;
        }
        let at = self.core.within(event.position);
        if !self.grid.panel.contains(&at) {
            return self.close(cx);
        }
        self.pointer = Some(at);
        self.aim(true);
        cx.notify();
        self.press = None;
        let Some(spot) = self.hot else {
            return;
        };
        let press = Press {
            button: event.button,
            spot,
        };
        let Spot::Card(index, _) = spot else {
            self.press = Some(press);
            return;
        };
        let window = self.cards[index].window;
        // 双击关闭按钮时，第二下可能落在刚补过来的另一张上
        let stray = event.click_count > 1 && self.pressed != window;
        self.pressed = window;
        if stray || self.cards[index].closing.is_some() {
            return;
        }
        if event.button == MouseButton::Right {
            let physical = |v: Pixels| (f32::from(v) * self.monitor.scale).round() as i32;
            let frame = self.place.frame;
            let at = POINT {
                x: frame.left + physical(event.position.x),
                y: frame.top + physical(event.position.y),
            };
            let _ = self.core.events.send(Event::OpenWindowMenu { at, window });
            return;
        }
        self.press = Some(press);
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let press = self.press.take_if(|press| press.button == event.button);
        cx.notify();
        let over = self.spot_at(self.core.within(event.position));
        // 按下之后滑到别处再松开，是反悔了
        let press = press.filter(|press| over == Some(press.spot) && self.core.is_open());
        let Some(Press { button, spot }) = press else {
            return;
        };
        match (button, spot) {
            (MouseButton::Left, Spot::Card(index, Part::Body)) => self.choose(index, cx),
            (MouseButton::Left, Spot::Card(index, Part::Close))
            | (MouseButton::Middle, Spot::Card(index, _)) => {
                self.shut(self.cards[index].window, cx);
            }
            (MouseButton::Left, Spot::Control(control)) => {
                if let Some(media) = self.media.clone() {
                    let _ = self.core.events.send(Event::Control(media, control));
                }
            }
            _ => {}
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.core.is_open() {
            return;
        }
        let selected = self.selected();
        match event.keystroke.key.as_str() {
            "enter" | "space" => {
                if let Some(index) = selected {
                    self.choose(index, cx);
                }
            }
            "delete" => {
                if let Some(index) = selected {
                    self.shut(self.cards[index].window, cx);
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
        let index = self.grid.neighbor(self.selected(), key);
        self.hot = index.map(|index| Spot::Card(index, Part::Body));
        self.pointer = None;
        for (at, card) in self.cards.iter_mut().enumerate() {
            let hot = index == Some(at);
            card.touch.hover.jump(if hot { 1.0 } else { 0.0 });
        }
    }

    /// 推进所有动画，返回是否还需要下一帧。
    fn advance(&mut self) -> bool {
        let (mut moving, tick) = self.core.advance();
        for edge in &mut self.edges {
            moving |= edge.tick(motion::SHIFT, 0.1, tick);
        }
        // 按下之后滑开，就不算按着了
        let down = self.hot.is_some() && self.hot == self.press.as_ref().map(|press| press.spot);
        for (index, card) in self.cards.iter_mut().enumerate() {
            let part = match self.hot {
                Some(Spot::Card(hot, part)) if hot == index => Some(part),
                _ => None,
            };
            moving |= card.tick(part, part.is_some() && down, tick);
        }
        for (touch, control) in self.controls.iter_mut().zip(Control::ALL) {
            moving |= touch.tick(self.hot == Some(Spot::Control(control)), down, tick);
        }
        let stage = &mut self.stage;
        self.leaving.retain_mut(|(card, _)| {
            if card.tick(None, false, tick) {
                moving = true;
                return true;
            }
            let removed = stage.as_mut().map(|stage| stage.remove(card.picture));
            if let Some(Err(error)) = removed {
                log::warn!("撤不掉窗口画面：{error}");
            }
            false
        });
        moving
    }

    /// 所有要画的卡片，正在离开的在最下面。
    fn shown(&self) -> impl Iterator<Item = (&Card, &Slot)> {
        let leaving = self.leaving.iter().map(|(card, slot)| (card, slot));
        leaving.chain(self.cards.iter().zip(&self.grid.slots))
    }

    /// 面板现在画在哪里，还没算上 [`Pose`]。
    fn panel(&self) -> Bounds<Pixels> {
        let [left, top, right] = self.edges.map(|edge| px(edge.value()));
        let panel = self.grid.panel;
        Bounds::from_corners(
            panel.origin + point(left, top),
            panel.bottom_right() + point(right, px(0.0)),
        )
    }

    fn form(&self, card: &Card, slot: &Slot, pose: &Pose) -> Form {
        let [x, y] = card.shift.map(|shift| px(shift.value()));
        let mut place = slot.card;
        place.origin += point(x, y);
        if card.entrance.target() == 0.0 {
            // 面板收窄得比它淡出快，跟着边缘走，不能落到外面
            place = keep_inside(place, self.panel().dilate(px(-PADDING)));
        }
        let entered = card.entrance.value();
        Form::new(place, entered, card.dim.value(), pose)
    }

    /// 让画面跟上卡片。
    fn place_pictures(&self, pose: &Pose) {
        let Some(stage) = &self.stage else {
            return;
        };
        let mut shown = self.shown();
        let placed = shown.try_for_each(|(card, slot)| {
            let form = self.form(card, slot, pose);
            let corner = form.corner + slot.picture.origin * form.scale;
            let physical = |v: Pixels| {
                let v = f32::from(v) * self.monitor.scale;
                // 停下来之后对齐像素，画面才不发虚
                if form.scale == 1.0 { v.round() } else { v }
            };
            let (left, top) = (physical(corner.x), physical(corner.y));
            stage.place(card.picture, left, top, form.scale, form.alpha)
        });
        if let Err(error) = placed.and_then(|()| stage.commit()) {
            log::warn!("移动窗口画面失败：{error}");
        }
    }

    fn icon(&self, side: f32) -> Option<Arc<RenderImage>> {
        // 贴图取显示尺寸的两倍，见 `super::icon_px`
        let px = (side * self.monitor.scale * 2.0).round() as u32;
        self.app.icon(px).cloned()
    }

    fn render_card(
        &self,
        card: &Card,
        slot: &Slot,
        pose: &Pose,
        palette: paint::Palette,
    ) -> impl IntoElement {
        let form = self.form(card, slot, pose);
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
        let pictured = self
            .stage
            .as_ref()
            .is_some_and(|stage| stage.has(card.picture));
        let selected = self.selected().map(|index| self.cards[index].window);
        let hot = selected == Some(card.window);
        div()
            .id(card.window as usize)
            .role(Role::ListBoxOption)
            .aria_label(card.title.clone())
            .when(hot, |card| card.aria_active_descendant())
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
                    .right(size(CLOSE_INSET + CLOSE + 2.0))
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
            .child(self.render_close(card, &form, palette))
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

impl PreviewView {
    /// 关闭按钮，指着卡片时才看得见，指着它自己时变红。
    fn render_close(&self, card: &Card, form: &Form, palette: paint::Palette) -> impl IntoElement {
        let size = |v: f32| px(v * form.scale);
        // 已经让它关了，就不用再点了
        let shown = if card.closing.is_some() {
            0.0
        } else {
            card.touch.hover.value()
        };
        let (red, pressed) = (card.close.hover.value(), card.close.press.value());
        let reach = CROSS * form.scale;
        let ink = palette.sheet().ink;
        div()
            .id("close")
            .role(Role::Button)
            .aria_label("关闭")
            .absolute()
            .right(size(CLOSE_INSET))
            .top(size(CLOSE_INSET))
            .size(size(CLOSE))
            .rounded(size(5.0))
            .bg(palette.danger().opacity(red * (1.0 - 0.2 * pressed)))
            .opacity(shown)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        let center = bounds.center();
                        for (color, alpha) in [(ink, 1.0 - red), (white(), red)] {
                            glyphs::cross(center, reach, color.opacity(alpha), window);
                        }
                    },
                )
                .size_full(),
            )
    }
}

impl PreviewView {
    /// 播放按钮，跟着面板走。放着还是停着直接换图：那是用来看的，不做动画。
    fn render_control(
        &self,
        media: &Media,
        (touch, control): (&Touch, Control),
        pose: &Pose,
        palette: paint::Palette,
    ) -> impl IntoElement {
        let bounds = button(self.panel(), control);
        let corner = pose.at(bounds.origin);
        let ink = palette.sheet().ink;
        let enabled = media.enabled.contains(&control);
        let color = ink.opacity(if enabled { 0.9 } else { 0.3 });
        let shrunk = 1.0 - (1.0 - motion::PRESSED_DETAIL) * touch.press.value();
        let unit = pose.scale * shrunk;
        let playing = media.playing;
        let (id, label) = match control {
            Control::Previous => ("previous", "上一首"),
            Control::Toggle if playing => ("toggle", "暂停"),
            Control::Toggle => ("toggle", "播放"),
            Control::Next => ("next", "下一首"),
        };
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .absolute()
            .left(corner.x)
            .top(corner.y)
            .size(pose.size(BUTTON))
            .rounded(pose.size(CARD_RADIUS))
            .bg(ink.opacity(touch.tint()))
            .opacity(pose.alpha)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        glyphs::playback(bounds.center(), unit, control, playing, color, window);
                    },
                )
                .size_full(),
            )
    }
}

impl Render for PreviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 鼠标走得快的话，离开窗口之前最后报告的位置还在卡片上
        self.aim(window.is_window_hovered());
        self.gaze(window, cx);
        let moving = self.advance();
        if self.core.proceed(moving, window) {
            self.stage = None;
        }
        let pose = self.core.pose();
        self.place_pictures(&pose);

        let palette = flyout::palette(window);
        let sheet = palette.sheet();
        let panel = self.panel();
        let corner = pose.at(panel.origin);
        let panel = div()
            .absolute()
            .left(corner.x)
            .top(corner.y)
            .w(panel.size.width * pose.scale)
            .h(panel.size.height * pose.scale)
            .rounded(pose.size(PANEL_RADIUS))
            .bg(sheet.paper)
            .shadow(flyout::shadow(&sheet))
            .opacity(pose.alpha);
        let cards = self
            .shown()
            .map(|(card, slot)| self.render_card(card, slot, &pose, palette));
        let cards: Vec<_> = cards.collect();
        let controls = self.media.iter().flat_map(|media| {
            let controls = self.controls.iter().zip(Control::ALL);
            controls.map(|control| self.render_control(media, control, &pose, palette))
        });
        let controls: Vec<_> = controls.collect();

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
            .children(controls)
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
    /// `entered` 是卡片自己出现了多少，`strength` 是它本来多浓，`pose` 是整个面板的样子。
    fn new(card: Bounds<Pixels>, entered: f32, strength: f32, pose: &Pose) -> Self {
        let own = SMALL + (1.0 - SMALL) * entered;
        let center = card.center();
        let rise = point(px(0.0), px(RISE * (1.0 - entered)));
        let corner = center + (card.origin - center) * own + rise;
        Self {
            corner: pose.at(corner),
            scale: own * pose.scale,
            alpha: pose.alpha * entered * strength,
        }
    }
}

/// 播放按钮 `control` 在面板 `panel` 里的位置：贴着底边居中排成一排。
fn button(panel: Bounds<Pixels>, control: Control) -> Bounds<Pixels> {
    let side = match control {
        Control::Previous => -1.0,
        Control::Toggle => 0.0,
        Control::Next => 1.0,
    };
    let center = point(
        panel.center().x + px(side * (BUTTON + GAP)),
        panel.bottom() - px(PADDING + BUTTON * 0.5),
    );
    Bounds::centered_at(center, size(px(BUTTON), px(BUTTON)))
}

/// 把 `card` 挪进 `panel` 的左、右、上三边之内，本来就在里面的不动。
fn keep_inside(mut card: Bounds<Pixels>, panel: Bounds<Pixels>) -> Bounds<Pixels> {
    let right = panel.right() - card.size.width;
    card.origin.x = card.origin.x.min(right).max(panel.left());
    card.origin.y = card.origin.y.max(panel.top());
    card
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
    panel: Bounds<Pixels>,
    slots: Vec<Slot>,
    /// 每排几张，画面多高
    per: usize,
    height: f32,
    /// 卡片下面留给播放按钮的高度，没有的话是零
    bar: f32,
}

fn cells(ratios: &[f32]) -> Vec<f32> {
    ratios.iter().map(|r| r.clamp(NARROW, WIDE)).collect()
}

/// 一排卡片占多宽，含面板两侧的空白。
fn row_width(cells: &[f32], height: f32) -> f32 {
    let cards = cells.iter().map(|cell| cell * height + PAD * 2.0 + GAP);
    cards.sum::<f32>() - GAP + PADDING * 2.0
}

impl Grid {
    /// 把宽高比为 `ratios` 的几个窗口摆进 `room` 这么大的地方，下面留出 `bar` 这么高。
    fn new(ratios: &[f32], room: Size<Pixels>, bar: f32) -> Self {
        let cells = cells(ratios);
        // 每排 `per` 张时，画面最高能有多高
        let fitting = |per: usize| {
            let rows = cells.len().div_ceil(per) as f32;
            let tall = f32::from(room.height) - bar - PADDING * 2.0 + GAP;
            let tall = tall / rows - GAP - HEAD - PAD;
            let wide = cells.chunks(per).map(|row| {
                let fixed = row_width(row, 0.0);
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
        Self::lay(ratios, best.0, best.1.max(TINY).floor(), bar)
    }

    /// 少了几张之后重新摆，大小和每排几张都不变：补位时只有位置在动，也不会比原来占的地方大。
    fn without(&self, ratios: &[f32]) -> Self {
        Self::lay(ratios, self.per, self.height, self.bar)
    }

    /// 整体挪到以 `origin` 为左上角。
    fn moved_to(mut self, origin: Point<Pixels>) -> Self {
        self.panel.origin += origin;
        for slot in &mut self.slots {
            slot.card.origin += origin;
        }
        self
    }

    fn lay(ratios: &[f32], per: usize, height: f32, bar: f32) -> Self {
        let cells = cells(ratios);
        let widest = cells.chunks(per).map(|row| row_width(row, height));
        let widest = widest.fold(0.0, f32::max);
        let mut slots = Vec::with_capacity(cells.len());
        for (row, chunk) in cells.chunks(per).enumerate() {
            let mut left = (widest - row_width(chunk, height)) * 0.5 + PADDING;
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
        let tall = PADDING * 2.0 + (HEAD + height + PAD + GAP) * rows - GAP + bar;
        Self {
            panel: Bounds::new(Point::default(), size(px(widest), px(tall))),
            slots,
            per,
            height,
            bar,
        }
    }

    /// `at` 处是哪张卡片的哪里。
    fn part_at(&self, at: Point<Pixels>) -> Option<(usize, Part)> {
        let index = self.slots.iter().position(|slot| slot.card.contains(&at))?;
        let card = self.slots[index].card;
        // 按钮到卡片边上的那点空隙也算，往角上一甩就点得中
        let reach = px(CLOSE_INSET + CLOSE);
        let on_close = at.x >= card.right() - reach && at.y < card.top() + reach;
        Some((index, if on_close { Part::Close } else { Part::Body }))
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

/// 鼠标在 `at` 算不算还在看 `panel`：在它上面，在图标上，或者正从图标走过来。
fn reaches(at: POINT, panel: RECT, icon: RECT) -> bool {
    let inside = |left: i32, top: i32, right: i32, bottom: i32| {
        (left..right).contains(&at.x) && (top..bottom).contains(&at.y)
    };
    inside(panel.left, panel.top, panel.right, panel.bottom)
        || inside(icon.left, icon.top, icon.right, icon.bottom)
        || inside(
            panel.left.min(icon.left),
            panel.bottom,
            panel.right.max(icon.right),
            icon.top,
        )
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
        Grid::new(ratios, room(icon(-1280), &MONITOR), 0.0)
    }

    fn rows(grid: &Grid) -> usize {
        grid.slots.last().map_or(0, |slot| slot.row + 1)
    }

    /// 卡片都在面板里，互不重叠，画面都在卡片里且保持比例。
    fn check(grid: &Grid, ratios: &[f32]) {
        assert_eq!(grid.slots.len(), ratios.len());
        let panel = grid.panel;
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
            let size = grid.panel.size;
            assert!(size.width <= room.width && size.height <= room.height);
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
        let size = grid(&[WIDESCREEN; 2]).panel.size;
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
    fn 从图标走到面板的途中都算还在看() {
        let icon = icon(-1280);
        let panel = place(grid(&[WIDESCREEN; 2]).panel.size, icon, &MONITOR).panel;
        let at = |x, y| reaches(POINT { x, y }, panel, icon);
        assert!(at(panel.left, panel.top) && at(panel.right - 1, panel.bottom - 1));
        assert!(at(-1250, panel.bottom) && at(-1250, icon.top - 1) && at(-1250, icon.bottom - 1));
        // 斜着走去最边上的那张
        assert!(at(panel.left, icon.top - 1));
        assert!(!at(panel.left, icon.top) && !at(-1250, panel.top - 1));
        assert!(!at(panel.right, panel.top) && !at(icon.right, icon.top));
    }

    #[test]
    fn 关掉几张后大小不变且不超出原来的地方() {
        for count in 2..=40 {
            let before = grid(&vec![WIDESCREEN; count]);
            let ratios = vec![WIDESCREEN; count - 1];
            let after = before.without(&ratios);
            check(&after, &ratios);
            assert_eq!(after.slots[0].picture, before.slots[0].picture);
            assert!(after.panel.size.width <= before.panel.size.width);
            assert!(after.panel.size.height <= before.panel.size.height);
            let moved = after.clone().moved_to(point(px(30.0), px(-4.0)));
            let by = moved.slots[0].card.origin - after.slots[0].card.origin;
            assert_eq!(by, moved.panel.origin);
        }
    }

    #[test]
    fn 离开的卡片不会落到面板外面() {
        let card = |x: f32| Bounds::new(point(px(x), px(6.0)), size(px(200.0), px(170.0)));
        let panel = Bounds::new(point(px(60.0), px(6.0)), size(px(400.0), px(170.0)));
        let kept = |x: f32| keep_inside(card(x), panel);
        assert_eq!(kept(0.0), card(60.0));
        assert_eq!(kept(100.0), card(100.0));
        assert_eq!(kept(390.0), card(260.0));
        // 面板比它还窄时对齐左边
        let narrow = Bounds::new(panel.origin, size(px(120.0), px(170.0)));
        assert_eq!(keep_inside(card(390.0), narrow), card(60.0));
    }

    #[test]
    fn 播放按钮在卡片下面且不超出屏幕() {
        let room = room(icon(-1280), &MONITOR);
        for count in 1..=40 {
            let ratios = vec![WIDESCREEN; count];
            let grid = Grid::new(&ratios, room, GAP + BUTTON);
            check(&grid, &ratios);
            assert!(grid.panel.size.height <= room.height);
            let cards = grid.slots.iter().map(|slot| slot.card.bottom());
            let bottom = cards.fold(px(0.0), Pixels::max);
            let buttons = Control::ALL.map(|control| button(grid.panel, control));
            assert!(buttons[0].top() >= bottom + px(GAP) - px(0.01));
            assert_eq!(buttons[0].bottom(), grid.panel.bottom() - px(PADDING));
            assert!(
                buttons[0].right() < buttons[1].left() && buttons[1].right() < buttons[2].left()
            );
        }
        // 最窄的面板也放得下
        let narrow = Grid::new(&[0.3], room, GAP + BUTTON).panel;
        let (first, last) = (
            button(narrow, Control::Previous),
            button(narrow, Control::Next),
        );
        assert!(first.left() >= px(PADDING) && last.right() <= narrow.right() - px(PADDING));
    }

    #[test]
    fn 点得中关闭按钮() {
        let grid = grid(&[WIDESCREEN; 2]);
        let card = grid.slots[1].card;
        let at = |x: f32, y: f32| grid.part_at(point(card.right() - px(x), card.top() + px(y)));
        assert_eq!(at(16.0, 16.0), Some((1, Part::Close)));
        // 贴着角也算
        assert_eq!(at(0.5, 0.0), Some((1, Part::Close)));
        assert_eq!(at(29.0, 16.0), Some((1, Part::Body)));
        assert_eq!(at(16.0, 29.0), Some((1, Part::Body)));
        assert_eq!(at(-GAP * 0.5, 16.0), None);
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
