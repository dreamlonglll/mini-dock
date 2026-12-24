//! 没有回弹的弹簧。中途改目标时位置和速度都接得上，不会跳。

/// 大约多久走完（秒）
const RESPONSE: f32 = 0.30;
/// 卡顿之后一帧最多推进这么久，免得一步跳完
pub const MAX_FRAME: f32 = 1.0 / 30.0;

#[derive(Debug, Clone, Copy)]
pub struct Spring {
    pub value: f32,
    velocity: f32,
    pub target: f32,
}

impl Spring {
    pub fn at(value: f32) -> Self {
        Self {
            value,
            velocity: 0.0,
            target: value,
        }
    }

    /// 推进 `dt` 秒，返回是否还在动。
    pub fn step(&mut self, dt: f32) -> bool {
        let omega = std::f32::consts::TAU / RESPONSE;
        let away = self.value - self.target;
        // 临界阻尼的精确解，结果和帧率无关
        let slope = self.velocity + omega * away;
        let decay = (-omega * dt).exp();
        self.value = self.target + (away + slope * dt) * decay;
        self.velocity = (self.velocity - omega * slope * dt) * decay;
        if (self.value - self.target).abs() < 0.3 && self.velocity.abs() < 8.0 {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 走到终点且不过冲() {
        let mut spring = Spring::at(0.0);
        spring.target = 400.0;
        let mut frames = 0;
        while spring.step(1.0 / 60.0) {
            assert!(spring.value <= 400.0);
            frames += 1;
        }
        assert_eq!(spring.value, 400.0);
        assert!((10..40).contains(&frames), "{frames} 帧");
    }

    #[test]
    fn 结果和帧率无关() {
        let after = |hz: u32| {
            let mut spring = Spring::at(0.0);
            spring.target = 400.0;
            (0..hz / 10).for_each(|_| _ = spring.step(1.0 / hz as f32));
            spring.value
        };
        assert!((after(60) - after(240)).abs() < 0.01);
    }

    #[test]
    fn 中途改目标不跳() {
        let mut spring = Spring::at(0.0);
        spring.target = 400.0;
        (0..5).for_each(|_| _ = spring.step(1.0 / 60.0));
        let before = spring.value;
        spring.target = 0.0;
        spring.step(0.0005);
        assert!((spring.value - before).abs() < 3.0);
    }
}
