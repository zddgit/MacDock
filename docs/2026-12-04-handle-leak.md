# Windows 10 桌面卡顿与 C 盘空间异常下降故障报告

日期：2026-12-04  
影响版本：MacDock 0.6.2  
环境：Windows 10 Enterprise 22H2（build 19045），64 位

## 摘要

MacDock 运行时出现桌面卡顿，C 盘可用空间快速下降，退出程序后空间又恢复。实际原因不是临时文件或图标缓存，而是三个 Windows 内核句柄泄漏点：

1. 菜单栏在 `ABN_POSCHANGED` 回调中反复调用 `SHAppBarMessage`；
2. Genie 的全局低级鼠标钩子按鼠标事件泄漏 `Section` / `ALPC Port`；
3. Windows 10 不支持无边框窗口捕获，但实时玻璃仍在启动时安装全局窗口事件钩子并创建 D3D 设备。

三者都会持续创建内核共享内存节和 ALPC 端口，推高分页池与系统提交量，最终表现为系统卡顿和 C 盘空间下降。修复后，连续运行 60 秒句柄与磁盘占用保持稳定。

## 现象

- 程序运行一段时间后桌面明显卡顿。
- C 盘可用空间快速下降，严重时一次测试从约 52 GB 降到约 33 GB。
- 退出 MacDock 后，C 盘空间随即恢复。
- `genie.log` 出现 GPU 路径失败：

  ```text
  GPU genie failed, falling back to the CPU: 内存资源不足，无法完成此操作。 (0x8007000E)
  ```

- `hang.log` 出现主线程卡在 DWM 调用超过 2 秒的记录。

## 定位过程

### 1. 排除普通文件缓存

检查 `%APPDATA%\MacDock`、`%LOCALAPPDATA%\MacDock` 和 `%TEMP%`，没有发现会增长到数 GB 的临时文件；Genie 快照只有一个约 334 KB 的 PNG，且退出后会清理。

使用 Windows 性能计数器观察进程：

- 私有内存基本稳定在几十 MB；
- 句柄数持续增长；
- GDI 对象和 USER 对象保持稳定。

因此问题指向内核句柄，而不是普通堆内存或 GDI 泄漏。

### 2. 统计句柄类型

通过 `NtQuerySystemInformation(SystemHandleInformation)` 枚举目标进程句柄，再用 `DuplicateHandle` + `NtQueryObject` 读取类型。稳定增长的类型是：

- `Section`
- `ALPC Port`

修复前约 30 秒内：

| 指标 | 开始 | 结束 |
|---|---:|---:|
| 进程句柄数 | 590 | 3934 |
| `Section` | 198 | 1574 |
| `ALPC Port` | 103 | 791 |

这些对象不是普通文件，而是内核共享内存和通信端口，会占用分页池并推高系统提交量。

### 3. 追踪 `NtCreateSection` 调用栈

使用 Frida Hook `ntdll!NtCreateSection`，结合带符号的 release 构建定位调用来源。主要栈为：

```text
SHAppBarMessage
  <- macdock::taskbar::appbar_message
  <- macdock::menubar::MenuBar::reserve
  <- macdock::menubar::MenuBar::handle
```

关闭 Dock 自动隐藏、关闭实时背景和移除鼠标钩子做对照后，确认存在三个独立来源。

## 根因

### 根因一：菜单栏重复登记 AppBar

