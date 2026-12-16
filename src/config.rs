//! 配置。用户只通过设置窗口修改，`%APPDATA%\mini-dock\config.toml` 只是存储。

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

/// 一个数值选项的取值范围，滑块和读取配置共用。
#[derive(Debug, Clone, Copy)]
pub struct Range {
    pub min: f32,
    pub max: f32,
    pub step: f32,
}

pub const SPEED: Range = Range::new(0.25, 3.0, 0.05);
pub const MAGNIFY: Range = Range::new(1.0, 2.0, 0.05);
pub const ICON_SIZE: Range = Range::new(24.0, 96.0, 2.0);
pub const GAP: Range = Range::new(0.0, 64.0, 1.0);

impl Range {
    const fn new(min: f32, max: f32, step: f32) -> Self {
        Self { min, max, step }
    }

    /// 收进范围内，并去掉滑块带来的浮点尾数（0.85000002 → 0.85）。
    pub fn normalize(self, value: f32, fallback: f32) -> f32 {
        if value.is_finite() {
            (value.clamp(self.min, self.max) * 100.0).round() / 100.0
        } else {
            fallback
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub animation: Animation,
    pub dock: Dock,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Animation {
    pub mode: AnimationMode,
    pub speed: f32,
    pub magnify: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnimationMode {
    #[default]
    Always,
    System,
    Off,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dock {
    pub icon_size: f32,
    pub gap: f32,
    pub monitors: Monitors,
    pub backdrop: Backdrop,
    /// 运行时把原生任务栏藏起来
    pub hide_taskbar: bool,
    /// 平时滑出屏幕，鼠标碰到屏幕底边才出来
    pub auto_hide: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Monitors {
    #[default]
    All,
    Primary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backdrop {
    #[default]
    Liquid,
    Acrylic,
    Solid,
}

impl Default for Animation {
    fn default() -> Self {
        Self {
            mode: AnimationMode::Always,
            speed: 1.0,
            magnify: 1.25,
        }
    }
}

impl Default for Dock {
    fn default() -> Self {
        Self {
            icon_size: 40.0,
            gap: 8.0,
            monitors: Monitors::All,
            backdrop: Backdrop::Liquid,
            hide_taskbar: true,
            auto_hide: false,
        }
    }
}

impl AnimationMode {
    /// 动画是否播放。`system_enabled` 是 Windows“动画效果”开关的当前值，只有 `System` 会看它。
    pub fn plays(self, system_enabled: bool) -> bool {
        match self {
            Self::Always => true,
            Self::System => system_enabled,
            Self::Off => false,
        }
    }
}

impl Config {
    fn parse(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        let default = Self::default();
        let Animation { speed, magnify, .. } = &mut config.animation;
        *speed = SPEED.normalize(*speed, default.animation.speed);
        *magnify = MAGNIFY.normalize(*magnify, default.animation.magnify);
        let Dock { icon_size, gap, .. } = &mut config.dock;
        *icon_size = ICON_SIZE.normalize(*icon_size, default.dock.icon_size);
        *gap = GAP.normalize(*gap, default.dock.gap);
        Ok(config)
    }

    /// 读取配置；还没有文件时返回默认值。
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("读取 {} 失败", path.display()));
            }
        };
        // 旧版让用户手改这个文件，记事本可能写入 BOM，toml 不认
        Self::parse(text.trim_start_matches('\u{feff}'))
            .with_context(|| format!("{} 格式有误", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write(path, &toml::to_string_pretty(self)?)
    }
}

/// 先写临时文件再改名，中途断电或被杀也不会留下半份。
pub fn write(path: &Path, text: &str) -> Result<()> {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, text)
        .and_then(|()| std::fs::rename(&temporary, path))
        .with_context(|| format!("保存 {} 失败", path.display()))
}

/// 配置目录，没有就创建。`MINI_DOCK_CONFIG_DIR` 可以改到别处，测试用它隔离用户的真实配置。
pub fn dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("MINI_DOCK_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => {
            Path::new(&std::env::var_os("APPDATA").context("找不到 %APPDATA%")?).join("mini-dock")
        }
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {} 失败", dir.display()))?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 存取往返不变() {
        let mut config = Config::default();
        config.animation.mode = AnimationMode::System;
        config.animation.speed = 0.85;
        config.animation.magnify = 1.35;
        config.dock.monitors = Monitors::Primary;
        config.dock.backdrop = Backdrop::Solid;
        config.dock.hide_taskbar = false;
        config.dock.auto_hide = true;
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(text.contains("speed = 0.85\n"), "{text}");
        assert_eq!(Config::parse(&text).unwrap(), config);
    }

    #[test]
    fn 没有文件时用默认值() {
        let path = std::env::temp_dir().join("mini-dock-不存在/config.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
    }

    #[test]
    fn 去掉滑块的浮点尾数() {
        let mut value = SPEED.min;
        while value < SPEED.max {
            value += SPEED.step;
            let text = format!("{:?}", SPEED.normalize(value, 1.0));
            assert!(text.len() <= 4, "{text}");
        }
    }

    #[test]
    fn 默认忽略系统开关() {
        let mode = Config::parse("").unwrap().animation.mode;
        assert!(mode.plays(false));
        assert!(mode.plays(true));
    }

    #[test]
    fn 三种模式() {
        assert!(!AnimationMode::System.plays(false));
        assert!(AnimationMode::System.plays(true));
        assert!(!AnimationMode::Off.plays(true));
    }

    #[test]
    fn 越界值收回范围内() {
        let config = Config::parse(
            "[animation]\nspeed = 99.0\nmagnify = 0.1\n[dock]\nicon_size = 1\ngap = nan",
        )
        .unwrap();
        assert_eq!(config.animation.speed, SPEED.max);
        assert_eq!(config.animation.magnify, 1.0);
        assert_eq!(config.dock.icon_size, 24.0);
        assert_eq!(config.dock.gap, 8.0);
    }

    #[test]
    fn 拼错的键和值会报错() {
        assert!(Config::parse("[animation]\nmod = \"off\"").is_err());
        assert!(Config::parse("[animation]\nmode = \"never\"").is_err());
    }
}
