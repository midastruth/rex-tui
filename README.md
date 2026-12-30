# rex-tui

[Rex](https://www.superlogical.com/rex) 的终端客户端。Rex 在 Linux 上只有 server 和命令行,没有界面;
rex-tui 像 `tmux attach` 一样接上去,界面和快捷键照搬
[omarchy-tmux-config](https://github.com/midastruth/omarchy-tmux-config) 与
[tmux-argos](https://github.com/midastruth/tmux-argos)。

![主界面](docs/main.png)
![Agent 选择器](docs/picker.png)

## 安装

需要 Rex(在 1.0.1 上测试)、Rust 1.88 以上,以及一款 Nerd Font。

```sh
curl -fsSL https://pkgs.superlogical.com/rex/install.sh | sh   # 安装 Rex
git clone git@github.com:midastruth/rex-tui.git
cargo install --locked --path rex-tui
```

## 使用

```sh
rex-tui                 # 接入第一个会话,没有就新建
rex-tui attach work     # 按名称或 ID 接入
rex-tui new work        # 新建会话
rex-tui keys            # 列出全部快捷键
```

Rex server 没运行时会自动启动。退出客户端不会影响会话里的程序。
远程机器请先 `ssh` 过去,再在那边运行 rex-tui。

## 快捷键

前缀是 `Ctrl-Space`。完整列表按 `前缀 ?`,常用的有:

| 按键 | 作用 |
| --- | --- |
| `前缀 \|` / `前缀 -` / `Alt-Shift-Enter` | 左右 / 上下 / 左右分屏 |
| `Ctrl-Alt-方向键`,加 `Shift` | 切换窗格,调整大小 |
| `前缀 x` / `e` / `z` | 关闭窗格 / 关闭其他窗格 / 放大 |
| `前缀 c` / `r`,`Alt-0…9`,`Alt-←→` | 新建 / 重命名 / 切换窗口 |
| `Alt-Shift-←→` | 移动窗口 |
| `前缀 C` / `R` / `X`,`Alt-↑↓` | 新建 / 重命名 / 关闭 / 切换会话 |
| `前缀 [` | 复制模式(vi 键位,`v` 选择,`y` 复制) |
| `前缀 g` / `v` / `V` / `a` | hunk diff / nvim / fzf 找文件 / Pi 弹窗 |
| `Ctrl-Alt-u` / `Ctrl-Alt-y` | Agent 选择器 / 启动 agent |
| `Ctrl-Alt-d` | 退出客户端,或关闭弹窗 |

鼠标可以切换窗格和窗口、拖动边框、滚动、选中复制,状态栏右侧的图标也能点。

`hunk`、`nvim`、`fzf`、`bat`、`pi`、`xdg-open`、`wl-copy` 需要自行安装,缺少时只影响对应的键。

## 与 tmux 配置的不同

- `前缀 q` 重新加载的是 Rex 的配置。rex-tui 的键位写在 `src/keys.rs`,改完需要重新编译。
- 多了 `前缀 U`,恢复刚刚关闭的窗格或窗口。
- 窗口没有改过名时,标签显示当前目录。
- Agent 状态只来自程序通过 OSC 7501 上报的信息,没有上报的显示 `unknown`。
  tmux-argos 的屏幕内容识别和选择器里的历史会话(`Tab`)没有移植。
- 命令启动后 250 毫秒内就失败时,窗格会留着显示错误,这是 Rex 的默认行为。
- 波浪下划线显示为普通下划线。
- `Alt-Shift-Enter` 需要终端支持 kitty 键盘协议。

## 开发

```sh
cargo test
cargo build && python3 tests/e2e.py   # 需要 rex 和 tmux,使用独立的 HOME,不碰现有会话
```
