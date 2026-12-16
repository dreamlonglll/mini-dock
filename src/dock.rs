//! 一块屏幕上的 dock 视图。
//!
//! 所有动画都在这里推进：每帧算一次弹簧和布局，直接画图标。窗口尺寸在动画期间不变。

mod bubble;
pub mod flyout;
mod glyphs;
mod marks;
pub mod menu;
mod paint;
pub mod preview;
mod tail;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use flume::Sender;
use gpui::{
    App as Gpui, Bounds, ContentMask, Context, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, RenderImage, Size, Styled as _, Task,
    Window, WindowAppearance, canvas, point, px,
};
use windows::Win32::Foundation::RECT;

use crate::{
    config::Config,
    layout::{self, Focus, Layout, Metrics, Spot},
    motion::{self, Spring, Tick},
    win::{
        shell::{Action, App, Event, Shell},
        surface::{self, Layers},
        system::{Panel, Status, System},
        tray::{Button, Marks, Tray, TrayIcon, TrayInput},
    },
};
use bubble::Bubble;
use marks::{Alert, Badge};
use paint::Palette;
use tail::Tail;

/// 全屏程序启动时机器很忙，滑出屏幕的动画可能走得很慢。最多等这么久（按原速算），到时直接藏起来
pub const SINK_LIMIT: Duration = Duration::from_millis(400);

/// 按下后横向移动超过这么多像素才算拖动
const DRAG_THRESHOLD: f32 = 6.0;
/// 点完箭头后指针移动不到这么多像素，就当作没动过
const STILL: f32 = 4.0;
/// 点得急的时候手还在动。这么快就松开、图标又没换位置的，仍然算点击
const QUICK_CLICK: Duration = Duration::from_millis(250);
/// 松手后最多带着这个速度归位（格/秒），再快会冲到邻居身上
const MAX_RELEASE: f32 = 6.0;
/// 已经开着别的应用的预览时，停这么久就换过来。不能为零：鼠标斜着走去预览的途中会擦过旁边的图标
const WARM: Duration = Duration::from_millis(100);

/// 从 dock 上弹出来、正开着的是什么。
#[derive(Debug, Clone, PartialEq)]
pub enum Raised {
    Menu,
    /// 这个应用的窗口预览，是点出来的
    Preview(String),
    /// 同上，是鼠标停在图标上弹出来的。dock 照常跟着指针走
    Browse(String),
}

pub struct DockView {
    shell: Shell,
    tray: Tray,
    system: System,
    events: Sender<Event>,
    layers: Option<Layers>,
    config: Config,
    /// 动画是否播放（配置和系统开关合并后的结果）
    plays: bool,
    /// 屏幕缩放
    scale: f32,
    /// 1 在屏幕外，0 在原位
    away: Spring,
    /// 最近一次开始滑进或滑出的时刻
    moved_at: Instant,
    start: Start,
    items: Vec<Item>,
    /// 第一份应用列表到达前为假：开机时已有的应用直接就位，不逐个弹出
    populated: bool,
    foreground: isize,
    marks: Marks,
    tail: Tail,
    bubble: Bubble,
    pointer: Point<Pixels>,
    /// 上一帧鼠标是否在 dock 上
    hovered: bool,
    /// 指针下的东西。按着的时候只认按着的那个
    hot: Option<Target>,
    /// 点过展开箭头之后，指针还停在这里没动。右边没地方时整条会往左让，箭头就从指针下移开了；这时
    /// 接着点还算点它，不会点到滑过来的图标上
    toggled: Option<Point<Pixels>>,
    /// 放大的展开程度
    magnify: Spring,
    /// 放大的中心忽然换了地方时，从旧位置滑过去的剩余距离
    drift: Spring,
    /// 右键菜单或窗口预览是从这里弹出来的。开着的时候放大停在原样，不跟着指针走，看得出是谁的
    held: Option<f32>,
    raised: Option<Raised>,
    /// 等着弹出指着的应用的预览，丢弃就是取消
    linger: Option<Task<()>>,
    /// 按过这个应用的图标，指针离开之前不再自己弹出预览：刚收起来的会马上又冒出来
    spent: Option<String>,
    /// 窗口的宽度，逻辑像素
    width: f32,
    press: Option<Press>,
    /// 最近拖过的图标，画在最上面
    lifted: Option<String>,
    last_frame: Option<Instant>,
    /// 不再用的图标，下次渲染时释放显存里的贴图
    retired: Vec<Arc<RenderImage>>,
    stats: Option<Stats>,
}

/// dock 上能用鼠标操作的东西。
#[derive(Debug, Clone, PartialEq)]
enum Target {
    Start,
    App(String),
    /// 托盘的展开箭头
    Arrow,
    Tray(u32),
    Status,
    Clock,
}

/// 按下后还没松开。
struct Press {
    button: MouseButton,
    /// 按在什么上面，空白处为空
    target: Option<Target>,
    /// 按下时指针的位置和时刻
    x: f32,
    since: Instant,
    /// 按下时图标中心和指针的距离：抓住图标的哪里，就一直是哪里
    grab: f32,
    /// 已经拖起来了
    drag: Option<Drag>,
    /// 按的是正展开着窗口预览的那个图标。按下时预览已经收了，松开时不能再展开一次
    dismisses: bool,
}

struct Drag {
    /// 拖动时图标中心和指针的距离
    grab: f32,
    /// 开始拖的时候排第几
    origin: usize,
}

/// 开始按钮。
struct Start {
    press: Spring,
    /// 开始菜单开着：1，关着：0
    open: Spring,
}

