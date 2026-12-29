<h1 align="center">c-shell</h1>

<p align="center">
  <a href="README.md">English</a>
  ·
  简体中文
</p>

<p align="center">
  <strong>由真实编译器驱动的 C 语言交互式 Shell。</strong>
  <br>
  无需临时编写 <code>main</code>，即可探索 C 语法、类型、诊断与具体实现行为。
</p>

<p align="center">
  <a href="https://crates.io/crates/c-shell"><img alt="crates.io 版本" src="https://img.shields.io/crates/v/c-shell?style=flat-square&logo=rust&label=crates.io"></a>
  <a href="https://github.com/ChenZhongPu/C-Shell/actions/workflows/ci.yml"><img alt="CI 状态" src="https://img.shields.io/github/actions/workflow/status/ChenZhongPu/C-Shell/ci.yml?branch=main&style=flat-square&logo=githubactions&logoColor=white&label=CI"></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust 1.96 或更高版本" src="https://img.shields.io/badge/Rust-1.96%2B-000000?style=flat-square&logo=rust"></a>
  <a href="https://github.com/ChenZhongPu/C-Shell/releases"><img alt="Linux、macOS 和 Windows" src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-4C566A?style=flat-square"></a>
  <a href="LICENSE"><img alt="MIT 许可证" src="https://img.shields.io/badge/license-MIT-2F80ED?style=flat-square"></a>
</p>

<p align="center">
  <a href="#快速体验">快速体验</a>
  ·
  <a href="#安装">安装</a>
  ·
  <a href="#使用方式与命令">使用方式</a>
  ·
  <a href="examples/notebook-tour.ipynb">Notebook 示例</a>
  ·
  <a href="PERFORMANCE.md">性能测试</a>
  ·
  <a href="#架构与运行模式">架构与文档</a>
</p>

<p align="center">
  <img src="demo.gif" alt="c-shell 交互式会话演示" width="900">
</p>

