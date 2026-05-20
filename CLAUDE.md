每次完成代码修改后，自动调用 /codex-review 进行复审。

## 环境

- 本机为无头 (headless) Linux 环境，没有显示服务器，无法直接启动 GUI 窗口
  （Tauri / X11 / Wayland 应用不能在此 shell 内交互验证）。需要 GUI 时只能
  做到编译通过 + 静态检查；运行验证须由用户在带显示的机器上完成。

## 目标平台

- **Windows 优先**：当某个 source / sink / 平台 API 在 Windows 与 Linux/macOS
  之间存在实现差异、能力差异或可行性差异时，**优先保证 Windows 上能跑、跑得
  好**；Linux/macOS 可以做到"能编译 + 功能降级"即可，不必为它们牺牲 Windows
  侧的设计。
- 跨平台抽象出现选型分歧时（例如窗口列表 / 进程枚举 / 全局热键 / 通知），按
  Windows 上最自然的 API 倒推接口形状，再为其它平台做适配，而不是反过来。
- 这条优先级**不**意味着放弃 Linux/macOS；它只是排序：Windows ≥ 其它。
