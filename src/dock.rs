//! 一块屏幕上的 dock 视图。
//!
//! 所有动画都在这里推进：每帧算一次弹簧和布局，直接画图标。窗口尺寸在动画期间不变。

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use flume::Sender;
use gpui::{
    BorderStyle, Bounds, ContentMask, Context, Hsla, InteractiveElement as _, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Render,
    RenderImage, Styled as _, Window, WindowAppearance, canvas, div, point, px, quad, size,
    transparent_black, white,
};

use crate::{
    config::Config,
    layout::{self, Focus, Layout, Metrics},
    motion::{self, Spring, Tick},
    win::{
        shell::{App, Event, Shell},
        surface::Layers,
        system::{Status, System},
        tray::{Marks, Tray, TrayIcon},
    },
};

/// 停下来之后的第一帧没有上一帧可比，按 60Hz 起步
const FIRST_FRAME: f32 = 1.0 / 60.0;
/// 卡顿后单帧最多推进这么久，免得动画一步跳完
const MAX_FRAME: f32 = 1.0 / 20.0;

/// 按下后横向移动超过这么多像素才算拖动
const DRAG_THRESHOLD: f32 = 6.0;
/// 点得急的时候手还在动。这么快就松开、图标又没换位置的，仍然算点击
const QUICK_CLICK: Duration = Duration::from_millis(250);
/// 松手后最多带着这个速度归位（格/秒），再快会冲到邻居身上
const MAX_RELEASE: f32 = 6.0;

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
    items: Vec<Item>,
    /// 第一份应用列表到达前为假：开机时已有的应用直接就位，不逐个弹出
    populated: bool,
    foreground: isize,
    pointer: f32,
    /// 上一帧鼠标是否在 dock 上
    hovered: bool,
    /// 放大的展开程度
    magnify: Spring,
    /// 收回途中从另一处重新移入时，放大中心从旧位置滑到指针处的剩余距离
    drift: Spring,
    press: Option<Press>,
    /// 最近拖过的图标，画在最上面
    lifted: Option<String>,
    last_frame: Option<Instant>,
    /// 不再用的图标，下次渲染时释放显存里的贴图
    retired: Vec<Arc<RenderImage>>,
    stats: Option<Stats>,
}

/// 鼠标左键按下后还没松开。
struct Press {
    app: String,
    /// 按下时指针的位置和时刻
    x: f32,
    since: Instant,
    /// 按下时图标中心和指针的距离：抓住图标的哪里，就一直是哪里
    grab: f32,
    /// 已经拖起来了
    drag: Option<Drag>,
}

struct Drag {
    /// 拖动时图标中心和指针的距离
    grab: f32,
    /// 开始拖的时候排第几
    origin: usize,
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
            items: Vec::new(),
            populated: false,
            foreground: 0,
            pointer: 0.0,
            hovered: false,
            magnify: Spring::at(0.0),
            drift: Spring::at(0.0),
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

    pub fn set_config(&mut self, config: Config, plays: bool, cx: &mut Context<Self>) {
        self.config = config;
        self.plays = plays;
        cx.notify();
    }

    pub fn set_foreground(&mut self, window: isize, cx: &mut Context<Self>) {
        self.foreground = window;
        cx.notify();
    }

    pub fn set_tray(&mut self, _icons: &[TrayIcon], cx: &mut Context<Self>) {
        cx.notify();
    }

    pub fn set_marks(&mut self, _marks: &Marks, cx: &mut Context<Self>) {
        cx.notify();
    }

    pub fn set_status(&mut self, _status: &Status, cx: &mut Context<Self>) {
        cx.notify();
    }

