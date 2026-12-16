//! 动效参数与弹簧。
//!
//! dock 每天要用上百次，所以：悬停放大 1:1 跟手，点击立即生效不等动画，常用动作不带回弹。
//! 只有少见的“新图标、新角标出现”留一点点过冲。内容本身的变化（时间、电量、托盘图标换了样子）直接换，
//! 不做动画：那是用来读的，不该为了好看而晃动。
//!
//! 弹簧由本模块自己推进，不经过 gpui 的 `App::reduce_motion`，因此播不播只由
//! [`crate::config::AnimationMode`] 决定。

use std::time::Duration;

use gpui::{SpringConfig, SpringState};

/// 停下来之后的第一帧没有上一帧可比，按 60Hz 起步
pub const FIRST_FRAME: f32 = 1.0 / 60.0;
/// 卡顿后单帧最多推进这么久，免得动画一步跳完
const MAX_FRAME: f32 = 1.0 / 20.0;

/// 弹簧参数，按“响应时间 + 阻尼比”描述，比刚度/阻尼直观。
#[derive(Debug, Clone, Copy)]
pub struct Token {
    /// 大致的完成时间（秒）
    response: f32,
    /// 阻尼比：1 无回弹，越小越弹
    damping: f32,
}

/// 指针移入，放大展开
pub const HOVER_IN: Token = Token::new(0.20, 1.0);
/// 指针移出，收回
pub const HOVER_OUT: Token = Token::new(0.26, 1.0);
/// 按下与松开
pub const PRESS: Token = Token::new(0.14, 1.0);
/// 新图标、新角标出现：低频，允许约 1% 的过冲
pub const ENTER: Token = Token::new(0.36, 0.82);
/// 图标离开：比出现快
pub const EXIT: Token = Token::new(0.24, 1.0);
/// 换位时让到旁边，以及松手后归位
pub const SHIFT: Token = Token::new(0.26, 1.0);
/// 指示条在窗口之间切换
pub const INDICATOR: Token = Token::new(0.24, 1.0);
/// 右侧小按钮的底色随指针亮起和熄灭：指针扫过一排图标时不能拖出尾巴
pub const TINT: Token = Token::new(0.12, 1.0);
/// 托盘展开和收起
pub const UNROLL: Token = Token::new(0.24, 1.0);
/// 角标换了一张，新旧交叉淡化
pub const SWAP: Token = Token::new(0.18, 1.0);
/// 请求注意的底色一明一暗
pub const BLINK: Token = Token::new(0.34, 1.0);
/// 提示气泡浮现和消失
pub const BUBBLE: Token = Token::new(0.15, 1.0);
/// 右键菜单从点击处长出来，窗口预览从图标处长出来
pub const MENU_IN: Token = Token::new(0.20, 1.0);
/// 它们消失：主意已定，比出现快
pub const MENU_OUT: Token = Token::new(0.12, 1.0);
/// 窗口预览的卡片一张接一张出现，隔多久（秒）。排在 [`STAGGERED`] 后面的一起来，谁都不用等太久
pub const STAGGER: f32 = 0.03;
pub const STAGGERED: usize = 3;
/// dock 从屏幕底边升上来：刚启动，或者全屏程序退出了
pub const RISE: Token = Token::new(0.36, 1.0);
/// 自动隐藏的 dock 从屏幕底边出来：鼠标已经到了，等着用，比 [`RISE`] 快
pub const PEEK: Token = Token::new(0.22, 1.0);
/// dock 让出屏幕：要在全屏画面出来之前走完，不留尾巴
pub const SINK: Token = Token::new(0.18, 1.0);

/// 按下时图标缩到多小
pub const PRESSED_SCALE: f32 = 0.94;
/// 右侧的小图标按下时缩到多小。它们本来就小，缩得和大图标一样看不出来
pub const PRESSED_DETAIL: f32 = 0.86;

impl Token {
    const fn new(response: f32, damping: f32) -> Self {
        Self { response, damping }
    }

    fn config(self) -> SpringConfig {
        let omega = std::f32::consts::TAU / self.response;
        SpringConfig::new(omega * omega, 2.0 * self.damping * omega, 1.0)
    }
}

/// 一帧的推进参数。
#[derive(Debug, Clone, Copy)]
pub struct Tick {
    /// 已经乘过速度倍率的秒数
    pub dt: f32,
    /// 为假时所有弹簧直接到终点
    pub plays: bool,
}

impl Tick {
    /// `elapsed` 是离上一帧多久，`speed` 是速度倍率。
    pub fn after(elapsed: Option<Duration>, speed: f32, plays: bool) -> Self {
        let dt = elapsed.map_or(FIRST_FRAME, |e| e.as_secs_f32().min(MAX_FRAME));
        Self {
            dt: dt * speed,
            plays,
        }
    }
}

/// 一个可打断的标量动画：改目标时位置和速度都接得上，不会跳，也不会从头开始。
#[derive(Debug, Clone, Copy)]
pub struct Spring {
    state: SpringState,
    target: f32,
}

impl Spring {
    pub fn at(value: f32) -> Self {
        Self {
            state: SpringState {
                position: value,
                velocity: 0.0,
            },
            target: value,
        }
    }

