//! 把一次闪烁连着来的许多条消息合并成一次“请求注意”。
//!
//! 窗口闪烁时，系统每亮一下发一条 `HSHELL_FLASH`，每灭一下发一条 `HSHELL_REDRAW`，最后停在亮着。程序取消闪烁
//! 时只来一条 `HSHELL_REDRAW`，改标题、换小图标也会各来一条，长得一模一样，所以每条都要找到说法：改标题随后
//! 有别的事件，换图标能查出来，都不是才算取消。

use std::{collections::HashMap, mem};

use windows::Win32::Foundation::HWND;

#[derive(Default)]
pub struct Flashes {
    windows: HashMap<isize, Flash>,
    last_alert: u32,
    /// 亮和灭之间隔多久（毫秒）
    blink: u32,
}

#[derive(Default)]
struct Flash {
    alert: u32,
    /// 最近一条消息的时刻
    last: u32,
    /// 隔了很久才又有动静，接下来再亮就是新的一次请求
    renewed: bool,
    /// 最近一次亮了之后，还有几条说不清的 `HSHELL_REDRAW`
    unexplained: i32,
    /// 已经约好过一会儿来看
    waiting: bool,
    /// 窗口的小图标，用来看它换没换
    icon: Option<isize>,
}

impl Flashes {
    pub fn new(blink: u32) -> Self {
        Self {
            blink,
            ..Default::default()
        }
    }

    /// 灭了之后等多久（毫秒）还不亮，就不会再亮了。
    pub fn patience(&self) -> u32 {
        self.blink * 3
    }

    /// 亮了一下。返回是不是新的一次请求。
    pub fn lit(&mut self, window: HWND, time: u32) -> bool {
        let flash = self.windows.entry(window.0 as isize).or_default();
        flash.notice(time, self.blink);
        let is_new = flash.alert == 0 || flash.renewed;
        if is_new {
            self.last_alert += 1;
            flash.alert = self.last_alert;
        }
        flash.renewed = false;
        flash.unexplained = 0;
        flash.waiting = false;
        is_new
    }

    /// 来了一条 `HSHELL_REDRAW`。返回要不要约好过一会儿来看。
    pub fn redrawn(&mut self, window: HWND, time: u32) -> bool {
        let Some(flash) = self.windows.get_mut(&(window.0 as isize)) else {
            return false;
        };
        // 有的闪法新一轮是从灭开始的
        flash.notice(time, self.blink);
        flash.unexplained += 1;
        !mem::replace(&mut flash.waiting, true)
    }

    /// 窗口改了标题。这个事件可能比它带来的 `HSHELL_REDRAW` 先到，所以允许减成负的。
    pub fn renamed(&mut self, window: HWND) {
        if let Some(flash) = self.windows.get_mut(&(window.0 as isize)) {
            flash.unexplained -= 1;
        }
    }

    /// 约好的时间到了，还没再亮。返回是不是有说不清的，要查一下图标。
    pub fn is_suspicious(&mut self, window: HWND) -> bool {
        let Some(flash) = self.windows.get_mut(&(window.0 as isize)) else {
            return false;
        };
        flash.waiting = false;
        flash.unexplained = flash.unexplained.max(0);
        flash.unexplained > 0
    }

    /// 记下窗口的图标，留着以后比。
    pub fn remember_icon(&mut self, window: HWND, icon: isize) {
        if let Some(flash) = self.windows.get_mut(&(window.0 as isize)) {
            flash.icon = Some(icon);
        }
    }

    /// 查到了图标。没换就是程序取消了闪烁，返回有没有取消。
    pub fn settle(&mut self, window: HWND, icon: isize) -> bool {
        let Some(flash) = self.windows.get_mut(&(window.0 as isize)) else {
            return false;
        };
        let changed = flash.icon.replace(icon).is_some_and(|old| old != icon);
        let stopped = mem::take(&mut flash.unexplained) > 0 && !changed;
        stopped && self.clear(window)
    }

    /// 不再请求注意。返回之前是不是在请求。
    pub fn clear(&mut self, window: HWND) -> bool {
        self.windows.remove(&(window.0 as isize)).is_some()
    }

