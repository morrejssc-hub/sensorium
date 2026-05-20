每次完成代码修改后，自动调用 /codex-review 进行复审。

## 环境

- 本机为无头 (headless) Linux 环境，没有显示服务器，无法直接启动 GUI 窗口
  （Tauri / X11 / Wayland 应用不能在此 shell 内交互验证）。需要 GUI 时只能
  做到编译通过 + 静态检查；运行验证须由用户在带显示的机器上完成。
