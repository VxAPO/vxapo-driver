# VxAPO Driver

<!-- 徽章区（待补）：CI 状态 · 许可证 · 最近发布 -->

[中文](#vxapo-driver) · [English](#vxapo-driver-english)

VxAPO Driver 在 Windows 音频引擎（`audiodg`）内做逐端点的实时音频处理。它以标准 APO
（Audio Processing Object）形式注册，引擎随后加载它。它按端点读取
`C:\ProgramData\VxAPO\{GUID}\config.toml`，再逐帧处理音频流。配置是只读输入：只有 CLI
（提权）与 App 会写文件，DLL 从不修改任何文件。

阅读顺序：实现要点 → 与 Equalizer APO 的差异 → 架构 → 实时契约 → 配置 → 效果器与支持面 →
性能 → 上手 → 三端契约 → 测试与排障 → 参考。

> **在本仓工作前先读 [`AGENTS.md`](AGENTS.md)**（面向人与 AI）：格式由 `cargo fmt` 单一
> 权威决定、提交前须 `git config core.hooksPath .githooks`、`dead_code` 标注的处理约定、
> 实时契约接入点、以及改动前后不得回退的质量基线。

## 1 · 实现要点

本项目围绕一个问题展开：**驱动级实时音频处理能否完整用 Rust 实现，同时遵守既有
COM/APO 约定而不绕开它们。** 本节只列做法与可核验位置。

| 做法 | 说明 | 可核验位置 |
|---|---|---|
| 按标准 APO 契约实现并被引擎加载 | 实现 `IAudioProcessingObject` / `…RT` / `IAudioFormat` / `IPropertyStore`，在聚合模式（`pUnkOuter` 非空）下工作；导出 `DllGetClassObject` / `DllRegisterServer`，自维护实例与锁计数以支撑 `DllCanUnloadNow` | `object/apo/`、`object/dll_exports.rs`；注册项 `HKLM\SOFTWARE\…\AudioEngine\AudioProcessingObjects\{CLSID}` |
| 安装/卸载走事务，并带安装后自检 | `install --verify`：停/启音频服务 → `CoCreateInstance` → `GetMixFormat` → `Initialize` → `test_pipe` 回环；卸载后槽位与 `childApoKeyExists` 复原，设备配置与起始逐字节一致 | `install/selector/operation.rs`；CLI `vxapo-cli install --verify` |
| 用 windows-rs 类型化绑定代替手写 COM 样板 | APO 接口取自 windows-rs 0.62 `Win32::Media::Audio::Apo`（含 `*_Impl` traits）；`ClassFactory` 由 `#[implement]` 生成 vtable 与引用计数 | `object/factory.rs` |
| `unsafe` 收敛在 FFI 边界并逐处注明 | 515 处 / 43 个文件（大头在 `aggregate/vtable.rs`、`audiodg/service.rs`、`dll_exports.rs`、`factory.rs`、`process/rt_process.rs`），配 412 处 `// SAFETY:` 说明；唯一手写 vtable 偏移在 COM 聚合外壳（引擎要求多接口固定 offset 布局），该处注明布局依据 | `src/`（搜索 `unsafe`）、`object/apo/aggregate.rs` |
| 实时约束写进类型系统 | `unsafe trait RtSafe` 约束实时可达方法（经 `Filter::process` 与 `Chain::process` 到达）无分配、无锁、无 I/O、无 panic，`Filter` trait 以它为界，`Chain` 与内置滤波器均实现；`RtCopy` 约束值语义类型；`RealtimeContext` 为零尺寸编译期见证，RT 入口创建 `RtGuard` 建立 RT 上下文；发布构建 `panic = "abort"`；链上零分配 | `pipeline/realtime/`、`pipeline/chain.rs` |
| 以测试与告警作为回归基线 | **567** 个测试通过（1 ignored 为真机用例）；release 下 557 passed / 1 ignored；`cargo build` 与 `cargo build --tests` 均 0 告警；`cargo clippy --all-targets -- -D warnings` 退出码 0 | `cargo test`、`cargo test --release`、`cargo build --tests`、`cargo clippy` |

## 2 · 与 Equalizer APO 的差异

两者解决同一个问题：系统级、逐端点、脚本可驱动的音频处理。两者的实现路线不同。下表只列
差异。

| 面 | Equalizer APO | VxAPO |
|---|---|---|
| 配置载体 | `config.txt` 逐行命令语法（`GraphicEQ:` 等） | 每端点一份 TOML；旧命令体系整体移除，`vxapo-cli config convert` 做一次性转换 |
| 语法错误处理 | 无冒号行**静默跳过**（`FilterEngine.cpp` 329-330：`pos == -1` 时整行不解析、不报错） | TOML 解析失败报 `TomlError`，模型校验失败报 `ModelError`，整体失败且不产出 spec（有意更严格） |
| 安装模式探测 | `load()` 396-413（C41-C44）三档自动探测 LfxGfx / SfxMfx / SfxEfx | 移植为 `slots::detect_install_mode`，判定改为「VxAPO CLSID 成对」（EDIFIER 实证：按任意 GUID 占槽会误判 SfxMfx） |
| 子 APO 注册表 | `APP_REGPATH = HKLM\SOFTWARE\EqualizerAPO`（`RegistryHelper.h` 33）、`childApoPath`（`DeviceAPOInfo.cpp` 43）、值名 `PreMixChild` / `PostMixChild`（`DeviceAPOInfo.cpp` 558-563） | 机制相同但**路径隔离**：`HKLM\SOFTWARE\VxAPO\Child APOs\{deviceGuid}`；禁止读写 EAPO 路径，否则污染其安装信息区 |
| 槽位值类型 | 第三方实测写入 `REG_SZ` GUID 字符串 | 双格式兼容（`REG_SZ` / 16 字节 LE `REG_BINARY`），全零 GUID 归一为「无 APO」 |
| 配置热重载 | `notificationThread`：`FindNextChangeNotification` 后 `WaitFor`，以 10 ms 窗口合并编辑器「写临时文件 + rename」 | `config/watcher.rs` 同构：事件驱动（非轮询）+ 10 ms 去重 + `spec()` 指纹幂等跳过 |
| 安装后自检 | `CoCreateInstance` 验证 | 同一机制，扩展为「停/启服务 → `CoCreateInstance` → `GetMixFormat` → `Initialize` → `test_pipe`」闭环 |
| 停服与管道权限 | `ServiceHelper` 停/启序；管道 DACL 授予 `Everyone` | 同款停服序与 DACL |
| 卷积与延迟 | GraphicEQ：对数频率插值 + 最小相位 FIR + 1024 点直接时域卷积；分块卷积 `libHybridConv`；无 child 时 `GetLatency` 返回 0 | 同思路：`< 200 Hz` IIR（RBJ）、`≥ 200 Hz` 最小相位 FIR，> 2048 抽头改分块 FFT；`wide` 的分频为线性相位 FIR；延迟上报见 §9 |
| 设备状态判定 | `DEVICE_STATE_DISABLED` / `DEVICE_STATE_NOTPRESENT` | `is_disabled()` / `is_unplugged()` 同判定 |
| 许可 | GPL-2.0（© Jonas Thedering） | GPL-3.0-or-later，独立实现，不含 EAPO 代码 |

EAPO 侧行为记录见 `vxapo-docs/driver/zh/配置与DSP设计.md` §5「EqualizerAPO 行为参考」，
各模块规范里也重复了细节，见 `vxapo-docs/driver` 的架构与模块规范。`Equalizer 行为文档` 本身已移除。
当前保留四项可对照机制：子 APO 创建与委托、安装模式探测、槽位备份与恢复、安装后自检。

## 3 · 架构

driver 内部按实时性划分为两条路径。

| 路径 | 进入时机 | 模块 |
|---|---|---|
| 实时路径 | 每帧（`APOProcess`） | `pipeline/realtime/`（`RtSafe` / `RtCopy` 契约、编译期见证、无锁环形缓冲）、`pipeline/dsp/`（效果器链，7 个效果器见 §6） |
| 控制路径 | 初始化、热重载、诊断 | `object/apo/`（APO 对象、聚合外壳、子 APO、协商、热重载、RT 转储）、`config/`（TOML → 链模型、校验、目录监控）、`install/`（枚举、槽位、安装事务、残留迁移）、`sys/`（COM、注册表、音频格式常量）、`telemetry/`（日志、panic 记录）、`utils/`（环形缓冲、对齐、GUID、错误类型） |

实时路径只依赖 `pipeline/`。`install/` 与 `sys/` 只在初始化与安装阶段进入。模块树、
依赖规则与三条数据流（安装 / 配置加载 / 实时处理）见
[`../vxapo-docs/driver/zh/架构与模块规范.md`](../vxapo-docs/driver/zh/架构与模块规范.md)。

## 4 · 实时安全契约（`src/pipeline/realtime/`）

实时性由类型系统表达，不依赖约定：

- `unsafe trait RtSafe` 约束**实时可达方法**：经 `Filter::process` 与 `Chain::process` 到达的
  方法只做数值计算与状态更新，只访问自身状态、预分配的只读数据与调用方传入的切片，
  不分配、不取锁、不做 I/O、不 panic，并且只调用同样满足约束的方法。`Filter` trait 以
  `RtSafe` 为上界；`Chain` 与全部内置滤波器（`PassthroughFilter`、`ChannelScopedFilter`、
  `GainFilter`、`BiquadFilter`、`AuralEnhancerFilter`、`CompressorFilter`、`LoudnessFilter`、
  `HybridPeqFilter`、`ReverbFilter`、`WideFilter`）均实现 `RtSafe`，`contract.rs` 的
  `rt_safe_compile_time_witnesses` 在编译期逐项断言。`new` / `initialize` /
  `set_channel_indices` / `fixed_channel_indices` / `reset` 属控制路径方法，可分配临时缓冲与
  状态。`RtCopy` 约束可在实时路径使用的值语义类型（`Copy`，且字段均为 `RtSafe`）。
- `RealtimeContext` 是零尺寸见证类型。它没有字段，也没有用户可达的构造函数，RT harness
  按引用传递它。它出现在调用栈上，就表示「这份配置服务于实时路径」。这样，运行时断言
  前移为编译期约束。
- 非规格化值防护：RT 入口设置硬件 FTZ/DAZ（`math.rs`）。输出端用 `is_finite` 兜底。
- 处理链零分配：`buffer` / `interleave` / `ring` 在初始化阶段预分配。链随后逐帧复用它们。
- 发布构建启用 `panic = "abort"`。RT 路径上不存在可触发 unwind 的调用。
- **已知边界**：`child_apo` 经 `OnceLock::get()` 无锁读取；`apo_process_inner` 每帧仍取
  `ApoObjectInner` 互斥锁，并在锁内完成过渡混音、重载触发与调用统计。`RtSafe` 覆盖的是
  滤波器链与 `Chain::process`，不覆盖对象胶水层的这次取锁；重型链析构、文件 I/O 与落盘由
  控制线程在锁外或锁内统一完成。debug 构建的 RT 上下文断言在显式调用
  `rt_require_non_rt!` / `rt_assert_in_rt!` 的位置生效，不是对所有取锁的自动拦截。

## 5 · 配置模型与热重载（`src/config/`）

- 模型转换：TOML `FileModel` 转成 DSP `ChainModel`（`version` / `enabled` / `[meta]` /
  `[[effects]]`）。转换时丢弃 `name` / `group` 等 UI 元数据，因此改名不会改动 DSP 指纹。
- 校验与限幅：config 层校验声道名、参数范围与 PEQ 段数。段数上限按块计，单块 1–31。**声道未
  声明**的块共享 31 段预算，**声明声道**的块按声道各自 31 段（`L 20 + R 20` 合法）。越界值只在
  内存中 clamp，不回写文件。
- PEQ 块合并：相邻、同声道且均启用的 PEQ 块合并为单条 FIR。31 段各自级联等于 N 条独立
  1024–8192 抽头卷积，实时成本随段数线性增长（384 kHz / 31 段实测 17 ms，超出 10 ms 预算）。
  合并后频响相同（dB 求和），相位为单一最小相位，成本回到单条 FIR。
- 热重载：`FindFirstChangeNotificationW` 监控目录（10 ms 去抖，合并编辑器「临时文件 +
  rename」模式）。随后依次是 128 KB 内容闸门、重新解析、与 `active_spec` 指纹逐项比对。
  内容未变时链幂等跳过。内容变更时链经双链过渡（`transition.rs`）切换，避免爆音。
- 总开关 `enabled = false`：整链直通。文件内容保留，但不再参与校验。

## 6 · 效果器与支持面

| 效果器 | 实现 |
|---|---|
| `peq` | 混合 PEQ：`fc < 200 Hz` 走 IIR（RBJ 双线性），`≥ 200 Hz` 走最小相位 FIR；高采样率 / 长 IR 走分块 FFT；≤ 31 段，支持 peaking / low_shelf / high_shelf / low_pass / high_pass |
| `preamp` | 基准电平增益（-120..+48 dB），峰值对齐 |
| `aural` | 谐波激励器：二阶 Butterworth 高通提取频段 → 电平无关软饱和（tanh 奇次 + 半波整流偶次，DC 阻断）→ 湿干混合 |
| `reverb` | Dattorro 板式混响：4 级 AllPass 扩散 + 双槽交叉反馈环路（调制 AllPass → 主延迟 → 槽内滤波 → 扩散 → 尾延迟）+ 14 抽头输出；房间大小 / 衰减 / 阻尼 / 带宽 / 密度 / 预延迟 / 调制可调 |
| `compressor` | 全声道瞬时功率 → 慢轴响度检测（mean-square 非对称 0.5/0.2 s + 10 dB crest 补偿）：增益在音符尺度近似恒定，峰与峰身等比平移、crest 保留；峰值包络仅供 `lift` 封顶（瞬态撤升），3 dB 软膝（超阈按 ratio 削减，阈下按 `lift` 抬升），dB 域平滑：attack 1–100 ms，释放固定自动——100/600 ms 慢权重立方随深度退权，`mix` 干湿混合，无需 makeup |
| `wide` | 线性相位 FIR 分频（Kaiser）→ 低频走 RBJ 低架降低（Q 0.707、拐点 = `crossover_hz`、深度 = `low_shelf_depth_db` × `gain`，加在重建后的干声和上保持两路对称），高频进 M/S：mid 空气吸收（4k–5.5k 高架 + 10k–16k 二阶 Bessel 低通，按 f² 曲线推远中置），side 不增不减、1.5 kHz 以上做 ITD 分数延迟去相关（`side_itd` 是干湿比旋钮：0→不动、1→全额，按比缩放分数延迟长度 0.10/0.15 ms，纯延迟不改幅度、不做干湿相加以免带内抵消），增量过截止 = 分频点的一阶高通，输出端软膝限幅兜底 |
| `loudness` | 等响度补偿：按目标 / 参考 phon 以 1/3 倍频程 GraphicEq **近似** ISO 226 等响曲线（简化实现，非完整查表；完整查表与曲线拟合见 `CHANGELOG.md` 的 roadmap） |

支持面如下，每行注明实现位置以便复核。

| 项 | 范围 | 实现位置 |
|---|---|---|
| 采样率 | 不设硬限制（协商阶段仅校验 float 格式与 1–8 声道） | `object/apo/negotiate.rs` |
| 通道数 | 1 – 8（含 7.1） | 同上；通道名由 `dwChannelMask` 推导 |
| 位深 | 引擎侧 16 / 24 / 32-bit；APO 内部与连接格式为 32-bit float | `pipeline/context.rs`；`negotiate.rs` 校验 `WAVE_FORMAT_IEEE_FLOAT` |
| 音频方向 | 播放与采集端点 | `pipeline/context.rs`（`DeviceType::Render / Capture`） |
| 安装模式 | `LfxGfx`（Win8.1+ 传统槽位）/ `SfxMfx`（Win11 蓝牙组合）/ `SfxEfx`（默认） | `install/device/slots`、`install/selector` |
| 系统要求 | Windows 8.1+；LFX/GFX 需 8.1+，SFX 槽位需 Win10+，蓝牙 MFX 需 Win11 | `install/device/info.rs`（`is_windows_version_at_least(6,3,9600)`） |

## 7 · 性能

- **PEQ 初始化启用 SIMD 点积（AVX2 + FMA）**：1024 抽头直通链由标量 **3.2 ms / 480 帧**
  降至 **0.1 ms**。这消除了初始化期实时欠载造成的杂音（提交 `c89c959`）。
- **DSP 链零分配**：`buffer` / `interleave` / `ring` 在初始化期预分配，链逐帧复用它们。
  `Filter::process` 与 `Chain::process` 不做堆分配、不加锁、不做 I/O、不 panic；对象入口
  每帧取 inner 互斥锁（`child_apo` 经 `OnceLock` 无锁读取）的边界见 §4。
- **FIR 自适应**：`fc ≥ 200 Hz` 的段按（频段指纹, 采样率）在进程内缓存最小相位 FIR。
  抽头数 1024–8192：≤ 2048 走直接卷积，> 2048 走分块 FFT。
- **热重载幂等**：内容未变时链按 `spec()` 指纹跳过，不重建 DSP 链。

## 8 · 快速上手

前提：Windows 8.1+ 与 Rust（MSVC）工具链。driver 不单独安装：CLI 或 App 负责部署它。

```bash
# 构建驱动 DLL
cargo build --release           # 产物 vxapo_driver.dll

# 安装到目标端点（CLI 自动将自身同级目录下的 vxapo_driver.dll 注册为 COM 类）
vxapo-cli list                                  # 查设备（序号或 {GUID}）
vxapo-cli install -d 0 --mode SfxEfx --verify   # 安装并闭环验证

# 核对变更 / 卸载
vxapo-cli snapshot diff -d 0
vxapo-cli uninstall -d 0
```

- 配置目录：`C:\ProgramData\VxAPO\{端点 GUID}\config.toml`（不存在时使用默认链）。
- 完整命令见 [`../vxapo-cli`](../vxapo-cli) 与 [`../vxapo-app`](../vxapo-app)。driver 不提供
  命令行入口。

## 9 · 三端契约对齐

App / CLI / Driver 共享同一份配置契约，三者的行为必须一致：

- **配置契约**：`version = 1`、顶层 `enabled`、`[meta]`、`[[effects]]`。PEQ 块固定写
  `crossover_hz = 200`。`channels` 声明作用声道，缺省为全部声道。
- **类型兼容**：driver 自动映射旧类型名——`maximizer` / `leveler` → `compressor`、
  `auralenhancer` → `aural`、`loudnesscorrection` → `loudness`。App 只写当前名。
- **数值边界**：增益 `[-120, +48]` dB，滤波深切地板 -60 dB，拒绝 NaN/inf。限幅只在内存
  中执行，写回侧的限幅由 App 负责，DLL 不写文件。
- **段数上限**：每块 1–31 段（沿用 GraphicEQ 上限）。声道未声明时整设备 31 段。声明声道时每个
  声道 31 段。App 的 `applyPreset` / `addBand` 按同一口径校验。
- **指纹与热重载**：`spec()` 指纹不含 `name` / `group`，因此改名或改分组不触发 DSP 重建。
- **延迟上报**：`latency()` 计入 wide FIR 与分块 FFT 的固定延迟。单声道直通。

## 10 · 测试与排障

测试规模与运行方式：

```bash
cargo test              # 580 passed（1 ignored）；release：570 passed（1 ignored）
cargo build --tests     # 构建测试目标（预期 0 告警）
cargo clippy --all-targets -- -D warnings   # 预期退出码 0
```

- 部分用例写入 `HKCU\SOFTWARE\VxAPO`（注册表往返），因此需要写权限。它们不触碰 `HKLM` 与
  真实端点槽位。
- `install/device/*` 的枚举用例在无设备或无权限环境下仍返回 `Ok`（可能为空列表）。

RT 契约与诊断口径（`pipeline/realtime/contract.rs`、`object/apo/process.rs`）：

- `RtSafe` 约束实时可达方法（`Filter::process` / `Chain::process` 可达），`RtCopy` 约束
  值语义类型；控制路径方法（`new` / `initialize` / `set_channel_indices` /
  `fixed_channel_indices` / `reset`）可分配与重建状态。`child_apo` 经 `OnceLock::get()` 无锁
  读取；`apo_process_inner` 仍每帧取 inner 互斥锁，属已知边界（见 §4）。
- debug 构建下 `apo_process` 创建 `RtGuard` 建立线程局部、深度计数的 RT 上下文；
  `apo_process_inner` 以 `rt_assert_in_rt!` 断言处于 RT 上下文，
  `object/apo/reload.rs::hot_reload_impl` 以 `rt_require_non_rt!` 断言不在 RT 上下文。
  断言只在显式标注处生效，release 下编译为空操作。
- `UnlockForProcess` 写一行 `UNLOCK` 诊断日志：
  `calls=[(seq,frames,in_flags,in_peak,out_flags,out_peak) ...]` 记录最近 8 次调用；
  `hot=(out,in,call)` 是锁定周期内输出峰值高水位、对应帧的输入峰值与调用序号；
  `silent_dirty=(calls,max_in)` 统计标为静音但内容非零的输入；
  `clamped=(normal,rt)` 统计帧数截断。`calls` 首列是同一锁定周期内从 1 起逐次递增的
  调用序号，由 RT 侧自维护，不读系统时钟；`hot` 第三项是同一序号。
  日志只含调用序号、峰值、脏静音计数与帧数截断计数，不含时钟耗时或秒级时间戳字段。

| 现象 | 排查方式 |
|---|---|
| 安装后无效果 | `vxapo-cli snapshot diff -d <device>` 确认槽位是否写入；`vxapo-cli list` 查看「槽位失守」标记 |
| 音频异常（爆音 / 杂音） | 确认热重载是否被反复触发（编辑器重复写文件）；内容未变时不应重建链 |
| 需要 RT 实际数据 | RT 转储：`HKLM\SOFTWARE\VxAPO\RtDumpSecs`（DWORD）设为秒数 > 0，前 N 秒逐帧写入 `C:\ProgramData\VxAPO\rt_dump_*.f32`（`[in_L, in_R, out_L, out_R]`）。RT 路径只写内存，落盘在控制线程；分析后应删除该值 |
| 热重载 / 协商过程 | 驱动诊断日志 `diag.log`（路径解析见 `object/apo/config.rs`） |
| 参数范围与默认值 | `vxapo-cli effects schema --json`（与 App 参数界面同源） |

## 11 · 参考与致谢

**Equalizer APO**：本项目的以下做法参考了
[Equalizer APO](https://sourceforge.net/projects/equalizerapo/) 的公开实践：逐设备注册
APO 槽位的安装模型、以配置文件驱动 DSP 的思路、31 段 GraphicEQ 上限、事件驱动的配置热重载
（对齐其 notification thread 模式）、聚合委托语义、安装后验证流程。
**VxAPO 是独立实现，不含 Equalizer APO 任何代码**。Equalizer APO 由 Jonas Thedering
开发，GPL-2.0 许可。

**算法参考**：混响算法依据 Jon Dattorro《Effect Design Part 1》公开论文实现。拓扑正确性
已与 ValleyRackFree（GPL-3.0-or-later）及 johnhw/dattoro_reverb（MIT）交叉核对。本仓库是
独立的 Rust 实现。

## 文档与许可

- 项目文档：[`../vxapo-docs`](../vxapo-docs)，模块规范见
  [`../vxapo-docs/driver`](../vxapo-docs/driver)。
- 许可证：GPL-3.0-or-later（全文见 [`LICENSE`](LICENSE)）。
  Copyright (C) 2026 VxAPO。本程序**不提供任何担保**，详见 GPL-3.0 第 15、16 条。

---

<a id="vxapo-driver-english"></a>

# VxAPO Driver

<!-- Badges (TODO): CI status · license · latest release -->

[中文](#vxapo-driver) · [English](#vxapo-driver-english)

Per-endpoint real-time audio processing inside the Windows audio engine (`audiodg`).
VxAPO Driver registers and is loaded as a standard APO (Audio Processing Object), reads
`C:\ProgramData\VxAPO\{GUID}\config.toml` per endpoint, and processes audio frame by frame.
Configuration is a read-only input. Only the CLI (elevated) and the App write files, and the
DLL never modifies them.

Reading order: implementation notes → differences from Equalizer APO → architecture →
real-time contracts → configuration → effects and support surface → performance →
getting started → cross-component contracts → testing and troubleshooting → references.

> **Read [`AGENTS.md`](AGENTS.md) before working in this repository** (for humans and AI):
> formatting is decided solely by `cargo fmt`, run `git config core.hooksPath .githooks`
> once per clone, the `dead_code` annotation policy, the real-time contract integration
> points, and the quality baselines that must not regress.

## 1 · Implementation notes

The project answers one question: **can driver-level real-time audio processing be written
entirely in Rust while respecting the existing COM/APO contracts instead of bypassing
them.** This section lists the practices and where each can be checked.

| Practice | What it means | Where to check |
|---|---|---|
| Implements the standard APO contracts and is loaded by the engine | Implements `IAudioProcessingObject` / `…RT` / `IAudioFormat` / `IPropertyStore`, works in aggregated mode (`pUnkOuter` non-null); exports `DllGetClassObject` / `DllRegisterServer` and tracks instance/lock counts for `DllCanUnloadNow` | `object/apo/`, `object/dll_exports.rs`; registry entry `HKLM\SOFTWARE\…\AudioEngine\AudioProcessingObjects\{CLSID}` |
| Install/uninstall as transactions with a post-install self-check | `install --verify`: stop/start audio service → `CoCreateInstance` → `GetMixFormat` → `Initialize` → `test_pipe`; after uninstall the slots and `childApoKeyExists` are restored and the device config is byte-identical to its starting state | `install/selector/operation.rs`; CLI `vxapo-cli install --verify` |
| Typed windows-rs bindings instead of hand-written COM plumbing | APO interfaces from windows-rs 0.62 `Win32::Media::Audio::Apo` (incl. `*_Impl` traits); `ClassFactory` uses `#[implement]` for vtables and reference counting | `object/factory.rs` |
| `unsafe` confined to the FFI boundary, documented per site | 515 occurrences / 43 files (mostly `aggregate/vtable.rs`, `audiodg/service.rs`, `dll_exports.rs`, `factory.rs`, `process/rt_process.rs`) with 412 `// SAFETY:` notes; the only hand-written vtable offsets are in the COM aggregate shell (the engine requires fixed multi-interface offsets there), with the layout rationale documented on site | `src/` (search `unsafe`), `object/apo/aggregate.rs` |
| Real-time constraints encoded in the type system | `unsafe trait RtSafe` constrains RT-reachable methods (reached through `Filter::process` and `Chain::process`) to no allocation, no locking, no I/O and no panics; the `Filter` trait is bounded by it, and `Chain` plus every built-in filter implement it. `RtCopy` constrains value types; `RealtimeContext` is a zero-sized compile-time witness and the RT entry creates `RtGuard` to mark RT context; release builds use `panic = "abort"`; zero-allocation chain | `pipeline/realtime/`, `pipeline/chain.rs` |
| Tests and warning-free builds as the regression baseline | **580** tests pass (1 ignored, hardware-dependent); release: 570 passed / 1 ignored; `cargo build` and `cargo build --tests` report zero warnings; `cargo clippy --all-targets -- -D warnings` exits 0 | `cargo test`, `cargo test --release`, `cargo build --tests`, `cargo clippy` |

## 2 · Differences from Equalizer APO

Both projects address system-wide, per-endpoint, script-driven audio processing, along
different routes. Only the **differences** are listed.

| Aspect | Equalizer APO | VxAPO |
|---|---|---|
| Config carrier | `config.txt` line-command syntax (`GraphicEQ:` etc.) | One TOML per endpoint; the old command set was removed entirely, with `vxapo-cli config convert` for one-time migration |
| Syntax errors | Lines without a colon are **silently skipped** (`FilterEngine.cpp` 329-330: nothing parsed and no error when `pos == -1`) | TOML parse failures raise `TomlError`; model validation failures raise `ModelError`; the whole file fails and produces no spec (intentionally stricter) |
| Install mode detection | `load()` 396-413 (C41-C44) auto-detects LfxGfx / SfxMfx / SfxEfx | Ported as `slots::detect_install_mode`, with the decision changed to "paired VxAPO CLSIDs" (EDIFIER evidence: arbitrary GUIDs in slots misdetect as SfxMfx) |
| Child APO registry | `APP_REGPATH = HKLM\SOFTWARE\EqualizerAPO` (`RegistryHelper.h` 33), `childApoPath` (`DeviceAPOInfo.cpp` 43), value names `PreMixChild` / `PostMixChild` (`DeviceAPOInfo.cpp` 558-563) | Same mechanism but with an **isolated path**: `HKLM\SOFTWARE\VxAPO\Child APOs\{deviceGuid}`; reading or writing EAPO's path is prohibited (it would corrupt EAPO's install record) |
| Slot value types | `REG_SZ` GUID strings observed from third parties | Accepts both (`REG_SZ` and 16-byte LE `REG_BINARY`) and normalises the all-zero GUID to "no APO" |
| Config hot reload | `notificationThread`: `FindNextChangeNotification` + `WaitFor` with a 10 ms window to merge the editor's "temp file + rename" | `config/watcher.rs` mirrors it: event-driven (not polling), 10 ms dedup, idempotent skip via the `spec()` fingerprint |
| Post-install self-check | `CoCreateInstance` validation | Same mechanism, extended into a loop: stop/start service → `CoCreateInstance` → `GetMixFormat` → `Initialize` → `test_pipe` |
| Service control and pipe ACL | `ServiceHelper` stop/start sequence; pipe DACL grants `Everyone` | Same sequence and DACL |
| Convolution and latency | GraphicEQ: logarithmic frequency interpolation, minimum-phase FIR, 1024-point direct convolution; `libHybridConv` for partitioned convolution; `GetLatency` returns 0 with no child | Same approach: IIR (RBJ) below 200 Hz, minimum-phase FIR at/above 200 Hz, partitioned FFT above 2048 taps; `wide` uses a linear-phase FIR crossover; latency reporting in §9 |
| Device state | `DEVICE_STATE_DISABLED` / `DEVICE_STATE_NOTPRESENT` | `is_disabled()` / `is_unplugged()` with the same checks |
| License | GPL-2.0 (© Jonas Thedering) | GPL-3.0-or-later, independent implementation, no EAPO code |

`vxapo-docs/driver/zh/配置与DSP设计.md` §5 ("EqualizerAPO 行为参考") records the EAPO-side
behaviour, and the architecture and module specs under `vxapo-docs/driver` repeat the details. The
`Equalizer 行为文档` document no longer exists. Four comparable mechanisms remain: child APO
creation and delegation, install mode detection, slot backup and restore, and post-install
self-check.

## 3 · Architecture

Inside the driver, code is split by real-time eligibility.

| Path | Entered | Modules |
|---|---|---|
| Real-time | every frame (`APOProcess`) | `pipeline/realtime/` (`RtSafe` / `RtCopy` contracts, compile-time witness, lock-free ring buffer), `pipeline/dsp/` (effect chain; the 7 effects are listed in §6) |
| Control | initialization, hot reload, diagnostics | `object/apo/` (APO object, aggregate shell, child APO, negotiation, hot reload, RT dump), `config/` (TOML → chain model, validation, directory watcher), `install/` (enumeration, slots, install transaction, stale migration), `sys/` (COM, registry, audio-format constants), `telemetry/` (logging, panic records), `utils/` (ring buffer, alignment, GUID, error types) |

The real-time path depends only on `pipeline/`. The driver enters `install/` and `sys/` during
initialization and installation only. Module tree, dependency rules and the three data flows
(install / config load / real-time processing) are in
[`../vxapo-docs/driver/zh/架构与模块规范.md`](../vxapo-docs/driver/zh/架构与模块规范.md).

## 4 · Real-time contracts (`src/pipeline/realtime/`)

The type system expresses real-time safety. It does not depend on convention:

- `unsafe trait RtSafe` constrains **RT-reachable methods**: methods reached through
  `Filter::process` and `Chain::process` only compute and update state, only touch their own
  state, pre-allocated read-only data and caller-provided slices, and never allocate, lock,
  perform I/O, panic or call methods outside the same contract. The `Filter` trait is bounded
  by `RtSafe`; `Chain` and every built-in filter (`PassthroughFilter`,
  `ChannelScopedFilter`, `GainFilter`, `BiquadFilter`, `AuralEnhancerFilter`,
  `CompressorFilter`, `LoudnessFilter`, `HybridPeqFilter`, `ReverbFilter`, `WideFilter`)
  implement `RtSafe`, asserted at compile time by `rt_safe_compile_time_witnesses` in
  `contract.rs`. `new` / `initialize` / `set_channel_indices` / `fixed_channel_indices` /
  `reset` are control-path methods and may allocate temporary buffers and state. `RtCopy`
  constrains value types usable on the RT path (`Copy` with only `RtSafe` fields).
- `RealtimeContext` is a zero-sized witness. It has no fields and no user-reachable
  constructor, and the RT harness passes it by reference. Its presence on the call path
  means "this configuration serves the real-time path". It moves runtime assertions to
  compile time.
- Denormal protection: the RT entry sets hardware FTZ/DAZ (`math.rs`). The output side
  keeps an `is_finite` guard.
- Zero-allocation chain: `buffer` / `interleave` / `ring` allocate during initialization.
  The chain reuses them every frame.
- Release builds use `panic = "abort"`. No unwinding call can occur on the RT path.
- **Known boundary**: `child_apo` is read lock-free via `OnceLock::get()`.
  `apo_process_inner` still takes the `ApoObjectInner` mutex on every frame, and performs
  transition mixing, reload triggering and call statistics under the lock. `RtSafe` covers the
  filter chain and `Chain::process`, not this object-glue lock. Heavy chain destruction, file
  I/O and flushing run on the control thread outside or under the lock. Debug-build RT
  assertions fire at explicit `rt_require_non_rt!` / `rt_assert_in_rt!` sites; they are not an
  automatic trap on every lock.

## 5 · Configuration model and hot reload (`src/config/`)

- Model conversion: TOML `FileModel` → DSP `ChainModel` (`version` / `enabled` / `[meta]` /
  `[[effects]]`). The parser drops UI metadata such as `name` / `group`, so the DSP
  fingerprint never changes with a rename.
- Validation and clamping: the config layer validates channel names, parameter ranges and
  PEQ band counts. The cap applies per block: 1–31 bands. Blocks **without** a declared
  channel share one 31-band budget. Blocks **with** a declared channel get 31 bands each
  (`L 20 + R 20` is valid). The layer clamps out-of-range values in memory only and never
  writes them back.
- PEQ block merge: adjacent, enabled PEQ blocks on the same channel merge into a single FIR.
  Cascading 31 bands separately gives N independent 1024–8192-tap convolutions, and the
  real-time cost grows with the band count (17 ms measured at 384 kHz with 31 bands, above a
  10 ms budget). After the merge the response is identical (a dB sum) and the phase is a
  single minimum-phase response, so the cost returns to one FIR.
- Hot reload: `FindFirstChangeNotificationW` watches the directory (10 ms dedup, which
  merges the editor's "temp file + rename" pattern). A 128 KB content gate, a re-parse and
  a per-item comparison against the `active_spec` fingerprint follow. The chain skips
  unchanged content. Changed content switches over through a dual-chain transition
  (`transition.rs`) to avoid clicks.
- Master switch `enabled = false`: the whole chain passes audio through. The file content
  stays, but validation ignores it.

## 6 · Effects and support surface

| Effect | Implementation |
|---|---|
| `peq` | Hybrid PEQ: IIR (RBJ bilinear) below 200 Hz, minimum-phase FIR at/above 200 Hz; partitioned FFT for high sample rates / long IRs; ≤ 31 bands; peaking / low_shelf / high_shelf / low_pass / high_pass |
| `preamp` | Reference-level gain (-120..+48 dB), peak alignment |
| `aural` | Harmonic exciter: 2nd-order Butterworth high-pass → level-independent soft saturation (odd-order tanh + half-wave-rectified even order, DC-blocked) → wet/dry mix |
| `reverb` | Dattorro plate reverb: 4-stage AllPass diffusion plus dual cross-coupled feedback loops (modulated AllPass → main delay → in-loop filtering → diffusion → tail delay) with 14-tap output; room size / decay / damping / bandwidth / density / pre-delay / modulation |
| `compressor` | All-channel instantaneous power feeds two detectors. A slow loudness axis (mean-square, 0.5 s rise / 0.2 s fall, plus 10 dB crest compensation) drives the curve. Gain stays nearly constant at the note scale, so peaks travel with their bodies and the crest stays intact. The peak envelope only caps `lift` with instant attack, so loud transients drop the boost. The fixed 3 dB soft-knee curve cuts above threshold by ratio while `lift` raises quiet content below. Gain smoothing runs in dB domain with a 1–100 ms attack. Release stays automatic: 100 ms / 600 ms poles whose slow weight follows the cube of reduction depth. `mix` blends dry and wet, and the design needs no makeup. |
| `wide` | A linear-phase FIR crossover (Kaiser) splits the signal: the low band goes through an RBJ low shelf, the high band into M/S. Its corner is `crossover_hz`, its Q stays at 0.707, and its depth is `low_shelf_depth_db` × `gain`. The shelf sits on the rebuilt dry sum so the crossover branches stay symmetric. Mid runs air absorption (4k–5.5k shelf plus a 2nd-order Bessel low-pass at 10k–16k on the f² curve) that pushes the center back. Side content neither gains nor loses level. Above 1.5 kHz it gets ITD fractional-delay decorrelation. `side_itd` acts as a wet amount from 0 (no shift) to 1 (full ITD). It scales a pure fractional delay (0.10 / 0.15 ms) rather than summing dry and wet, so no comb notches appear. The processing delta passes a 1st-order high-pass at the crossover, then a soft-knee limiter guards the output. |
| `loudness` | Loudness compensation: 1/3-octave GraphicEq **approximating** the ISO 226 equal-loudness curves by target/reference phon (simplified, no full table lookup; full lookup and curve fitting are tracked in the `CHANGELOG.md` roadmap) |

The support surface follows. Each row names the implementation location.

| Item | Range | Where implemented |
|---|---|---|
| Sample rate | no hard limit (negotiation only checks the float format and 1–8 channels) | `object/apo/negotiate.rs` |
| Channels | 1 – 8 (incl. 7.1) | same; channel names derived from `dwChannelMask` |
| Bit depth | 16 / 24 / 32-bit on the engine side; 32-bit float internally and on the connection format | `pipeline/context.rs`; `negotiate.rs` checks `WAVE_FORMAT_IEEE_FLOAT` |
| Direction | Render and capture endpoints | `pipeline/context.rs` (`DeviceType::Render / Capture`) |
| Install mode | `LfxGfx` (Win8.1+ legacy slots) / `SfxMfx` (Win11 Bluetooth) / `SfxEfx` (default) | `install/device/slots`, `install/selector` |
| OS | Windows 8.1+; LFX/GFX need 8.1+, SFX slots need Win10+, Bluetooth MFX needs Win11 | `install/device/info.rs` (`is_windows_version_at_least(6,3,9600)`) |

## 7 · Performance

- **SIMD dot products (AVX2 + FMA) enabled during PEQ initialization**: a 1024-tap
  pass-through chain dropped from **3.2 ms / 480 frames** (scalar) to **0.1 ms**, removing
  the audible artefact caused by real-time underruns during initialization (commit
  `c89c959`).
- **Zero-allocation DSP chain**: buffers / interleave / ring are pre-allocated at init, and the
  chain reuses them per frame. `Filter::process` and `Chain::process` perform no heap
  allocation, locking, I/O or panics; the per-frame inner mutex boundary at the object
  entry (`child_apo` is read lock-free via `OnceLock`) is described in §4.
- **Adaptive FIR**: bands with `fc ≥ 200 Hz` generate min-phase FIRs cached in-process per
  (band fingerprint, sample rate). Taps number 1024–8192: direct convolution up to 2048,
  partitioned FFT above that.
- **Idempotent hot reload**: unchanged content is skipped by `spec()` fingerprint, so the
  DSP chain is not rebuilt.

## 8 · Getting started

Prerequisites: Windows 8.1+ and a Rust (MSVC) toolchain. The driver is not installed on its
own. The CLI or App deploys it.

```bash
# Build the driver DLL
cargo build --release           # produces vxapo_driver.dll

# Install onto a target endpoint (the CLI registers the vxapo_driver.dll
# sitting next to its own executable as a COM class)
vxapo-cli list                                  # find the device (index or {GUID})
vxapo-cli install -d 0 --mode SfxEfx --verify   # install with closed-loop verification

# Inspect changes / uninstall
vxapo-cli snapshot diff -d 0
vxapo-cli uninstall -d 0
```

- Config directory: `C:\ProgramData\VxAPO\{endpoint GUID}\config.toml` (a default chain is
  used when absent).
- Full command reference: [`../vxapo-cli`](../vxapo-cli) and
  [`../vxapo-app`](../vxapo-app). The driver has no CLI entry point.

## 9 · Cross-component contract alignment

App, CLI and Driver share one configuration contract and must stay consistent:

- **Config contract**: `version = 1`, top-level `enabled`, `[meta]`, `[[effects]]`. PEQ
  blocks always carry `crossover_hz = 200`. `channels` declares the scope (default = all).
- **Type compatibility**: the driver maps legacy names automatically — `maximizer` /
  `leveler` → `compressor`, `auralenhancer` → `aural`, `loudnesscorrection` → `loudness`.
  The App writes current names only.
- **Numeric bounds**: gain `[-120, +48]` dB, filter deep-cut floor -60 dB, NaN/inf rejected.
  The driver clamps in memory only, the App clamps on write, and the DLL never writes files.
- **Band limit**: 1–31 bands per block (inherited from GraphicEQ). With no declared channel,
  the device limit is 31 bands. With declared channels, each channel gets 31 bands. The App's
  `applyPreset` / `addBand` check the same scope.
- **Fingerprint and hot reload**: `spec()` fingerprints exclude `name` / `group`, so renaming
  or regrouping does not rebuild the DSP chain.
- **Latency reporting**: `latency()` accounts for the fixed delay of the wide FIR and
  partitioned FFT. Mono passes through.

## 10 · Testing and troubleshooting

Scale and invocation:

```bash
cargo test              # 580 passed (1 ignored); release: 570 passed (1 ignored)
cargo build --tests     # build test targets (expect zero warnings)
cargo clippy --all-targets -- -D warnings   # expect exit 0
```

- Some cases write `HKCU\SOFTWARE\VxAPO` (registry round trips) and need write access. They
  do not touch `HKLM` or real endpoint slots.
- Enumeration cases under `install/device/*` still return `Ok` (possibly an empty list)
  without devices or permissions.

RT contract and diagnostics (`pipeline/realtime/contract.rs`, `object/apo/process.rs`):

- `RtSafe` constrains RT-reachable methods (reached through `Filter::process` /
  `Chain::process`); `RtCopy` constrains value types. Control-path methods (`new` /
  `initialize` / `set_channel_indices` / `fixed_channel_indices` / `reset`) may allocate and
  rebuild state. `child_apo` is read lock-free via `OnceLock::get()`; `apo_process_inner`
  still takes the inner mutex every frame, which is a known boundary (see §4).
- In debug builds `apo_process` creates an `RtGuard` that establishes a thread-local,
  depth-counted RT context; `apo_process_inner` asserts RT context with `rt_assert_in_rt!`,
  and `object/apo/reload.rs::hot_reload_impl` asserts non-RT context with
  `rt_require_non_rt!`. Assertions act only at explicitly annotated sites and compile to
  no-ops in release.
- `UnlockForProcess` writes one `UNLOCK` diagnostics line:
  `calls=[(seq,frames,in_flags,in_peak,out_flags,out_peak) ...]` holds the last 8 calls;
  `hot=(out,in,call)` is the output-peak high-water mark of the lock cycle, the input peak of
  that frame and its call sequence number; `silent_dirty=(calls,max_in)` counts inputs flagged
  silent with non-zero content; `clamped=(normal,rt)` counts frame truncation. The first
  column of `calls` is a call sequence number starting at 1 and incrementing per call within
  one lock cycle, maintained on the RT side without reading the system clock; the third item
  of `hot` uses the same sequence number. The log carries only call sequence numbers,
  peaks, dirty-silent counters and frame-truncation counters; it has no clock-duration or
  wall-clock second fields.

| Symptom | What to check |
|---|---|
| Installed but inaudible effect | `vxapo-cli snapshot diff -d <device>` to confirm slots were written; `vxapo-cli list` for "slot lost" markers |
| Audio artefacts (clicks / noise) | Check whether hot reload fires repeatedly (an editor rewriting the file); the chain should not rebuild when content is unchanged |
| Need real RT data | RT dump: set `HKLM\SOFTWARE\VxAPO\RtDumpSecs` (DWORD) to N seconds > 0; the first N seconds are written frame by frame to `C:\ProgramData\VxAPO\rt_dump_*.f32` (`[in_L, in_R, out_L, out_R]`). The RT path writes memory only; flushing happens on the control thread. Remove the value afterwards |
| Hot-reload / negotiation details | Driver diagnostics log `diag.log` (path resolution in `object/apo/config.rs`) |
| Parameter ranges and defaults | `vxapo-cli effects schema --json` (same source as the App parameter UI) |

## 11 · References and acknowledgments

**Equalizer APO**: the per-device APO slot installation model, config-file-driven DSP, the
31-band GraphicEQ limit, event-driven config hot reload (aligned with its notification thread
pattern), aggregate delegation semantics and the post-install verification workflow all
reference the public practice of
[Equalizer APO](https://sourceforge.net/projects/equalizerapo/).
**VxAPO is an independent implementation and contains no Equalizer APO code**. Jonas
Thedering develops Equalizer APO under GPL-2.0.

**Algorithm references**: the reverb follows Jon Dattorro's public paper "Effect Design
Part 1". Its topology came from cross-checks against ValleyRackFree (GPL-3.0-or-later) and
johnhw/dattoro_reverb (MIT). The implementation in this repository is independent Rust.

## Documentation and license

- Project documentation: [`../vxapo-docs`](../vxapo-docs). Module reference:
  [`../vxapo-docs/driver`](../vxapo-docs/driver).
- License: GPL-3.0-or-later (full text in [`LICENSE`](LICENSE)).
  Copyright (C) 2026 VxAPO. This program comes with **absolutely no warranty**; see
  sections 15 and 16 of GPL-3.0.
