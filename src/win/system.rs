//! 原生任务栏藏起来之后要补上的系统功能：时钟、网络、音量、电量，以及打开开始菜单等系统面板。

use anyhow::Result;
use flume::Sender;

use super::shell::Event;

/// 要显示在 dock 上的系统状态。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Status {
    /// 按用户的区域格式写好的时间和日期，直接显示
    pub time: String,
    pub date: String,
    pub network: Network,
    /// 没有播放设备时为空
    pub volume: Option<Volume>,
    /// 没有电池时为空
    pub battery: Option<Battery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    #[default]
    Offline,
    Wired,
    /// 信号强度 0~3
    Wifi(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    /// 0~100
    pub percent: u8,
    pub muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    /// 0~100
    pub percent: u8,
    pub charging: bool,
}

/// 系统自己的面板。已经开着时再开一次就是关掉。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    /// 开始菜单
    Start,
    /// 开始按钮的右键菜单（Win+X）
    PowerUser,
    /// 快速设置：网络、音量、电量（Win+A）
    QuickSettings,
    /// 通知和日历（Win+N）
    Notifications,
}

/// 给系统线程发指令的句柄。
#[derive(Clone)]
pub struct System {}

impl System {
    /// 开始跟踪。状态有变化就发 [`Event::Status`]，开始菜单开关时发 [`Event::StartMenu`]。
    pub fn start(_events: Sender<Event>) -> Result<Self> {
        Ok(Self {})
    }

    pub fn open(&self, _panel: Panel) {}
}
