//! 设置。文件只是存储，一行一项 `名字=值`，在设置窗口或托盘菜单里改。
//!
//! 插件的写成 `plugin.<标识>=true` 和 `plugin.<标识>.<选项>=值`，拖到了哪里写成
//! `dock.<屏幕>=<标识>,<标识>` 和 `place.<屏幕>.<标识>=位置`。

use std::{collections::BTreeMap, fmt::Write as _, path::PathBuf};

use mini_dock_plugin::Options;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Corner {
    Small,
    Medium,
    Full,
}

/// 小岛的底色。垫在任务栏身后，由系统的毛玻璃柔化，不会染到图标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// 不垫，就是系统原来的样子
    Plain,
    /// 系统的强调色
    Accent,
    Aurora,
    Sunset,
    Ocean,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginSettings {
    /// 没设过的为空，见 [`crate::plugins::Found::is_enabled`]
    pub enabled: Option<bool>,
    pub options: Options,
}

/// 一块屏幕上各个插件放在哪里。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Places {
    /// 挨着托盘的那一组从左到右的次序。没写到的排在后面
    pub dock: Vec<String>,
    /// 拖到别处的，中心在任务栏宽度的百万分之几
    pub at: BTreeMap<String, u32>,
}

/// [`Places::at`] 的单位
pub const WHOLE: u32 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub split: bool,
    pub corner: Corner,
    pub base: Base,
    pub rim: bool,
    pub shadow: bool,
    pub plugins: BTreeMap<String, PluginSettings>,
    /// 按屏幕的名字分开记，没拖动过的不在里面
    pub screens: BTreeMap<String, Places>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            split: true,
            corner: Corner::Medium,
            base: Base::Plain,
            rim: true,
            shadow: true,
            plugins: BTreeMap::new(),
            screens: BTreeMap::new(),
        }
    }
}

const CORNERS: [(Corner, &str); 3] = [
    (Corner::Small, "small"),
    (Corner::Medium, "medium"),
    (Corner::Full, "full"),
];
const BASES: [(Base, &str); 5] = [
    (Base::Plain, "plain"),
    (Base::Accent, "accent"),
    (Base::Aurora, "aurora"),
    (Base::Sunset, "sunset"),
    (Base::Ocean, "ocean"),
];

fn name<T: PartialEq>(all: &[(T, &'static str)], value: T) -> &'static str {
    all.iter().find(|(v, _)| *v == value).map_or("", |(_, n)| n)
}

fn pick<T: Copy>(all: &[(T, &'static str)], text: &str) -> Option<T> {
    all.iter().find(|(_, n)| *n == text).map(|(v, _)| *v)
}

impl Config {
    /// 不认识的项和值都跳过，用默认的。
    fn parse(text: &str) -> Self {
        let mut config = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let (value, flag) = (value.trim(), value.trim().parse().ok());
            match key.trim() {
                "split" => config.split = flag.unwrap_or(config.split),
                "rim" => config.rim = flag.unwrap_or(config.rim),
                "shadow" => config.shadow = flag.unwrap_or(config.shadow),
                "corner" => config.corner = pick(&CORNERS, value).unwrap_or(config.corner),
                "base" => config.base = pick(&BASES, value).unwrap_or(config.base),
                key => config.parse_plugin(key, value),
            }
        }
        config
    }

    fn parse_plugin(&mut self, key: &str, value: &str) {
        let Some((kind, key)) = key.split_once('.') else {
            return;
        };
        let (name, rest) = key.split_once('.').unwrap_or((key, ""));
        let name = name.to_owned();
        match kind {
            "plugin" if rest.is_empty() => {
                self.plugins.entry(name).or_default().enabled = value.parse().ok();
            }
            "plugin" => {
                let options = &mut self.plugins.entry(name).or_default().options;
                options.insert(rest.to_owned(), value.to_owned());
            }
            "dock" => {
                let ids = value.split(',').map(str::trim).filter(|id| !id.is_empty());
                self.screens.entry(name).or_default().dock = ids.map(str::to_owned).collect();
            }
            "place" => {
                if let Some(at) = value.parse().ok().filter(|at| *at <= WHOLE) {
                    let places = &mut self.screens.entry(name).or_default().at;
                    places.insert(rest.to_owned(), at);
                }
            }
            _ => {}
        }
    }

    fn format(&self) -> String {
        let mut text = String::new();
        let (corner, base) = (name(&CORNERS, self.corner), name(&BASES, self.base));
        let _ = writeln!(text, "split={}\ncorner={corner}\nbase={base}", self.split);
        let _ = writeln!(text, "rim={}\nshadow={}", self.rim, self.shadow);
        for (id, settings) in &self.plugins {
            if let Some(enabled) = settings.enabled {
                let _ = writeln!(text, "plugin.{id}={enabled}");
            }
            for (key, value) in &settings.options {
                // 一行一项，换行会串到别的项里去
                let value = value.replace(['\r', '\n'], " ");
                let _ = writeln!(text, "plugin.{id}.{key}={value}");
            }
        }
        for (screen, places) in &self.screens {
            if !places.dock.is_empty() {
                let _ = writeln!(text, "dock.{screen}={}", places.dock.join(","));
            }
            for (id, at) in &places.at {
                let _ = writeln!(text, "place.{screen}.{id}={at}");
            }
        }
        text
    }

    pub fn load() -> Self {
        let text = path().and_then(|path| std::fs::read_to_string(path).ok());
        text.map_or_else(Self::default, |text| Self::parse(&text))
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = path().ok_or(std::io::ErrorKind::NotFound)?;
        std::fs::write(path, self.format())
    }

    /// 用户给插件选了什么。
    pub fn options(&self, id: &str) -> Options {
        self.plugins
            .get(id)
            .map(|s| s.options.clone())
            .unwrap_or_default()
    }
}

/// 配置目录，没有就建。测试时用 `MINI_DOCK_CONFIG_DIR` 换到别处。
pub fn dir() -> Option<PathBuf> {
    let dir = match std::env::var_os("MINI_DOCK_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("APPDATA")?).join("mini-dock"),
    };
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// 不叫 config.toml：那是以前那个 dock 用过的名字，内容完全不同。
fn path() -> Option<PathBuf> {
    Some(dir()?.join("skin.conf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 存了再读不变() {
        for (corner, _) in CORNERS {
            for (base, _) in BASES {
                let mut config = Config {
                    split: false,
                    corner,
                    base,
                    rim: false,
                    shadow: true,
                    plugins: BTreeMap::new(),
                    screens: BTreeMap::new(),
                };
                let network = config.plugins.entry("network".into()).or_default();
                network.enabled = Some(false);
                // 值里可以有等号和点
                network.options.insert("adapter".into(), "{A-1}=x.y".into());
                let places = config.screens.entry("DISPLAY1".into()).or_default();
                places.dock = vec!["gpu".into(), "cpu".into()];
                places.at.insert("network".into(), WHOLE);
                assert_eq!(Config::parse(&config.format()), config);
            }
        }
    }

    #[test]
    fn 坏内容用默认值() {
        assert_eq!(Config::parse(""), Config::default());
        let odd =
            "split=maybe\ncorner = full \n乱写\nbase=\nunknown=1\nplace.A.cpu=1000001\nplace.A.b=x";
        let expected = Config {
            corner: Corner::Full,
            ..Config::default()
        };
        assert_eq!(Config::parse(odd), expected);
    }
}
