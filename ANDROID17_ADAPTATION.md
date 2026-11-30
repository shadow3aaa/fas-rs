# fas-rs Android 17 (API 37) 适配说明

本版本（`v4.9.2`）在完整保留 `fas-rs` 核心帧感知调度（FAS）、Lua 扩展接口、Scene/vtools 功耗模式切换与温控机制的基础上，针对 **Android 17（API 37）** 底层变更完成了以下深度适配：

## 1. 修复 Android 17 `libgui.so` `Surface::queueBuffer` 符号变更导致的帧耗时失效
- **背景**：Android 17（如 `CP41.260831.016`）的 `/system/lib64/libgui.so` 移除了 `frame-analyzer 0.3.4` 硬编码的两个 C++ 修饰符号（`_ZN7android7Surface11queueBufferEP19ANativeWindowBufferi` 与 `_ZN7android7Surface11queueBufferEP19ANativeWindowBufferiPNS_24SurfaceQueueBufferOutputE`），导致原有 eBPF uprobe 无法挂载。
- **适配方案**（`src/framework/scheduler/frame_tracker.rs`、`src/framework/scheduler/mod.rs`、`src/framework/scheduler/looper/mod.rs`）：
  - 引入统一帧追踪封装 `FrameTracker`，零新增第三方 Crate 依赖，保持 `Cargo.lock` 完整兼容。
  - **Android 12–16**：检测到旧符号存在时继续无缝使用原版 `frame-analyzer` eBPF 后端，行为零变化。
  - **Android 17+（及修改了 `libgui.so` ABI 的 ROM）**：自动切换至内置的 `DynamicUprobeAnalyzer`：
    - 内置纯 Rust ELF64 `.dynsym` / `.dynstr` / `PT_LOAD` 解析器，结合 `/proc/<pid>/maps` 动态定位目标进程加载的 `libgui.so` 与精确文件偏移（`st_value - p_vaddr + p_offset`）。
    - 按优先级动态匹配 `Surface::queueBuffer(ANativeWindowBuffer*, ...)` 新重载、`Surface::hook_queueBuffer`（`ANativeWindow::queueBuffer` 稳定 C-ABI 虚表入口）、`Surface::queueBufferInternal` 及 `BufferQueueProducer::queueBuffer`。
    - 通过 Linux 内核 `perf_event_open`（读取 `/sys/bus/event_source/devices/uprobe/type`，开启 `inherit` 以覆盖游戏 RenderThread/Vulkan 渲染线程、`CLOCK_MONOTONIC` 时间戳与 `mmap` 环形缓冲区 + `poll` 阻塞等待）实时计算每帧耗时并向 `Looper` 输出完全一致的 `(pid, Duration)` 帧数据流。

## 2. 适配 Android 17 WindowManager 多窗口/桌面窗口化与 `dumpsys window` 解析
- **适配方案**（`src/framework/scheduler/topapp.rs`）：
  - 新增 `parse_a17_format`（优先于 `parse_a16_format` 与 `parse_a15_format`）：跳过系统属主的 `Splash Screen` / `Starting` 窗口，使用精确包名边界匹配避免前缀误判，且遇到不含 `mSession=` 的窗口块时继续向后扫描所有 `Window #` 节而非提前中止；同时支持 `mOwnerPid=` / `pid=` 格式。
  - 增强焦点应用识别：若 `mFocusedApp=` 为空（如 Android 17 桌面/多屏切换过渡态），自动回退解析 `mCurrentFocus=`。
  - 增加 `/proc/<pid>/cmdline` 最终兜底，确保任何 OEM Android 17 ROM 修改 `dumpsys` 输出格式时仍可解析前台游戏 PID。
  - 扩展小窗/桌面模式检测：覆盖 `WINDOWING_MODE_FREEFORM`、`DesktopModeWindowDecor`、`CaptionWindowDecoration` 及非零 `mFreeformState=`。
  - 增强 `TopAppsWatcher` 容错：`visible-apps` 失败时依次回退 `windows` 与 CLI `dumpsys window visible-apps`，连续失败后自动重连 `window` Binder 服务。

## 3. Android 17 系统环境与内核兼容性加固
- **cgroup v2 兼容**（`src/main.rs`）：后台分组写入依次兼容 `/dev/cpuset/background/cgroup.procs`、Android 16/17 统一层级 `/sys/fs/cgroup/background/cgroup.procs` 与 `/dev/cpuset/system-background/cgroup.procs`。
- **无 `/cache` 分区兼容**（`src/framework/scheduler/looper/clean.rs`）：绑定挂载掩码文件优先使用可写 tmpfs 路径 `/dev/fas_rs/.mount_mask_<value>`，避免现代 A/B 设备无 `/cache` 分区导致锁值失效。
- **新平台 SoC 温控节点与防崩溃**（`src/framework/scheduler/thermal.rs`、`src/framework/scheduler/looper/mod.rs`）：新增 `cpuss-`、`cpu_`、`soc_therm`、`soc-thermal`、`BIG`/`MID`/`LITTLE` 等节点识别，并在读取受限时优雅降级而不 panic。
- **含空格线程名解析修复**（`src/cpu_common/process_monitor.rs`）：通过 `rfind(')')` 解析 `/proc/<pid>/task/<tid>/stat`，避免线程名含空格导致 `utime`/`stime` 错位或越界。
- **模块安装与启动脚本加固**（`module/customize.sh`、`module/service.sh`）：为所有 Shell 变量加引号以防 `persist.sys.locale` 为空报错，新增 Android 17（API 37+）检测提示，并为缺少 `killall` 的系统提供 `pkill -x fas-rs` 兜底。

## 编译说明
请在配置好 Rust Nightly 与 Android NDK（`cargo-ndk`）及 Node.js（WebUI）的构建环境中运行：
```bash
cargo xtask build --release
```
生成的刷机包位于 `output/fas-rs(release).zip`。
