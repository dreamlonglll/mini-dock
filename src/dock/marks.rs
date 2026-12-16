//! 应用图标上的角标，和请求注意时背后的底色。这里只管状态怎么变，画法在 [`super::paint`]。

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::RenderImage;

use crate::motion::{self, Spring, Tick};

/// 一拍多久（秒）：底色一拍亮、一拍暗
const BEAT: f32 = 0.4;
/// 闪三轮，之后常亮
const BEATS: f32 = 6.0;
const BRIGHT: f32 = 1.0;
const DIM: f32 = 0.2;
/// 常亮时比闪到最亮时淡一点，久看不刺眼
const STEADY: f32 = 0.75;

/// 角标隔这么久没换过，再换时才交叉淡化。换得更勤的多半自己就是动画，比如转圈的进度：每张都淡化的话不光糊成
/// 一片，还会让 dock 一刻不停地重画
const RESTED: Duration = Duration::from_millis(600);

/// 请求注意的底色。
pub struct Alert {
    /// 底色的浓淡
    level: Spring,
    /// 正在请求的窗口，和各自最近一次请求的编号
    requests: Vec<(isize, u32)>,
    /// 最近一次请求以来过了几拍，到 [`BEATS`] 就不再闪
    beat: f32,
}

impl Alert {
    pub fn new() -> Self {
        Self {
            level: Spring::at(0.0),
            requests: Vec::new(),
            beat: BEATS,
        }
    }

    /// `settled` 为真时不闪：刚创建的视图把早就有的请求摆上去，不算新来的。
    pub fn set(&mut self, requests: Vec<(isize, u32)>, settled: bool) {
        let fresh = requests.iter().any(|r| !self.requests.contains(r));
        self.requests = requests;
        if settled {
            self.beat = BEATS;
            self.level.jump(self.target());
        } else if fresh {
            self.beat = 0.0;
        }
    }

    fn target(&self) -> f32 {
        if self.requests.is_empty() {
            0.0
        } else if self.beat >= BEATS {
            STEADY
        } else if (self.beat as u32).is_multiple_of(2) {
            BRIGHT
        } else {
            DIM
        }
    }

    pub fn tick(&mut self, tick: Tick) -> bool {
        if !tick.plays {
            self.beat = BEATS;
        }
        let target = self.target();
        let flashing = target != 0.0 && self.beat < BEATS;
        if flashing {
            self.beat += tick.dt / BEAT;
        }
        self.level.set_target(target);
        let token = if target == 0.0 {
            motion::EXIT
        } else {
            motion::BLINK
        };
        // 一拍之内底色可能已经到位，但还要等下一拍
        self.level.tick(token, 0.004, tick) || flashing
    }

    pub fn level(&self) -> f32 {
        self.level.value()
    }
}

/// 角标。
pub struct Badge {
    /// 1 在场，0 已离开
    presence: Spring,
    /// 离开途中还留着，要画到完全消失
    image: Option<Arc<RenderImage>>,
    /// 刚被换下来的那张
    old: Option<Arc<RenderImage>>,
    /// 新的盖过旧的，从 0 到 1
    swap: Spring,
    /// 最近一次换图的时刻
    changed: Option<Instant>,
}

impl Badge {
    pub fn new() -> Self {
        Self {
            presence: Spring::at(0.0),
            image: None,
            old: None,
            swap: Spring::at(1.0),
            changed: None,
        }
    }

    /// `settled` 为真时直接就位。不再用的图放进 `retired`。
    pub fn set(
        &mut self,
        image: Option<Arc<RenderImage>>,
        settled: bool,
        now: Instant,
        retired: &mut Vec<Arc<RenderImage>>,
    ) {
        let target = if image.is_some() { 1.0 } else { 0.0 };
        self.presence.set_target(target);
        if settled {
            self.presence.jump(target);
        }
        if image.is_none() || image == self.image {
            return;
        }
        retired.extend(self.old.take());
        let old = std::mem::replace(&mut self.image, image);
        let last = self.changed.replace(now);
        let rested = last.is_none_or(|last| now.duration_since(last) >= RESTED);
        if rested {
            self.old = old;
        } else {
            retired.extend(old);
        }
        // 没有旧的可以衬着时不用交叉淡化，出现的动画就够了
        self.swap.jump(if self.old.is_some() { 0.0 } else { 1.0 });
        self.swap.set_target(1.0);
    }

