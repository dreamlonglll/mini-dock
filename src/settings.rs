//! 设置窗口。改动立即发给主循环，dock 实时跟着变；落盘由主循环在停手后统一做。

use std::time::Instant;

use flume::Sender;
use gpui::component::{
    ActiveTheme as _, Disableable as _, Root, Sizable as _, Theme, TitleBar,
    button::Button,
    h_flex,
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, DisplayId, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, WindowBounds, WindowOptions, div,
    prelude::FluentBuilder as _, px, size,
};

use crate::{
    config::{self, AnimationMode, Backdrop, Config, Monitors, Range},
    motion::{self, Spring, Tick},
    win::{self, shell::Event},
};

const WIDTH: f32 = 480.0;
const HEIGHT: f32 = 800.0;

const MODES: [(AnimationMode, &str); 3] = [
    (AnimationMode::Always, "始终播放"),
    (AnimationMode::System, "跟随系统"),
    (AnimationMode::Off, "关闭"),
];
const BACKDROPS: [(Backdrop, &str); 3] = [
    (Backdrop::Liquid, "液态玻璃"),
    (Backdrop::Acrylic, "毛玻璃"),
    (Backdrop::Solid, "纯色"),
];
const MONITORS: [(Monitors, &str); 2] =
    [(Monitors::All, "所有屏幕"), (Monitors::Primary, "仅主屏")];

pub struct SettingsView {
    config: Config,
    events: Sender<Event>,
    speed: Entity<SliderState>,
    magnify: Entity<SliderState>,
    icon_size: Entity<SliderState>,
    gap: Entity<SliderState>,
    /// 恢复默认后正在滑回去的滑块，以及各自从哪里滑到哪里
    travels: Vec<(Entity<SliderState>, f32, f32)>,
    /// 滑了多远：0 刚开始，1 到了
    progress: Spring,
    last_frame: Option<Instant>,
    _subscriptions: Vec<Subscription>,
}

/// 设置窗口的创建参数：居中放在 `display` 上，不能改大小。
pub fn window_options(display: Option<DisplayId>, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(display, size(px(WIDTH), px(HEIGHT)), cx);
    let mut options = TitleBar::window_options();
    if let Some(titlebar) = &mut options.titlebar {
        titlebar.title = Some("mini-dock 设置".into());
    }
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        is_resizable: false,
        ..options
    }
}

