# 架构

本页概述 Argus 的分层、各目录的职责与数据流。

Argus 是 Windows（x64 与 ARM64）原生应用。`argus-core` 读取系统数据，`argus-app` 调度采样和管理设置，`src-gpui` 在桌面进程内以 GPUI Kit 绘制界面。GPUI 的平台边界见开发指南的 [GPUI 开发](../development/gpui.md)。

## 目录与职责

各目录的职责如下：

| 目录 | 职责 |
| --- | --- |
| `crates/argus-core` | 领域模型、Windows 原生采集、历史记录与系统操作 |
| `crates/argus-service` | 可选特权服务、固定传感器模块与任务管理器辅助程序 |
| `crates/argus-app` | 用例编排、端口边界、采样调度、设置、界面偏好、任务启动和安装辅助 |
| `crates/argus-view-logic` | 不依赖 GPUI、操作系统接口与 `argus-app` 的纯界面逻辑 |
| `crates/argus-update-signature` | 更新的 ML-DSA-65 后量子签名：客户端校验，签名工具生成 |
| `src-gpui` | GPUI 视图、窗口生命周期、托盘、快捷键、平台适配和更新 |
| `resources` | 应用元数据、图标、主题、动画参数与硬件指标定义 |
| `tools` | 独立窗口捕获探针和发布签名工具 |

`crates/argus-view-logic` 包含进程行与分组、进程列、显示筛选、界面偏好、区域格式、历史曲线分桶、磁盘健康排表、监控投影与任务栏监控排版。`argus-core` 领域层、`argus-view-logic` 与 `argus-app` 构成跨平台整洁依赖闭包，通过 `aarch64-apple-darwin` 目标编译检查。

## 数据流

采样线程按前台、最小化或托盘状态选择间隔，产出不可变的 `Arc<Snapshot>` 直接交给界面层。视图模型以零拷贝索引组织进程分组与树结构，不逐拍序列化 JSON 或逐行克隆进程，同时保留当前排序和行选择；连接列表与自动列宽的完整行在后台线程准备。曲线使用采样时间戳，动画按显示节拍绘制。

## 系统操作与权限

文件占用查询和进程操作由宿主分配给工作线程。修改进程前核对 PID 和创建时间。需要内核权限的传感器读数经特权服务和固定的 PawnIO 模块获取，缺失值标为未知。

## macOS 移植

macOS 版使用同一套界面、采样调度与历史记录，只支持 Apple 芯片，不提供经 Apple 公证的发布包。`argus-core` 的 `mac.rs` 经 Mach、sysctl 与 IOKit 采集系统与设备，`mac/processes.rs` 采集进程，`argus-app` 的采样调度、历史记录与设置不变。宿主使用 GPUI 的 macOS 后端，平台能力与前端仍然分离；`src-gpui/src` 下以 `_macos.rs` 结尾的同名模块对不可用的能力返回“不支持”，不模拟成功。

| 不可用的能力 | 原因 |
| --- | --- |
| 断开连接、拾取窗口定位进程 | macOS 没有对等的系统接口 |
| 其他账户的文件占用与进程检查 | 内核只向本账户开放进程打开的文件、映射与线程 |
| 创建内存转储 | 读取其他程序的内存需要苹果授权或 root |
| CPU 电压 | 尚未接入 macOS |
| 更改系统服务、删除服务 | 需要 root；Argus 不附带以 root 运行的组件 |
| 任务栏监控、替换系统任务管理器 | macOS 没有任务栏，也没有可替换的任务管理器入口 |
| 安装更新 | 尚未接入 macOS |
| I/O 优先级、内存优先级 | 系统只允许进程更改自己的 |

设置、组件与首次引导不列出在 macOS 上不起作用的项目：两个页面的分区由各自的 `SECTIONS` 决定，卡片由 `section_rail.rs` 的 `NOT_ON_MACOS` 决定，首次引导的步骤由 `onboarding.rs` 的 `MACOS_STEPS` 决定。上游发布的安装包只适用于 Windows，macOS 构建不检查更新。

进程操作按同一用户的权限执行：结束、挂起、恢复与优先级经 `kill` 和 `setpriority`，修改前核对 PID 与启动时间；没有权限时返回“拒绝访问”。窗口服务器与登录窗口视为关键进程，按程序文件名判断；文件已被删除或替换（软件更新后常见）的进程没有路径，改按内核记录的名称判断，仍可结束。结束访达（Finder）由 launchd 重新启动，与资源管理器的“重新启动”走同一条流程。菜单栏图标显示 CPU 占用，单击与全局快捷键一样，显示或隐藏主窗口；关闭窗口按设置隐藏到菜单栏或退出。再次启动经 Unix 域套接字转交给已运行的实例。登录时启动写入用户的 LaunchAgent。窗口位置与大小保存在 `preferences.json`，按 AppKit 的屏幕坐标恢复；标题栏已不在任何显示器内时（所在的显示器已断开），移入最近的一台。全屏时不保存位置。

