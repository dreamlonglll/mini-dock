//! 一块屏幕上的 dock 视图。
//!
//! 所有动画都在这里推进：每帧算一次弹簧和布局，直接画图标。窗口尺寸在动画期间不变。

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    BorderStyle, Bounds, ContentMask, Context, Hsla, InteractiveElement as _, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Render,
    RenderImage, Styled as _, Window, WindowAppearance, canvas, div, point, px, quad, size,
    transparent_black, white,
};

use crate::{
    config::Config,
    layout::{Focus, Layout, Metrics},
    motion::{self, Spring, Tick},
    win::{
        shell::{App, Shell},
        surface::Layers,
    },
};

/// 停下来之后的第一帧没有上一帧可比，按 60Hz 起步
const FIRST_FRAME: f32 = 1.0 / 60.0;
/// 卡顿后单帧最多推进这么久，免得动画一步跳完
const MAX_FRAME: f32 = 1.0 / 20.0;

pub struct DockView {
    shell: Shell,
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
    pressed: Option<String>,
    last_frame: Option<Instant>,
    /// 不再用的图标，下次渲染时释放显存里的贴图
    retired: Vec<Arc<RenderImage>>,
    stats: Option<Stats>,
}

struct Item {
    app: App,
    /// 1 在场，0 已离开
    presence: Spring,
    press: Spring,
    /// 指示条：1 前台，0 后台
    active: Spring,
}

impl DockView {
    pub fn new(shell: Shell, config: Config, plays: bool, scale: f32) -> Self {
        Self {
            shell,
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
            pressed: None,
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
        for app in apps {
            if self.items.iter().any(|item| item.app.id == app.id) {
                continue;
            }
            let mut presence = Spring::at(if self.populated { 0.0 } else { 1.0 });
            presence.set_target(1.0);
            self.items.push(Item {
                app: app.clone(),
                presence,
                press: Spring::at(1.0),
                active: Spring::at(0.0),
            });
        }
        self.populated = true;
        cx.notify();
    }

    fn metrics(&self) -> Metrics {
        metrics(&self.config)
    }

    fn layout(&self, width: f32) -> (Metrics, Layout) {
        let metrics = self.metrics().fit(width, self.items.len());
        let presence: Vec<f32> = self.items.iter().map(|i| i.presence.value()).collect();
        let focus = Focus {
            x: self.pointer + self.drift.value(),
            amount: self.magnify.value(),
        };
        (metrics, Layout::new(width, &presence, metrics, focus))
    }

    /// 推进所有弹簧，返回是否还需要下一帧。
    fn advance(&mut self, now: Instant) -> bool {
        let elapsed = self.last_frame.map(|last| now - last);
        let tick = Tick {
            dt: elapsed.map_or(FIRST_FRAME, |e| e.as_secs_f32().min(MAX_FRAME))
                * self.config.animation.speed,
            plays: self.plays,
        };

        self.hovered = self.layers.as_ref().is_some_and(Layers::hovered);
        if !self.hovered {
            self.pressed = None;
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

            let pressed = self.pressed.as_ref() == Some(&item.app.id);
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

        if let Some(stats) = &mut self.stats {
            stats.record(elapsed, moving);
        }
        self.last_frame = moving.then_some(now);
        moving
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
        self.pointer = x;
        cx.notify();
    }

    fn hit(&self, x: Pixels, window: &Window) -> Option<&Item> {
        let (_, layout) = self.layout(f32::from(window.viewport_size().width));
        self.items.get(layout.hit(f32::from(x))?)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.pressed = self
            .hit(event.position.x, window)
            .map(|item| item.app.id.clone());
        cx.notify();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let pressed = self.pressed.take();
        cx.notify();
        let Some(item) = self.hit(event.position.x, window) else {
            return;
        };
        // 在别处按下、拖到这里松开的不算点击
        if pressed.as_ref() != Some(&item.app.id) {
            return;
        }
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
        let sprites = self
            .items
            .iter()
            .zip(&layout.slots)
            .enumerate()
            .map(|(index, (item, slot))| {
                let presence = item.presence.value();
                let side = metrics.icon * slot.scale * item.press.value();
                // 出现时从底板下沿升上来，离开时沉下去，出界部分由底板边缘裁掉
                let baseline = metrics.baseline(height);
                let sunk = (1.0 - presence) * (height - baseline + side);
                // 按压时以图标中心收缩，其余时候以底边为准放大
                let bottom =
                    baseline + sunk - metrics.icon * slot.scale * (1.0 - item.press.value()) * 0.5;
                let active = item.active.value();
                let ink = if dark { white() } else { gpui::black() };
                Sprite {
                    image: item.app.icon(icon_px).cloned(),
                    left: slot.center() - side * 0.5,
                    top: bottom - side,
                    side,
                    highlight: (hit == Some(index)).then(|| ink.opacity(0.1)),
                    indicator: Indicator {
                        center: point(px(slot.center()), px(metrics.indicator_y(height) + sunk)),
                        width: 5.0 + 11.0 * active,
                        color: ink.opacity(0.45 + 0.45 * active),
                        halo: if dark { gpui::black() } else { white() }.opacity(0.35),
                    },
                }
            })
            .collect();
        (layout, sprites)
    }
}

impl Render for DockView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.advance(Instant::now()) {
            window.request_animation_frame();
        }
        self.sweep(window);

        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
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

        div()
            .id("dock")
            .size_full()
            .on_mouse_move(cx.listener(Self::mouse_moved))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, _: &MouseUpEvent, _, _| this.shell.show_menu()),
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| {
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
