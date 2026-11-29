# DeskCrate v0.2.0 性能与正确性审计

审计从 `12f77612530ca1266d22db293222f5f679df7199` 开始，覆盖 Win32 消息泵、DWM 与软件 Direct2D/DirectWrite、目录监听与快照、图标和缩略图、Everything IPC、原生 Shell、归档与配置。过去的选型和验证记录见 [原始架构审计](AUDIT_AND_PLAN.md)。

## 改动与验证依据

| 路径 | 改动 |
| --- | --- |
| 消息循环与显示 | 单次高精度计时器与消息、目录 APC 一起等待，动画期间 UI 线程可直接处理输入。显示参数缓存随拓扑、DPI 和恢复事件失效。Explorer 重建时恢复网格可见性与监听。 |
| 文件夹 | 枚举和自然排序移到一个后台线程。同路径刷新合并为一个后续扫描，路径变更取消旧任务。UI 共享有序快照，过滤保存索引，相同快照跳过重排。目录通知按监听器合并，配置监听只匹配配置文件名。 |
| 绘制 | 共享软件 D2D 目标直接绑定脏区，减少一次整窗像素拷贝。胶囊每次尺寸更新合并绘制，滚轮动画只重绘发生变化的区域，提示条静止期间暂停绘制。可见区域附近保留有限的文字布局。 |
| 图标与搜索 | 图标队列、负缓存和像素预算有上限。文件版本变化可使缩略图失效。Everything 查询移出 UI 线程，按完整网格标识和请求序号接收结果，并验证响应边界。 |
| Shell 和文件安全 | 保留原生拖放、上下文菜单和 IFileOperation，防止 COM 重入重复派发与选择部分解析。归档后台串行执行，先持久化移动意图，复核源和目标身份，撤销时跳过已被替换的文件。支持已有撤销日志。 |
| 配置 | 错误的配置可在修复后恢复热重载，应用内写操作保留无法解析的原文件。修复重复网格 ID、无效尺寸和旧 ID 写回错位，保留现有注释。 |