[src/menubar.rs:647](../src/menubar.rs#L647) 原先在每次 `ABN_POSCHANGED` 时调用 `MenuBar::reserve()`。任务栏自动隐藏会持续产生该回调，而每次登记都会执行：

```text
ABM_QUERYPOS
ABM_SETPOS
```

Windows 10 上这两类 `SHAppBarMessage` 调用会泄漏 `Section` 句柄。菜单栏顶部位置本身固定，该重复登记没有实际收益。

### 根因二：Genie 全局低级鼠标钩子

[src/genie.rs](../src/genie.rs) 原先启动独立的 `WH_MOUSE_LL` 全局钩子线程，用于在按住最小化按钮时提前显示 Genie 覆盖层。该钩子每收到鼠标事件都会在进程中留下成对的 `Section` / `ALPC Port` 句柄。

鼠标活动越频繁，泄漏越快。这是长时间使用时句柄快速增长的主要来源之一。

### 根因三：Windows 10 上的实时玻璃捕获

[src/backdrop.rs:186](../src/backdrop.rs#L186) 原先只检查 `GraphicsCaptureSession::IsSupported()`。该 API 在 Windows 10 返回可用，但后续的 `SetIsBorderRequired` 只存在于 Windows 11 / Server 2022（build 20348+），因此真正开始捕获时必然失败。

问题是失败之前，代码已经：

- 创建了 D3D 设备；
- 安装了四组全局 `SetWinEventHook` 窗口事件钩子。

这些全局事件钩子会持续接收窗口位置、显示、打开、关闭等事件，在 Windows 10 上造成额外的 `Section` / `ALPC Port` 泄漏。

### 关于 GPU 的“内存资源不足”

`genie.log` 中的 `0x8007000E` 是句柄和分页池耗尽后的结果，不是独立的 GPU 内存泄漏。主泄漏修复后，该错误不再作为根因处理。

## 修复

### 1. 停止菜单栏重复登记

[src/menubar.rs:647](../src/menubar.rs#L647)

`ABN_POSCHANGED` 不再调用 `reserve()`。AppBar 仍只在以下时机登记：

- 启动；
- 显示器或 DPI 变化；
- Explorer 重启。

### 2. 移除 Genie 全局鼠标钩子

[src/genie.rs:737](../src/genie.rs#L737) 不再启动 `WH_MOUSE_LL` 线程。

最初的修复同时删除了钩子线程、`armed` 状态、`TIMER_DISARM` 和相关消息，于是按住最小化按钮时的
“提前显示预览”也被去掉，点击最小化时窗口先消失一帧、动画才出来（闪一下）。后续改为用**原始输入**
（`RegisterRawInputDevices` + `RIDEV_INPUTSINK`）在独立线程上接收左键按下/抬起：

- 不安装任何钩子，`WM_INPUT` 直接发到本进程自己的窗口，不产生 `Section` / `ALPC Port`；
- 指针停在最小化按钮上时预绘快照，并在停留一小段时间（精确按钮 70ms、按标准位置猜的 120ms）后直接显示；
  点击本身有几十到上百毫秒，覆盖层总能先被合成，按下时窗口已经盖着；
- 按钮位置从实际最小化中学习：拒绝应答 `WM_NCHITTEST` 的自绘标题栏（Chromium、Tauri、资源管理器的标题栏）
  第一次最小化时记下 (dx, dy)，按进程持久化到 `%APPDATA%\MacDock\genie-cells.txt`，以后悬停即盖；
- 管理员权限窗口（Clash Verge 等）在 UIPI 下原始输入完全收不到，于是再用 `GetAsyncKeyState` 轮询物理按键
  兜底，并且这类窗口拒绝应答命中测试时，标题栏右上角的停留/按下也按候选按钮处理；
- 未绘制完的快照（96% 以上同色，白屏/黑帧）绝不显示，避免把刚打开的应用盖成“一片空白”；
- 松开在按钮上后有 450ms 保持期：资源管理器这类最小化要 130–220ms 的应用，期间指针离开按钮也不撤盖；
  窗口被拖动、最大化、隐藏到托盘则立即撤盖；`EVENT_SYSTEM_MINIMIZESTART` 一到就交给动画（第 3 帧起播）；
- 游戏模式下与钩子时期一样停用。

最小化与还原动画仍保留：

- 定时截取前台窗口快照；
- 收到系统 `EVENT_SYSTEM_MINIMIZESTART` 后调用 [Genie::on_minimize_start](../src/genie.rs#L1172)；
- 使用已有快照播放 Genie 动画。

### 3. Windows 10 禁用实时玻璃捕获

[src/genie.rs:174](../src/genie.rs#L174) 新增 `borderless_capture()`，按 Windows build 判断：

```rust
pub(crate) fn borderless_capture() -> bool {
    windows_build() >= 20348
}
```

[src/backdrop.rs:190](../src/backdrop.rs#L190) 在创建 D3D 设备和事件钩子之前直接返回：

```rust
if !crate::genie::borderless_capture() || !GraphicsCaptureSession::IsSupported().ok()? {
    return None;
}
```

Windows 10 因此不再加载任何实时玻璃捕获相关资源；Windows 11 / Server 2022 行为不变。

## 验证

使用真实用户配置运行修复后的 release 构建，每 10 秒采样一次：

| 时间 | 句柄数 | `Section` | `ALPC Port` | C 盘可用 |
|---|---:|---:|---:|---:|
| 10 s | 516 | 27 | 14 | 56,235 MB |
| 20 s | 565 | 33 | 17 | 56,235 MB |
| 30 s | 678 | 34 | 18 | 56,235 MB |
| 40 s | 673 | 36 | 18 | 56,235 MB |

修复前，同类测试在 30 秒内句柄即可从约 590 涨到 3900 以上；修复后进入稳定区间，C 盘可用空间不再下降。

其他验证：

- `cargo test --locked`：52 项通过，0 项失败，31 项按设计忽略。
- 重新构建：[target/release/macdock.exe](../target/release/macdock.exe)。
- 测试结束后执行 `macdock.exe --restore`，Windows 任务栏已恢复。

## 防回归建议

1. 不要在 `ABN_POSCHANGED` 等高频 AppBar 回调中重复调用 `SHAppBarMessage`。位置没有变化时直接返回。
2. 避免全局 `WH_MOUSE_LL`。需要鼠标按键时用 `RIDEV_INPUTSINK` 原始输入，或窗口事件 `SetWinEventHook`。
3. 系统能力判断不能只看单个 API 是否存在。Windows 10 上 `GraphicsCaptureSession::IsSupported()` 为真，不代表支持无边框捕获。
4. 对常驻进程增加句柄数诊断：例如启动 5 分钟后比较句柄增量，超过阈值时写入日志。
5. 排查句柄泄漏时，优先按类型统计 `Section`、`ALPC Port`、`Event`、`File`、`Key`，再对 `NtCreateSection` 等创建点做调用栈采样。

## 修改文件

- [src/menubar.rs](../src/menubar.rs)：停止在 `ABN_POSCHANGED` 中重登记顶部 AppBar。
- [src/genie.rs](../src/genie.rs)：移除全局鼠标钩子，改用 `RIDEV_INPUTSINK` 原始输入；增加 Windows build 判断。
- [src/backdrop.rs](../src/backdrop.rs)：Windows 10 跳过实时捕获初始化。
- [src/gfx.rs](../src/gfx.rs)、[src/flyout.rs](../src/flyout.rs)、[src/widgets.rs](../src/widgets.rs)、[src/wireless.rs](../src/wireless.rs)：保留此前 Windows 10 图标字体回退修复。

## 参考资料

- [SetWindowsHookExA function](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowshookexa)
- [The Final Windows Handle Leak Guide](https://aloiskraus.wordpress.com/2024/06/24/the-final-windows-handle-leak-guide/)
- [SHAppBarMessage function](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shappbarmessage)