    pub fn value(&self) -> f32 {
        self.state.position
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// 不经动画直接改当前值，速度归零。
    pub fn jump(&mut self, value: f32) {
        *self = Self {
            target: self.target,
            ..Self::at(value)
        };
    }

    /// 起算点变了，当前值跟着改，画面上的位置和速度都不变。
    pub fn nudge(&mut self, by: f32) {
        self.state.position += by;
    }

    /// 由指针牵着走，同时记下速度，松手后弹簧接着动。速度不超过 `limit`，免得甩出去太远。
    pub fn drag_to(&mut self, value: f32, limit: f32, dt: f32) {
        let velocity = (value - self.state.position) / dt.max(f32::EPSILON);
        // 和上一帧平均，单独一帧的速度很不稳
        let velocity = (self.state.velocity + velocity) * 0.5;
        self.state = SpringState {
            position: value,
            velocity: velocity.clamp(-limit, limit),
        };
    }

    /// 推进一帧，返回是否还在动。`epsilon` 是视觉上可以忽略的残差。
    pub fn tick(&mut self, token: Token, epsilon: f32, tick: Tick) -> bool {
        let config = token.config();
        if tick.plays {
            self.state = config.step(self.state, self.target, tick.dt);
        }
        if !tick.plays || config.is_settled(self.state, self.target, epsilon) {
            self.state = SpringState {
                position: self.target,
                velocity: 0.0,
            };
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Tick = Tick {
        dt: 1.0 / 60.0,
        plays: true,
    };

    fn run(spring: &mut Spring, token: Token) -> (usize, f32) {
        let mut frames = 0;
        let mut peak = f32::MIN;
        while spring.tick(token, 0.002, FRAME) {
            peak = peak.max(spring.value());
            frames += 1;
            assert!(frames < 600, "弹簧没有停下来");
        }
        (frames, peak)
    }

    #[test]
    fn 到达终点后停止() {
        let mut spring = Spring::at(0.0);
        spring.set_target(1.0);
        run(&mut spring, HOVER_IN);
        assert_eq!(spring.value(), 1.0);
        assert!(!spring.tick(HOVER_IN, 0.002, FRAME));
    }

    #[test]
    fn 高频动作无回弹且够快() {
        for token in [
            HOVER_IN, HOVER_OUT, PRESS, EXIT, SHIFT, INDICATOR, TINT, UNROLL, SWAP, BUBBLE,
            MENU_IN, MENU_OUT, RISE, PEEK, SINK,
        ] {
            let mut spring = Spring::at(0.0);
            spring.set_target(1.0);
            let (frames, peak) = run(&mut spring, token);
            assert!(peak <= 1.0 + 1e-4, "{token:?} 过冲到 {peak}");
            assert!(frames <= 30, "{token:?} 用了 {frames} 帧");
        }
    }

    #[test]
    fn 出现只有轻微过冲() {
        let mut spring = Spring::at(0.0);
        spring.set_target(1.0);
        let (_, peak) = run(&mut spring, ENTER);
        assert!((1.001..1.03).contains(&peak), "峰值 {peak}");
    }

    #[test]
    fn 中途反向不跳变() {
        let mut spring = Spring::at(0.0);
        spring.set_target(1.0);
        for _ in 0..4 {
            spring.tick(HOVER_IN, 0.002, FRAME);
        }
        let before = spring.value();
        spring.set_target(0.0);
        // 改目标本身不动位置；极短的一步之后仍沿原速度前进，而不是突然掉头
        assert_eq!(spring.value(), before);
        spring.tick(
            HOVER_OUT,
            0.002,
            Tick {
                dt: 0.001,
                plays: true,
            },
        );
        assert!(spring.value() > before);
        run(&mut spring, HOVER_OUT);
        assert_eq!(spring.value(), 0.0);
    }

    #[test]
    fn 松手后接着拖动的速度() {
        let mut spring = Spring::at(0.0);
        for step in 1..=10 {
            spring.drag_to(step as f32 * 0.01, 5.0, FRAME.dt);
        }
        let released = spring.value();
        spring.tick(SHIFT, 0.002, Tick { dt: 0.001, ..FRAME });
        assert!(spring.value() > released, "松手瞬间掉头了");
        run(&mut spring, SHIFT);
        assert_eq!(spring.value(), 0.0);

        // 按着不动一会儿再松手，就没有余速
        for _ in 0..20 {
            spring.drag_to(0.3, 5.0, FRAME.dt);
        }
        spring.tick(SHIFT, 0.002, Tick { dt: 0.001, ..FRAME });
        assert!(spring.value() < 0.3);
    }

    #[test]
    fn 关闭动画时一步到位() {
        let mut spring = Spring::at(0.0);
        spring.set_target(1.0);
        assert!(!spring.tick(
            ENTER,
            0.002,
            Tick {
                dt: 0.0,
                plays: false
            }
        ));
        assert_eq!(spring.value(), 1.0);
    }

    #[test]
    fn 结果与帧率无关() {
        let after = |hz: u32| {
            let mut spring = Spring::at(0.0);
            spring.set_target(1.0);
            for _ in 0..hz / 10 {
                spring.tick(
                    ENTER,
                    0.0,
                    Tick {
                        dt: 1.0 / hz as f32,
                        plays: true,
                    },
                );
            }
            spring.value()
        };
        assert!((after(60) - after(240)).abs() < 1e-3);
    }
}