struct Item {
    app: App,
    /// 1 在场，0 已离开
    presence: Spring,
    /// 离自己的位置还差几格：换位后从原来的地方滑过去，拖动时由指针决定
    shift: Spring,
    press: Spring,
    /// 指示条：1 前台，0 后台
    active: Spring,
    badge: Badge,
    alert: Alert,
}

impl Item {
    /// 从各窗口汇总角标和请求。`settled` 为真时直接就位，不做动画。
    fn mark(&mut self, marks: &Marks, settled: bool, retired: &mut Vec<Arc<RenderImage>>) {
        let windows = self.app.windows.iter();
        let marks = windows.filter_map(|window| Some((*window, marks.get(window)?)));
        // 窗口按最近用过的排，取第一个有角标的
        let badge = marks.clone().find_map(|(_, mark)| mark.badge.clone());
        self.badge.set(badge, settled, Instant::now(), retired);
        let requests = marks.filter(|(_, mark)| mark.alert != 0);
        let requests = requests.map(|(window, mark)| (window, mark.alert));
        self.alert.set(requests.collect(), settled);
    }
}

impl DockView {
    pub fn new(
        shell: Shell,
        tray: Tray,
        system: System,
        events: Sender<Event>,
        config: Config,
        plays: bool,
        scale: f32,
    ) -> Self {
        Self {
            shell,
            tray,
            system,
            events,
            layers: None,
            config,
            plays,
            scale,
            away: Spring::at(1.0),
            moved_at: Instant::now(),
            start: Start {
                press: Spring::at(1.0),
                open: Spring::at(0.0),
            },
            items: Vec::new(),
            populated: false,
            foreground: 0,
            marks: Marks::new(),
            tail: Tail::new(),
            bubble: Bubble::new(),
            pointer: Point::default(),
            hovered: false,
            hot: None,
            toggled: None,
            magnify: Spring::at(0.0),
            drift: Spring::at(0.0),
            held: None,
            raised: None,
            linger: None,
            spent: None,
            width: 0.0,
            press: None,
            lifted: None,
            last_frame: None,
            retired: Vec::new(),
            stats: Stats::from_env(scale),
        }
    }

    pub fn attach(&mut self, layers: Layers, cx: &mut Context<Self>) {
        self.layers = Some(layers);
        cx.notify();
    }

    pub fn detach(&mut self) -> Option<Layers> {
        self.layers.take()
    }

    pub fn layers(&self) -> Option<&Layers> {
        self.layers.as_ref()
    }

    /// 滑进屏幕或滑出去；`animate` 为假时直接就位。途中改主意就从当前位置折返。窗口本身的显隐由主循环管。
    pub fn set_visible(&mut self, visible: bool, animate: bool, cx: &mut Context<Self>) {
        let away = if visible { 0.0 } else { 1.0 };
        if self.away.target() != away {
            self.away.set_target(away);
            self.moved_at = Instant::now();
        }
        if !animate {
            self.away.jump(away);
        }
        cx.notify();
    }

    /// 正要离开的话，是不是该把窗口藏起来了：已经滑出屏幕，或者等得太久。
    pub fn gone(&mut self) -> Option<bool> {
        if self.away.target() == 0.0 {
            return None;
        }
        let limit = SINK_LIMIT.div_f32(self.config.animation.speed);
        let gone = self.away.value() == 1.0 || self.moved_at.elapsed() >= limit;
        if gone {
            // 下次从屏幕外面进来
            self.away.jump(1.0);
            self.last_frame = None;
        }
        Some(gone)
    }

    pub fn set_config(&mut self, config: Config, plays: bool, cx: &mut Context<Self>) {
        self.config = config;
        self.plays = plays;
        cx.notify();
    }

    pub fn set_foreground(&mut self, window: isize, cx: &mut Context<Self>) {
        self.foreground = window;
        cx.notify();
    }

    /// 有的程序一秒换几十次图标，或者不停地改提示。看得见的部分没变就不重画。
    pub fn set_tray(&mut self, icons: &[TrayIcon], cx: &mut Context<Self>) {
        let tip = |view: &Self| view.hot.as_ref().and_then(|target| view.tail.tip(target));
        let before = tip(self);
        if self.tail.set_icons(icons, &mut self.retired) || tip(self) != before {
            cx.notify();
        }
    }

    pub fn set_marks(&mut self, marks: &Marks, cx: &mut Context<Self>) {
        self.marks.clone_from(marks);
        for item in &mut self.items {
            item.mark(&self.marks, false, &mut self.retired);
        }
        cx.notify();
    }

    pub fn set_status(&mut self, status: &Status, cx: &mut Context<Self>) {
        self.tail.set_status(status);
        cx.notify();
    }

    pub fn set_start_menu(&mut self, open: bool, cx: &mut Context<Self>) {
        self.start.open.set_target(if open { 1.0 } else { 0.0 });
        cx.notify();
    }

    /// 正按着鼠标，可能在拖图标。
    pub fn is_pressed(&self) -> bool {
        self.press.is_some()
    }

    /// 从这个 dock 上弹出来、正开着的东西变了。
    pub fn set_raised(&mut self, raised: Option<Raised>, cx: &mut Context<Self>) {
        let held = matches!(raised, Some(Raised::Menu | Raised::Preview(_)));
        if self.held.is_some() != held {
            self.hold(held.then(|| f32::from(self.pointer.x)));
        }
        if self.raised != raised {
            self.raised = raised;
            cx.notify();
        }
    }