    pub fn set_start_menu(&mut self, _open: bool, cx: &mut Context<Self>) {
        cx.notify();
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
            let item = Item {
                app: app.clone(),
                presence,
                shift: Spring::at(0.0),
                press: Spring::at(1.0),
                active: Spring::at(0.0),
            };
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

    fn layout(&self, width: f32) -> (Metrics, Layout) {
        let metrics = self.metrics().fit(width, self.items.len());
        let focus = Focus {
            x: self.pointer + self.drift.value(),
            amount: self.magnify.value(),
        };
        let layout = Layout::new(width, &self.presence(), metrics, focus);
        (metrics, layout)
    }

    /// 推进所有动画，返回是否还需要下一帧。`width` 是窗口宽度。
    fn advance(&mut self, now: Instant, width: f32) -> bool {
        let elapsed = self.last_frame.map(|last| now - last);
        let tick = Tick {
            dt: elapsed.map_or(FIRST_FRAME, |e| e.as_secs_f32().min(MAX_FRAME))
                * self.config.animation.speed,
            plays: self.plays,
        };

        self.hovered = self.layers.as_ref().is_some_and(Layers::hovered);
        if !self.hovered {
            self.let_go();
        }
        // 关掉动画时也不放大：位置变化本身就是动效，改用静态高亮
        let expanded = self.hovered && self.plays;
        self.magnify.set_target(if expanded { 1.0 } else { 0.0 });
        let token = if expanded {
            motion::HOVER_IN
        } else {
            motion::HOVER_OUT
        };
        let mut moving = self.magnify.tick(token, 0.002, tick);
        moving |= self.drift.tick(motion::HOVER_IN, 0.1, tick);

        for item in &mut self.items {
            let token = if item.presence.target() > 0.5 {
                motion::ENTER
            } else {
                motion::EXIT
            };
            moving |= item.presence.tick(token, 0.004, tick);

            let press = self.press.as_ref().filter(|p| p.app == item.app.id);
            let dragged = press.is_some_and(|press| press.drag.is_some());
            if !dragged {
                moving |= item.shift.tick(motion::SHIFT, 0.004, tick);
            }
            // 拖起来之后恢复原来的大小
            let pressed = press.is_some() && !dragged;
            item.press.set_target(if pressed && self.plays {
                motion::PRESSED_SCALE
            } else {
                1.0
            });
            moving |= item.press.tick(motion::PRESS, 0.002, tick);

            let active = item.app.windows.contains(&self.foreground);
            item.active.set_target(if active { 1.0 } else { 0.0 });
            moving |= item.active.tick(motion::INDICATOR, 0.004, tick);
        }
        moving |= self.carry(width, tick.dt);

        if let Some(stats) = &mut self.stats {
            stats.record(elapsed, moving);
        }
        self.last_frame = moving.then_some(now);
        moving
    }

    /// 让拖着的图标跟住指针，经过别的图标时和它换位。返回是否正在拖。
    fn carry(&mut self, width: f32, dt: f32) -> bool {
        let Some(press) = &self.press else {
            return false;
        };
        let (Some(drag), Some(index)) = (&press.drag, self.index(&press.app)) else {
            return false;
        };
        let (_, layout) = self.layout(width);
        let presence = self.presence();
        let place = layout::hold(layout.place(self.pointer + drag.grab), &presence);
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

    fn mouse_moved(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let x = f32::from(event.position.x);
        if !self.hovered {
            self.hovered = true;
            // 还没收完就从别处移入：让放大中心滑过去，而不是瞬移
            let from = self.pointer + self.drift.value();
            let visible = self.magnify.value() > 0.01;
            self.drift.jump(if visible { from - x } else { 0.0 });
        }
        if event.pressed_button != Some(MouseButton::Left) {
            // 松开的消息可能被别的窗口抢走
            self.let_go();
        }
        self.point_at(x);
        cx.notify();
    }

    /// 指针到了 `x`。按着图标移动得够远，就把它拖起来。
    fn point_at(&mut self, x: f32) {
        self.pointer = x;
        let Some(press) = &self.press else {
            return;
        };
        let moved = x - press.x;
        if press.drag.is_some() || moved.abs() <= DRAG_THRESHOLD {
            return;
        }
        let Some(origin) = self.index(&press.app) else {
            return;
        };
        self.lifted = Some(press.app.clone());
        if let Some(press) = &mut self.press {
            // 留着 `DRAG_THRESHOLD` 这点距离不补，图标才不会在拖起来的瞬间跳一下
            let grab = press.grab - DRAG_THRESHOLD.copysign(moved);
            press.drag = Some(Drag { grab, origin });
        }
    }

    /// 松手。甩得快的时候最后一段移动还没画过，先按松手的位置换好位。
    fn released_at(&mut self, x: Pixels, window: &Window) {
        let width = f32::from(window.viewport_size().width);
        self.point_at(f32::from(x));
        self.carry(width, FIRST_FRAME);
    }

    /// 手势到此为止，不算点击：在 dock 外面松开，或鼠标被别的窗口抢走。
    fn let_go(&mut self) {
        if let Some(press) = self.press.take() {
            self.drop_icon(&press);
        }
    }

    /// 拖动换了位置的话，把新顺序报给主循环并返回真。
    fn drop_icon(&self, press: &Press) -> bool {
        let (Some(drag), Some(index)) = (&press.drag, self.index(&press.app)) else {
            return false;
        };
        if index == drag.origin {
            return false;
        }
        let present = self.items.iter().filter(|i| i.presence.target() > 0.5);
        let apps = present.map(|item| item.app.id.clone()).collect();
        log::debug!("拖动 {}：{} -> {index}", press.app, drag.origin);
        // 主循环退出后没人收，忽略
        let _ = self.events.send(Event::Reordered {
            apps,
            moved: press.app.clone(),
        });
        true
    }

    fn hit(&self, x: Pixels, window: &Window) -> Option<&Item> {
        let (_, layout) = self.layout(f32::from(window.viewport_size().width));
        self.items.get(layout.hit(f32::from(x))?)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let x = f32::from(event.position.x);
        let (_, layout) = self.layout(f32::from(window.viewport_size().width));
        let centers = layout::centers(&self.presence());
        self.press = layout.hit(x).map(|index| {
            let item = &self.items[index];
            let (center, _) = layout.icon(centers[index] + item.shift.value());
            Press {
                app: item.app.id.clone(),
                x,
                since: Instant::now(),
                grab: center - x,
                drag: None,
            }
        });
        cx.notify();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        self.released_at(event.position.x, window);
        let Some(press) = self.press.take() else {
            return;
        };
        if self.drop_icon(&press) {
            return;
        }
        let clicked = if press.drag.is_some() {
            press.since.elapsed() < QUICK_CLICK
        } else {
            let hit = self.hit(event.position.x, window);
            hit.is_some_and(|item| item.app.id == press.app)
        };
        let item = self.index(&press.app).map(|index| &self.items[index]);
        let Some(item) = item.filter(|_| clicked) else {
            return;
        };
        let action = click_action(&item.app.windows, self.foreground);
        log::debug!("点击 {}：{action:?}", item.app.id);
        match action {
            Some(Click::Activate(window)) => self.shell.activate(window),
            Some(Click::Minimize(window)) => self.shell.minimize(window),
            None => {}
        }
    }

    /// 移除已经完全离开的图标，释放显存里不再用的贴图。
    fn sweep(&mut self, window: &mut Window) {
        let gone = |item: &mut Item| item.presence.target() == 0.0 && item.presence.value() == 0.0;
        for item in self.items.extract_if(.., gone) {
            self.retired.extend(item.app.icons.into_values());
        }
        for icon in self.retired.drain(..) {
            if let Err(error) = window.drop_image(icon) {
                log::warn!("释放图标失败：{error}");
            }
        }
    }

    fn scene(&self, width: f32, height: f32, dark: bool) -> (Layout, Vec<Sprite>) {
        let (metrics, layout) = self.layout(width);
        let icon_px = icon_px(&self.config, self.scale);
        let hit = (self.hovered && !self.plays)
            .then(|| layout.hit(self.pointer))
            .flatten();
        let centers = layout::centers(&self.presence());
        let mut sprites: Vec<(bool, Sprite)> = self
            .items
            .iter()
            .zip(centers)
            .enumerate()
            .map(|(index, (item, place))| {
                let presence = item.presence.value();
                let (center, scale) = layout.icon(place + item.shift.value());
                let side = metrics.icon * scale * item.press.value();
                // 出现时从底板下沿升上来，离开时沉下去，出界部分由底板边缘裁掉
                let baseline = metrics.baseline(height);
                let sunk = (1.0 - presence) * (height - baseline + side);
                // 按压时以图标中心收缩，其余时候以底边为准放大
                let bottom =
                    baseline + sunk - metrics.icon * scale * (1.0 - item.press.value()) * 0.5;
                let active = item.active.value();
                let ink = if dark { white() } else { gpui::black() };
                let sprite = Sprite {
                    image: item.app.icon(icon_px).cloned(),
                    left: center - side * 0.5,
                    top: bottom - side,
                    side,
                    highlight: (hit == Some(index)).then(|| ink.opacity(0.1)),
                    indicator: Indicator {
                        center: point(px(center), px(metrics.indicator_y(height) + sunk)),
                        width: 5.0 + 11.0 * active,
                        color: ink.opacity(0.45 + 0.45 * active),
                        halo: if dark { gpui::black() } else { white() }.opacity(0.35),
                    },
                };
                (self.lifted.as_ref() == Some(&item.app.id), sprite)
            })
            .collect();
        sprites.sort_by_key(|(lifted, _)| *lifted);
        let sprites = sprites.into_iter().map(|(_, sprite)| sprite).collect();
        (layout, sprites)
    }
}

impl Render for DockView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        if self.advance(Instant::now(), width) {
            window.request_animation_frame();
        }
        self.sweep(window);

        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let (layout, sprites) = self.scene(width, height, dark);
        let metrics = self.metrics();
        if let Some(layers) = &self.layers {
            layers.set_theme(self.config.dock.backdrop, dark);
            layers.place_plate(
                layout.left,
                layout.right,
                metrics.bar_height(),
                metrics.radius(),
                self.scale,
            );
        }

        let moved = cx.listener(Self::mouse_moved);
        div()
            .id("dock")
            .size_full()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    this.released_at(event.position.x, window);
                    this.let_go();
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, _: &MouseUpEvent, _, _| this.shell.show_menu()),
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
                        // 拖动时指针会离开窗口，元素自己的 `on_mouse_move` 收不到
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase.capture() {
                                moved(event, window, cx);
                            }
                        });
                        window.with_content_mask(Some(ContentMask { bounds }), |window| {
                            for sprite in &sprites {
                                sprite.paint(window);
                            }
                        });
                    },
                )
                .size_full(),
            )
    }
}