impl SettingsView {
    /// 建好界面并套上组件库要求的根视图。
    pub fn build(
        config: Config,
        events: Sender<Event>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Root> {
        Theme::sync_system_appearance(Some(window), cx);
        let view = cx.new(|cx| Self::new(config, events, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    }

    fn new(
        config: Config,
        events: Sender<Event>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![cx.observe_window_appearance(window, |_, window, cx| {
            Theme::sync_system_appearance(Some(window), cx);
        })];
        let mut slider = |range: Range, value: f32, set: fn(&mut Config, f32)| {
            let state = cx.new(|_| {
                SliderState::new()
                    .min(range.min)
                    .max(range.max)
                    .step(range.step)
                    .default_value(value)
            });
            subscriptions.push(cx.subscribe(&state, move |this, state, event, cx| {
                if let SliderEvent::Change(value) = event {
                    // 滑回去的途中被抓住了，以手为准
                    this.travels.retain(|(slider, ..)| *slider != state);
                    let value = range.normalize(value.end(), range.min);
                    this.edit(cx, |config| set(config, value));
                }
            }));
            state
        };
        let (animation, dock) = (&config.animation, &config.dock);
        Self {
            speed: slider(config::SPEED, animation.speed, |c, v| c.animation.speed = v),
            magnify: slider(config::MAGNIFY, animation.magnify, |c, v| {
                c.animation.magnify = v;
            }),
            icon_size: slider(config::ICON_SIZE, dock.icon_size, |c, v| {
                c.dock.icon_size = v
            }),
            gap: slider(config::GAP, dock.gap, |c, v| c.dock.gap = v),
            config,
            events,
            travels: Vec::new(),
            progress: Spring::at(1.0),
            last_frame: None,
            _subscriptions: subscriptions,
        }
    }

    fn edit(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Config)) {
        let before = self.config.clone();
        change(&mut self.config);
        if self.config != before {
            // 主循环退出时窗口也跟着关，发不出去就不用管
            let _ = self.events.send(Event::Config(self.config.clone()));
            cx.notify();
        }
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(cx, |config| *config = Config::default());
        let Config { animation, dock } = self.config.clone();
        let sliders = [
            (&self.speed, animation.speed),
            (&self.magnify, animation.magnify),
            (&self.icon_size, dock.icon_size),
            (&self.gap, dock.gap),
        ];
        // 设置已经生效了，滑块自己滑过去，看得出是哪几项变了
        let travels =
            sliders.map(|(slider, to)| (slider.clone(), slider.read(cx).value().end(), to));
        self.travels = travels.into();
        self.progress.jump(0.0);
        self.last_frame = None;
        self.travel(window, cx);
    }

    /// 让滑块往新的值走一帧。
    fn travel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let elapsed = self.last_frame.replace(now).map(|last| now - last);
        let animation = &self.config.animation;
        let plays = animation.mode.plays(win::system_animations_enabled());
        let tick = Tick::after(elapsed, animation.speed, plays);
        let moving = self.progress.tick(motion::SHIFT, 0.002, tick);
        for (slider, from, to) in &self.travels {
            let value = from + (to - from) * self.progress.value();
            slider.update(cx, |slider, cx| slider.set_value(value, window, cx));
        }
        if moving {
            cx.on_next_frame(window, Self::travel);
        } else {
            self.travels.clear();
        }
    }

    /// 一组互斥选项。
    fn choice<T: Copy + PartialEq + 'static, const N: usize>(
        id: &'static str,
        options: [(T, &'static str); N],
        current: T,
        set: fn(&mut Config, T),
        cx: &Context<Self>,
    ) -> AnyElement {
        TabBar::new(id)
            .segmented()
            .small()
            .children(options.map(|(_, label)| Tab::new().label(label)))
            .when_some(
                options.iter().position(|(value, _)| *value == current),
                |tabs, index| tabs.selected_index(index),
            )
            .on_click(cx.listener(move |this, index: &usize, _, cx| {
                this.edit(cx, |config| set(config, options[*index].0));
            }))
            .into_any_element()
    }
}

/// 滑块加上右侧的当前值。
fn slider(
    state: &Entity<SliderState>,
    label: &'static str,
    value: String,
    disabled: bool,
) -> AnyElement {
    h_flex()
        .gap_3()
        .child(
            div().w(px(150.0)).child(
                Slider::new(state)
                    .accessibility_label(label)
                    .disabled(disabled),
            ),
        )
        .child(div().w(px(44.0)).text_right().text_sm().child(value))
        .into_any_element()
}

/// 一行设置：左边名称和说明，右边控件。
fn row(
    title: &'static str,
    hint: impl Into<SharedString>,
    control: AnyElement,
    first: bool,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .justify_between()
        .gap_4()
        .px_4()
        .py_3()
        .when(!first, |row| row.border_t_1().border_color(theme.border))
        .child(
            v_flex()
                .flex_1()
                .gap_0p5()
                .child(div().text_sm().child(title))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(hint.into()),
                ),
        )
        .child(div().flex_none().child(control))
}

fn group(title: &'static str, cx: &App) -> (gpui::Div, gpui::Div) {
    let theme = cx.theme();
    let heading = div()
        .px_1()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(title);
    let card = v_flex()
        .border_1()
        .border_color(theme.border)
        .rounded(theme.radius_lg);
    (heading, card)
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Config { animation, dock } = self.config.clone();
        let off = animation.mode == AnimationMode::Off;
        let mode_hint = match animation.mode {
            AnimationMode::Always => "忽略 Windows 的“动画效果”开关",
            AnimationMode::System if win::system_animations_enabled() => "系统开关目前是开的",
            AnimationMode::System => "系统开关目前是关的，所以没有动画",
            AnimationMode::Off => "悬停时只显示静态高亮",
        };

        let (animation_title, animation_card) = group("动画", cx);
        let (dock_title, dock_card) = group("外观", cx);
        let content = v_flex()
            .id("content")
            .flex_1()
            // 屏幕太矮时窗口会被压缩，内容改为滚动
            .min_h_0()
            .overflow_y_scroll()
            .gap_2()
            .px_5()
            .pt_3()
            .child(animation_title)
            .child(
                animation_card
                    .child(row(
                        "播放动画",
                        mode_hint,
                        Self::choice(
                            "mode",
                            MODES,
                            animation.mode,
                            |c, v| c.animation.mode = v,
                            cx,
                        ),
                        true,
                        cx,
                    ))
                    .child(row(
                        "速度",
                        "越大越快",
                        slider(
                            &self.speed,
                            "动画速度",
                            format!("{:.2}×", animation.speed),
                            off,
                        ),
                        false,
                        cx,
                    ))
                    .child(row(
                        "悬停放大",
                        "鼠标移到图标上时放到多大",
                        slider(
                            &self.magnify,
                            "悬停放大",
                            format!("{:.0}%", animation.magnify * 100.0),
                            off,
                        ),
                        false,
                        cx,
                    )),
            )
            .child(dock_title.mt_3())
            .child(
                dock_card
                    .child(row(
                        "图标大小",
                        "dock 会跟着一起变",
                        slider(
                            &self.icon_size,
                            "图标大小",
                            format!("{:.0} px", dock.icon_size),
                            false,
                        ),
                        true,
                        cx,
                    ))
                    .child(row(
                        "底部间距",
                        "dock 与屏幕底边的距离",
                        slider(&self.gap, "底部间距", format!("{:.0} px", dock.gap), false),
                        false,
                        cx,
                    ))
                    .child(row(
                        "背景",
                        "玻璃显示不正常时可换纯色",
                        Self::choice(
                            "backdrop",
                            BACKDROPS,
                            dock.backdrop,
                            |c, v| c.dock.backdrop = v,
                            cx,
                        ),
                        false,
                        cx,
                    ))
                    .child(row(
                        "显示位置",
                        "多块屏幕时生效",
                        Self::choice(
                            "monitors",
                            MONITORS,
                            dock.monitors,
                            |c, v| c.dock.monitors = v,
                            cx,
                        ),
                        false,
                        cx,
                    ))
                    .child(row(
                        "自动隐藏",
                        "平时收起来，鼠标碰到屏幕底边时出来",
                        Switch::new("auto_hide")
                            .small()
                            .accessibility_label("自动隐藏 dock")
                            .checked(dock.auto_hide)
                            .on_click(cx.listener(|this, _: &bool, _, cx| {
                                this.edit(cx, |config| {
                                    config.dock.auto_hide = !config.dock.auto_hide;
                                });
                            }))
                            .into_any_element(),
                        false,
                        cx,
                    ))
                    .child(row(
                        "隐藏系统任务栏",
                        "关掉或退出 mini-dock 后恢复",
                        Switch::new("hide_taskbar")
                            .small()
                            .accessibility_label("隐藏系统任务栏")
                            .checked(dock.hide_taskbar)
                            // 不用控件给的新值：点得快时它还没来得及重画，连着两下会给出同一个
                            .on_click(cx.listener(|this, _: &bool, _, cx| {
                                this.edit(cx, |config| {
                                    config.dock.hide_taskbar = !config.dock.hide_taskbar;
                                });
                            }))
                            .into_any_element(),
                        false,
                        cx,
                    )),
            );

        let is_default = self.config == Config::default();
        v_flex()
            .size_full()
            .child(TitleBar::new().child(div().text_sm().child("mini-dock 设置")))
            .child(content)
            .child(
                h_flex()
                    .justify_between()
                    .px_5()
                    .py_4()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("改动立即生效并自动保存"),
                    )
                    .child(
                        Button::new("reset")
                            .label("恢复默认")
                            .small()
                            .disabled(is_default)
                            .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx))),
                    ),
            )
    }
}
