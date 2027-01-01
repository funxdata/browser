# TODO

本目录记录当前仓库在本机（Linux）环境下需要解决的长期任务与设计草案。每一项任务都应包含背景、现状代码位置、目标、验收标准和风险，便于后续逐条推进。

## 当前最核心问题

- [Linux 移除 WebKitGTK，改用 Chromium 内核](linux-chromium-backend.md) — **核心已完成，剩余 Wayland/拖放等项见文档**

## 目录约定

- 每个主题一个 Markdown 文件，文件名使用小写连字符。
- `README.md` 只保留索引与当前最高优先级。
- 任务完成后不直接删除文件：把状态改为"已完成"，并保留决策记录（尤其是后端选型、依赖变更、兼容性取舍）。
- 涉及代码位置的描述尽量带上路径与行号；行号可能随后续修改漂移，但路径与函数名应保持可检索。

## 本机环境快照（2026-01-02）

| 项目 | 现状 |
|---|---|
| 系统 | Ubuntu 24.04，内核 `7.0.0-44-generic`，`x86_64` |
| 显示 | `DISPLAY=:0`，`XDG_SESSION_TYPE=x11`，无 `WAYLAND_DISPLAY`（仅 X11 会话） |
| WebKitGTK / GTK | `webkit2gtk-4.1 2.52.6`、`gtk+-3.0 3.24.41` 已安装 |
| Chromium | `/usr/bin/chromium-browser`、`/snap/bin/chromium` 存在（snap 版，不能直接作为可嵌入内核复用） |
| CEF | 未安装任何 `libcef*` / CEF 运行库 |
| Rust | `cargo 1.99.0`、`rustc 1.99.0`；仓库 `rust-version = "1.92"` |
| 离线构建 | `cargo test --lib --offline` 失败：本地 registry 缓存缺少 dev-dependency `tao` |

> 注意：本机 `snap` 的 Chromium 不能作为 funxbrowser 的内嵌浏览器内核使用，需要独立引入 Chromium Embedded Framework（CEF）或同类可嵌入的 Chromium 分发。