    /// 正在请求注意的窗口和各自的编号。
    pub fn alerts(&self) -> impl Iterator<Item = (isize, u32)> {
        self.windows
            .iter()
            .map(|(window, flash)| (*window, flash.alert))
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    pub fn retain(&mut self, exists: impl Fn(HWND) -> bool) {
        self.windows.retain(|window, _| exists(HWND(*window as _)));
    }
}

impl Flash {
    fn notice(&mut self, time: u32, blink: u32) {
        // 时刻是开机以来的毫秒数，四十多天回绕一次
        self.renewed |= time.wrapping_sub(self.last) > blink * 3 / 2;
        self.last = time;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: HWND = HWND(0x100 as _);
    const BLINK: u32 = 530;

    /// 照实测的时序放一遍消息：F 亮、R 灭、T 改标题、I 换图标，数字是隔了多少毫秒。
    struct Player {
        flashes: Flashes,
        time: u32,
        /// 约好来看的时刻
        due: Option<u32>,
        icon: isize,
    }

    impl Player {
        fn new() -> Self {
            Self {
                flashes: Flashes::new(BLINK),
                time: u32::MAX - 2000,
                due: None,
                icon: 1,
            }
        }

        fn wait(&mut self, time: u32) {
            if let Some(due) = self.due
                && due <= time
            {
                self.due = None;
                if self.flashes.is_suspicious(WINDOW) {
                    self.flashes.settle(WINDOW, self.icon);
                }
            }
            self.due = self.due.map(|due| due - time);
            self.time = self.time.wrapping_add(time);
        }

        /// 返回这一段之后的编号，0 表示没有请求。
        fn play(&mut self, steps: &[(u32, char)]) -> u32 {
            for &(delay, step) in steps {
                self.wait(delay);
                match step {
                    'F' => {
                        self.due = None;
                        if self.flashes.lit(WINDOW, self.time) {
                            self.flashes.remember_icon(WINDOW, self.icon);
                        }
                    }
                    'R' | 'T' | 'I' => {
                        self.icon += (step == 'I') as isize;
                        if self.flashes.redrawn(WINDOW, self.time) {
                            self.due = Some(self.flashes.patience());
                        }
                        if step == 'T' {
                            self.flashes.renamed(WINDOW);
                        }
                    }
                    _ => {}
                }
            }
            self.alert()
        }

        fn alert(&self) -> u32 {
            self.flashes.alerts().next().map_or(0, |(_, alert)| alert)
        }
    }

    /// `FlashWindowEx` 带标题栏一起闪三下
    const ALL_3: [(u32, char); 7] = [
        (0, 'R'),
        (2, 'F'),
        (542, 'R'),
        (528, 'F'),
        (526, 'R'),
        (542, 'F'),
        (518, 'F'),
    ];
    /// 只闪任务栏一下
    const TRAY_1: [(u32, char); 3] = [(0, 'F'), (527, 'R'), (525, 'F')];

    #[test]
    fn 一次闪烁合并成一次请求() {
        let mut player = Player::new();
        for step in ALL_3 {
            assert!(player.play(&[step]) <= 1);
        }
        assert_eq!(player.alert(), 1);
        // 停在亮着，一直保持
        assert_eq!(player.play(&[(60_000, '-')]), 1);
    }

    #[test]
    fn 一直闪也只算一次() {
        let mut player = Player::new();
        player.play(&TRAY_1);
        for _ in 0..100 {
            assert_eq!(player.play(&[(530, 'R'), (541, 'F')]), 1);
        }
    }

    #[test]
    fn 再来一次换编号() {
        let mut player = Player::new();
        assert_eq!(player.play(&TRAY_1), 1);
        assert_eq!(player.play(&[(948, 'F'), (529, 'R'), (528, 'F')]), 2);
        player.play(&[(3000, '-')]);
        assert_eq!(player.play(&ALL_3), 3);
        // 从灭开始的新一轮，灭和亮挨得很近
        player.play(&[(900, 'R')]);
        assert_eq!(player.play(&[(1, 'F')]), 4);
    }

    #[test]
    fn 程序取消() {
        for gap in [155, 372, 947, 1505, 30_000] {
            let mut player = Player::new();
            player.play(&TRAY_1);
            assert_eq!(player.play(&[(gap, 'R')]), 1, "间隔 {gap}");
            assert_eq!(player.play(&[(2000, '-')]), 0, "间隔 {gap}");
            // 取消之后再闪是新的一次
            assert_eq!(player.play(&TRAY_1), 2);
        }
        // 正灭着的时候取消
        let mut player = Player::new();
        assert_eq!(player.play(&[(0, 'F'), (530, 'R'), (100, 'R')]), 1);
        assert_eq!(player.play(&[(2000, '-')]), 0);
    }

    #[test]
    fn 改标题和换图标不算取消() {
        let mut player = Player::new();
        player.play(&ALL_3);
        assert_eq!(player.play(&[(1828, 'T'), (3000, '-')]), 1);
        assert_eq!(player.play(&[(500, 'I'), (3000, '-')]), 1);
        assert_eq!(player.play(&[(500, 'T'), (10, 'T'), (3000, '-')]), 1);
        // 改完标题紧接着取消
        assert_eq!(player.play(&[(500, 'T'), (5, 'R'), (3000, '-')]), 0);
    }

    #[test]
    fn 闪着的时候改标题() {
        let mut player = Player::new();
        player.play(&[(0, 'F'), (5, 'T'), (525, 'R')]);
        assert_eq!(player.play(&[(540, 'F'), (16, 'T'), (512, 'R')]), 1);
        assert_eq!(player.play(&[(540, 'F'), (5000, '-')]), 1);
    }

    #[test]
    fn 改标题的事件先到() {
        let mut player = Player::new();
        player.play(&TRAY_1);
        player.flashes.renamed(WINDOW);
        assert_eq!(player.play(&[(5000, 'R'), (3000, '-')]), 1);
        // 多出来的事件不会攒着，下次取消照样认得
        player.flashes.renamed(WINDOW);
        player.play(&[(0, 'T'), (3000, '-')]);
        assert_eq!(player.play(&[(100, 'R'), (3000, '-')]), 0);
    }

    #[test]
    fn 没在闪的窗口不理会() {
        let mut flashes = Flashes::new(BLINK);
        assert!(!flashes.redrawn(WINDOW, 0));
        flashes.renamed(WINDOW);
        assert!(!flashes.is_suspicious(WINDOW));
        assert!(!flashes.settle(WINDOW, 1));
        assert!(!flashes.clear(WINDOW));
        assert_eq!(flashes.alerts().count(), 0);
    }

    #[test]
    fn 各窗口互不影响() {
        let other = HWND(0x200 as _);
        let mut flashes = Flashes::new(BLINK);
        flashes.lit(WINDOW, 0);
        flashes.lit(other, 10);
        let mut alerts: Vec<_> = flashes.alerts().collect();
        alerts.sort_unstable();
        assert_eq!(alerts, [(0x100, 1), (0x200, 2)]);
        assert!(flashes.clear(WINDOW));
        flashes.retain(|window| window != other);
        assert_eq!(flashes.alerts().count(), 0);
    }
}