    /// 指针是不是正在 `app` 的图标上。
    pub fn points_at(&self, app: &str) -> bool {
        matches!(&self.hot, Some(Target::App(hot)) if hot == app)
    }

    /// 换放大的中心，画面上从原来的地方滑过去。
    fn hold(&mut self, held: Option<f32>) {
        let before = self.focus();
        self.held = held;
        self.drift.nudge(before - self.focus());
    }

    /// 放大的中心该在哪里，还没算上 `drift`。
    fn focus(&self) -> f32 {
        self.held.unwrap_or(f32::from(self.pointer.x))
    }

    /// `apps` 已经按要显示的顺序排好。
    pub fn set_apps(&mut self, apps: &[App], cx: &mut Context<Self>) {
        for item in &mut self.items {
            match apps.iter().find(|app| app.id == item.app.id) {
                Some(app) => {
                    let old = std::mem::replace(&mut item.app, app.clone());
                    let replaced = old
                        .icons
                        .into_values()
                        .filter(|icon| !app.icons.values().any(|new| Arc::ptr_eq(new, icon)));
                    self.retired.extend(replaced);
                    // 离开途中又打开：从当前位置折返
                    item.presence.set_target(1.0);
                    // 窗口或它们的先后变了，该显示谁的角标也可能跟着变
                    item.mark(&self.marks, false, &mut self.retired);
                }
                None => item.presence.set_target(0.0),
            }
        }
        for (index, app) in apps.iter().enumerate() {
            if self.index(&app.id).is_some() {
                continue;
            }
            let mut presence = Spring::at(if self.populated { 0.0 } else { 1.0 });
            presence.set_target(1.0);
            let mut item = Item {
                app: app.clone(),
                presence,
                shift: Spring::at(0.0),
                press: Spring::at(1.0),
                active: Spring::at(0.0),
                badge: Badge::new(),
                alert: Alert::new(),
            };
            item.mark(&self.marks, !self.populated, &mut self.retired);
            let left = index.checked_sub(1).and_then(|i| self.index(&apps[i].id));
            self.items.insert(left.map_or(0, |left| left + 1), item);
        }
        self.populated = true;
        // 正在拖的时候以手上的顺序为准，松手后会再来一次
        if self.press.as_ref().is_none_or(|press| press.drag.is_none()) {
            self.rearrange(|items| {
                // 正在离开的图标不在 `apps` 里，跟着左边的邻居走
                let mut rank = 0;
                let mut ranked: Vec<(usize, Item)> = Vec::with_capacity(items.len());
                for item in items.drain(..) {
                    if let Some(index) = apps.iter().position(|app| app.id == item.app.id) {
                        rank = index + 1;
                    }
                    ranked.push((rank, item));
                }
                ranked.sort_by_key(|(rank, _)| *rank);
                items.extend(ranked.into_iter().map(|(_, item)| item));
            });
        }
        cx.notify();
    }

    fn index(&self, app: &str) -> Option<usize> {
        self.items.iter().position(|item| item.app.id == app)
    }

    fn presence(&self) -> Vec<f32> {
        self.items.iter().map(|i| i.presence.value()).collect()
    }

    /// 改变图标的先后。位置变了的图标从现在画着的地方滑过去。
    fn rearrange(&mut self, change: impl FnOnce(&mut Vec<Item>)) {
        let ids = self.items.iter().map(|item| item.app.id.clone());
        let before: Vec<(String, f32)> = ids.zip(layout::centers(&self.presence())).collect();
        change(&mut self.items);
        let after = layout::centers(&self.presence());
        for (item, center) in self.items.iter_mut().zip(after) {
            if let Some((_, old)) = before.iter().find(|(id, _)| *id == item.app.id) {
                item.shift.nudge(old - center);
            }
        }
    }

    fn metrics(&self) -> Metrics {
        metrics(&self.config)
    }

    /// 底板下沿离窗口底边多远，滑出屏幕的途中是负数。
    fn lift(&self) -> f32 {
        let gap = self.config.dock.gap;
        self.metrics()
            .lift(gap, self.away.value(), surface::SHADOW, self.scale)
    }

    /// 窗口里归 dock 用的部分，底边就是底板下沿。再往下是离屏幕底边的间距，滑出屏幕时从那里走。
    fn area(&self, window: &Window) -> Size<Pixels> {
        let whole = window.viewport_size();
        Size {
            height: whole.height - px(self.lift()),
            ..whole
        }
    }

    fn layout(&self, width: f32) -> (Metrics, Layout) {
        let (presence, tail) = (self.presence(), self.tail.layout());
        let apps = presence.iter().map(|p| p.max(0.0)).sum();
        let metrics = self.metrics().fit(width, apps, &tail);
        let focus = Focus {
            x: self.focus() + self.drift.value(),
            amount: self.magnify.value(),
        };
        let layout = Layout::new(width, &presence, &tail, metrics, focus);
        (metrics, layout)
    }

