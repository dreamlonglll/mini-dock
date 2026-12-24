//! 找插件。一个插件一个文件夹，里面有 `plugin.json`。
//!
//! 两个地方：程序旁边的 `plugins`（自带的，默认开启），和配置目录里的 `plugins`（用户自己放的，要在设置里打开才会运行）。

use std::{
    io::Read as _,
    os::windows::process::CommandExt as _,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use mini_dock_plugin::{Manifest, OptionSpec};

use crate::config::{self, Config};

/// 问插件有哪些选项，最多等这么久
const PATIENCE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub manifest: Manifest,
    pub dir: PathBuf,
    /// 自带的
    pub bundled: bool,
}

/// 用户自己放插件的地方。
pub fn user_dir() -> Option<PathBuf> {
    Some(config::dir()?.join("plugins"))
}

/// 所有能用的插件，按显示的先后排好。标识重复时自带的优先。
pub fn discover() -> Vec<Found> {
    let bundled = std::env::current_exe().ok();
    let bundled = bundled.and_then(|exe| Some(exe.parent()?.join("plugins")));
    let mut found: Vec<Found> = Vec::new();
    for (root, bundled) in [(bundled, true), (user_dir(), false)] {
        for plugin in root.map(|root| scan(&root, bundled)).unwrap_or_default() {
            if found
                .iter()
                .all(|known| known.manifest.id != plugin.manifest.id)
            {
                found.push(plugin);
            }
        }
    }
    found.sort_by(|a, b| {
        let key = |f: &Found| (f.manifest.order, f.manifest.id.clone());
        key(a).cmp(&key(b))
    });
    found
}

fn scan(root: &Path, bundled: bool) -> Vec<Found> {
    let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
    let load = |dir: PathBuf| {
        let text = std::fs::read_to_string(dir.join("plugin.json")).ok()?;
        let manifest: Manifest = serde_json::from_str(&text).ok()?;
        let found = Found {
            manifest,
            dir,
            bundled,
        };
        (found.manifest.is_valid() && found.program().is_some()).then_some(found)
    };
    entries.filter_map(|entry| load(entry.path())).collect()
}

impl Found {
    /// 要启动的程序。只能是插件自己文件夹里的。
    fn program(&self) -> Option<PathBuf> {
        let command = Path::new(&self.manifest.command);
        let inside = command
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
        let program = self.dir.join(command);
        (inside && program.is_file()).then_some(program)
    }

    /// 准备好启动它的命令，不弹出控制台窗口。
    pub fn command(&self) -> Option<Command> {
        const NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new(self.program()?);
        command.current_dir(&self.dir).creation_flags(NO_WINDOW);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Some(command)
    }

    /// 没设过的话，自带的开着，用户放的关着。
    pub fn is_enabled(&self, config: &Config) -> bool {
        let settings = config.plugins.get(&self.manifest.id);
        settings.and_then(|s| s.enabled).unwrap_or(self.bundled)
    }

    /// 问它有哪些选项。会等它答完，不能在界面线程上频繁调用。
    pub fn options(&self) -> Vec<OptionSpec> {
        let Some(mut child) = self
            .command()
            .and_then(|mut c| c.arg("--options").spawn().ok())
        else {
            return Vec::new();
        };
        let (answer, wait) = std::sync::mpsc::channel();
        if let Some(out) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = out.take(256 * 1024).read_to_string(&mut text);
                let _ = answer.send(text);
            });
        }
        let began = Instant::now();
        let text = wait.recv_timeout(PATIENCE).unwrap_or_default();
        // 答完了自己会退；没答完或者赖着不走的结束掉
        while began.elapsed() < PATIENCE && matches!(child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = child.kill();
        let _ = child.wait();
        serde_json::from_str(&text).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 仓库里的示例能用() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");
        let found = scan(Path::new(root), false);
        assert_eq!(found.len(), std::fs::read_dir(root).unwrap().count());
    }

    #[test]
    fn 只认自己文件夹里的程序() {
        let root = std::env::temp_dir().join(format!("mini-dock-plugins-{}", std::process::id()));
        let add = |name: &str, command: &str, order: i32| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("x.exe"), "").unwrap();
            let text = format!(
                r#"{{"id":"{name}","name":"{name}","command":"{command}","order":{order}}}"#
            );
            std::fs::write(dir.join("plugin.json"), text).unwrap();
        };
        add("good", "x.exe", 1);
        add("missing", "y.exe", 1);
        add("outside", "../good/x.exe", 1);
        add("absolute", "C:/Windows/System32/cmd.exe", 1);
        std::fs::create_dir_all(root.join("empty")).unwrap();
        let found = scan(&root, false);
        std::fs::remove_dir_all(&root).unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.manifest.id.as_str()).collect();
        assert_eq!(ids, ["good"]);
        // 用户放的默认不开
        assert!(!found[0].is_enabled(&Config::default()));
    }
}