效率模式是内核的后台策略（`PRIO_DARWIN_BG`）：进程改在较慢的核心上以低频运行，磁盘与网络让位于其他进程，优先级不变。只能更改当前用户的进程，是否开启从 `proc_pidinfo` 的标志读取。规则由 `argus-service-mac` 的 `rules.rs` 在单独的线程中执行。

设置、界面偏好与历史记录保存在 `~/Library/Application Support/<标识>`，日志在 `~/Library/Logs/<标识>`。历史记录不放在 `~/Library/Caches`：磁盘空间不足时系统会清空它。

进程观察与 Windows 共用记录格式与流程。macOS 没有进程句柄，每次采样按 PID 与启动时间核对实例是否仍在运行，同一程序以可执行文件的路径识别。提交量与内存、I/O 与磁盘在 macOS 上是同一读数，句柄没有来源，观察页不列出这三项。记录文件用 `flock` 独占，关闭前主动解锁：正在启动的子进程在执行新程序前也持有这把锁。

进程名单取自 `KERN_PROC` sysctl，包含全部账户的进程与 `kernel_task`。内核只向本账户开放 libproc 的计数器，其他账户的进程（约占三分之一）改由系统自带的 setuid 工具读取（`mac/foreign.rs`），Argus 自身不需要更高权限：每次采样运行一次 `ps` 取 CPU 时间，常驻一个 `top` 每 5 秒取一次内存与线程数，`top` 在 Argus 退出后随管道关闭而结束。这些进程的磁盘读写没有来源，显示为未知。

每个进程的网络流量取自系统自带的 `nettop`（`mac/traffic.rs`），每秒一次，含已关闭的连接与本机回环，与 Windows 的口径一致。内核的连接计数对没有苹果授权的程序只给出本账户的进程，因此不直接读取。`nettop` 运行在由系统自带的 `script` 打开的伪终端中：输出不会滞留，Argus 无论以何种方式退出，系统都会挂断该终端并使其结束；`script` 若在终端接好之前就已退出，则不再启动 `nettop`，否则它会失去输入而空转。启动子进程不使用 `pre_exec`：它需要 `fork`，多线程程序的副本在执行新程序前可能崩溃。

连接列表同样取自 `nettop`（`connections/nettop.rs`），打开连接页时逐次运行，列出全部账户的套接字，不含只等待端口释放的 `TIME_WAIT`。不使用 `netstat`：由临时签名的程序启动时，系统只给它一张空表。

一个应用的辅助进程、系统代它运行的 XPC 服务与扩展，大多是 launchd 的子进程，从进程树看不出归属。`mac/applications.rs` 查询系统记录的责任进程（`responsibility_get_pid_responsible_for_pid`，没有公开文档，按名称查找，找不到时不归组），写入 `app_id`，按应用视图据此归为一行。值为应用主进程的 PID 与启动时间，同一应用打开两次各为一行。应用启动的其他程序（如终端中的命令）不归入该应用；其他账户的进程查不到责任进程。“隐藏系统进程”按所属应用判断，Safari 的网页进程因此不会单独隐藏。按名称排序时的“应用”一类，包括屏幕上有窗口的程序，以及窗口已最小化、隐藏或在其他桌面上、但在程序坞中显示的程序。

每个进程的功耗以瓦显示：处理器部分由内核按进程计量（`rusage_info_v6` 的 `ri_energy_nj`），GPU 只有总功率，按各进程占用 GPU 的时间分摊（`power.rs` 的 `apply_measured`）。内核只提供当前用户进程的读数，其余显示为未知，不以零代替。

程序的名称、版本、发布者与图标由 `mac_programs.rs` 读取，经 `MetaStore` 在后台线程解析并按路径缓存。图标与名称来自程序所在的应用包；辅助进程自身没有图标，取外层第一个带图标的应用。不在应用包内的程序没有图标。名称按系统语言显示，要求应用包的 `Info.plist` 设置 `CFBundleAllowMixedLocalizations`，否则显示英文。`crates/argus-core/tests/mac_readings.rs` 在本机上逐个进程核对名单、内存与 CPU 时间是否与这两个工具一致。

