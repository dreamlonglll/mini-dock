//! 设置窗口。改了马上存，并通知主程序，没有“确定”按钮。
//!
//! 单独一个程序，用的时候才打开，平时不占内存。界面用 cpui 画。

#![windows_subsystem = "windows"]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::mpsc::{Receiver, Sender, channel},
};

use cpui::{App, Color, Options, Theme, Ui};
use mini_dock_core::{
    SETTINGS_TITLE,
    config::{Base, Config, Corner},
    notify_host,
    plugins::{Found, discover, user_dir},
    protocol::{Choice, OptionSpec},
    startup,
};
use windows::{
    Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    },
    core::HSTRING,
};

const BASES: [(Base, &str); 5] = [
    (Base::Plain, "系统原色"),
    (Base::Accent, "强调色"),
    (Base::Aurora, "极光"),
    (Base::Sunset, "日落"),
    (Base::Ocean, "海洋"),
];

type Answer = (String, Vec<OptionSpec>);

struct Settings {
    plugins: Vec<Found>,
    /// 问过选项的插件，包括还没答复的
    asked: BTreeSet<String>,
    options: BTreeMap<String, Vec<OptionSpec>>,
    answers: (Sender<Answer>, Receiver<Answer>),
}

impl Settings {
    fn new() -> Self {
        Self {
            plugins: discover(),
            asked: BTreeSet::new(),
            options: BTreeMap::new(),
            answers: channel(),
        }
    }

    /// 到后台去问插件有哪些选项。问就是运行它，所以没打开的不能问。
    fn ask(&mut self, ui: &Ui<'_>, plugin: &Found) {
        if !self.asked.insert(plugin.manifest.id.clone()) {
            return;
        }
        let (plugin, waker, answer) = (plugin.clone(), ui.waker(), self.answers.0.clone());
        std::thread::spawn(move || {
            let _ = answer.send((plugin.manifest.id.clone(), plugin.options()));
            waker.wake();
        });
    }

    fn plugins(&mut self, ui: &mut Ui<'_>, config: &mut Config) {
        ui.heading("插件");
        ui.text("按住就能拖到任务栏的任何空位，每块屏幕分开记。拖回托盘旁边会重新排进去。")
            .muted()
            .text_sm();
        for plugin in self.plugins.clone() {
            let id = plugin.manifest.id.clone();
            ui.key(id.clone(), |ui| {
                ui.card().w_fill().gap(12).children(|ui| {
                    let mut on = plugin.is_enabled(config);
                    let manifest = &plugin.manifest;
                    line(ui, &manifest.name, &manifest.description, |ui| {
                        if !plugin.bundled {
                            ui.badge("自己添加的");
                        }
                        if toggle(ui, &mut on, &manifest.name) {
                            config.plugins.entry(id.clone()).or_default().enabled = Some(on);
                        }
                    });
                    if on {
                        self.ask(ui, &plugin);
                        let specs = self.options.get(&id).map_or(&[][..], Vec::as_slice);
                        specs.iter().for_each(|spec| choose(ui, config, &id, spec));
                    }
                });
            });
        }
        ui.text("插件是普通的程序，能做的事和别的程序一样多，只打开信得过的。")
            .muted()
            .text_sm();
        ui.row().gap(8).children(|ui| {
            if ui.button("打开插件文件夹").outline().clicked()
                && let Some(dir) = user_dir()
                && std::fs::create_dir_all(&dir).is_ok()
            {
                let _ = std::process::Command::new("explorer").arg(dir).spawn();
            }
            if ui.button("重新查找").outline().clicked() {
                *self = Self::new();
            }
            let back = ui.button("全部放回托盘旁边").outline();
            if back.disabled(config.screens.is_empty()).clicked() {
                config.screens.clear();
            }
        });
    }
}

impl App for Settings {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.options.extend(self.answers.1.try_iter());
        // 托盘菜单也会改，每次都从文件读，免得用旧的把它盖掉
        let before = Config::load();
        let mut config = before.clone();
        ui.scroll().fill().p(20).gap(12).children(|ui| {
            self.plugins(ui, &mut config);
            ui.separator();
            looks(ui, &mut config);
        });
        if config != before && config.save().is_ok() {
            notify_host();
        }
    }
}