pub fn metrics(config: &Config) -> Metrics {
    Metrics {
        icon: config.dock.icon_size,
        magnify: config.animation.magnify,
    }
}

/// 图标贴图的边长。取静止尺寸的两倍：gpui 的图集没有 mipmap，缩小超过一半会有锯齿；
/// 两倍又正好给 [`Sprite::paint`] 的亚像素裁剪留出精度。
pub fn icon_px(config: &Config, scale: f32) -> u32 {
    (config.dock.icon_size * scale * 2.0).round() as u32
}

#[derive(Debug, PartialEq)]
enum Click {
    Activate(isize),
    Minimize(isize),
}

/// 点击的效果和系统任务栏一致：不在前台就切过去，已在前台就最小化；有多个窗口时轮流切换。
/// `windows` 按 Z 序，最近用过的在前。
fn click_action(windows: &[isize], foreground: isize) -> Option<Click> {
    let first = *windows.first()?;
    if !windows.contains(&foreground) {
        return Some(Click::Activate(first));
    }
    Some(if windows.len() == 1 {
        Click::Minimize(foreground)
    } else {
        // 最久没用的那个，连续点击就能走遍所有窗口
        Click::Activate(*windows.iter().rev().find(|w| **w != foreground)?)
    })
}

struct Sprite {
    image: Option<Arc<RenderImage>>,
    left: f32,
    top: f32,
    side: f32,
    highlight: Option<Hsla>,
    indicator: Indicator,
}