采集口径与 Windows 不同，以活动监视器为准。进程的“内存”与“提交大小”都是物理占用（physical footprint），含已压缩的部分，不含与其他进程共享的页；macOS 的虚拟地址空间不计入提交。系统的“使用中”为总量减去空闲页与缓存，缓存为文件页加可清除页，因此固件预留的内存也计入使用中。CPU 沿用 Windows 任务管理器的口径，以全部处理器为 100%，活动监视器以单个处理器为 100%。进程的用户与架构取自进程表，对全部账户有效，经 Rosetta 转译的程序显示为 x64；完整性级别、I/O 优先级与内存优先级在 macOS 上没有来源，详细信息中不列出。命令行经 `KERN_PROCARGS2` 读取，只有当前账户的进程可读；同一份数据中的环境变量可能含有密钥，不读取。`ProcessRow` 的 `coverage` 注明系统对该进程提供多少计数：句柄、内核池与其他 I/O 在 macOS 上没有来源，上下文切换、缺页、I/O 与效率模式只对当前账户的进程提供，缺少的一律显示为未知，不以零代替。用户编号 500 以下的系统账户归入系统会话，其余账户各为一个登录会话，编号由用户编号推出；“隐藏系统进程”按程序所在的受保护目录判断。网络适配器只列 `en*` 与 `utun*`，名称与类型取自 SystemConfiguration（`mac/adapters.rs`），与“系统设置”中一致，隧道沿用接口名；磁盘只列物理卷，不列磁盘映像。GPU 利用率取自 IOAccelerator 的 `PerformanceStatistics`，渲染（Renderer）与分块（Tiler）两个阶段各为一个引擎；每个进程的占用由 IOAccelerator 下各客户端累计的 GPU 时间求差（`mac/gpu.rs`）。GPU 使用整机内存，共享内存的总量即内存容量，不显示专用内存、驱动与 DirectX。

温度与风扇取自系统管理控制器（`mac/smc.rs`），功耗取自 IOReport 的能量计数（`mac/ioreport.rs`），macOS 27 上 `Energy Model` 的计数常常不动，改用 AppleCLPC 驱动的计数（`mac/clpc.rs`）；这些都不需要更高权限。`mac/sensors.rs` 在 `BoundedWorker` 的后台线程读取，较慢的读数不拖延采样。核心的类型按 `hw.perflevel*` 与设备树的 `cluster-type` 判断，不假定编号靠前的是性能核；M5 一代有“超级核”与“性能核”，没有能效核。各核心的频率由 IOReport 中该核心在各档位停留的时间加权得出，档位对应的频率取自设备树 `pmgr` 的 `voltage-states`（`mac/cpu.rs`）。传感器的键、CLPC 计数的编号与 IOReport 的用法参考 macmon（MIT，许可见 `crates/argus-core/vendor/macmon`）。

硬盘的温度与健康信息经 IOKit 的 NVMe SMART 插件读取（`mac/disk_health.rs`），不需要更高权限；采样时每 10 秒读一次温度，详情页每次打开时读取完整的健康日志与控制器信息，由 `disk_details/nvme.rs` 与 Windows 共用解析。系统没有为 USB 硬盘提供对应的插件。

内置硬盘的活动时间取自 IOReport 中其控制器（`ANS2`）与闪存之间链路的状态：链路处于 `L0` 的时间占比，与至少有一个读写请求未完成的时间占比一致，实测相差不超过 1 个百分点。其他硬盘没有这项计数，以各请求耗时之和除以采样间隔代替，多个请求同时进行时会偏高，最高显示 100%。

责任进程、SMART 插件等接口的选取参考了 Stats（MIT），未使用其代码。

电池取自 IOKit 的 `AppleSmartBattery`（`mac/battery.rs`），不需要更高权限。系统以毫安时计量容量，Argus 按每节 3.82 V 的额定电压换算为瓦时，与 Apple 标注的额定容量相差不超过 1%；没有电池的机型每分钟重新查询一次。

文件占用（`filelock/open_files.rs`）逐个检查当前账户的进程：打开的文件、当前目录与根目录，以及映射到内存的程序与动态库，都取自 `proc_pidinfo`。文件按设备与索引节点比较，因此硬链接与符号链接指向同一文件；文件夹按路径前缀比较。查询在单独的线程执行，12 秒后返回已有的结果并注明不完整。不使用 `lsof`：它不给出进程的启动时间，结束进程前无法核对身份。

进程检查（`inspector/mac.rs`）与文件占用共用 `mac_files.rs` 的读取，在 Argus 自身的进程中执行，不启动辅助进程：内核直接给出描述符所指的对象，不必像 Windows 那样复制句柄。“句柄”页签改为文件描述符，“模块”页签改为映射到内存的文件；系统自带的动态库合并在共享缓存中，不逐个列出。线程编号与系统自带工具一致。查询前后各核对一次 PID 与启动时间，5 秒后返回已有的结果并注明不完整。

