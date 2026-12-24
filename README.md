# mini-dock

给 Windows 11 原生任务栏换个样子：裁成悬浮的圆角小岛，还能在上面放插件。

- **不替换、不注入**：开始菜单、图标、托盘都还是系统自己的，功能不变。退出就恢复原样，被强行结束也会自动恢复。
- **两种样式**：图标和托盘各成一段小岛，或者整条悬浮。圆角、底色、描边和投影都可以改。
- **插件**：自带 CPU、GPU、内存和网速，按住就能拖到任务栏的任何空位。也可以[自己写](docs/plugins.md)，用什么语言都行。

## 编译和运行

需要 Windows 11、Rust 1.89 或更新的版本，以及 PowerShell 7。

```powershell
git clone https://github.com/dreamlonglll/mini-dock.git
cd mini-dock
pwsh -File pack.ps1
.\dist\mini-dock.exe
```

要从 `dist` 里运行，`target\release` 里那个旁边没有插件。

## 使用

- 右键托盘图标可以改样式、设置开机启动、打开设置窗口，或者退出并恢复任务栏。
- 插件的开关和选项（比如看哪块网卡、哪块显卡）在“插件和设置…”里。
- 按住插件拖动可以换位置，每块屏幕分开记。拖回托盘旁边会重新排进去。

设置保存在 `%APPDATA%\mini-dock\skin.conf`。在命令行里运行 `mini-dock.exe --quit` 也可以退出。

## 写插件

插件是一个独立的程序，每有新数据就输出一行 JSON：

```json
{"top": "CPU", "bottom": "12%", "level": 0.12}
```

完整说明见 [docs/plugins.md](docs/plugins.md)，可以直接用的例子见 [examples/disk](examples/disk)。

插件和别的程序一样，能读写你的文件、访问网络，只打开信得过的。

## 目前的状态

还在早期，只在 Windows 11 26H2 上用过。深色模式、全屏程序、任务栏自动隐藏、插拔显示器这些情况还没有仔细测过，遇到问题欢迎提 issue。

## 代码在哪里

| 目录 | 内容 |
|---|---|
| `src` | 主程序：裁剪任务栏、画装饰和插件 |
| `settings` | 设置窗口，界面用 [cpui](https://github.com/DEEIX-AI/cpui) |
| `plugins` | 自带的插件 |
| `crates/plugin` | 插件的约定，以及用 Rust 写插件的骨架 |
| `crates/core` | 主程序和设置窗口共用的部分 |

## 许可证

[MIT](LICENSE)