struct Indicator {
    center: gpui::Point<Pixels>,
    width: f32,
    color: Hsla,
    /// 反色的描边：玻璃很透，背后和指示条一样深浅时靠它看清
    halo: Hsla,
}

impl Sprite {
    fn paint(&self, window: &mut Window) {
        let whole = Bounds::new(
            point(px(self.left), px(self.top)),
            size(px(self.side), px(self.side)),
        );
        if let Some(color) = self.highlight {
            fill(whole.dilate(px(3.0)), 6.0, color, window);
        }
        match &self.image {
            Some(image) => {
                // gpui 会把贴图的边吸附到整数像素，慢速移动时一格一格地跳。只画完整覆盖的像素，
                // 让它去裁贴图，位移就有半个像素的精度
                let visible = inner_pixels(whole, window.scale_factor());
                let painted =
                    window.paint_image(visible, whole, 0.0.into(), image.clone(), 0, false);
                if let Err(error) = painted {
                    log::error!("画图标失败：{error}");
                }
            }
            None => fill(
                whole.dilate(px(-4.0)),
                8.0,
                gpui::opaque_grey(0.5, 0.6),
                window,
            ),
        }
        let height = 3.0;
        let Indicator {
            center,
            width,
            color,
            halo,
        } = self.indicator;
        let bar = Bounds::new(
            point(center.x - px(width * 0.5), center.y - px(height * 0.5)),
            size(px(width), px(height)),
        );
        fill(bar.dilate(px(1.0)), height * 0.5 + 1.0, halo, window);
        fill(bar, height * 0.5, color, window);
    }
}

