//! 处理器使用率。

use mini_dock_plugin::{Options, Plugin, Tile, pdh::Counter};

struct Cpu(Counter);

impl Plugin for Cpu {
    fn start(_: &Options) -> Option<Self> {
        // 任务管理器用的也是这一项。它算进了睿频，可能超过 100%
        Counter::open(r"\Processor Information(_Total)\% Processor Utility").map(Self)
    }

    fn sample(&mut self) -> Option<Tile> {
        let (_, value) = self.0.read().into_iter().next()?;
        let value = value.clamp(0.0, 100.0);
        Some(Tile {
            top: "CPU".into(),
            bottom: format!("{value:.0}%"),
            level: Some((value / 100.0) as f32),
            pair: false,
        })
    }
}

fn main() {
    mini_dock_plugin::run::<Cpu>();
}
