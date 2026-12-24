//! 运行插件：启动它们的程序，读它们写出来的数据。约定见 [`mini_dock_core::protocol`]。
//!
//! 每个插件一个后台线程。它崩溃、卡住或者乱写，都只影响自己那一格。

use std::{
    collections::VecDeque,
    io::{BufRead as _, BufReader, Read as _},
    os::windows::io::AsRawHandle as _,
    process::{Child, ChildStdin},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use mini_dock_core::{
    config::Config,
    plugins::{Found, discover},
    protocol::{OPTIONS_ENV, Options, Tile},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
    },
    core::Result,
};

/// 曲线留多少个点
pub const SAMPLES: usize = 30;
/// 一行最长多少字节，再长就当它坏了
const LINE: u64 = 64 * 1024;
/// 一格里一行字最多几个字
const TEXT: usize = 40;
/// 写得再勤，也隔这么久才收一次
const PACE: Duration = Duration::from_millis(100);
/// 连续这么多次一启动就退出，便不再试
const TRIES: u32 = 5;
/// 撑过这么久就算启动成功
const STEADY: Duration = Duration::from_secs(10);

/// 要画的一格。
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub id: String,
    pub tile: Tile,
    /// 从旧到新
    pub history: Vec<f32>,
    pub widest: String,
    /// `#RRGGBB`
    pub color: String,
}

pub struct Plugins {
    changed: Arc<dyn Fn() + Send + Sync>,
    running: Vec<Running>,
}

struct Running {
    found: Found,
    options: Options,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    data: Mutex<Data>,
    life: Mutex<Life>,
    stop: Condvar,
}

#[derive(Default)]
struct Data {
    tile: Option<Tile>,
    history: VecDeque<f32>,
}

#[derive(Default)]
struct Life {
    stopped: bool,
    /// 扔掉就是结束它。标准输入留着不关：关了是告诉插件该退了
    program: Option<(Job, ChildStdin)>,
}

impl Plugins {
    /// 有新数据时调用 `changed`（在后台线程上）。
    pub fn new(changed: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            changed: Arc::new(changed),
            running: Vec::new(),
        }
    }

    /// 按设置开关插件。没变的接着跑，选项变了的重新启动。
    pub fn apply(&mut self, config: &Config) {
        let mut old = std::mem::take(&mut self.running);
        for found in discover().into_iter().filter(|f| f.is_enabled(config)) {
            let options = config.options(&found.manifest.id);
            let same = |r: &Running| r.found == found && r.options == options;
            let running = match old.iter().position(same) {
                Some(index) => old.swap_remove(index),
                None => self.start(found, options),
            };
            self.running.push(running);
        }
    }

    pub fn tiles(&self) -> Vec<Shown> {
        let show = |running: &Running| {
            let data = running.shared.data.lock().unwrap();
            Some(Shown {
                id: running.found.manifest.id.clone(),
                tile: data.tile.clone()?,
                history: data.history.iter().copied().collect(),
                widest: running.found.manifest.widest.clone(),
                color: running.found.manifest.color.clone(),
            })
        };
        self.running.iter().filter_map(show).collect()
    }

    fn start(&self, found: Found, options: Options) -> Running {
        let shared = Arc::new(Shared::default());
        let running = Running {
            found: found.clone(),
            options: options.clone(),
            shared: shared.clone(),
        };
        let changed = self.changed.clone();
        std::thread::spawn(move || {
            let id = &found.manifest.id;
            let mut failed = 0;
            loop {
                let began = Instant::now();
                if !shared.run_once(&found, &options, &*changed) {
                    return;
                }
                failed = if began.elapsed() < STEADY {
                    failed + 1
                } else {
                    1
                };
                crate::log(format_args!("插件 {id} 退出了，第 {failed} 次"));
                if failed == TRIES {
                    break;
                }
                if shared.rest(Duration::from_secs(1 << (failed - 1))) {
                    return;
                }
            }
            crate::log(format_args!("插件 {id} 总是启动不了，不再试"));
            *shared.data.lock().unwrap() = Data::default();
            changed();
        });
        running
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut life = self.shared.life.lock().unwrap();
        life.stopped = true;
        life.program = None;
        self.shared.stop.notify_all();
    }
}

impl Shared {
    /// 启动一次，一直读到它退出。返回还要不要再试。
    fn run_once(&self, found: &Found, options: &Options, changed: &dyn Fn()) -> bool {
        let out = {
            let mut life = self.life.lock().unwrap();
            if life.stopped {
                return false;
            }
            let options = serde_json::to_string(options).unwrap_or_default();
            let spawned = found
                .command()
                .map(|mut c| c.env(OPTIONS_ENV, options).spawn());
            let Some(Ok(mut child)) = spawned else {
                return true;
            };
            let job = Job::holding(&child);
            let (Ok(job), Some(input), Some(out)) = (job, child.stdin.take(), child.stdout.take())
            else {
                let _ = child.kill();
                return true;
            };
            life.program = Some((job, input));
            out
        };
        let mut reader = BufReader::new(out);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.by_ref().take(LINE).read_until(b'\n', &mut line);
            if read.is_err() || line.last() != Some(&b'\n') || self.life.lock().unwrap().stopped {
                break;
            }
            // 不认识的行跳过
            if let Ok(tile) = serde_json::from_slice(&line) {
                self.data.lock().unwrap().push(tile);
                changed();
            }
            std::thread::sleep(PACE);
        }
        let mut life = self.life.lock().unwrap();
        life.program = None;
        !life.stopped
    }

    /// 歇一会儿。返回是不是该停了。
    fn rest(&self, time: Duration) -> bool {
        let life = self.life.lock().unwrap();
        let wait = self
            .stop
            .wait_timeout_while(life, time, |life| !life.stopped);
        wait.unwrap().0.stopped
    }
}

impl Data {
    fn push(&mut self, mut tile: Tile) {
        for text in [&mut tile.top, &mut tile.bottom] {
            *text = text
                .chars()
                .filter(|c| !c.is_control())
                .take(TEXT)
                .collect();
        }
        if let Some(level) = &mut tile.level {
            *level = level.clamp(0.0, 1.0);
            self.history.push_back(*level);
            if self.history.len() > SAMPLES {
                self.history.pop_front();
            }
        }
        self.tile = Some(tile);
    }
}

/// 插件的程序，连同它启动的其他程序。扔掉时全部结束；主程序一没，不管是怎么没的，系统也会这样做。
struct Job(HANDLE);

// SAFETY: 句柄可以在任何线程上用
unsafe impl Send for Job {}

impl Job {
    fn holding(child: &Child) -> Result<Self> {
        // SAFETY: limits 的类型和大小与要设置的项目一致；进程句柄在 child 活着时有效
        unsafe {
            let job = Self(CreateJobObjectW(None, None)?);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )?;
            AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle()))?;
            Ok(job)
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: 只关一次
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 坏数据收拾干净() {
        let mut data = Data::default();
        for level in 0..50 {
            data.push(Tile {
                top: "a\u{7}\n".repeat(100),
                level: Some(level as f32),
                ..Tile::default()
            });
        }
        let tile = data.tile.unwrap();
        assert_eq!((tile.top, tile.level), ("a".repeat(TEXT), Some(1.0)));
        assert_eq!(data.history.len(), SAMPLES);
    }
}
