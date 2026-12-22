# handfree

**一个静态二进制里的编码代理 —— [`FreeHand`](https://github.com/microsoft/FreeHand) 的 Rust 实现。**

[English](README.md) · 简体中文

> **用人不疑，疑人不用。用 "Agent" 不疑，疑 "Agent" 不用。**
>
> *Trust the "agent" you use; do not use the "agent" you doubt.*

handfree 是微软 FreeHand 代理内核的完整 Rust 重写：一个循环，把对话发给模型，执行模型要求的 shell 命令，
再把结果追加回去。没有 Python 运行时，没有 virtualenv，没有需要常驻的服务。一个约 3–6 MB 的可执行文件，
启动只要毫秒，拷到哪里都能跑。

```
  ⢰⠋⢳       handfree v0.3.4
  ⢸ ⡼       Give the model a freehand!
  ⣼⠞⠁       auto/deepseek-v4.1-flash · high
  ⣠⠴⠚⣇⣠⠤⠖⠒⠂    D:\Projects\my-project
```

本项目对齐 FreeHand 0.1.6 及之后至 `e8dfbed` 的修复。核心循环、提供商、会话、浏览器页面与 ACP 已移植；Electron 桌面应用、Copilot 提供商和模型品牌图标仍不在范围内。模型会被告知自己能接收哪些输入；支持时图片原生发送，不支持时保留为本地文件供模型检查。


![handfree 终端界面演示](docs/assets/readme-demo.jpg)

---

## 为什么要有它

FreeHand 的设计确实好：一个很小的内核，把上下文交给模型自己管，只给它一个工具。但它需要 Python 环境才能跑。
在沙箱里、容器里、CI 里、同事的笔记本上，这是拿到第一个 token 之前就要交的税。

handfree 把这份税去掉，设计原样保留：

- **一个二进制，无运行时。** `cargo build --release` 之后拷走即可。Linux 静态 musl 构建约 3 MB。
- **同一批会话。** 它按 FreeHand 的布局读写 —— `prompt.md`、`config.json`、`transcript.json`、
  `log/journal.jsonl`、`.state/meta.json` —— 所以 `freehand` 和 `handfree` 能互相续接彼此的工作。
- **三个界面，一个内核。** 全屏终端、浏览器页面、编辑器用的 ACP，以及给脚本用的无头模式，跑的都是同一个循环。
- **在所运行的平台上就是原生的。** Windows 上默认说 PowerShell，用 job object 杀进程树，能读剪贴板图片，
  会把控制台代码页设成 UTF-8 —— 不需要 Git Bash。

---

## 安装

一行命令，不需要管理员权限，PATH 帮你配好：

```bash
# Linux 与 macOS
curl -fsSL https://raw.githubusercontent.com/zcg/handfree/main/scripts/install.sh | sh
```

```powershell
# Windows（PowerShell）
irm https://raw.githubusercontent.com/zcg/handfree/main/scripts/install.ps1 | iex
```

之后**开一个新终端**，`handfree` 就在 PATH 上了。脚本自己识别系统与架构（x64 或 arm64），挑对应压缩包，
用发布的 `SHA256SUMS` 校验 SHA-256，然后**优先装进一个已经在 PATH 里、且可写的目录**：
Linux/macOS 上依次看 `~/.local/bin`、`~/bin`、`/usr/local/bin`、`/opt/homebrew/bin`；
Windows 上依次看 `~/.local/bin`、`~/bin`、Rust 自己的 `$CARGO_HOME/bin`（未设置时是 `~/.cargo/bin`）。
两边都把 Rust 的目录放在最后，而且只在真的装了工具链时才用。都不满足时才装到用户目录 ——
`~/.local/bin`，或 `%LOCALAPPDATA%\handfree\bin` —— 并在 shell 配置或用户 PATH 里用一个带标记的区块加进去，
重复运行不会写重复。

两个脚本都**安装最新版本**，走 `releases/latest/download`，不需要选版本，也没有需要手动跟进的东西。

| 变量 | 作用 |
|---|---|
| `HANDFREE_PREFIX=…` | 装到别处，二进制落在 `<prefix>/bin` |
| `HANDFREE_REPO=…` | 从自己的 fork 装 |
| `HANDFREE_NO_PATH=1` | 不动你的 shell 配置或用户 PATH |
| `HANDFREE_DRY_RUN=1` | 只打印选中的平台、目录与资产，然后退出 |

预编译包，每个平台一个：

| 平台 | 文件 |
|---|---|
| Linux x64 | `handfree-linux-x64.tar.gz` |
| Linux arm64 | `handfree-linux-arm64.tar.gz` |
| macOS Apple silicon | `handfree-macos-arm64.tar.gz` |
| Windows x64 | `handfree-windows-x64.zip` |
| Windows arm64 | `handfree-windows-arm64.zip` |

每个压缩包都是 `cargo build --release` 的产物，每个 Release 旁边都带一个 `SHA256SUMS`。Intel Mac 不提供预编译包，
用下面的源码构建。

### 从源码

```bash
cargo install --path .                 # 装到 ~/.cargo/bin
cargo build --release                  # 或者自己编译后拷 target/release/handfree
cargo zigbuild --release --target x86_64-unknown-linux-musl   # 静态链接，不依赖 OpenSSL
```

## 头五分钟

```bash
handfree                      # 在终端里开一个交互会话
handfree "看看这个仓库"        # 同上，把任务作为第一条消息
handfree -p "跑一下测试"       # 无头：过程走 stderr，最终回复走 stdout
handfree web                  # 浏览器界面，只监听本机，URL 里带一次性 token
handfree acp                  # stdio 上的 ACP v1，给编辑器用
handfree runtime              # 容器模式：跑 $FREEHAND_SESSION 里布置好的会话
```

然后：

```
handfree login deepseek       # 也可以 openai、anthropic、openrouter、gemini、kimi、qwen、zai、xai、groq、mistral…
handfree status               # 谁登录了、有哪些 key、新会话用什么
handfree models               # 服务端列出哪些模型，含上下文窗口
handfree doctor               # 离线环境与安全自检
```

不止内置服务，任何兼容端点都能用：

```bash
handfree -p "任务" \
  --provider openai-responses \
  --api-base http://127.0.0.1:8080/v1 \
  --model my-model
```

`--provider` 只接受 `openai-responses`、`anthropic`、`openai-chat`；本机或局域网端点可以完全不要 key。
也可以把它存成一条连接 —— 写进 `~/.handfree/config.json`，或者在界面里用 `/provider` 与「设置 → 连接」——
两个界面看到的是同一份配置。

---

## 你能得到什么

### 终端

全屏会话：回复边流边渲染成 Markdown，代码、表格、列表都是排好版给你看的。模型干活时活动行显示它在跑什么。

| 按键 | 作用 |
|---|---|
| `Esc` | 立刻停掉这一轮 —— 界面绝不等网络 |
| `Ctrl-C` | 清空输入框；连按两次退出 |
| `Ctrl-V` | 粘贴剪贴板里的图片，或拖进来的文件 |
| `Shift-Enter` | 输入框里换行；`↑` `↓` 在输入框的各行间移动，保持列位置 |
| `Ctrl-R` | 历史搜索；`Ctrl-P` `Ctrl-N` 和输入框上的滚轮翻历史 |
| `Ctrl-L` | 重画；日志上的滚轮滚日志，滚动条可以拖 |
| `/` | 命令：`/model`、`/provider`、`/effort`、`/theme`、`/resume`、`/fork`、`/export`、`/copy`、`/context`、`/login`、`/logout`、`/mcp`、`/skills`、`/init`、`/review` |
| `@` | 从项目里补全文件，走 `git ls-files` |
| `!` `!!` | 自己跑一条 shell 命令，不经过模型 |
| `Esc` `Esc` | 先停，再清空输入框（输入为空时把上一条消息放回） |
| `Ctrl-D` | 直接退出 |

### Skills

Skills 来自项目（`.freehand/skills`、`.agents/skills`、`.claude/skills`、`.codex/skills`，当前目录和仓库根都看）、
FreeHand home，以及全局目录（`~/.agents`、`~/.claude`、`~/.codex`）；`extra_skill_roots` 可以再加。同名只出现一次，
项目的副本优先。`handfree skills` 列出全部，`--all` 显示被项目遮蔽的副本，`--roots` 显示查找顺序。

模型干活时你打的字，会在它的下一步交付；如果服务实现了 `response.steer`，还会直接并入正在生成的那条回复。

### 浏览器页面

```bash
handfree web --port 9000
```

它打印一个带一次性 token 的地址；页面只绑回环，并对每个请求校验 token、`Host` 和 `Origin`。里面有会话与
事件流、文件预览、工作台（文件、Git、终端、设置、连接、技能、限额），以及每轮文件快照的撤销、回滚与回溯。

### 无头模式

```bash
handfree -p "任务" --json     # 每行一个 JSON 事件，最后一行是结果
handfree -c -p "接着来"       # 续接本目录最近一次会话
handfree resume              # 本目录的会话：时间、轮数、在做什么；--all 看全部目录
handfree --resume ID -p "…"   # 按 ID 前缀；加 --fork 在副本里继续
handfree -p - < task.md       # 任务从 stdin 读
```

退出码、stdout 和 JSON 事件流与 FreeHand 的形状一致 —— 这正是差分测试能成立的原因。

### 编辑器

`handfree acp` 在 stdio 上讲 ACP v1：会话创建与加载、提示词在独立线程运行并以 `session/update` 回流、
图片与取消、以及编辑器交给会话的 MCP 服务器。

---

## Windows，不需要 POSIX shell

Windows 是一等目标，不是兼容层。

- **shell 可配置，默认 PowerShell。** `~/.handfree/config.json` 里的 `"shell": "pwsh"` 可选
  `pwsh`、`powershell`、`bash`、`cmd`；系统提示词、工具描述、环境块全都跟着它走 —— 配 pwsh 就告诉模型写 PowerShell。
- **进程树真的会死。** 每条命令加入一个 kill-on-close 的 job object，取消一轮会连孙进程一起带走 ——
  不用 `taskkill`，不留孤儿服务。
- **文件保持私有。** 会话与凭据文件带「仅当前用户」的 ACL，超过 `MAX_PATH` 的路径也一样。
- **控制台行为正确。** UTF-8 代码页、括号粘贴，以及进入时关掉的 Kitty 粘贴事件模式 ——
  这样终端永远没法把自己的协议打进你的输入行。

## 与 FreeHand 兼容

handfree 把会话放在 FreeHand 放的地方 —— `$FREEHAND_HOME/sessions/`，默认 `~/.freehand` —— 文件写法也一致：
`prompt.md`、`config.json`、`transcript.json`、`log/journal.jsonl`、`.state/meta.json`，以及旁边的调用轨迹。
`freehand` 和 `handfree` 能互相续接彼此的会话，FreeHand 的轨迹读取器也仍然能重建 handfree 记录的每一次请求。
**不搬家、不迁移**：共用同一个家，本身就是兼容性。

- 同一套 `config.json` 键、连接配置、可信目录、hooks、skills 与 MCP 服务器列表；
- 同一个 `auth.json`，ChatGPT 登录由先发现到期的那一个刷新；
- 两边都说 ACP v1，谁都可以作为编辑器运行的代理；
- FreeHand 的系统提示词，只加了一句：工具在各平台都叫 `bash`，提示词写明命令实际跑在哪个 shell 里，
  模型据此写 PowerShell、bash 或 `cmd` 的语法。

`FREEHAND_HOME` 设置时优先；`HANDFREE_HOME` 是给「想把两者分开」的机器的别名。两个都没设时，两边都用
`~/.freehand`。

---

## 它是怎么搭的

| 层 | 位置 | 职责 |
|---|---|---|
| 循环 | `src/agent/` | 回合循环、停止条件、重试与退避、HTTP 400 的修复、笔记、日志、调用轨迹、会话锁 |
| 模型接入 | `src/providers/` | OpenAI Responses（HTTP+SSE 与可 steer 的 WebSocket 模式）、Anthropic Messages、OpenAI 兼容 Chat Completions，以及它们之间的转写转换 |
| 磁盘格式 | `src/session.rs`、`settings.rs`、`home.rs`、`calltrace.rs` | 逐字节对得上 FreeHand |
| 终端 | `src/tui/` | crossterm 界面：Markdown、补全、选择器、图片、滚动回溯 |
| 浏览器 | `src/server.rs`、`control.rs`、`workbench.rs`、`web/` | 手写 HTTP/1.1 服务（仅回环）、JSON API 与页面 |
| 编辑器 | `src/acp.rs`、`acp_mcp.rs` | stdio 上的 ACP v1 |
| 平台层 | `src/platform/` | 文件、管道、进程树、控制台、剪贴板、ACL、时间 —— Windows 用 `windows-sys`，其他用 `libc` |
| 周边 | `snapshots.rs`、`gitflow.rs`、`terminals.rs`、`mcp.rs`、`compaction.rs`、`hooks.rs`、`pricing.rs`、`export.rs` | 每轮快照、工作台、MCP、上下文压缩、钩子、价格、导出 |

三种协议，没有 SDK：每个请求都由 HTTP 与 SSE 手工拼出，形状与 FreeHand 发出的一致 ——
所以差分测试能逐请求比对。

## 如何验证它对得上 FreeHand

```bash
cargo test                                    # 单元测试，加上假的 MCP / auth / 模型服务与金标准输出
cargo zigbuild --target x86_64-unknown-linux-gnu --tests   # 在 Windows 上也能对 Unix 半边做类型检查
python3 tests/differential/diff.py --freehand PATH/TO/FreeHand --python PATH/TO/venv/bin/python \
                                   --handfree target/debug/handfree
```

`diff.py` 让两个实现跑同一套脚本化模型 API（FreeHand 自己的假服务），逐个比较请求、转写、`meta.json`、
日志、退出码、stdout 与 `--json` 事件；再把会话在两者之间来回续接，并用 FreeHand 的读取器校验 handfree
记录的调用轨迹。

差分测试驱动的是无头循环。终端、页面与 ACP 代理不在其中，它们与无头共享的部分（会话、MCP、认证、终端、
用户命令、设置）由单元测试覆盖。

## 没有移植的部分

- 页面里的模型品牌图标；`/api/model-icons` 一律不返回。
- Electron 桌面版（`desktop/`），以及 FreeHand 的 `integrations/harbor.py` 基准适配器。
- Copilot provider：它是围绕私有 SDK 的厂商桥，上面三种协议已经覆盖了人们真正会指向的服务。
- 文件撤销与回滚是页面的能力；终端里 `Esc Esc` 清空输入框，输入为空时把上一条消息放回。

`PORTING.tsv` 列出 FreeHand 每个模块的状态与缺口。

## 许可与致谢

MIT，见 `LICENSE`；`NOTICE` 记录了从 FreeHand 派生而来的部分，`LICENSE-FreeHand` 保留了原始 MIT 文本。

handfree 是对 **[FreeHand](https://github.com/microsoft/FreeHand)** 的独立重写实现，原项目由
**微软公司（Microsoft Corporation）** 及其作者完成。设计 —— 一个循环、一个工具、上下文归模型自己管 ——
是他们的；`src/prompt.md`、磁盘上的会话格式、`tests/golden/` 下的金标准输出与价格表同样来自他们，
其 MIT 许可证原样保留在 `LICENSE-FreeHand`。**感谢他们公开了一个小到能读懂、又好到让人想用另一种语言重写一遍的内核。**

Rust 实现、终端界面、浏览器页面、Windows 平台层与差分测试，是本项目自己的工作。