fn looks(ui: &mut Ui<'_>, config: &mut Config) {
    ui.heading("外观");
    ui.card().w_fill().gap(14).children(|ui| {
        line(ui, "样式", "", |ui| {
            ui.segmented(&mut config.split).children(|group| {
                group.item(true, "分段小岛");
                group.item(false, "整条悬浮");
            });
        });
        line(ui, "圆角", "", |ui| {
            ui.segmented(&mut config.corner).children(|group| {
                group.item(Corner::Small, "小");
                group.item(Corner::Medium, "中");
                group.item(Corner::Full, "胶囊");
            });
        });
        line(
            ui,
            "底色",
            "由系统的毛玻璃柔化，不会染到图标",
            |ui| {
                ui.select(&mut config.base, &BASES)
                    .aria_label("底色")
                    .w(140);
            },
        );
        line(ui, "描边高光", "", |ui| {
            toggle(ui, &mut config.rim, "描边高光");
        });
        line(ui, "投影", "", |ui| {
            toggle(ui, &mut config.shadow, "投影");
        });
    });
    ui.card().w_fill().children(|ui| {
        let mut on = startup::is_on();
        line(ui, "开机自动启动", "", |ui| {
            if toggle(ui, &mut on, "开机自动启动")
                && let Ok(exe) = std::env::current_exe()
            {
                let _ = startup::set(on, &exe.with_file_name("mini-dock.exe"));
            }
        });
    });
}

/// 一行：左边是名字和说明，右边是控件。
fn line(ui: &mut Ui<'_>, name: &str, note: &str, control: impl FnOnce(&mut Ui<'_>)) {
    ui.row().w_fill().gap(12).children(|ui| {
        ui.column().w_fill().gap(2).children(|ui| {
            ui.text(name);
            if !note.is_empty() {
                ui.text(note).muted().text_sm();
            }
        });
        control(ui);
    });
}

/// 名字已经写在左边了，这里只画开关。返回有没有改。
fn toggle(ui: &mut Ui<'_>, on: &mut bool, name: &str) -> bool {
    let mut changed = false;
    // 名字空着，它也会在右边留一道缝。限宽让缝露到外面去，右边才对得齐
    ui.row()
        .w(36)
        .children(|ui| changed = ui.switch(on, "").aria_label(name).changed());
    changed
}

/// 插件的一个选项。
fn choose(ui: &mut Ui<'_>, config: &mut Config, id: &str, spec: &OptionSpec) {
    let Some(first) = spec.choices.first() else {
        return;
    };
    let saved = config.options(id).remove(&spec.key);
    let mut value = saved.unwrap_or_else(|| first.value.clone());
    let show = |choice: &Choice| (choice.value.clone(), choice.label.clone());
    let mut choices: Vec<(String, String)> = spec.choices.iter().map(show).collect();
    if choices.iter().all(|(known, _)| *known != value) {
        // 比如选过的网卡拔掉了：照样列出来，不要悄悄换成别的
        choices.push((value.clone(), "已选的（现在找不到）".into()));
    }
    ui.key(&spec.key, |ui| {
        line(ui, &spec.label, "", |ui| {
            let select = ui.select(&mut value, &choices).aria_label(&spec.label);
            if select.w(280).changed() {
                let settings = config.plugins.entry(id.to_owned()).or_default();
                settings.options.insert(spec.key.clone(), value.clone());
            }
        });
    });
}

/// 已经开着就换到前台。
fn show_existing() -> bool {
    // SAFETY: 只是查找窗口，再让它显示出来
    unsafe {
        let Ok(window) = FindWindowW(None, &HSTRING::from(SETTINGS_TITLE)) else {
            return false;
        };
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        SetForegroundWindow(window).as_bool()
    }
}