    /// 推进所有动画，返回是否还需要下一帧。`area` 见 [`Self::area`]。
    fn advance(&mut self, now: Instant, area: Size<Pixels>, cx: &mut Context<Self>) -> bool {
        let elapsed = self.last_frame.map(|last| now - last);
        let tick = Tick::after(elapsed, self.config.animation.speed, self.plays);
        let width = f32::from(area.width);

        let away = self.away.value();
        let (token, epsilon) = if self.away.target() > 0.5 {
            // 最后一小段只剩投影淡得看不见的边，不等它，早点把窗口藏起来
            (motion::SINK, 0.03)
        } else if self.config.dock.auto_hide {
            (motion::PEEK, 0.002)
        } else {
            (motion::RISE, 0.002)
        };
        let mut moving = self.away.tick(token, epsilon, tick);
        if away < 1.0 && self.away.value() == 1.0 {
            // 主循环退出后没人收，忽略
            let _ = self.events.send(Event::Sunk);
        }

        self.hovered = self.held.is_none() && self.layers.as_ref().is_some_and(Layers::hovered);
        if !self.hovered {
            self.let_go();
            self.toggled = None;
            if self.held.is_none() {
                self.spent = None;
            }
        }
        let dragging = self
            .press
            .as_ref()
            .is_some_and(|press| press.drag.is_some());
        let on_tail = f32::from(self.pointer.x) >= self.layout(width).1.tail();
        if self.held.is_none() {
            // 关掉动画时也不放大：位置变化本身就是动效，改用静态高亮。指针在右侧时同样不放大：那里的
            // 图标小，整条一动就点偏了
            let expanded = if self.hovered {
                dragging || !on_tail
            } else {
                // 指针去了它弹出的预览上，图标留着原样，看得出是谁的
                matches!(self.raised, Some(Raised::Browse(_)))
            };
            let expanded = expanded && self.plays;
            self.magnify.set_target(if expanded { 1.0 } else { 0.0 });
        }
        let token = if self.magnify.target() == 1.0 {
            motion::HOVER_IN
        } else {
            motion::HOVER_OUT
        };
        moving |= self.magnify.tick(token, 0.002, tick);
        moving |= self.drift.tick(motion::HOVER_IN, 0.1, tick);

        let pressed = self.press.as_ref().and_then(|press| press.target.as_ref());
        for item in &mut self.items {
            let token = if item.presence.target() > 0.5 {
                motion::ENTER
            } else {
                motion::EXIT
            };
            moving |= item.presence.tick(token, 0.004, tick);

            let held = matches!(pressed, Some(Target::App(app)) if *app == item.app.id);
            if !(held && dragging) {
                moving |= item.shift.tick(motion::SHIFT, 0.004, tick);
            }
            // 拖起来之后恢复原来的大小
            item.press.set_target(if held && !dragging && self.plays {
                motion::PRESSED_SCALE
            } else {
                1.0
            });
            moving |= item.press.tick(motion::PRESS, 0.002, tick);

            let active = item.app.windows.contains(&self.foreground);
            item.active.set_target(if active { 1.0 } else { 0.0 });
            moving |= item.active.tick(motion::INDICATOR, 0.004, tick);
            moving |= item.badge.tick(tick, &mut self.retired);
            moving |= item.alert.tick(tick);
        }
        let held = pressed == Some(&Target::Start) && self.plays;
        self.start
            .press
            .set_target(if held { motion::PRESSED_SCALE } else { 1.0 });
        moving |= self.start.press.tick(motion::PRESS, 0.002, tick);
        moving |= self.start.open.tick(motion::INDICATOR, 0.004, tick);
        moving |= self.tail.tick(tick);
        moving |= self.carry(width, tick.dt);

        // 位置都定了，再看指针下是什么：指针不动，东西也可能从它下面经过
        self.aim(area, now, cx);
        moving |= self
            .tail
            .touch(self.hot.as_ref(), self.press.is_some(), tick);
        moving |= self.bubble.tick(tick);

        if let Some(stats) = &mut self.stats {
            stats.record(elapsed, moving);
        }
        self.last_frame = moving.then_some(now);
        moving
    }

    /// 让拖着的图标跟住指针，经过别的图标时和它换位。返回是否正在拖。
    fn carry(&mut self, width: f32, dt: f32) -> bool {
        let Some((drag, index)) = self.press.as_ref().and_then(|press| self.dragged(press)) else {
            return false;
        };
        let (_, layout) = self.layout(width);
        let presence = self.presence();
        let x = f32::from(self.pointer.x) + drag.grab;
        let place = layout::hold(layout.place(x), &presence);
        let target = layout::destination(&presence, index, place);
        if target != index {
            self.rearrange(|items| {
                let item = items.remove(index);
                items.insert(target, item);
            });
        }
        let center = layout::centers(&self.presence())[target];
        let shift = &mut self.items[target].shift;
        shift.drag_to(place - center, MAX_RELEASE, dt);
        true
    }