    pub fn tick(&mut self, tick: Tick, retired: &mut Vec<Arc<RenderImage>>) -> bool {
        let token = if self.presence.target() > 0.5 {
            motion::ENTER
        } else {
            motion::EXIT
        };
        let mut moving = self.presence.tick(token, 0.004, tick);
        moving |= self.swap.tick(motion::SWAP, 0.004, tick);
        if self.swap.value() == 1.0 {
            retired.extend(self.old.take());
        }
        if self.presence.value() == 0.0 && self.presence.target() == 0.0 {
            retired.extend(self.image.take());
        }
        moving
    }

    pub fn presence(&self) -> f32 {
        self.presence.value()
    }

    /// 要画的图和各自的不透明度，从下往上。
    pub fn images(&self) -> impl Iterator<Item = (&Arc<RenderImage>, f32)> {
        // 新的先盖上来，旧的再退掉。两张同时半透明的话，中途会一起变淡
        let swap = self.swap.value() * 2.0;
        let old = self.old.iter().map(move |image| (image, 2.0 - swap));
        let new = self.image.iter().map(move |image| (image, swap));
        old.chain(new).map(|(image, alpha)| (image, alpha.min(1.0)))
    }

    /// 离场时把图交出去，好释放贴图。
    pub fn into_images(self) -> impl Iterator<Item = Arc<RenderImage>> {
        self.image.into_iter().chain(self.old)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Frame, RgbaImage};

    const FRAME: Tick = Tick {
        dt: 1.0 / 60.0,
        plays: true,
    };

    /// 一直推进到停下，返回途中每一帧的浓淡
    fn run(alert: &mut Alert) -> Vec<f32> {
        let mut levels = Vec::new();
        while alert.tick(FRAME) {
            levels.push(alert.level());
            assert!(levels.len() < 600, "一直没有停下来");
        }
        levels
    }

    /// 从亮变暗了几次
    fn flashes(levels: &[f32]) -> usize {
        let turns = levels.windows(3).filter(|l| l[0] < l[1] && l[1] >= l[2]);
        turns.count()
    }

    #[test]
    fn 闪三轮后常亮然后不再要新帧() {
        let mut alert = Alert::new();
        alert.set(vec![(1, 7)], false);
        let levels = run(&mut alert);
        assert_eq!(flashes(&levels), 3);
        assert_eq!(alert.level(), STEADY);
        assert!(!alert.tick(FRAME));
        let seconds = levels.len() as f32 * FRAME.dt;
        assert!((2.4..3.2).contains(&seconds), "{seconds} 秒");
    }

    #[test]
    fn 取消后淡出() {
        let mut alert = Alert::new();
        alert.set(vec![(1, 7)], false);
        run(&mut alert);
        alert.set(Vec::new(), false);
        let levels = run(&mut alert);
        assert!(levels.is_sorted_by(|a, b| a >= b));
        assert_eq!(alert.level(), 0.0);
    }

    #[test]
    fn 闪到一半取消从当前浓淡淡出() {
        let mut alert = Alert::new();
        alert.set(vec![(1, 7)], false);
        for _ in 0..12 {
            alert.tick(FRAME);
        }
        let before = alert.level();
        alert.set(Vec::new(), false);
        alert.tick(FRAME);
        assert!(before > 0.5 && (alert.level() - before).abs() < 0.15);
        run(&mut alert);
        assert_eq!(alert.level(), 0.0);
    }

