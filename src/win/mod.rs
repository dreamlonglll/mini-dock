//! 所有直接碰 Win32 的代码。

mod glass;
pub mod icons;
pub mod monitor;
pub mod shell;
pub mod surface;

use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
        System::Threading::CreateMutexW,
        UI::WindowsAndMessaging::{
            SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        },
    },
    core::{BOOL, w},
};

/// Windows“设置 > 辅助功能 > 视觉效果 > 动画效果”的当前值。读不到按开启处理。
pub fn system_animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    // SAFETY: SPI_GETCLIENTAREAANIMATION 往 pvParam 写一个 BOOL
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_err() || enabled.as_bool()
}

/// 抢到单实例锁时返回句柄（进程存活期间不能释放），已有实例在跑时返回 `None`。
pub fn single_instance() -> windows::core::Result<Option<HANDLE>> {
    // SAFETY: 参数都是常量；GetLastError 紧跟在 CreateMutexW 之后
    unsafe {
        let mutex = CreateMutexW(None, false, w!("Local\\mini-dock"))?;
        Ok((GetLastError() != ERROR_ALREADY_EXISTS).then_some(mutex))
    }
}