    /// 正在拖的图标，和它现在排第几。
    fn dragged<'a>(&self, press: &'a Press) -> Option<(&'a Drag, usize)> {
        match &press.target {
            Some(Target::App(app)) => Some((press.drag.as_ref()?, self.index(app)?)),
            _ => None,
        }
    }

    /// 更新指针下的东西：告诉托盘图标的主人指针来了或者走了，换掉提示气泡的内容。
    fn aim(&mut self, area: Size<Pixels>, now: Instant, cx: &mut Context<Self>) {
        let width = f32::from(area.width);
        self.width = width;
        let mut hot = self
            .hovered
            .then(|| self.target(self.pointer, area))
            .flatten();
        if let Some(press) = &self.press {
            hot = hot.filter(|hot| press.target.as_ref() == Some(hot));
        }
        let left = std::mem::replace(&mut self.hot, hot);
        let changed = left != self.hot;
        if changed {
            if let Some(Target::Tray(icon)) = left {
                self.tell(icon, TrayInput::Leave, width);
            }
            if let Some(Target::Tray(icon)) = self.hot {
                self.tell(icon, TrayInput::Enter, width);
            }
            self.linger = None;
            if self.hot.is_some() && self.spent.as_ref().is_some_and(|app| !self.points_at(app)) {
                self.spent = None;
            }
        }
        let tip = self.hot.as_ref().and_then(|target| self.tail.tip(target));
        if self.bubble.aim(changed, tip.is_some(), now) {
            self.bubble.timer = Some(cx.spawn(async move |view, cx| {
                cx.background_executor().timer(bubble::DELAY).await;
                // 窗口可能已经关了
                let _ = view.update(cx, |view, cx| {
                    view.bubble.open();
                    cx.notify();
                });
            }));
        }
        if let Some(target) = &self.hot
            && let Some(tip) = tip
            && let Some((left, right)) = self.part(target, width)
        {
            self.bubble.follow(tip, (left + right) * 0.5);
        }
    }

    /// 鼠标动过了。指着应用的话，停一会儿就弹出它的预览。图标自己挪到鼠标下面的不算。
    fn linger(&mut self, cx: &mut Context<Self>) {
        let Some(Target::App(app)) = &self.hot else {
            return;
        };
        if self.linger.is_some() || self.spent.as_ref() == Some(app) {
            return;
        }
        let wait = match &self.raised {
            Some(Raised::Browse(shown)) if shown == app => return,
            Some(Raised::Browse(_)) => WARM,
            _ => bubble::DELAY,
        };
        let app = app.clone();
        self.linger = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(wait).await;
            // 窗口可能已经关了
            let _ = view.update(cx, |view, _| view.browse(app));
        }));
    }

    fn browse(&self, app: String) {
        // 已经按下去的，等松开再说
        if self.press.is_some() || self.held.is_some() {
            return;
        }
        let index = self.index(&app).filter(|_| self.points_at(&app));
        if let Some(icon) = index.and_then(|index| self.icon_on_screen(index, self.width)) {
            // 主循环退出后没人收，忽略
            let _ = self.events.send(Event::Browse { app, icon });
        }
    }

    /// `position` 在不在 dock 上。窗口上方还有一大截是留给提示气泡的，那里不算。
    fn inside(&self, position: Point<Pixels>, area: Size<Pixels>) -> bool {
        let (metrics, layout) = self.layout(f32::from(area.width));
        // 放大的图标会冒出底板一截
        let reach = metrics.bar_height() + metrics.overhang();
        (layout.left..layout.right).contains(&f32::from(position.x))
            && (0.0..reach).contains(&f32::from(area.height - position.y))
    }

    /// 指针在 `position` 时指着什么。
    fn target(&self, position: Point<Pixels>, area: Size<Pixels>) -> Option<Target> {
        if self.toggled.is_some() && self.tail.position(&Target::Arrow).is_some() {
            return Some(Target::Arrow);
        }
        if !self.inside(position, area) {
            return None;
        }
        let (_, layout) = self.layout(f32::from(area.width));
        match layout.spot(f32::from(position.x))? {
            Spot::Start => Some(Target::Start),
            Spot::App(index) => Some(Target::App(self.items[index].app.id.clone())),
            Spot::Part(index) => self.tail.target(index),
        }
    }

    /// 右侧的 `target` 现在画在哪里（左右边）。
    fn part(&self, target: &Target, width: f32) -> Option<(f32, f32)> {
        let index = self.tail.position(target)?;
        self.layout(width).1.parts.get(index).copied()
    }

    /// 把鼠标操作转给托盘图标的主人。
    fn tell(&self, icon: u32, input: TrayInput, width: f32) {
        // 图标可能刚好在这时离开了
        let Some((left, right)) = self.part(&Target::Tray(icon), width) else {
            return;
        };
        let Some(layers) = &self.layers else {
            return;
        };
        // 高度取整条底板：程序会贴着这个矩形弹出面板，只给图标那么大的话，面板会压住 dock
        let height = self.layout(width).0.bar_height();
        let anchor = layers.on_screen(left, right, height, self.lift(), self.scale);
        self.tray.input(icon, input, anchor);
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.held.is_some() {
            self.pointer = event.position;
            return;
        }
        self.enter(event.position);
        let held = self.press.as_ref().map(|press| press.button);
        if held.is_some() && event.pressed_button != held {
            // 松开的消息可能被别的窗口抢走
            self.let_go();
        }
        self.point_at(event.position);
        let before = self.hot.clone();
        let area = self.area(window);
        self.aim(area, Instant::now(), cx);
        if let Some(Target::Tray(icon)) = self.hot
            && self.hot == before
        {
            self.tell(icon, TrayInput::Move, f32::from(area.width));
        }
        self.linger(cx);
        cx.notify();
    }

    /// 指针从别处来到 `position`。还没收完就又移入的话，让放大中心滑过去，而不是瞬移。
    fn enter(&mut self, position: Point<Pixels>) {
        if self.hovered {
            return;
        }
        self.hovered = true;
        let from = self.focus() - f32::from(position.x) + self.drift.value();
        let visible = self.magnify.value() > 0.01;
        self.drift.jump(if visible { from } else { 0.0 });
        self.held = None;
    }

    /// 指针到了 `position`。按着图标移动得够远，就把它拖起来。
    fn point_at(&mut self, position: Point<Pixels>) {
        self.pointer = position;
        let still = |from: &Point<Pixels>| (position - *from).magnitude() < f64::from(STILL);
        self.toggled = self.toggled.filter(still);
        let Some(press) = &self.press else {
            return;
        };
        let moved = f32::from(position.x) - press.x;
        if press.drag.is_some()
            || press.button != MouseButton::Left
            || moved.abs() <= DRAG_THRESHOLD
        {
            return;
        }
        let Some(Target::App(app)) = &press.target else {
            return;
        };
        let Some(origin) = self.index(app) else {
            return;
        };
        self.lifted = Some(app.clone());
        if let Some(press) = &mut self.press {
            // 留着 `DRAG_THRESHOLD` 这点距离不补，图标才不会在拖起来的瞬间跳一下
            let grab = press.grab - DRAG_THRESHOLD.copysign(moved);
            press.drag = Some(Drag { grab, origin });
            // 图标要走了，它的预览不能留在原地
            let _ = self.events.send(Event::Pressed);
        }
    }

    /// 手势到此为止，不算点击：在 dock 外面松开，或鼠标被别的窗口抢走。
    fn let_go(&mut self) {
        if let Some(press) = self.press.take() {
            self.drop_icon(&press);
        }
    }

    /// 拖动换了位置的话，把新顺序报给主循环并返回真。
    fn drop_icon(&self, press: &Press) -> bool {
        let Some((drag, index)) = self.dragged(press) else {
            return false;
        };
        if index == drag.origin {
            return false;
        }
        let present = self.items.iter().filter(|i| i.presence.target() > 0.5);
        let apps = present.map(|item| item.app.id.clone()).collect();
        let moved = self.items[index].app.id.clone();
        log::debug!("拖动 {moved}：{} -> {index}", drag.origin);
        // 主循环退出后没人收，忽略
        let _ = self.events.send(Event::Reordered { apps, moved });
        true
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // 拖着图标时又按了别的键，不打断
        if self
            .press
            .as_ref()
            .is_some_and(|press| press.drag.is_some())
        {
            return;
        }
        let area = self.area(window);
        let width = f32::from(area.width);
        // 上一次按下没等到松开的话，就当它取消了
        self.press = None;
        self.enter(event.position);
        self.point_at(event.position);
        self.aim(area, Instant::now(), cx);
        self.bubble.dismiss();
        self.linger = None;
        self.spent = match &self.hot {
            Some(Target::App(app)) => Some(app.clone()),
            _ => None,
        };
        cx.notify();
        // 开始按钮和托盘图标的右键另有用处
        if event.button == MouseButton::Right
            && !matches!(self.hot, Some(Target::Start | Target::Tray(_)))
            && self.inside(event.position, area)
            && let Some(layers) = &self.layers
        {
            let at = layers.to_screen(event.position, self.scale);
            // 主循环退出后没人收，忽略
            let _ = self.events.send(Event::OpenMenu(at));
            self.hold(Some(f32::from(event.position.x)));
            return;
        }
        let (dismisses, keeps) = match &self.raised {
            Some(Raised::Preview(app)) => (self.points_at(app), false),
            // 预览已经自己弹出来了，点下去只是把它留住
            Some(Raised::Browse(app)) => {
                let left = event.button == MouseButton::Left;
                (false, left && self.points_at(app) && self.expands(app))
            }
            _ => (false, false),
        };
        if !keeps {
            let _ = self.events.send(Event::Pressed);
        }

        let x = f32::from(event.position.x);
        let grab = match &self.hot {
            Some(Target::App(app)) => self.index(app).map(|index| {
                let place = layout::centers(&self.presence())[index];
                let shift = self.items[index].shift.value();
                self.layout(width).1.icon(place + shift).0 - x
            }),
            _ => None,
        };
        self.press = Some(Press {
            button: event.button,
            target: self.hot.clone(),
            x,
            since: Instant::now(),
            grab: grab.unwrap_or_default(),
            drag: None,
            dismisses,
        });
        if let Some(Target::Tray(icon)) = self.hot
            && let Some(button) = tray_button(event.button)
        {
            // 连着点的第二下、第四下……算双击，和系统一样
            let input = if event.click_count.is_multiple_of(2) {
                TrayInput::Double(button)
            } else {
                TrayInput::Down(button)
            };
            self.tell(icon, input, width);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let held = self.press.as_ref().map(|press| press.button);
        if held != Some(event.button) {
            return;
        }
        let area = self.area(window);
        let width = f32::from(area.width);
        // 甩得快的时候最后一段移动还没画过，先按松手的位置换好位
        self.point_at(event.position);
        self.carry(width, motion::FIRST_FRAME);
        let over = self.target(event.position, area);
        let Some(press) = self.press.take() else {
            return;
        };
        if self.drop_icon(&press) {
            return;
        }
        let inside = self.inside(event.position, area);
        let clicked = if press.drag.is_some() {
            inside && press.since.elapsed() < QUICK_CLICK
        } else {
            over == press.target
        };
        match (press.target, press.button) {
            (Some(Target::Tray(icon)), button) => {
                if let Some(button) = tray_button(button).filter(|_| clicked) {
                    self.tell(icon, TrayInput::Up(button), width);
                }
            }
            (Some(Target::Start), MouseButton::Right) => {
                if clicked {
                    self.system.open(Panel::PowerUser);
                }
            }
            (Some(target), MouseButton::Left) if clicked && !press.dismisses => {
                self.click(&target, width);
            }
            _ => {}
        }
    }

    fn click(&mut self, target: &Target, width: f32) {
        match target {
            Target::Start => self.system.open(Panel::Start),
            Target::App(app) => self.click_app(app, width),
            Target::Arrow => {
                self.tail.toggle();
                self.toggled = Some(self.pointer);
            }
            Target::Status => self.system.open(Panel::QuickSettings),
            Target::Clock => self.system.open(Panel::Notifications),
            // 按下和松开已经分别转给了它的主人
            Target::Tray(_) => {}
        }
    }

    /// 点 `app` 的图标是不是会展开它的窗口。
    fn expands(&self, app: &str) -> bool {
        let item = self.index(app).map(|index| &self.items[index]);
        let action = item.and_then(|item| click_action(&item.app.windows, self.foreground));
        action == Some(Click::Expand)
    }

    fn click_app(&mut self, app: &str, width: f32) {
        let Some(index) = self.index(app) else {
            return;
        };
        let action = click_action(&self.items[index].app.windows, self.foreground);
        log::debug!("点击 {app}：{action:?}");
        match action {
            Some(Click::Activate(window)) => self.shell.activate(window),
            Some(Click::Minimize(window)) => self.shell.act(window, Action::Minimize),
            Some(Click::Expand) => {
                if let Some(icon) = self.icon_on_screen(index, width) {
                    let app = app.to_owned();
                    // 主循环退出后没人收，忽略
                    let _ = self.events.send(Event::OpenPreview { app, icon });
                    self.hold(Some(f32::from(self.pointer.x)));
                }
            }
            None => {}
        }
    }

    /// 第 `index` 个图标现在占着屏幕上的哪一块，物理像素。至少和底板一样高，弹在它上方的东西才不会压住 dock。
    fn icon_on_screen(&self, index: usize, width: f32) -> Option<RECT> {
        let (metrics, layout) = self.layout(width);
        let place = layout::centers(&self.presence())[index];
        let (center, scale) = layout.icon(place + self.items[index].shift.value());
        let (bar, side) = (metrics.bar_height(), metrics.icon * scale);
        let height = bar.max(bar - metrics.baseline(bar) + side);
        let (left, right) = (center - side * 0.5, center + side * 0.5);
        let layers = self.layers.as_ref()?;
        Some(layers.on_screen(left, right, height, self.lift(), self.scale))
    }

    /// 每次更新之后收拾一遍。藏着的窗口、没引起重画的更新都不会出帧，换下来的贴图只有在这里才还得回去。
    pub fn tidy(&mut self, window: &mut Window) {
        if self.away.value() == 1.0 && self.away.target() == 1.0 {
            // 没人看着，来的和走的直接就位。请求注意的不动，留到 dock 回来时再闪
            let settle = Tick {
                dt: 0.0,
                plays: false,
            };
            for item in &mut self.items {
                item.presence.tick(motion::EXIT, 0.0, settle);
                item.badge.tick(settle, &mut self.retired);
            }
            self.tail.tick(settle);
        }
        self.sweep(window);
    }

    /// 移除已经完全离开的图标，释放显存里不再用的贴图。
    fn sweep(&mut self, window: &mut Window) {
        let gone = |item: &mut Item| item.presence.target() == 0.0 && item.presence.value() == 0.0;
        for item in self.items.extract_if(.., gone) {
            self.retired.extend(item.app.icons.into_values());
            self.retired.extend(item.badge.into_images());
        }
        self.tail.sweep(&mut self.retired);
        for icon in self.retired.drain(..) {
            if let Err(error) = window.drop_image(icon) {
                log::warn!("释放图标失败：{error}");
            }
        }
    }

    fn paint(&self, area: Size<Pixels>, palette: Palette, window: &mut Window, cx: &mut Gpui) {
        let (metrics, layout) = self.layout(f32::from(area.width));
        let height = f32::from(area.height);
        let bar = metrics.bar_height();
        for (x, strength) in &layout.dividers {
            paint::divider(
                *x,
                height - bar * 0.5,
                metrics.zoom,
                *strength,
                palette,
                window,
            );
        }
        self.paint_start(&layout, metrics, height, palette, window);
        self.paint_apps(&layout, metrics, height, palette, window, cx);
        self.tail
            .paint(&layout, metrics, height, palette, window, cx);
        self.bubble.paint(height - bar, palette, window, cx);
    }

    /// 指着和按着图标时的静态高亮，只在关掉动画或者不放大时用：平时靠放大和缩小就看得出来。
    fn highlight(&self, target: &Target) -> f32 {
        let magnifies = self.plays && self.config.animation.magnify > 1.0;
        if magnifies || self.hot.as_ref() != Some(target) {
            0.0
        } else if self.press.is_some() {
            0.18
        } else {
            0.1
        }
    }

    fn paint_start(
        &self,
        layout: &Layout,
        metrics: Metrics,
        height: f32,
        palette: Palette,
        window: &mut Window,
    ) {
        let (center, scale) = layout.icon(layout.start);
        let side = metrics.icon * scale;
        let center = point(px(center), px(metrics.baseline(height) - side * 0.5));
        let tint = self
            .highlight(&Target::Start)
            .max(0.14 * self.start.open.value());
        paint::plate(
            center,
            side,
            metrics.zoom,
            palette.ink.opacity(tint),
            window,
        );
        glyphs::logo(center, side * self.start.press.value(), palette, window);
    }

    fn paint_apps(
        &self,
        layout: &Layout,
        metrics: Metrics,
        height: f32,
        palette: Palette,
        window: &mut Window,
        cx: &mut Gpui,
    ) {
        let icon_px = icon_px(&self.config, self.scale);
        let centers = layout::centers(&self.presence());
        let mut items: Vec<(&Item, f32)> = self.items.iter().zip(centers).collect();
        items.sort_by_key(|(item, _)| self.lifted.as_ref() == Some(&item.app.id));
        for (item, place) in items {
            let (center, scale) = layout.icon(place + item.shift.value());
            let whole = metrics.icon * scale;
            let side = whole * item.press.value();
            // 出现时从底板下沿升上来，离开时沉下去，出界部分由底板边缘裁掉
            let baseline = metrics.baseline(height);
            let sunk = (1.0 - item.presence.value()) * (height - baseline + side);
            // 按压时以图标中心收缩，其余时候以底边为准放大
            let center = point(px(center), px(baseline + sunk - whole * 0.5));
            let bounds = paint::square(center, side);

            let alert = palette.alert().opacity(item.alert.level());
            let highlight = self.highlight(&Target::App(item.app.id.clone()));
            for color in [alert, palette.ink.opacity(highlight)] {
                paint::plate(center, whole, metrics.zoom, color, window);
            }

            let image = item.app.icon(icon_px);
            paint::picture(image, bounds, 1.0, window, cx);
            paint::badge(&item.badge, bounds, metrics.zoom, palette, window, cx);
            let y = metrics.indicator_y(height) + sunk;
            let active = item.active.value();
            paint::indicator(
                point(center.x, px(y)),
                active,
                metrics.zoom,
                palette,
                window,
            );
        }
    }
}

