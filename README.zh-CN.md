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
  <a href="#重放模式性能">性能测试</a>
  ·
  <a href="#运行模式与文档">更多文档</a>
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
c-shell 0.5.0  ·  gcc (GCC) 16.1.1 (默认标准 gnu23)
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

- **由真实编译器给出答案。** 支持 **[FTLC](https://github.com/rysana-os/ftlc)**
  （推荐，检测到时默认优先，单进程极速编译）、LLVM/Apple Clang 和 GNU GCC
  （Windows 上为 WinLibs），语言规则、ABI 行为与诊断完全来自你的真实工具链。
- **有状态的 C 会话。** 声明、语句、函数和类型可供后续输入复用，同时保留真实 C
  作用域规则（局部重声明自动遮蔽、文件作用域原位替换）。
- **丰富的值与类型检查。** 自动打印标量、字符串、数组、结构体和 `u8"..."` 字面量，
  并提供 `%type`、`%bits`/`%Bits`、`%utf8`/`%utf16`/`%utf32`、`%where`、
  `%check`、`%time` 和 `%timeit`。
- **终端、浏览器与批处理输入。** 支持语法高亮、Tab 补全、智能多行续行、`--web`
  本机浏览器终端、`-e` 脚本求值以及管道/重定向批处理。
- **跨平台能力探测。** 在 Linux、macOS 和 Windows 上按 `ftlc` → `clang` →
  `gcc` 顺序自动探测，通过实际编译验证能力而非猜测文件名。

## 安装

构建需要 Rust 工具链；运行时支持以下三个编译器：
**[FTLC](https://github.com/rysana-os/ftlc)（推荐）**、Clang（LLVM 或 Apple
Clang）与 GNU GCC。其他编译器不在当前支持和测试范围内。

> [!TIP]
> **日常交互式使用推荐安装 FTLC。** 默认重放模式下每次求值都会重新编译完整会话，
> FTLC 采用单进程直出机器码的架构，可将交互耗时大约缩短一半；默认即支持
> C23（`gnu23`）并自带运行时与数学库，在 Windows 上也无需额外配置
> MinGW/WinLibs。只要 `ftlc` 位于 `PATH` 中，c-shell 就会默认优先选用，未安装
> 时自动回退到 `clang` 或 `gcc`（`--resident` 常驻模式需要共享库，也会自动回退
> 到 `clang` 或 `gcc`）。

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
c-shell --resident                   # 启用常驻模式（使用 clang/gcc）
c-shell --web                        # 在本机打开浏览器终端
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

## 重放模式性能

默认的**重放模式**在每次输入时都会重新组装并完整编译整个会话。一个常见疑问是：
当用户已经输入了较多语句（例如 200 条）时，编译耗时是否会明显变慢？

在 Linux（`x86_64`，release 模式）下使用内置基准 `benchmark_replay_scaling`
实测（预热后 9 次中位数；历史语句为混合变量声明与算术更新，随后求值 `base + 1`）：

| 已保留历史语句数 | FTLC `0.4.28` 总耗时 (ms) | GCC `16.2.1` 总耗时 (ms) | Clang `23.1.7` 总耗时 (ms) |
|---:|---:|---:|---:|
| 0 | 26.1 | 57.1 | 57.9 |
| 50 | 31.3 | 56.9 | 67.3 |
| 200 | 31.6 | 56.2 | 66.6 |
| 500 | 36.7 | 56.4 | 61.9 |
| 1000 | 36.9 | 61.8 | 62.4 |

- **200 条语句不会带来明显编译延迟。** 每次调用的固定开销（进程启动、预处理十余个
  标准头文件与运行时代码、链接可执行文件）远大于编译几百行普通 C 代码本身的开销；
  即使累积到 1000 条语句，耗时也基本平稳。
- **推荐使用 FTLC：** 单进程直出机器码可将单次交互总耗时控制在约 **30 ms** 左右
  （约为 GCC / Clang 的一半），交互体验接近即时响应。
- **真正可能拖慢重放的不是语句数量，而是重放中的运行时开销：** 如果历史语句包含
  耗时很长的循环或重复 I/O，可改用 `--resident` 模式（配合 Clang 或 GCC）将状态
  保留在常驻进程中。

纯编译耗时拆分、策略缓存优化数据及本地复现命令请参阅 **[PERFORMANCE.md](PERFORMANCE.md)**。

## 运行模式与文档

`c-shell` 默认运行在**重放模式**（`ftlc` → `clang` → `gcc`，支持 `%check`、VLA
与标准输入录制重放）。如需将变量状态保留在常驻进程中，可传入 `--resident` 启用
实验性的**常驻模式（Step-DLL）**——每步编译为共享库动态加载，自动跳过 FTLC 并
使用 Clang 或 GCC（不支持 `%check`、VLA 与非输出副作用）。

| 文档 | 内容 |
| --- | --- |
| **[COMMANDS.zh-CN.md](COMMANDS.zh-CN.md)**（[English](COMMANDS.md)） | 完整 `%` 命令详解、多行续行、重复声明、补全与 `--web` |
| **[PERFORMANCE.md](PERFORMANCE.md)** | FTLC / GCC / Clang 在 0–1000 条语句下的重放性能与策略缓存实测 |
| **[HOW_IT_WORKS.md](HOW_IT_WORKS.md)** | 重放模型、stdin tape、`_Generic` 值打印、诊断映射与能力缓存 |
| **[LIMITATIONS.md](LIMITATIONS.md)** | 安全边界、标准输入范围、值打印与常驻模式限制 |
| **[DESIGN.md](DESIGN.md)** | 架构决策、常驻模式设计与开发注意事项 |

## 开发

克隆仓库后可启用与 CI 一致的提交前检查（`cargo fmt`、`cargo clippy` 与测试）：

```sh
git config core.hooksPath .githooks
```

`rust-toolchain.toml` 固定了 Rust 工具链版本，确保本地与 CI 的 Clippy 一致。界面
翻译位于 `locales/`（编译器诊断与用户程序输出始终原样传递）。

## 许可证

MIT