全局快捷键经 Carbon 的 `RegisterEventHotKey` 注册（`src-gpui/src/hotkey/mac.rs`），不需要“辅助功能”权限，其他程序中按下同样有效。设置中的组合沿用 Windows 的写法，`Alt` 为 ⌥，`Super` 为 ⌘；按键以键盘上的位置保存，显示的字符随当前布局变化。Carbon 不报告与系统快捷键的冲突，注册前先用 `CopySymbolicHotKeys` 核对。⌘ 按住期间 AppKit 不报告其他键松开，录制时以松开 ⌘ 为组合结束。

桌面监控（`src-gpui/src/shell_macos/desk.rs`）是不会激活程序的面板，隐藏 Argus 时不受影响，在所有桌面上显示。指针由覆盖在内容上的透明视图处理：拖动按屏幕上的位移移动窗口，不越过显示器的可用区域；右键菜单是系统菜单；指针停留 0.4 秒后，旁边显示该组设备的详情（`flyout.rs`）。AppKit 以点为单位放置窗口，各显示器一致，坐标换算集中在 `panel.rs`。

AI 访问与 Windows 共用 `automation.rs`，管道换成数据目录中的 Unix 域套接字 `ai-access.sock`（`src-gpui/src/user_socket.rs`），权限为 0600，仅在开启期间存在。两端都用 `getpeereid` 核对对方是同一用户，客户端名称由 `LOCAL_PEERPID` 得到的进程查出。路径中的用户文件夹写作 `~`；窗口标题与句柄数量在 macOS 上不提供，回答为 `null`。

服务即 launchd 的任务（`mac_launchd.rs`、`services/launchd.rs`），经 `launchctl print` 列出系统域与当前用户的两个域，名称为完整目标，如 `system/com.openssh.sshd`。启动类型中“自动”为随域启动，“按需”为等待触发；用户在 launchd 中的选择优先于定义文件的 `Disabled`，没有定义文件的任务不显示启动类型。当前用户的任务可直接更改；系统域的更改由 launchd 拒绝，Argus 报告“拒绝访问”。停止会从 launchd 卸载任务，否则设为保持运行的任务会立即重启；再次启动时由定义文件重新载入。没有定义文件的任务卸载后无法再载入，只向其进程发送 SIGTERM。

启动项（`startup/launchd.rs`）有三个来源：“系统设置”中登录时打开的应用，`LaunchAgents` 与 `LaunchDaemons` 文件夹中的定义，以及应用自行注册、没有定义文件的任务。登录时打开的应用只能在“系统设置”中更改，Argus 给出入口。发布者取自程序签名的证书，不验证签名。登录项数据库（`mac_background_items.rs`）只有获得“完全磁盘访问”的程序才能读取，可读时补充发布者与用户在“系统设置”中关闭的项目，不可读时不影响列表。删除把定义文件移到废纸篓。

应用由 `node scripts/bundle-macos.mjs` 构建并打包为 `target/release/bundle/Argus.app`；`--skip-build` 只重新打包，`--identity` 指定签名证书。不指定证书时为临时签名（ad hoc），只适合在构建它的电脑上使用：经网络下载后会被 macOS 拦截。应用图标在打包时由 `resources/logo.svg` 绘制，按 macOS 的图标网格留边。版本号取自 `resources/app.json`，构建号为提交数。

macOS 构建的第三方许可声明为 `THIRD-PARTY-NOTICES-macOS.txt`，依赖变化后由 `node scripts/notices.mjs --macos` 重新生成，随应用一起分发。

语言文件中的 `<键>@mac` 在 macOS 上代替 `<键>`，在其他平台忽略；含义相同只是称呼不同的文案用它，不在代码中按平台选键。

界面沿用同一套布局，控件改用 macOS 的样式：系统字体、系统蓝、6 px 圆角，开关与分段控件按 macOS 的尺寸绘制。主题底色取自 `resources/theme.json`，控件与强调色在 `theme.rs` 中按平台替换，Windows 构建保持 Fluent 外观。标题栏左侧是系统交通灯，右侧只保留置顶按钮。标题栏由 Argus 绘制，AppKit 不负责拖动：`caption::window_mover` 在登记为 `WindowControlArea::Drag` 的区域内按下并移动指针时，请求系统移动窗口；双击执行系统设置中选定的操作。主题选择跟随系统时取主窗口的 AppKit 外观，系统切换浅色与深色后界面随之切换。