fn main() -> Result<(), cpui::Error> {
    if show_existing() {
        return Ok(());
    }
    let options = Options::new(SETTINGS_TITLE)
        .size(560, 760)
        .min_size(460, 400);
    let (light, dark) = (theme(Theme::light()), theme(Theme::dark()));
    cpui::run(options.themes(light, dark), Settings::new())
}

fn theme(base: Theme) -> Theme {
    let mut theme = base.with_accent(Color::hex(0x2f7bff));
    theme.accent_foreground = Color::hex(0xffffff);
    theme
}

#[cfg(test)]
mod tests {
    use cpui::{Context, Offscreen};
    use cpui_test::{Harness, Role, Setup};

    use super::*;

    fn plugin(id: &str, name: &str, bundled: bool) -> Found {
        let text =
            format!(r#"{{"id":"{id}","name":"{name}","description":"说明","command":"none.exe"}}"#);
        Found {
            manifest: serde_json::from_str(&text).unwrap(),
            dir: "none".into(),
            bundled,
        }
    }

    fn settings() -> Settings {
        let mut settings = Settings::new();
        settings.plugins = vec![
            plugin("cpu", "CPU", true),
            plugin("network", "网速", true),
            plugin("mine", "我的插件", false),
        ];
        let choices = vec![Choice::new("", "自动"), Choice::new("{A}", "WLAN")];
        let (key, label) = ("adapter".into(), "网卡".into());
        let spec = OptionSpec {
            key,
            label,
            choices,
        };
        settings.asked.extend(["cpu".into(), "network".into()]);
        settings.options.insert("network".into(), vec![spec]);
        settings
    }

    #[test]
    fn 点了就存() {
        let dir = std::env::temp_dir().join(format!("mini-dock-settings-{}", std::process::id()));
        // SAFETY: 这个程序只有这一个测试，没有别的线程在读环境变量
        unsafe { std::env::set_var("MINI_DOCK_CONFIG_DIR", &dir) };
        let mut harness = Harness::with(Setup::new().size(560.0, 1000.0), settings());
        assert!(!dir.join("skin.conf").exists(), "只看不改，不该写配置");

        harness.click(Role::Switch, "CPU");
        harness.click(Role::Switch, "我的插件");
        harness.click(Role::Switch, "投影");
        harness.click(Role::ComboBox, "网卡");
        harness.settle();
        harness.click(Role::ListBoxOption, "WLAN");
        let config = Config::load();
        let on = |id: &str| config.plugins[id].enabled;
        assert_eq!((on("cpu"), on("mine")), (Some(false), Some(true)));
        assert_eq!(config.options("network")["adapter"], "{A}");
        assert_eq!((config.shadow, config.rim), (false, true));

        // 托盘菜单同时改了别的，不能被盖掉
        let mut tray = Config {
            split: false,
            ..config
        };
        let places = tray.screens.entry("DISPLAY1".into()).or_default();
        places.at.insert("cpu".into(), 500);
        tray.save().unwrap();
        harness.click(Role::Switch, "投影");
        let config = Config::load();
        assert_eq!((config.split, config.shadow), (false, true));
        assert_eq!(config.screens, tray.screens);

        harness.click(Role::Button, "全部放回托盘旁边");
        assert!(Config::load().screens.is_empty());

        shoot();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 设了 `MINI_DOCK_SHOT` 就用系统字体画出来，存到那个目录，方便看样子。
    fn shoot() {
        let Some(dir) = std::env::var_os("MINI_DOCK_SHOT") else {
            return;
        };
        for (name, base) in [("light", Theme::light()), ("dark", Theme::dark())] {
            let mut target = Offscreen::new(560.0, 900.0, 1.5).unwrap();
            let (mut context, mut settings) = (Context::new(theme(base)), settings());
            context.frame(&mut target, &mut settings);
            context.frame(&mut target, &mut settings);
            let shot = target.snapshot();
            let bytes: Vec<u8> = shot.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
            let file = format!("{name}-{}x{}.raw", shot.width, shot.height);
            std::fs::write(std::path::Path::new(&dir).join(file), bytes).unwrap();
        }
    }
}