> [!WARNING]
> 本项目是 C 编程语言的 REPL，与 Unix Shell
> [C shell（`csh`）](https://en.wikipedia.org/wiki/C_shell)无关。

## 快速体验

启动 `c-shell --lang zh`，然后直接在提示符中输入 C 代码：

```text
c-shell 0.7.0  ·  gcc (GCC) 16.1.1 (默认标准 gnu23)
In [1]: int x = 41;
In [2]: x + 1
Out[2]: 42
In [3]: 3 / 2
Out[3]: 1
In [4]: 3.0 / 2
Out[4]: 1.5
In [5]: -1 > 0u
<input>:1:4: warning: comparison of integer expressions of different signedness
    1 | -1 > 0u
      |    ^
Out[5]: 1
```

## 主要特点

- **双后端架构，真实工具链驱动。** 默认**重放模式（Replay）**支持
  **[FTLC](https://github.com/rysana-os/ftlc)**（推荐）、LLVM/Apple Clang 和
  GNU GCC（Windows 上为 WinLibs）；可选的 `--resident` **增量常驻模式（Persistent
  state）**直接基于 LLVM `clang-repl` 实现毫秒级增量 JIT 求值——语言规则、ABI
  与诊断始终来自真实编译器。
- **有状态的 C 会话。** 声明、语句、函数和类型可供后续输入复用，同时保留真实 C
  作用域规则（局部重声明自动遮蔽、文件作用域原位替换）。
- **丰富的值与类型检查。** 自动打印标量、字符串、数组、结构体和 `u8"..."` 字面量，
  并提供 `%type`、`%bits`/`%Bits`、`%utf8`/`%utf16`/`%utf32`、`%where`、
  `%check`、`%time` 和 `%timeit`。
- **终端、浏览器工作台（含 C Notebook）与批处理。** 支持语法高亮、Tab
  补全、智能多行续行、`--web` 本机浏览器工作台（内置 PTY 终端与兼容 Jupyter
  `.ipynb` 的 C Notebook，集成 CodeMirror 6、文件树、检查点、`.c` 导出与
  Light/Dark/System 主题，可直接预览
  **[examples/notebook-tour.ipynb](examples/notebook-tour.ipynb)**）、`-e`
  脚本求值以及管道/重定向批处理。
- **跨平台能力探测。** 在 Linux、macOS 和 Windows 上按 `ftlc` → `clang` →
  `gcc` 顺序自动探测，通过实际编译验证能力而非猜测文件名。

## 安装

构建需要 Rust 工具链；运行时支持以下三个编译器：
**[FTLC](https://github.com/rysana-os/ftlc)（推荐）**、Clang（LLVM 或 Apple
Clang）与 GNU GCC。其他编译器不在当前支持和测试范围内。

> [!TIP]
> **如何选择后端？**
> - **默认重放模式（完整功能）——推荐 FTLC**：支持 `%check`、VLA、`scanf`
>   标准输入录制重放与文件/进程 I/O；FTLC 单进程直出机器码可将重放耗时缩减约
>   一半（~30 ms vs GCC/Clang ~60 ms），默认支持 C23（`gnu23`）并自带运行时与
>   数学库（Windows 免配置 MinGW）。只要 `ftlc` 在 `PATH` 中就会默认优先选用，
>   否则自动回退到 `clang` 或 `gcc`。
> - **最低延迟与持久化状态——使用 `--resident`（`clang-repl`）**：单步增量
>   耗时仅 **~3 ms**（比 FTLC 重放快约 10 倍）且无需重跑历史耗时循环；代价是
>   必须安装 LLVM `clang-repl`（不回退），且不支持 `%check`、VLA 与非输出 I/O。

### 1. 安装 C 编译器

**推荐 — FTLC**（Linux、Apple Silicon macOS、Windows x64）：

```sh
# Linux / macOS
curl -fsSL https://ftlc.sh | bash
export PATH="$HOME/.ftlc/bin:$PATH"   # 建议写入 ~/.bashrc 或 ~/.zshrc
```

```powershell
# Windows (PowerShell) —— 安装到 %LOCALAPPDATA%\ftlc\bin 并自动加入 PATH
irm https://ftlc.sh/install.ps1 | iex
```

**回退选项 — Clang 或 GCC：**
- **Linux / macOS**：通过系统包管理器或 Xcode Command Line Tools 安装 `clang`
  或 `gcc`。
- **Windows**：安装 WinLibs GCC（或其他 MinGW-w64 GCC/Clang），并将其 `bin`
  目录加入 `PATH`；不支持 MSVC（`cl.exe`）与 `clang-cl`。

**可选 — LLVM `clang-repl`（仅 `--resident` 常驻模式需要）：**
- **Linux**：安装 `clang` / `clang-tools`（LLVM 18+ 内含 `clang-repl`）。
- **macOS**：`brew install llvm`（Xcode Command Line Tools 不含 `clang-repl`，
  安装后将 Homebrew LLVM 的 `bin` 加入 `PATH` 或使用 `--cc <路径>`）。
- **Windows**：推荐通过 MSYS2 CLANG64 安装 `mingw-w64-clang-x86_64-clang`（自带
  `clang-repl.exe` 与 C 标准库头文件）并将 `C:\msys64\clang64\bin` 加入
  `PATH`；或安装官方 LLVM 并配合 Visual Studio Build Tools / Windows SDK
  使用（`llvm-mingw` 不包含 `clang-repl.exe`）。

### 2. 安装 c-shell

```sh
cargo install c-shell          # 从 crates.io 安装
# 或从本地源码目录安装：
cargo install --path .
```

### 启动与编译器选择

使用 `--cc` 时只尝试指定的编译器；否则先检查 `$CC`，再按跨平台顺序尝试 `PATH`
中的 **`ftlc` → `clang` → `gcc`**（Windows 同时尝试 `.exe` 后缀）。`--cc` 与
`$CC` 必须是单个可执行文件名或路径，不能包含参数。

```sh
c-shell                              # 自动检测：ftlc（默认）→ clang → gcc
c-shell --cc clang --std c23         # 指定编译器与语言标准
c-shell --timeout 30                 # 每次编译或运行的最长秒数
c-shell --lang zh                    # 强制中文界面（en 为英文）
c-shell --resident                   # 启用基于 clang-repl 的常驻模式（无回退）
c-shell --web                        # 打开本机浏览器终端与 C Notebook（有 clang-repl 时自动优先使用）
c-shell --web --no-open              # 只显示本机网址，不自动打开
c-shell -e 'sizeof(long)'            # 求值后退出（裸值输出到 stdout）
c-shell < demo.csh                   # 从标准输入批量运行
```

## 使用方式与命令

| 输入 | 行为 |
| --- | --- |
| `x + 1` | 求值并显示为 `Out[n]` |
| `x + 1;` | 末尾带 `;`，静默执行 |
| `int x = 41;` | 声明变量，后续输入可见 |
| `int f(int a) { ... }` | 定义函数，并自动放到文件作用域 |
| `int main() { ... }` | 拒绝并给出提示（`main` 由 c-shell 提供） |
| `#include <time.h>` | 自动放到文件作用域 |

常用标准库头文件（`stdio`、`stdlib`、`string`、`math`、`stdbool`、`stdint`、
`inttypes`、`stddef`、`limits`、`float`、`ctype`、`stdarg`、`time`、`wchar`，
以及可用时的 `<uchar.h>`）会自动预包含。

### Magic 命令速览

| 命令 | 说明 |
| --- | --- |
| `%help [--verbose]` | 显示命令列表（`--verbose` 附带使用说明） |
| `%quit` / `%exit` / `%clear` / `%reset` | 退出、清屏或重置会话 |
| `%src [--raw]` / `%header` / `%edit [n]` | 查看生成源码、预包含头文件或重新编辑 `In[n]` |
| `%type <表达式>` | 使用 `_Generic` 查询表达式类型（不求值） |
| `%bits <表达式>` / `%Bits <表达式>` | 查看标量对象表示与 IEEE-754 浮点字段 |
| `%utf8` / `%utf16` / `%utf32 [-n N] <表达式>` | 严格解码 Unicode 代码单元 |
| `%where <标识符>` | 查询 ISO C89–C23 标准头文件与可用版本 |
| `%check [--address \| --undefined] <代码>` | 在重放模式下运行 ASan/UBSan 检查（FTLC 支持 UBSan） |
| `%time <代码>` / `%timeit <代码>` | 单次计时或自动选择循环次数的基准测试 |
| `%cc [路径]` / `%std [标准 \| default]` | 查看或切换编译器与 C 语言标准 |

各命令完整示例、多行续行规则、重复声明遮蔽/替换、Tab 补全以及 `--web` 浏览器终端
详情请参阅 **[COMMANDS.zh-CN.md](COMMANDS.zh-CN.md)**。

## 架构与运行模式

<p align="center">
  <img src="c-shell.svg" alt="c-shell 架构图：编译器重放后端（GCC/Clang/FTLC）与增量常驻后端（Clang-Repl）" width="460">
</p>

`c-shell` 使用统一的交互前端（语法高亮、自动括号对齐、补全、历史与 `%type` /
`%bits` / `%utf8` / `%where`），底层提供两种后端模式：

| 模式 | 参数 | 后端 | 特点 |
| --- | --- | --- | --- |
| **重放模式（Replay，默认）** | *（无）* | `ftlc` → `clang` → `gcc` | 每步完整重编译；支持 `%check`、VLA 与标准输入录制重放 |
| **增量常驻模式（Persistent state）** | `--resident` | LLVM `clang-repl`（不回退） | 一次加载标准头（首步冷启动 ~33 ms），后续增量 JIT 约 ~3 ms 同进程保活；缺失 `clang-repl` 时直接报错不回退（不支持 `%check`、VLA 与非输出副作用） |

### 相关文档

| 文档 | 内容 |
| --- | --- |
| **[examples/notebook-tour.ipynb](examples/notebook-tour.ipynb)** | 带真实运行输出的 C Notebook 演示，展示表达式、结构体/指针、`%type`、`%bits`、`%utf8`、`%where`、`%timeit` 与 `%src`（可在 GitHub 直接预览或在 `c-shell --web` 中打开运行） |
| **[COMMANDS.zh-CN.md](COMMANDS.zh-CN.md)**（[English](COMMANDS.md)） | 完整 `%` 命令详解、多行续行、重复声明、补全与 `--web` |
| **[PERFORMANCE.md](PERFORMANCE.md)** | 重放（FTLC/GCC/Clang）与 `--resident`（`clang-repl`）在 0–1000 条语句下的性能对比、冷启动、重计算循环与策略缓存实测 |
| **[HOW_IT_WORKS.md](HOW_IT_WORKS.md)** | 重放模型、`clang-repl` 增量常驻后端、stdin tape、`_Generic` 值打印与缓存 |
| **[LIMITATIONS.md](LIMITATIONS.md)** | 安全边界、标准输入范围、值打印与常驻模式限制 |
| **[DESIGN.md](DESIGN.md)** | 架构决策、`clang-repl` 常驻设计与开发注意事项 |

## 开发

克隆仓库后可启用与 CI 一致的提交前检查（`cargo fmt`、`cargo clippy` 与测试）：

```sh
git config core.hooksPath .githooks
```

`rust-toolchain.toml` 固定了 Rust 工具链版本，确保本地与 CI 的 Clippy 一致。界面
翻译位于 `locales/`（编译器诊断与用户程序输出始终原样传递）。

## 许可证

MIT
