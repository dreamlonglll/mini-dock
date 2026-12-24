//! 插件和主程序之间的约定，以及写插件用的骨架。
//!
//! 插件是一个独立的程序，放在自己的文件夹里，旁边有一份 `plugin.json`（[`Manifest`]）。主程序启动它之后：
//!
//! - 插件每有新数据，就往标准输出写一行 JSON（[`Tile`]），由主程序画到任务栏上；
//! - 用户选的选项放在环境变量 [`OPTIONS_ENV`] 里，是一个 JSON 对象。选项变了，主程序会重新启动它；
//! - 用 `--options` 启动时，只输出自己有哪些选项（[`OptionSpec`] 的数组）然后退出；
//! - 标准输入关闭表示主程序走了，插件应当退出。
//!
//! 给写插件的人看的说明在 `docs/plugins.md`，不用 Rust 的例子在 `examples/disk`。用什么语言写都行。用 Rust 的话，实现 [`Plugin`] 再调用 [`run`] 就好。

#[cfg(feature = "pdh")]
pub mod pdh;

use std::{
    collections::BTreeMap,
    io::{Read as _, Write as _},
    time::Duration,
};

use serde::{Deserialize, Serialize};

pub const OPTIONS_ENV: &str = "MINI_DOCK_OPTIONS";
/// 每隔多久取一次数
pub const EVERY: Duration = Duration::from_secs(1);

/// `plugin.json` 的内容。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// 只能用小写字母、数字、`-` 和 `_`
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 要启动的程序，相对于插件文件夹
    pub command: String,
    /// 曲线的颜色，`#RRGGBB`
    #[serde(default)]
    pub color: String,
    /// 可能出现的最宽的文字。按它留位置，数字变化时旁边的东西才不会跟着晃
    #[serde(default)]
    pub widest: String,
    /// 小的排在左边
    #[serde(default)]
    pub order: i32,
}

impl Manifest {
    /// 标识会写进配置文件的键里，不能有别的字符。
    pub fn is_valid(&self) -> bool {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c);
        !self.id.is_empty() && self.id.len() <= 40 && self.id.chars().all(plain)
    }
}

/// 任务栏上的一格：上下两行字，前面可以有一条小曲线。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    pub top: String,
    pub bottom: String,
    /// 0 到 1。有的话画成曲线
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<f32>,
    /// 上下两行一样重要，比如上行和下行。否则上面是标题，下面是数值
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pair: bool,
}

/// 一个让用户选的选项。第一个是默认值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionSpec {
    pub key: String,
    pub label: String,
    pub choices: Vec<Choice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

impl Choice {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// 用户选了什么，没选过的不在里面。
pub type Options = BTreeMap<String, String>;

pub trait Plugin: Sized {
    fn options() -> Vec<OptionSpec> {
        Vec::new()
    }

    /// 启动不了时返回空，程序随即退出，主程序过一会儿会再试。
    fn start(options: &Options) -> Option<Self>;

    /// 取一次数。暂时没有就返回空。
    fn sample(&mut self) -> Option<Tile>;
}

pub fn run<P: Plugin>() {
    let mut out = std::io::stdout();
    if std::env::args().any(|arg| arg == "--options") {
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string(&P::options()).unwrap_or_default()
        );
        return;
    }
    std::thread::spawn(|| {
        // 主程序走了，管道就断了
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        std::process::exit(0);
    });
    let options = std::env::var(OPTIONS_ENV).unwrap_or_default();
    let Some(mut plugin) = P::start(&serde_json::from_str(&options).unwrap_or_default()) else {
        std::process::exit(1);
    };
    // 使用率、速度都是两次之间的差，隔得太近算出来的数会乱跳
    std::thread::sleep(EVERY / 2);
    loop {
        if let Some(tile) = plugin.sample() {
            let line = serde_json::to_string(&tile).unwrap_or_default();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                return;
            }
        }
        std::thread::sleep(EVERY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 省略的字段有默认值() {
        let manifest: Manifest =
            serde_json::from_str(r#"{"id":"a-1","name":"甲","command":"a.exe"}"#).unwrap();
        assert!(manifest.is_valid() && manifest.color.is_empty() && manifest.order == 0);
        let tile: Tile = serde_json::from_str(r#"{"top":"CPU","bottom":"5%"}"#).unwrap();
        assert_eq!((tile.level, tile.pair), (None, false));
        assert_eq!(
            serde_json::to_string(&tile).unwrap(),
            r#"{"top":"CPU","bottom":"5%"}"#
        );
    }

    #[test]
    fn 标识不能带怪字符() {
        for id in ["", "A", "a.b", "a=b", "../x", "网速"] {
            let text = format!(r#"{{"id":"{id}","name":"x","command":"x"}}"#);
            let manifest: Manifest = serde_json::from_str(&text).unwrap();
            assert!(!manifest.is_valid(), "{id}");
        }
    }
}