impl Render for DockView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.tail.measure(window);
        let area = self.area(window);
        if self.advance(Instant::now(), area, cx) {
            window.request_animation_frame();
        }
        self.sweep(window);
        // 刚走了一步，重新量
        let area = self.area(window);

        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let (metrics, layout) = self.layout(f32::from(area.width));
        if let Some(layers) = &self.layers {
            layers.set_theme(self.config.dock.backdrop, dark);
            let (height, lift) = (metrics.bar_height(), self.lift());
            let bar = layers.on_screen(layout.left, layout.right, height, lift, self.scale);
            layers.place_plate(bar, (metrics.radius() * self.scale).round() as i32);
        }

        let view = cx.entity();
        let moved = cx.listener(Self::mouse_moved);
        let pressed = cx.listener(Self::mouse_down);
        let released = cx.listener(Self::mouse_up);
        canvas(
            |_, _, _| {},
            move |bounds, (), window, cx| {
                // 拖动时指针会离开窗口，元素自己的监听收不到，所以直接挂在窗口上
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
                let bounds = Bounds::new(bounds.origin, area);
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    view.update(cx, |view, cx| {
                        view.paint(area, Palette::new(dark), window, cx);
                    });
                });
            },
        )
        .size_full()
    }
}

pub fn metrics(config: &Config) -> Metrics {
    Metrics {
        icon: config.dock.icon_size,
        magnify: config.animation.magnify,
        zoom: 1.0,
    }
}

