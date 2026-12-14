<div align="center">

<img src="../resources/logo.svg" width="112" height="112" alt="Argus 标志">

# Argus for Mac

**任务管理器 [Argus](https://github.com/Ray-lea/Argus) 的 macOS 移植版**

[![平台](https://img.shields.io/badge/%E5%B9%B3%E5%8F%B0-macOS%2013%2B%20(Apple%20%E8%8A%AF%E7%89%87)-1f2937)](#系统要求)
[![上游版本](https://img.shields.io/badge/%E5%9F%BA%E4%BA%8E%E4%B8%8A%E6%B8%B8-0.8.0%20%E4%B9%8B%E5%90%8E%E7%9A%84%E5%BC%80%E5%8F%91%E7%89%88-2f80ed)](#与上游的关系)
[![许可证](https://img.shields.io/badge/%E8%AE%B8%E5%8F%AF%E8%AF%81-AGPL--3.0--or--later-A42E2B?logo=gnu&logoColor=white)](../LICENSE)

[功能](#功能) · [下载与安装](#下载与安装) · [从源码构建](#从源码构建) · [与 Windows 版的差别](#与-windows-版的差别) · [与上游的关系](#与上游的关系) · [English](#english)

</div>

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../docs/images/macos/processes-dark.png">
  <img src="../docs/images/macos/processes-light.png" alt="进程页按应用列出 CPU、内存、磁盘、GPU、网络与功耗。Safari 展开后，列出为它工作的网页、GPU 与网络进程。">
</picture>

<br>

Argus 采用 Rust 编写，界面基于 GPUI Kit。Mac 版沿用原版的界面、历史记录与规则，采集部分改用 macOS 自身的接口，控件按 macOS 的样式绘制。

> [!NOTE]
> 本仓库由社区维护，不是 Argus 的官方版本，目前提供预发布版。

## 功能

- **进程**：按应用、进程树或列表查看全部账户的进程。应用的辅助进程与系统代它运行的服务归入同一行，占用按整个应用合计。
- **功耗**：每个进程的功率以瓦显示，处理器部分由系统按进程计量。
- **性能**：CPU 每核心的利用率与频率、温度、功耗，内存占用与内存压力，以及磁盘、网络、GPU 与神经网络引擎。
- **硬盘健康**：NVMe 硬盘的温度、剩余寿命、读写总量与全部 SMART 属性。
- **电池**：电量、充放电功率、剩余时间、健康度与循环次数。
- **连接**：全部账户的 TCP 与 UDP 连接，可按端口、地址或进程查找，也可按应用归组。
- **文件占用**：将文件或文件夹拖到窗口上，查找正在使用它的进程。
- **进程检查**：列出一个进程打开的文件与连接、映射到内存的文件，以及全部线程。
- **历史记录**：保存资源占用，可回看任一时刻最忙的进程，也可持续观察指定的程序。
- **规则与效率模式**：程序启动时自动设置优先级，或切换到低频、低优先级的后台运行方式。
- **服务与启动项**：查看 launchd 任务并更改当前用户的任务，管理登录时启动的项目。
- **桌面监控**：以小窗显示所选读数，可选列表、曲线、仪表或横条样式；拖动即可移动，指针停留时显示设备详情。
- **菜单栏与快捷键**：图标实时显示 CPU 占用，右键点按可暂停刷新、运行新任务或退出，关闭窗口后可在后台继续记录；在任意程序中按 <kbd>⌃</kbd>+<kbd>⌥</kbd>+<kbd>Esc</kbd> 显示或隐藏窗口，组合键可更改。
- **AI 访问**：开启后，本机的 AI 客户端可通过 MCP 只读查询进程、性能、历史记录、服务与启动项，默认关闭。

Argus 以当前用户的权限运行，不安装以 root 运行的组件，不含使用遥测。界面支持 14 种语言，并跟随系统的浅色与深色外观。

<table>
<tr>
<td width="50%"><picture><source media="(prefers-color-scheme: dark)" srcset="../docs/images/macos/performance-dark.png"><img src="../docs/images/macos/performance-light.png" alt="性能页显示 CPU 最近一分钟的利用率曲线，以及各类核心的频率、温度与功耗"></picture></td>
<td width="50%"><picture><source media="(prefers-color-scheme: dark)" srcset="../docs/images/macos/disk-dark.png"><img src="../docs/images/macos/disk-light.png" alt="磁盘详情页显示健康状况、温度、剩余寿命、读写总量与 SMART 属性"></picture></td>
</tr>
<tr>
<td width="50%"><picture><source media="(prefers-color-scheme: dark)" srcset="../docs/images/macos/connections-dark.png"><img src="../docs/images/macos/connections-light.png" alt="连接页列出各进程的协议、本地与远程地址、端口和状态"></picture></td>
<td width="50%" valign="top"><br>图中的进程、数值与地址均为示例数据。</td>
</tr>
</table>

## 系统要求

- macOS 13 或更高版本
- Apple 芯片

## 下载与安装

1. 在[发布页](https://github.com/omsd512-W/Argus-macos/releases)下载 `Argus_<版本>_macos-arm64.zip` 并解压。
2. 将 `Argus.app` 移到“应用程序”文件夹，再从那里打开。
3. 安装包未经 Apple 公证，首次打开会被 macOS 拦截。打开**系统设置 → 隐私与安全性**，在“安全性”一栏点按**仍要打开**并确认，之后可直接打开。

Argus 每天检查一次正式版，在后台下载并校验签名，确认后才会安装。预发布版之间不自动更新，正式版发布后会更新到正式版。检查更新可在**设置 → 更新**中关闭。

目前只在 macOS 27 的 M5 Max 与 M4 上测试过，没有在 MacBook 上测试。

## 从源码构建

构建前需准备以下环境：

- Xcode 命令行工具，可用 `xcode-select --install` 安装，不需要完整的 Xcode
- [Rust](https://rustup.rs/) 1.100.0 或更高版本
- Node.js 24.22.3 及以上的 24.x 版本，或 26.13.1 及以上的 26.x 版本

```sh
git clone https://github.com/omsd512-W/Argus-macos.git
cd Argus-macos
node scripts/bundle-macos.mjs
open target/release/bundle/Argus.app
```

首次构建需下载依赖，耗时几分钟。完成后，可将 `target/release/bundle/Argus.app` 移到“应用程序”文件夹。

构建结果为临时签名，经网络传给其他电脑后，首次打开同样会被 macOS 拦截。拥有开发者证书时，可用 `--identity` 指定签名身份。

## 与 Windows 版的差别

| 项目 | Mac 版的情况 |
| --- | --- |
| 其他账户的进程 | 有 CPU、内存与网络读数；磁盘读写与功耗显示为未知，系统只向当前用户提供 |
| 硬盘健康 | 仅支持 NVMe 硬盘，系统没有为 USB 硬盘提供读取接口 |
| 系统服务 | 可以查看；更改需要 root 权限，Argus 会提示拒绝访问 |
| 进程优先级 | 只能降低，提高需要 root 权限；降低后须重新启动程序才能恢复 |
| 文件占用、进程检查 | 只能读取当前账户的进程，系统不向其他程序提供其余账户打开的文件 |
| 创建内存转储 | 不提供，系统限制读取其他程序的内存 |
| 断开连接、I/O 优先级、拾取窗口定位进程 | 系统没有对等的接口 |
| 任务栏监控、托盘图标样式 | macOS 没有任务栏；菜单栏图标只显示 CPU 占用 |
| 应用内更新 | 只更新到正式版，没有测试版通道，也不发送系统通知 |

采集方式、统计口径与限制的依据见[架构文档的“macOS 移植”](../docs/architecture/macos.md)。

## 快捷键

| 操作 | 按键 |
| --- | --- |
| 显示或隐藏 Argus | <kbd>⌃</kbd>+<kbd>⌥</kbd>+<kbd>Esc</kbd>（在其他程序中也可用，可更改） |
| 切换页面 | <kbd>⌘</kbd>+<kbd>1</kbd> … <kbd>⌘</kbd>+<kbd>9</kbd> |
| 下一个 / 上一个页面 | <kbd>Ctrl</kbd>+<kbd>Tab</kbd> / <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Tab</kbd> |
| 搜索 | <kbd>⌘</kbd>+<kbd>F</kbd> |
| 运行新任务 | <kbd>⌘</kbd>+<kbd>N</kbd> |
| 临时暂停刷新 | 按住 <kbd>⌘</kbd>，松开后恢复（进程页、性能页） |
| 结束进程 | <kbd>⌥</kbd>+<kbd>E</kbd> 或 <kbd>⌘</kbd>+<kbd>⌫</kbd> |

完整按键列表见**设置 → 快捷键 → 查看快捷键**。

## 与上游的关系

本仓库是 [Ray-lea/Argus](https://github.com/Ray-lea/Argus) 的分支，自 2026 年 12 月起修改。分叉点为上游 2026 年 12 月 11 日的提交 [`acddf326`](https://github.com/Ray-lea/Argus/commit/acddf326)，包含 0.8.0 发布之后的 122 个提交，因此已有部分尚未随正式版发布的改动。Mac 版的版本号自行编排，预发布版写作 `0.8.8-mac.1`。上游发布正式版后，再将其合并到本仓库。

- Windows 版请前往[上游仓库](https://github.com/Ray-lea/Argus)或[官网](https://argustask.com/)下载，其介绍见[上游的 README](../README.md)。
- Mac 版的问题请提交到[本仓库的 Issues](https://github.com/omsd512-W/Argus-macos/issues/new?template=01-macos.yml)，不要提交到上游仓库。
- 仓库中的使用指南与官网文档以 Windows 版为准，Mac 版的差别以本页和架构文档为准。

## 致谢

- [Ray-lea](https://github.com/Ray-lea) 与 [Argus 的全部贡献者](https://github.com/Ray-lea/Argus/graphs/contributors)
- [EveSunMaple](https://github.com/EveSunMaple)：macOS 界面与窗口的首批移植（[上游 #356](https://github.com/Ray-lea/Argus/pull/356)）
- [entrptaher](https://github.com/entrptaher)：处理器与 GPU 的温度、功耗读取，每个进程的 GPU 占用，以及全局快捷键与 AI 访问的接入思路
- [macmon](https://github.com/vladkens/macmon)：Apple 芯片的传感器与功耗读取方法
- [Stats](https://github.com/exelban/stats)：部分系统接口的选取

各第三方组件的许可声明见 [THIRD-PARTY-NOTICES-macOS.txt](../THIRD-PARTY-NOTICES-macOS.txt)。

## 许可证

依据 [GNU Affero General Public License](../LICENSE) 第 3 版或任何更高版本（`AGPL-3.0-or-later`）发布，与上游相同。

## English

Argus for Mac is a community port of [Argus](https://github.com/Ray-lea/Argus), a task manager written in Rust, to macOS 13 or later on Apple silicon. It is based on the development version after 0.8.0 (upstream commit `acddf326`). It lists the processes of every account grouped by application, with CPU, memory, disk, GPU, network and power in watts, and covers sensors, the neural engine, batteries, drive health, connections, files in use, launchd services and login items, with a history to look back on. A small desktop monitor, a global hotkey and read-only access for AI clients over MCP are included. It runs without root and has no telemetry. The interface comes in 14 languages, English included.

Prereleases are on the [releases page](https://github.com/omsd512-W/Argus-macos/releases). Unzip the download, move `Argus.app` to the Applications folder and open it from there. The app is not notarized, so macOS blocks it the first time: choose **Open Anyway** in **System Settings → Privacy & Security**. Argus updates itself to stable releases only; a prerelease does not update to another prerelease. It has been tested on macOS 27 with M5 Max and M4 only.

To build it yourself, install the Xcode command line tools, Rust 1.100 and Node.js 24 or 26, run `node scripts/bundle-macos.mjs` and open `target/release/bundle/Argus.app`. This is not an official release: please report problems of the Mac version in [the issues of this repository](https://github.com/omsd512-W/Argus-macos/issues/new?template=01-macos.yml), not to the upstream project.
