//! 显卡使用率。算法和任务管理器一样：同一个引擎上各进程的占用相加，再取最忙的那个引擎。

use std::collections::HashMap;

use mini_dock_plugin::{Choice, OptionSpec, Options, Plugin, Tile, pdh::Counter};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};

const ADAPTER: &str = "adapter";

struct Gpu {
    counter: Counter,
    /// 只看这几块（同名的可能不止一块），空的就都看
    only: Vec<String>,
}

impl Plugin for Gpu {
    fn options() -> Vec<OptionSpec> {
        let mut choices = vec![Choice::new("", "自动（最忙的一块）")];
        for (name, _) in adapters() {
            if choices.iter().all(|known| known.value != name) {
                choices.push(Choice::new(name.clone(), name));
            }
        }
        vec![OptionSpec {
            key: ADAPTER.into(),
            label: "显卡".into(),
            choices,
        }]
    }

    fn start(options: &Options) -> Option<Self> {
        let wanted = options.get(ADAPTER).filter(|name| !name.is_empty());
        let only = adapters()
            .into_iter()
            .filter(|(name, _)| Some(name) == wanted);
        Some(Self {
            counter: Counter::open(r"\GPU Engine(*)\Utilization Percentage")?,
            only: only.map(|(_, luid)| luid).collect(),
        })
    }

    fn sample(&mut self) -> Option<Tile> {
        let value = busiest(&self.counter.read(), &self.only);
        Some(Tile {
            top: "GPU".into(),
            bottom: format!("{value:.0}%"),
            level: Some((value / 100.0) as f32),
            pair: false,
        })
    }
}

/// 各块显卡的名字，和它在计数器实例名里的写法。
fn adapters() -> Vec<(String, String)> {
    let mut found = Vec::new();
    // SAFETY: 都是只读查询，枚举到头返回错误
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return found;
        };
        for index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(index) else {
                break;
            };
            let Ok(about) = adapter.GetDesc1() else {
                continue;
            };
            if DXGI_ADAPTER_FLAG(about.Flags as i32) == DXGI_ADAPTER_FLAG_SOFTWARE {
                continue;
            }
            let length = about.Description.iter().take_while(|c| **c != 0).count();
            let name = String::from_utf16_lossy(&about.Description[..length]);
            let luid = about.AdapterLuid;
            found.push((
                name,
                format!("luid_0x{:08X}_0x{:08X}", luid.HighPart, luid.LowPart),
            ));
        }
    }
    found
}

/// 实例名形如 `pid_4_luid_0x00000000_0x0000F4E3_phys_0_eng_0_engtype_3D`。
fn busiest(readings: &[(String, f64)], only: &[String]) -> f64 {
    let mut engines: HashMap<&str, f64> = HashMap::new();
    for (name, value) in readings {
        let Some(at) = name.find("luid_") else {
            continue;
        };
        let engine = &name[at..];
        if only.is_empty() || only.iter().any(|luid| starts_with(engine, luid)) {
            *engines.entry(engine).or_default() += value;
        }
    }
    engines.into_values().fold(0.0, f64::max).clamp(0.0, 100.0)
}

/// 十六进制的大小写，各版本系统不一样。
fn starts_with(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn main() {
    mini_dock_plugin::run::<Gpu>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 同引擎相加再取最忙的() {
        let name = |pid: u32, luid: &str, engine: u32| {
            format!("pid_{pid}_luid_0x00000000_{luid}_phys_0_eng_{engine}_engtype_3D")
        };
        let readings = [
            (name(1, "0x0000F4E3", 0), 20.0),
            (name(2, "0x0000F4E3", 0), 15.0),
            (name(1, "0x0000F4E3", 1), 30.0),
            (name(3, "0x0001ABCD", 0), 60.0),
            ("乱写的".into(), 99.0),
        ];
        assert_eq!(busiest(&readings, &[]), 60.0);
        assert_eq!(
            busiest(&readings, &["luid_0x00000000_0x0000f4e3".into()]),
            35.0
        );
        assert_eq!(
            busiest(&readings, &["luid_0x00000000_0x00000001".into()]),
            0.0
        );
        assert_eq!(busiest(&[], &[]), 0.0);
    }
}