软件 DC 目标自行保留内部位图。绑定到绘制 DC 之后，Direct2D 负责最终 GDI 复制。窗口材质继续由 DWM 合成。Windows 像素回归测试覆盖 100%、125%、150%、175%、200% DPI 下的局部坐标、预乘 Alpha、图层和裁剪外像素。 [Microsoft ID2D1DCRenderTarget](https://learn.microsoft.com/en-us/windows/win32/api/d2d1/nn-d2d1-id2d1dcrendertarget)

## Windows 测量方法

- Windows 11 23H2 `22631.4751`，Ryzen 7 9700X，32 GB 内存，Radeon RX 7900 XT，3840×2160 / 160 Hz / 175% DPI。两份程序使用同一台机器、锁定依赖和 Rust `1.100.0` MSVC Release 构建。
- 真实 NTFS 临时目录。`100×1` 是一个网格内 100 项，`10,000×4` 是四个独立网格各 1 万项。两种规模各做三轮交错运行，每次使用新进程和同一组文件。操作系统文件缓存保持正常状态。
- 启动时间从发起进程到观察到宿主、网格窗口或第一屏文件像素。文件变更计时覆盖目录通知、防抖、枚举排序、发布与绘制。筛选和滚轮响应从投递 Win32 输入到观察到首个像素变化。
- 活动周期来自 `QueryProcessCycleTime`，私有提交及峰值来自进程内存计数器。滚轮 P95/P99 统计捕获区域内可见内容变化的时间间隔，胶囊 P95/P99 统计窗口高度变化间隔。时间戳是观察器采样值，包含捕获开销，物理输入、扫描输出与 DWM/GPU 帧事务需要其他设备或跟踪。 [Microsoft QueryProcessCycleTime](https://learn.microsoft.com/en-us/windows/win32/api/realtimeapiset/nf-realtimeapiset-queryprocesscycletime)

## 端到端结果

基线 EXE 为 977,920 字节，SHA-256 为 `fb6da22e1cf19f61f35fc3d756b8038cc235896c73c2ceadddb17e1c87363f49`。v0.2.0 为 1,030,144 字节，SHA-256 为 `587aa8b7be6954c4726cfdd3628eebe9ca28e19df4dd4cc331cdf889c0c22970`。PE 导入表仅包含 Windows 系统 DLL，无 VC++ Redistributable 运行时依赖。

| 指标 | 单网格 × 100 项 | 四网格 × 10,000 项 |
| --- | ---: | ---: |
| 宿主窗口 | 55.93 → 51.70 ms | 54.66 → 54.70 ms |
| 全部网格窗口 | 82.89 → 75.49 ms | 163.79 → 86.03 ms |
| 首屏文件出现 | 93.78 → 94.81 ms | 237.21 → 191.47 ms |
| 空闲私有提交 | 8.07 → 7.46 MiB | 26.53 → 19.27 MiB |
| 私有提交峰值 | 34.70 → 32.51 MiB | 55.23 → 44.93 MiB |
| 工作集峰值 | 34.06 → 32.04 MiB | 48.73 → 40.52 MiB |
| 空闲 CPU 时间 / 周期 | 0 ms / 0 → 0 ms / 0 | 0 ms / 0 → 0 ms / 0 |
| 文件变化到像素刷新 | 166.27 → 158.99 ms | 275.64 → 252.17 ms |
| 文件变化活动周期 | 20.38 → 19.75 百万 | 447.34 → 387.49 百万 |
| 本地筛选到像素变化 | 6.33 → 6.14 ms | 6.05 → 5.81 ms |
| 筛选与清空活动周期 | 154.65 → 146.10 百万 | 213.64 → 158.76 百万 |
| 滚轮到首个像素变化 | 6.69 → 15.30 ms | 9.33 → 13.29 ms |
| 滚轮像素变化间隔 P95 / P99 | 18.58 / 24.05 → 13.08 / 14.32 ms | 19.16 / 21.18 → 12.01 / 14.86 ms |
| 36 次滚轮输入活动周期 | 1,557 → 1,720 百万 | 1,832 → 1,767 百万 |
| 胶囊高度变化间隔 P95 / P99 | 14.44 / 17.29 → 7.65 / 19.99 ms | 14.86 / 18.69 → 11.48 / 18.62 ms |
| 胶囊折叠耗时 | 221.58 → 225.91 ms | 224.31 → 225.07 ms |
| 胶囊折叠活动周期 | 547.3 → 333.8 百万 | 462.9 → 322.9 百万 |
| 配置修改到几何更新 | 482.69 → 485.68 ms | 486.21 → 486.50 ms |
| WM_CLOSE 到进程退出 | 12.12 → 11.54 ms | 20.14 → 17.69 ms |

普通指标取中位数。所有 12 轮均通过，每轮空闲采样约 3 秒。滚轮分位数按同轮内的相邻观测差合并计算。单网格样本数 195 → 264，轮询间隔 P99 为 12.00 → 14.38 ms。四网格样本数 247 → 351，轮询间隔 P99 为 12.32 → 12.50 ms。短至一个刷新周期的差异要结合观察器分辨率判断。CPU 时间计数在该负载下呈 15.625 ms 粒度。

160 Hz 下滚动期间可观察到更多内容更新。四网格活动周期减少 3.6%，单网格活动周期增加 10.5%。两类场景首个滚动像素变化均延后，单网格的胶囊 P99 增加 2.70 ms。长时序的稳定间隔改善、首次响应和轻负载总 CPU 是独立指标。

## 压力与回归

最终二进制在四网格各 15,000 个文本文件加 36 个 BMP 的夹具上运行。120 秒内各目录合计经历 1,207 批时间戳写入，结尾标记 220 ms 后出现在绘制区域。该阶段消耗 52.42 秒进程 CPU 时间，约为一个核心的 44%。私有提交从 52.10 到 55.06 MiB，句柄从 751 到 720，GDI 对象保持 73。

随后通过 30 次桌面与抽屉互切，包含 3 组面向进程的 `TaskbarCreated` 和自动恢复广播。全程私有提交峰值 78.36 MiB。最后收敛到 41.47 MiB、692 个句柄、71 个 GDI 对象，WM_CLOSE 后约 100 ms 完成退出。采样覆盖此次压力运行的资源回落。

实机通过了跨网格原生 OLE 文件夹移动和内容校验、F2 `IFileOperation` 重命名，以及合计一个刻度的两次 60 单位 Ctrl+滚轮。真实后台归档在隔离目录中保留了已有同名文件，按后缀移动，并跳过 `.part`。归档、恢复意图、撤销身份保护和换名冲突也由 Rust 测试覆盖。

该压力运行的图标数据显示 `bitmap=193255`、`pixels=151`、`pending=2487`、`negative=0`、`misses=87`，缓存已就绪命中占这些请求的 **98.69%**。87 次提取全部返回，无队列丢弃。基线缺少相同计数器，无法计算相同口径的命中率变化。

同一产物通过原预算脚本。独立的 100 项网格测得空闲私有内存 7.1 MiB，20 秒 CPU 增量 0.0 ms，关闭后没有残留进程。自动检查通过 26 项单测、Clippy 和格式检查，两项微基准单独运行。

## 隔离微基准

自然排序使用相同的 `StrCmpLogicalW` 比较器。两路输出逐项比对。以下是各 13 轮的中位数。

| 项数 | 原版 | 新版 | 缩短 |
| ---: | ---: | ---: | ---: |
| 128 | 0.090 ms | 0.062 ms | 31% |
| 10,000 | 14.882 ms | 12.948 ms | 13% |
| 50,000 | 96.519 ms | 85.592 ms | 11% |

软件光栅使用相同绘制内容、175% DPI 和相同 Direct2D 资源。每个路径 30 次预热、300 次交错采样。最后一列的图形更新只涉及底部 80 px，因此绘制范围更小。

| 客户区 | 原两次复制 P95 / P99 | 直接绑定 P95 / P99 | 80 px 脏区 P95 / P99 |
| --- | ---: | ---: | ---: |
| 560×800 | 1.393 / 1.503 ms | 1.317 / 1.521 ms | 0.674 / 0.815 ms |
| 1280×840 | 2.561 / 2.661 ms | 2.383 / 2.557 ms | 0.818 / 0.949 ms |
| 2560×1440 | 8.061 / 8.382 ms | 7.025 / 7.349 ms | 1.143 / 1.206 ms |

## 重现

在 Windows PowerShell 7 终端中，从版本库根目录构建基线和当前源码。比较脚本使用独立临时目录，并验证测试实例与现有 DeskCrate 状态隔离。测量期间保持桌面无遮挡，离开测试窗口区域。

```powershell
$baseline = Join-Path $env:TEMP ('DeskCrate-before-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $baseline | Out-Null
$source = Join-Path $baseline 'source'
$archive = Join-Path $baseline 'baseline.zip'
$commit = '12f77612530ca1266d22db293222f5f679df7199'
git archive --format=zip "--output=$archive" $commit
Expand-Archive -LiteralPath $archive -DestinationPath $source
Push-Location $source
try { cargo build --release --locked } finally { Pop-Location }
cargo build --release --locked
$before = Join-Path $source 'target\release\deskcrate.exe'
$after = (Resolve-Path 'target\release\deskcrate.exe').Path
& .\scripts\measure-performance.ps1 -Executable @($before, $after) `
    -Scenario @('10000x4', '100x1') -Rounds 3 -JsonPath (Join-Path $env:TEMP 'deskcrate-paired.json')
cargo test --release --locked compare_natural_sort -- --ignored --nocapture
cargo test --release --locked raster_transfer_profile -- --ignored --nocapture
```

压力测试使用 `-Executable $after -Scenario '15000x4' -Rounds 1 -RefreshBursts 10 -Thumbnails -RecoveryCycles 30 -SoakSeconds 120 -Zoom -DragDrop -TraceCache`。启用 `-TraceCache` 会写入诊断日志，读取 `bitmap`、`pixels`、`pending`、`negative`、`misses` 的累计计数。

## 验证边界

- WPR 检查确认没有既有录制。独立 `CPU.light` 会话因 Windows 系统性能采样权限失败（`0xc5585011`）。进程采样和隔离软件光栅测试继续使用 Win32 计数器完成。
- 物理混合 DPI、多显示器热插拔、真实 Explorer 重启和系统休眠恢复需要在相应环境进一步验收。自动压力测试向测试进程发送恢复消息。
- 本机 Everything 实例位于 Session 0。普通桌面中的真实索引结果未覆盖。单测覆盖查询编码与回复解析，隔离运行覆盖本地筛选。
- 当前目录刷新发布完整快照。失去响应的 UNC 目录可能占住唯一的枚举线程，目录监听的同步注册和第三方 Shell 扩展也存在各自的阻塞风险。跨卷移动在身份确认落盘前断电时，保留意图供人工核对。旧撤销日志可读取，其旧移动记录没有文件身份可验证。