fn fill(bounds: Bounds<Pixels>, radius: f32, color: Hsla, window: &mut Window) {
    window.paint_quad(quad(
        bounds,
        px(radius),
        color,
        px(0.0),
        transparent_black(),
        BorderStyle::default(),
    ));
}

/// 完全落在 `bounds` 里的设备像素组成的矩形。
fn inner_pixels(bounds: Bounds<Pixels>, scale: f32) -> Bounds<Pixels> {
    // 容差吸收浮点误差，让本来就对齐的边保持原样
    let inward = |v: Pixels| px((f32::from(v) * scale - 0.01).ceil() / scale);
    let outward = |v: Pixels| px((f32::from(v) * scale + 0.01).floor() / scale);
    Bounds::from_corners(
        point(inward(bounds.left()), inward(bounds.top())),
        point(outward(bounds.right()), outward(bounds.bottom())),
    )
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
        assert_eq!(click_action(&[2, 1], 9), Some(Click::Activate(2)));
    }

    #[test]
    fn 连续点击走遍所有窗口() {
        // 每次激活都会把那个窗口提到 Z 序最前
        let mut order = vec![1, 2, 3];
        let mut visited = Vec::new();
        for _ in 0..3 {
            let Some(Click::Activate(next)) = click_action(&order, order[0]) else {
                panic!("多窗口时不应最小化");
            };
            order.retain(|w| *w != next);
            order.insert(0, next);
            visited.push(next);
        }
        visited.sort_unstable();
        assert_eq!(visited, [1, 2, 3]);
    }

    #[test]
    fn 对齐的边不被裁掉() {
        let bounds = Bounds::new(point(px(8.0), px(4.0)), size(px(40.0), px(40.0)));
        assert_eq!(inner_pixels(bounds, 1.0), bounds);
        assert_eq!(inner_pixels(bounds, 1.25), bounds);
    }

    #[test]
    fn 不对齐的边向内收() {
        let bounds = Bounds::new(point(px(8.3), px(4.6)), size(px(40.0), px(40.0)));
        let inner = inner_pixels(bounds, 1.0);
        assert_eq!(inner.left(), px(9.0));
        assert_eq!(inner.right(), px(48.0));
        assert_eq!(inner.top(), px(5.0));
        assert_eq!(inner.bottom(), px(44.0));
    }
}