/// 图标贴图的边长。取静止尺寸的两倍：gpui 的图集没有 mipmap，缩小超过一半会有锯齿；
/// 两倍又正好给 [`paint::picture`] 的亚像素裁剪留出精度。
pub fn icon_px(config: &Config, scale: f32) -> u32 {
    (config.dock.icon_size * scale * 2.0).round() as u32
}

#[derive(Debug, PartialEq)]
enum Click {
    Activate(isize),
    Minimize(isize),
    /// 在图标上方展开各个窗口，让用户挑
    Expand,
}

/// 点击的效果和系统任务栏一致：不在前台就切过去，已在前台就最小化；有多个窗口时展开来挑。
fn click_action(windows: &[isize], foreground: isize) -> Option<Click> {
    match *windows {
        [] => None,
        [window] if window == foreground => Some(Click::Minimize(window)),
        [window] => Some(Click::Activate(window)),
        _ => Some(Click::Expand),
    }
}

/// 托盘图标只理会这三个键。
fn tray_button(button: MouseButton) -> Option<Button> {
    match button {
        MouseButton::Left => Some(Button::Left),
        MouseButton::Right => Some(Button::Right),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Navigate(_) => None,
    }
}

/// 帧间隔统计，`MINI_DOCK_STATS=1` 时打开：每段动画结束后往日志里写一行。
struct Stats {
    scale: f32,
    frames: Vec<Duration>,
}

