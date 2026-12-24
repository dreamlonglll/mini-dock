# 插件开发

插件是一个独立的程序：每有新数据，就往标准输出写一行 JSON。主程序负责启动它、把数据画到任务栏上、让用户拖动位置和保存选项。用什么语言写都行。

## 先跑起来

[`examples/disk`](../examples/disk) 是一个完整的例子，显示磁盘占用，需要装有 Python 3。

1. 把 `disk` 整个文件夹复制到 `%APPDATA%\mini-dock\plugins\`。
2. 右键 mini-dock 的托盘图标，打开“插件和设置…”，点“重新查找”。
3. 打开“磁盘”的开关。

自己放进去的插件默认是关着的，打开之前不会运行。改了代码之后，把开关关掉再打开就会重新启动；改了 `plugin.json`，要先点“重新查找”。

## 文件夹里有什么

```
%APPDATA%\mini-dock\plugins\
  disk\
    plugin.json   说明
    run.cmd       要启动的程序，可以是 .exe、.cmd 或 .bat
    disk.py
```

### plugin.json

UTF-8 编码，不带 BOM。

| 字段 | 必填 | 说明 |
|---|---|---|
| `id` | 是 | 标识，只能用小写字母、数字、`-`、`_`，最长 40 个字符。和自带的重复时用自带的 |
| `name` | 是 | 设置窗口里的名字 |
| `command` | 是 | 要启动的程序，必须在插件自己的文件夹里 |
| `description` | | 一句话说明 |
| `color` | | 曲线的颜色，`#RRGGBB`，不写是灰色 |
| `widest` | | 可能出现的最宽的文字，按它留宽度，数字变化时才不会晃。不写按 `100%` 算 |
| `order` | | 整数，小的排在左边，默认 0。自带的四个是 10 到 40。用户拖动过之后以用户的为准 |

## 输出数据

一行一个 JSON，UTF-8 编码：

```json
{"top": "CPU", "bottom": "12%", "level": 0.12}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `top` | 是 | 上面一行字，最多 40 个字 |
| `bottom` | 是 | 下面一行字，最多 40 个字 |
| `level` | | 0 到 1。写了就在左边画曲线，保留最近 30 个点 |
| `pair` | | `true` 表示上下两行一样重要，用同样的字号，比如上行和下行网速。不写时上面是小标题，下面是数值 |

- **每写一行都要刷新缓冲区**，否则主程序要等很久才收到。Python 用 `python -u`，C 用 `fflush(stdout)`。
- 多久输出一次由插件自己定，最快每 0.1 秒收一行。
- 看不懂的行会跳过。一行超过 64 KB 会被当成出错，插件会被重新启动。

## 选项

需要让用户选东西（比如哪块网卡）时才用得上，两件事：

**1. 说明有哪些选项。** 设置窗口会带着 `--options` 参数启动插件，这时输出一个 JSON 数组然后退出，3 秒之内要答完：

```json
[{"key": "drive", "label": "磁盘", "choices": [{"value": "C", "label": "C 盘"}, {"value": "D", "label": "D 盘"}]}]
```

第一个选择就是界面上的默认值。

**2. 读用户选了什么。** 平时启动时，环境变量 `MINI_DOCK_OPTIONS` 里是一个 JSON 对象，比如 `{"drive": "D"}`。没选过的不在里面，插件要自己用默认值。用户改了选项，插件会被重新启动。

## 启动和退出

- 当前目录是插件自己的文件夹，不会弹出控制台窗口，标准错误的内容会丢掉。
- 插件退出后会自动重启，间隔从 1 秒开始逐次加倍。连续 5 次都没撑过 10 秒，就不再试了，把开关关掉再打开可以重来。
- 关掉插件或主程序退出时，插件和它启动的其他程序会一起被结束，没有机会收尾，不要依赖退出时才保存的东西。

## 出了问题怎么查

- 先在命令行里直接运行 `command` 写的那个程序，看输出是不是一行一个 JSON；再加上 `--options` 试一次。
- 设置窗口里找不到插件：多半是 `plugin.json` 格式不对、`id` 里有不能用的字符，或者 `command` 指的文件不存在。
- 打开了但任务栏上没有：设好环境变量 `MINI_DOCK_LOG=1` 再启动 mini-dock，日志在 `%APPDATA%\mini-dock\skin.log`，插件退出过几次都会记下来。

## 用 Rust 写

[`crates/plugin`](../crates/plugin) 是现成的骨架，处理好了参数、环境变量、刷新和退出，只要实现取数：

```rust
use mini_dock_plugin::{Options, Plugin, Tile};

struct Hello;

impl Plugin for Hello {
    fn start(_: &Options) -> Option<Self> {
        Some(Self)
    }

    /// 每秒调用一次，暂时没有数据就返回 None
    fn sample(&mut self) -> Option<Tile> {
        Some(Tile {
            top: "你好".into(),
            bottom: "50%".into(),
            level: Some(0.5),
            pair: false,
        })
    }
}

fn main() {
    mini_dock_plugin::run::<Hello>();
}
```

它没有发布到 crates.io，要先把本仓库克隆下来，再用路径引用：`mini-dock-plugin = { path = "…/mini-dock/crates/plugin" }`。

带选项的例子见 [`plugins/network`](../plugins/network)，最简单的见 [`plugins/memory`](../plugins/memory)。

想让插件随 mini-dock 一起发布，就放进本仓库的 `plugins/<标识>/`，`pack.ps1` 会自动编译并打包，这样的插件默认是打开的。