    #[test]
    fn 只有新的请求才重新闪() {
        let mut alert = Alert::new();
        alert.set(vec![(1, 7), (2, 8)], false);
        run(&mut alert);
        // 同样的请求又报一遍，或者其中一个窗口不再请求
        alert.set(vec![(1, 7), (2, 8)], false);
        assert_eq!(flashes(&run(&mut alert)), 0);
        alert.set(vec![(2, 8)], false);
        assert_eq!(flashes(&run(&mut alert)), 0);
        assert_eq!(alert.level(), STEADY);
        // 同一个窗口再次请求
        alert.set(vec![(2, 9)], false);
        assert_eq!(flashes(&run(&mut alert)), 3);
    }

    #[test]
    fn 关闭动画或早就有的请求直接常亮() {
        let mut alert = Alert::new();
        alert.set(vec![(1, 7)], false);
        assert!(!alert.tick(Tick {
            plays: false,
            ..FRAME
        }));
        assert_eq!(alert.level(), STEADY);

        let mut alert = Alert::new();
        alert.set(vec![(1, 7)], true);
        assert_eq!(alert.level(), STEADY);
        assert!(!alert.tick(FRAME));
    }

    fn picture() -> Option<Arc<RenderImage>> {
        Some(Arc::new(RenderImage::new([Frame::new(RgbaImage::new(
            1, 1,
        ))])))
    }

    #[test]
    fn 角标出现更换消失() {
        let (first, second) = (picture(), picture());
        let now = Instant::now();
        let mut retired = Vec::new();
        let mut badge = Badge::new();
        badge.set(first.clone(), false, now, &mut retired);
        assert_eq!(badge.presence(), 0.0);
        while badge.tick(FRAME, &mut retired) {}
        assert_eq!(badge.presence(), 1.0);
        assert_eq!(badge.images().count(), 1);

        // 更换时两张叠着，底下那张不透明；换完旧的交出去
        badge.set(second.clone(), false, now + RESTED, &mut retired);
        badge.tick(FRAME, &mut retired);
        assert_eq!(badge.images().next(), first.as_ref().map(|i| (i, 1.0)));
        assert_eq!(badge.images().count(), 2);
        while badge.tick(FRAME, &mut retired) {}
        assert_eq!(badge.presence(), 1.0);
        assert_eq!(retired.pop(), first);

        // 消失途中还画得出来，完全消失后才交出去
        badge.set(None, false, now + RESTED, &mut retired);
        badge.tick(FRAME, &mut retired);
        assert_eq!(badge.images().count(), 1);
        while badge.tick(FRAME, &mut retired) {}
        assert_eq!(badge.images().count(), 0);
        assert_eq!(retired.pop(), second);
    }

    #[test]
    fn 角标消失途中又回来不从头开始() {
        let image = picture();
        let now = Instant::now();
        let mut retired = Vec::new();
        let mut badge = Badge::new();
        badge.set(image.clone(), true, now, &mut retired);
        assert_eq!(badge.presence(), 1.0);
        badge.set(None, false, now, &mut retired);
        for _ in 0..4 {
            badge.tick(FRAME, &mut retired);
        }
        let before = badge.presence();
        assert!((0.1..0.9).contains(&before));
        badge.set(image, false, now, &mut retired);
        assert_eq!(badge.presence(), before);
        while badge.tick(FRAME, &mut retired) {}
        assert_eq!(badge.presence(), 1.0);
        assert!(retired.is_empty());
    }

    #[test]
    fn 一直在换的角标直接换不淡化() {
        let mut now = Instant::now();
        let mut retired = Vec::new();
        let mut badge = Badge::new();
        badge.set(picture(), true, now, &mut retired);
        for count in 1..20 {
            now += Duration::from_millis(100);
            badge.set(picture(), false, now, &mut retired);
            // 换完就停，不用再出帧；旧的马上交出去
            assert!(!badge.tick(FRAME, &mut retired));
            assert_eq!(badge.images().count(), 1);
            assert_eq!(retired.len(), count);
        }
        // 歇了一阵再换，照常淡化
        badge.set(picture(), false, now + RESTED, &mut retired);
        assert!(badge.tick(FRAME, &mut retired));
        assert_eq!(badge.images().count(), 2);
    }
}