impl Stats {
    fn from_env(scale: f32) -> Option<Self> {
        std::env::var_os("MINI_DOCK_STATS").map(|_| Self {
            scale,
            frames: Vec::new(),
        })
    }

    fn record(&mut self, elapsed: Option<Duration>, moving: bool) {
        self.frames.extend(elapsed);
        if moving || self.frames.is_empty() {
            return;
        }
        self.frames.sort_unstable();
        let total: Duration = self.frames.iter().sum();
        let at = |q: f32| self.frames[((self.frames.len() - 1) as f32 * q) as usize];
        let ms = |d: Duration| d.as_secs_f32() * 1000.0;
        log::info!(
            "动画统计 缩放={} 帧数={} 平均={:.1}fps p50={:.1}ms p95={:.1}ms 最长={:.1}ms",
            self.scale,
            self.frames.len(),
            self.frames.len() as f32 / total.as_secs_f32(),
            ms(at(0.5)),
            ms(at(0.95)),
            ms(at(1.0)),
        );
        self.frames.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 点击效果() {
        assert_eq!(click_action(&[], 1), None);
        assert_eq!(click_action(&[1], 9), Some(Click::Activate(1)));
        assert_eq!(click_action(&[1], 1), Some(Click::Minimize(1)));
        // 在不在前台都展开
        assert_eq!(click_action(&[2, 1], 9), Some(Click::Expand));
        assert_eq!(click_action(&[2, 1], 2), Some(Click::Expand));
    }
}
