//! 物理内存使用率。

use mini_dock_plugin::{Options, Plugin, Tile};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

struct Memory;

impl Plugin for Memory {
    fn start(_: &Options) -> Option<Self> {
        Some(Self)
    }

    fn sample(&mut self) -> Option<Tile> {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: dwLength 已设好
        unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
        Some(Tile {
            top: "内存".into(),
            bottom: format!("{}%", status.dwMemoryLoad),
            level: Some(status.dwMemoryLoad as f32 / 100.0),
            pair: false,
        })
    }
}

fn main() {
    mini_dock_plugin::run::<Memory>();
}
