# rex-tui

[Rex](https://www.superlogical.com/rex) 的终端客户端。Rex 在 Linux 上只有 server 和命令行,没有界面;
rex-tui 像 `tmux attach` 一样接上去,界面和快捷键照搬
[omarchy-tmux-config](https://github.com/midastruth/omarchy-tmux-config) 与
[tmux-argos](https://github.com/midastruth/tmux-argos)。

![主界面](docs/main.png)
![Agent 选择器](docs/picker.png)
![拉到当前窗口的两个 agent](docs/agents.png)

## 安装

需要 Rex(在 1.0.1 上测试)和一款 Nerd Font。支持 Linux 和 macOS 的 x86_64 和 aarch64。

**Linux:**

```sh
curl -fsSL https://pkgs.superlogical.com/rex/install.sh | sh   # 安装 Rex
curl -fsSL https://github.com/midastruth/rex-tui/releases/latest/download/install.sh | sh
```

**macOS**(Rex 需要 macOS 15 以上):先安装并打开 [Rex for Mac](https://www.superlogical.com/rex/download),它自带 Rex server,再运行:

```sh
curl -fsSL https://github.com/midastruth/rex-tui/releases/latest/download/install.sh | sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zprofile   # 提示不在 PATH 里时才需要
```

`rex` 不在 `PATH` 里也没关系,rex-tui 会用 `/Applications/Rex.app` 或 `~/Applications/Rex.app` 里自带的那个。
还要改两个设置,不然快捷键会失灵:

- `Ctrl-Space` 常被系统用来切换输入法:在“系统设置 → 键盘 → 键盘快捷键 → 输入法”里关掉或改键。
- `Option` 要当 `Alt` 用:Kitty 在 `kitty.conf` 里加 `macos_option_as_alt yes`。

rex-tui 装到 `~/.local/bin`,再运行一次就是升级,删除 `~/.local/bin/rex-tui` 就是卸载。
在 `sh` 前面加 `REX_TUI_VERSION=0.1.0` 可以指定版本,加 `REX_TUI_BIN_DIR=目录` 可以换位置。

从源码安装需要 Rust 1.88 以上:

```sh
cargo install --locked --git https://github.com/midastruth/rex-tui
```

## 使用

```sh
rex-tui                 # 接入第一个会话,没有就新建
rex-tui attach work     # 按名称或 ID 接入
rex-tui new work        # 新建会话
rex-tui keys            # 列出全部快捷键
```

Rex server 没运行时会自动启动。退出客户端不会影响会话里的程序。

### 连接其他机器

和 Rex 客户端一样,直接用 `ssh://` 地址:

```sh
rex-tui ssh://alice@build.example.com            # 可加端口,如 ssh://alice@build:2222
rex-tui attach work ssh://alice@build.example.com
rex hosts add build ssh://alice@build.example.com  # 保存,与其他 Rex 客户端共用
rex-tui -S build
```

在界面里按 `前缀 S` 选择主机。也可以直接输入地址连接,或输入 `build ssh://alice@build.example.com`,
连接的同时保存。连接另一台机器时,当前会话留在屏幕上,连不上也不受影响。

- 对方机器只需要装 Rex,不需要 rex-tui。
- 使用系统的 `ssh`,密钥、agent 和 `~/.ssh/config` 都有效。必须能免密登录,并且已经确认过主机密钥:
  rex-tui 不会弹出密码或确认提示。
- 断线后自动重连,最多尝试 5 分钟。
- 对方是 Linux 时,在那边运行 `rex server install`,否则退出登录后会话可能被系统结束。
- 只支持 `ssh://` 和 `unix://` 地址,不支持 Tailscale 等 `https://` 地址。

## 快捷键

前缀是 `Ctrl-Space`。按下后停顿 0.2 秒,底部会列出接下来能按的键,和 Neovim 的 which-key 一样;
直接按下一个键就不会出现,`Esc` 或点一下鼠标关闭。完整列表按 `前缀 ?`,常用的有:

| 按键 | 作用 |
| --- | --- |
| `前缀 \|` / `前缀 -` / `Alt-Shift-Enter` | 左右 / 上下 / 左右分屏 |
| `前缀 Enter` | 智能分屏:窗格较宽就左右分,较高就上下分,和 Rex Mac 的 `⌘ Enter` 一样 |
| `Ctrl-Alt-方向键`,加 `Shift` | 切换窗格,调整大小 |
| `前缀 x` / `e` / `z` | 关闭窗格 / 关闭其他窗格 / 放大 |
| `前缀 c` / `r`,`Alt-0…9`,`Alt-←→` | 新建 / 重命名 / 切换窗口 |
| `Alt-Shift-←→` | 移动窗口 |
| `前缀 C` / `R` / `X`,`Alt-↑↓` | 新建 / 重命名 / 关闭 / 切换会话 |
| `前缀 空格` | 列出所有主机的会话,选中就切过去 |
| `前缀 S` | 选择或添加 Rex 主机 |
| `前缀 [` | 复制模式(vi 键位,`v` 选择,`y` 复制) |
| `前缀 g` / `v` / `F` / `i` | hunk diff / nvim / fzf 找文件 / Pi 弹窗 |
| `Alt-a` / `Alt-Shift-a`(或 `前缀 a` / `前缀 A`) | Agent 选择器 / 启动 agent |
| `Ctrl-Alt-a`(或 `前缀 Ctrl-a`) | 在工作环境和上一个 agent 之间来回切换 |
| `前缀 m` / `前缀 b` | 移动、重命名或关闭当前 agent / 把它送回原会话 |
| `前缀 M` | 布局模式:连续调整窗格,不用反复按前缀,`Esc` 退出 |
| `Ctrl-Alt-d` | 退出客户端,或关闭弹窗 |

放大窗格时,状态栏的会话名后面会出现 `Z`。
窗口太多放不下时,两侧的 `‹2`、`3›` 是没显示的窗口数,点一下打开窗口列表。

列表里直接输入就能过滤,快捷键列表里按 `/` 搜索。
在会话列表(`前缀 s`)里输入的名字没有匹配的会话时,按回车就用这个名字新建会话,目录和当前窗格相同。

### 布局模式

按 `前缀 M`(大写)进入,状态栏上面一行显示 `LAYOUT` 和可用的键。之后窗格和窗口的键直接按,和前缀后面的键相同:

| 按键 | 作用 |
| --- | --- |
| `hjkl` 或方向键 / `HJKL` | 切换窗格 / 调整大小 |
| `\|` `-`,`\` `_` | 左右、上下分屏,占满整个窗口的分屏 |
| `{` `}` / `z` / `x` / `e` | 交换窗格 / 放大 / 关闭窗格 / 关闭其他窗格 |
| `n` `p` `0…9` `Tab` / `<` `>` / `c` | 切换窗口 / 移动窗口 / 新建窗口 |
| `U` / `?` | 恢复刚刚关闭的 / 列出全部快捷键 |
| `Esc`,再按一次 `M`,或点一下那一行 | 退出 |

其他键不起作用,也不会输入到窗格里。带前缀的键和 `Alt` 组合键照常可用;
用它们打开列表、弹窗、复制模式或重命名时,布局模式自动结束。

### 所有主机的会话

按 `前缀 空格`(先按 `Ctrl-Space`,松开后再按空格),屏幕底部会弹出所有主机的会话,和 cosmos-nvim 里双击空格的 Smart Open 一样,边输入边过滤,
会话名、主机名和目录都能搜。回车切过去,会话在别的主机上时会自动换主机。

- 列出的主机有本机、`rex hosts` 里保存的,和这次运行中连接过的。
- 最近看过的会话排在前面,默认选中上一个,所以按 `前缀 空格` 再按回车就能在两个会话之间来回切换。顺序只在这次运行中有效。
- 连不上的主机写在列表下面,附原因,不影响其他主机。再打开一次列表就会重试。打开列表不会启动没在运行的 Rex server。
- 连接会保留到最后一次打开列表的 10 分钟后,这样再次打开时不用等 SSH。
- 在别的主机的会话上按 `Ctrl-x` 会先确认,因为关闭后不能用 `前缀 U` 恢复。
- `前缀 s` 仍然只列当前主机的会话。

鼠标可以切换窗格和窗口、拖动边框、滚动、选中复制。状态栏左侧点会话名打开会话列表,点用户名打开主机列表,
右键点会话名可以新建、重命名或关闭会话,右侧的图标也能点。在列表里点一下选中并预览,再点一下打开;点列表外面关闭。

### Agent 会话

`Alt-Shift-a` 启动的 agent 跟随当前窗格所在的 repo:每个 repo 有一个 `agent-<repo 名>` 会话,同一个 repo 的 agent 是里面的窗口,
名字是 `pi-1`、`claude-1` 这样。在 repo 的子目录里启动也一样。不在 git 仓库里时,用当前目录的名字。

- 不同位置的同名 repo 会带上上级目录,例如 `agent-other/web`。git worktree 算单独的 repo。
- `Alt-a` 列出所有 agent 和它们的 repo,输入 repo 名可以筛选。浮层里用 `Alt-←→` 切换同一个 repo 的 agent。
- 在 agent 会话里,`前缀 X` 和 `前缀 R` 只关闭或重命名当前 agent,关闭前会先确认,同一窗口里的其他窗格不受影响。
  在会话列表里对有多个窗口的 agent 会话按 `Ctrl-x` 会先确认。
- 旧版本为每个 agent 建了一个会话。rex-tui 启动时会把它们移到所属 repo 的会话里,程序不会中断。
- 会话里最后一个 agent 退出后,会话自动消失。

#### 移动 agent

agent 属于哪个 repo 由启动时的目录决定,显示在哪里由你决定。移动时程序一直在运行,对话、目录和终端历史都不变。

在 `Alt-a` 选择器里,对选中的 agent:

| 按键 | 作用 |
| --- | --- |
| `Alt-←↓↑→` | 拉到当前窗格的左、下、上、右边 |
| `Ctrl-b` | 送回所属 repo 的会话 |
| `Ctrl-o` | 打开菜单:四个方向、当前会话的独立窗口、其他会话或窗口、送回、重命名、关闭 |
| `回车` | 去 agent 所在的位置,在所属会话里的用浮层打开 |
| `Ctrl-x` / `Ctrl-r` | 关闭它 / 关闭所有匹配的空闲 agent |

焦点在 agent 上时(包括浮层里),`前缀 m` 打开同一个菜单,`前缀 b` 直接送回。

- 一个窗口里可以放多个 agent,也可以和 nvim、shell 混排。关闭 agent 不影响旁边的窗格。
- 不在原会话里的 agent,选择器会标出位置,例如 `↗ work:0`。可以按 repo、名字、状态和位置搜索。
- `Ctrl-Alt-a` 回到去 agent 之前的会话、窗口和窗格,放大状态也会恢复。
- 移动失败时 agent 留在原处,布局、焦点和放大状态都会还原,状态栏会说明 agent 在哪里和失败原因,至少显示 3 秒。
- 移动途中断线时 agent 继续运行。重新连接后,rex-tui 会清理移到一半的布局,并说明 agent 现在在哪里;这种情况下放大状态可能不会还原。
- 手动在 shell 里启动的 agent 也能移动,送回时进入它所在 repo 的会话。如果它是会话里唯一的窗格,原处会留下一个 shell。
- 归属记在 Rex 的窗格标签里,例如 `pi-1 @ ~/web`,所以退出或重新连接后都还在,其他 rex-tui 客户端也认得。
- 只能在同一台 Rex server 内移动。

`hunk`、`nvim`、`fzf`、`bat`、`pi`、`xdg-open`、`wl-copy` 需要自行安装,缺少时只影响对应的键。
macOS 上打开目录和复制用系统自带的 `open` 和 `pbcopy`。

`前缀 F` 选中文件后按回车,会在同一个浮层里用 nvim 打开。`前缀 i` 在 `~/workspace/alyn` 启动 Pi,
目录不存在时用当前窗格的目录。用环境变量 `REX_TUI_PI_DIR` 可以换成别的目录(连接其他机器时是那边的目录)。

## 与 tmux 配置的不同

- `前缀 q` 重新加载的是 Rex 的配置。rex-tui 的键位写在 `src/keys.rs`,改完需要重新编译。
- Agent 的键统一到 `a`:`前缀 a` / `Alt-a` 打开选择器,`前缀 A` / `Alt-Shift-a` 启动 agent,不是 tmux 配置里的 `u`、`y` 和 `Ctrl-Alt-u`、`Ctrl-Alt-y`。Pi 弹窗因此从 `前缀 a` 改到 `前缀 i`。
- 找文件是 `前缀 F`,不是 tmux 配置里的 `前缀 V`。选中文件后会打开它,tmux 配置里只是关闭浮层。
- 状态栏多了放大窗格和隐藏窗口的提示。快捷键列表按用途分组,相同作用的键合并成一行。
- Agent 选择器用主题颜色的圆点表示状态,不用 emoji;列表的选中行是灰底,这样能看清状态的颜色。
- 同一个 repo 的 agent 共用一个会话,tmux-argos 是每个 agent 一个会话。
- 按前缀后底部有按键提示,样式照搬 [cosmos-nvim](https://github.com/midastruth/cosmos-nvim) 的 which-key。
  相同作用的键只列一个,`hjkl`、`HJKL` 和数字各占一行。
- agent 可以移到任意窗格、窗口和会话再送回(`前缀 m`、`前缀 b`、`Ctrl-Alt-a`),tmux-argos 没有这个功能。
- 多了布局模式(`前缀 M`)。tmux 里 `前缀 M` 是取消标记窗格,rex-tui 没有标记功能。
- 多了 `前缀 空格`(列出所有主机的会话)、`前缀 U`(恢复刚刚关闭的窗格或窗口)和 `前缀 S`(选择主机)。
- 连接其他机器时,`前缀 o` 不可用,因为本机的文件管理器看不到那边的目录。
- 窗口没有改过名时,标签显示当前目录。
- Agent 状态只来自程序通过 OSC 7501 上报的信息,没有上报的显示 `unknown`。
  tmux-argos 的屏幕内容识别和选择器里的历史会话(`Tab`)没有移植。
- 命令启动后 250 毫秒内就失败时,窗格会留着显示错误,这是 Rex 的默认行为。
- 图片(Kitty 图片协议,如 `kitten icat`、yazi)需要外层终端支持 Unicode 占位符,例如 Kitty 和 Ghostty;
  其他终端里图片区域留空。连接会话之前就已显示的图片不会出现,需要程序重新输出。
- `Alt-Shift-Enter` 需要终端支持 kitty 键盘协议。

## 开发

```sh
cargo test
cargo build && python3 tests/e2e.py   # 加 main、moving、closing 或 failing 只跑一部分。 只在 Linux 上跑,需要 rex 和 tmux(有 sshd 时也测远程),使用独立的 HOME 和 XDG_RUNTIME_DIR,不碰现有会话
```

发布新版本:在 PR 里改 `Cargo.toml` 的版本号(并运行 `cargo build` 更新 `Cargo.lock`),合并到 `main` 后,
GitHub Actions 会自动打标签、构建并发布到 Releases。没改版本号的合并不会发布。
