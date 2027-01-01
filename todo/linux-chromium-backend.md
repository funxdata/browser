# Linux 移除 WebKitGTK，改用 Chromium 内核

状态：**核心已完成（Linux 默认后端已切换为 CEF），剩余项见下方"进展记录"**
优先级：最高（本机最核心的架构问题）
涉及平台：Linux（先 X11，Wayland 后续）
关联文档：[TODO 索引](README.md)

## 进展记录（2026-01-02）

已完成：
- 新增 `src/chromium/`（`mod.rs`、`context.rs`、`protocol.rs`、`ipc.rs`），基于 `cef` crate（158.1.1 / CEF 158.0.7）实现 Linux 后端：X11 窗口嵌入、GTK `EventBox` 容器（`build_gtk`）、CEF 初始化/子进程入口（`cef_execute_process`）、状态栏/事件泵（`cef_do_message_loop_work` + GLib 定时泵）、自定义协议（`{scheme}://` ↔ `http://{scheme}.` 映射）、IPC（`window.ipc`）、初始化脚本、`evaluate_script_with_callback`、导航拦截、标题/页面加载事件、权限、下载、Cookie、新窗口请求、DevTools、缩放、打印、清空浏览数据等。
- 删除 `src/webkitgtk/` 与 `webkit2gtk`/`webkit2gtk-sys`/`soup3`/`javascriptcore-rs` 依赖；`Cargo.toml` 的 `os-webview` 改为启用 `cef`/`gtk`/`gdkx11`/`x11-dl`，保留 `linux-body` 作为兼容别名；`build.rs` 的 `cfg(gtk)` 别名改为 `cfg(chromium)` 并补充 Linux RPATH。
- `lib.rs`：Linux 平台类型从 `webkit2gtk::WebView` 改为 `cef::Browser`，公开 `cef_execute_process` / `cef_initialize` / `cef_do_message_loop_work` / `cef_shutdown` 与 `pub use cef`；更新文档、README、权限说明与 CI（改为 GTK3 + cmake/ninja 依赖）。
- 验证：`cargo test --lib`（19 通过，含新增协议 URL 重写与 base64 测试）、`cargo check --lib --no-default-features --features os-webview`、`--all-features`、`cargo check/build --examples --tests`、`cargo clippy --lib`、`DISPLAY=:0` 下运行自建 tao 检查程序（自定义协议、初始化脚本、IPC、`evaluate_script_with_callback`、标题/加载事件、Cookie 读写、`load_html`）与 `examples/custom_protocol`。

仍待完成 / 已知限制：
- Wayland（当前 `build_gtk`/X11 路径均拒绝非 X11 GDK display / 非 X11 窗口句柄）。
- `drag_drop_handler` 在 Linux CEF 后端被忽略（尚未实现）。
- `set_background_color` 运行时修改不支持（仅创建时 `with_background_color`/`with_transparent` 生效）。
- `NewWindowResponse::Create` 不支持（按 `Deny` 处理）；`with_related_view` 为空操作；`with_extensions_path` 仅对首个初始化 CEF 的 webview 生效。
- 默认禁用 GPU（`--disable-gpu`，可用 `FUNXBROWSER_CEF_ENABLE_GPU=1` 开启）；默认关闭 CEF sandbox（`no_sandbox=1`，可设置 `FUNXBROWSER_CEF_NO_SANDBOX=0` 在 CEF 启用 sandbox 构建时打开）。
- `WebContext::set_allows_automation` 对 CEF 为空操作；`with_user_agent` 通过请求头覆盖实现，非浏览器级 UA。

---

## 1. 背景与目标

funxbrowser 在 Linux 上的唯一后端是 WebKitGTK（`src/webkitgtk/`），强依赖 `webkit2gtk` / `gtk` / `soup3` / `javascriptcore-rs` / `gdkx11` / `x11-dl` 等。当前仓库在 Linux 上要跑起来，系统必须安装 `libwebkit2gtk-4.1-dev`（见 `README.md` 的 Linux Dependencies 与 `.github/workflows/build.yml`）。这带来几个长期问题：

1. **系统依赖重且版本碎片化**：不同发行版的 WebKitGTK 版本差异大，funxbrowser 中大量 `#[cfg(feature = "v2_42")]` / WebKit API 版本判断（例如 `src/webkitgtk/mod.rs:604`、`source` 注释中的 v2_40 要求）持续累积。
2. **渲染行为与其它平台不一致**：Windows 的 WebView2 基于 Chromium；macOS/iOS 是 WKWebView；Linux 是 WebKitGTK。同一份前端代码在三端的差异（自定义协议 Origin、CSP、初始化脚本注入时机、媒体、权限等）需要逐平台适配。
3. **发行与安装体验**：Linux 桌面/嵌入式场景下 GTK/WebKitGTK 的安装与 ABI 绑定是常见阻塞；如果能自带 Chromium 运行时，可以显著降低宿主环境要求。
4. **本机诉求**：本机（Ubuntu 24.04 / X11）已装有 WebKitGTK，但需求明确要求：**Linux 上移除 WebKitGTK，改用 Chromium 核心**。

**目标**：
- 在 Linux 上提供一个基于 Chromium（CEF / Chromium Embedded Framework）的 WebView 后端，对外仍使用现有的 `WebViewBuilder` / `WebView` API。
- 在开启 Chromium 后端时，**Linux 构建不再需要 `webkit2gtk`、`gtk`、`soup3`、`javascriptcore-rs` 等依赖**，且代码层面移除/隔离 `src/webkitgtk/` 的编译入口。
- 先在本机 X11 上跑通 `examples/simple.rs`、`examples/custom_protocol.rs`、`examples/async_custom_protocol.rs`、`examples/multiwebview.rs`、`examples/permission_handler.rs`；后续补齐 Wayland、拖放、下载、权限、cookie、print、DevTools。

**非目标（本任务暂不做）**：
- Windows / macOS / iOS / Android 的后端迁移。
- 在 Linux 同时保留 WebKitGTK 与 Chromium 两套实现长期并存（允许过渡期通过 feature 二选一，最终默认改为 Chromium）。
- 自研 Chromium 内核或基于 `chromiumoxide` 的 CDP 方案（后者是浏览器自动化协议，不是可嵌入的 WebView 内核，不满足当前 API 语义）。

---

## 2. 现状代码位置（迁移前需要改/删的接口点）

### 2.1 特性与依赖
- `Cargo.toml:26-40`：
  - `default = ["os-webview", "x11"]`
  - `linux-body = ["webkit2gtk/v2_40", "os-webview"]`
  - `os-webview = ["javascriptcore-rs", "webkit2gtk", "webkit2gtk-sys", "dep:gtk", "soup3"]`
  - `x11 = ["x11-dl", "gdkx11", "tao/x11"]`
- `Cargo.toml:50-59`：Linux/BSD 目标的 `javascriptcore-rs`、`webkit2gtk`、`webkit2gtk-sys`、`gtk`、`soup3`、`x11-dl`、`gdkx11`、`percent-encoding`、`dirs`。
- `build.rs:117-127`：根据目标平台注入 `cfg(linux)` 与 `cfg(gtk)`（`alias("gtk", cfg!(feature = "os-webview") && linux)`），并处理 `macos_12_unavailable`、Android Kotlin 模板生成。
- `Cargo.toml:226-228`：`[lints.rust.unexpected_cfgs] check-cfg = ["cfg(linux)", "cfg(gtk)"]`。

### 2.2 平台选择与模块入口（`src/lib.rs`）
- `src/lib.rs:345-355`：`custom_protocol_workaround`（仅 windows/android/test）、`inject_initialization_scripts`（android/test）、`permissions`、`proxy`、`web_context`、`util` 的 `cfg` 边界。
- `src/lib.rs:371-377`：`#[cfg(gtk)] pub(crate) mod webkitgtk;` 与 `use webkitgtk::*;`。
- `src/lib.rs:392-401`：Windows 的 `webview2` 模块引入方式可作为新后端的写法参考。
- `src/lib.rs:2065-2076`：`PlatformSpecificWebViewAttributes` 的 Linux 版本，目前包含 `extension_path` 与 `related_view: Option<webkit2gtk::WebView>`。
- `src/lib.rs:2085-2135`：`WebViewBuilderExtUnix` / `Build` 的 `build_gtk<W: IsA<gtk::Container>>`、`with_extensions_path`、`with_related_view`（`with_related_view` 类型直接引用了 `webkit2gtk::WebView`，需替换）。
- `src/lib.rs:460-533`：`NewWindowResponse::Create`、`NewWindowOpener`（其中 `webview`/`environment`/`target_configuration` 按平台区分，Linux 引用 `webkit2gtk::WebView`）、`NewWindowFeatures` 需要重新设计 Linux 上的形态。
- `src/lib.rs:2488-2534`：`WebViewExtUnix` trait（`new_gtk`、`webview`、`reparent`，`webview()` 返回 `webkit2gtk::WebView`）。
- `src/lib.rs:2392-2397`：`webview_version()` 调用各平台 `platform_webview_version()`。
- `src/web_context.rs:5-6,53-60`：`WebContextImpl`（GTK 分支）与 `new_ephemeral`。
- `src/error.rs:8-22`：Glib/X11 相关错误变体（`GlibError`、`GlibBoolError`、`MissingManager`、`X11DisplayNotFound`、`XlibError`）。
- `src/permissions.rs`：`PermissionKind` 各平台的文档说明（Linux 使用 `GeolocationPermissionRequest` 等 WebKitGTK 类型）。
- `src/proxy.rs`：`ProxyConfig`（Chromium 可通过命令行 `--proxy-server` 或首选项接入）。

### 2.3 WebKitGTK 实现（迁移后删除或隔离）
- `src/webkitgtk/mod.rs`（约 1565 行）：`InnerWebView`、`new_x11`、`new_gtk`、`create_webview`、`set_webview_settings`、`attach_handlers`、IPC、自定义协议注册、X11 容器窗口、bounds/visible/focus、cookie 读写、打印、devtools、`platform_webview_version`、`SendEnteredSpan`、`scale_factor_from_x11`、`ffi::CookieManageExt` 与 GTK 布局测试。
- `src/webkitgtk/web_context.rs`（403 行）：`WebContextImpl`、`register_uri_scheme`、`load_uri`、`register_automation`、`register_download_handler`、`MainThreadRequest`。
- `src/webkitgtk/drag_drop.rs`、`src/webkitgtk/synthetic_mouse_events.rs`。
- `src/web_context.rs` 中的 `#[cfg(gtk)]`、`src/lib.rs` 中的 `#[cfg(gtk)]` 分支。

### 2.4 示例与基准中依赖 Linux/WebKitGTK/GTK 的部分
- `examples/gtk_multiwebview.rs`、`examples/gtk_opengl.rs`、`examples/reparent.rs`、`examples/multiwebview.rs`、`examples/custom_protocol.rs`、`examples/async_custom_protocol.rs`、`examples/permission_handler.rs`、`examples/cookies.rs`、`examples/simple.rs`、`examples/winit.rs`、`examples/wgpu.rs`、`examples/transparent.rs`、`examples/custom_titlebar.rs`、`examples/window_border.rs`、`examples/multiwindow.rs`、`examples/streaming.rs`。
- `bench/`（独立 workspace）下的测试应用也需要能选择 Chromium 后端。
- `.github/workflows/build.yml:33-40`：Linux 安装 `libwebkit2gtk-4.1-dev`；测试步骤在 Linux 使用 xvfb 跑 `--ignored` 的 GTK 测试。
- `README.md` / `src/lib.rs` 文档中的 Linux Dependencies 与 Feature flags 章节（`linux-body`、`os-webview` 等）。

---

## 3. 技术选型待决点

写入代码前需要先确定并记录结论（建议先放在本文件顶部作为 ADR）：

- [ ] **内核封装方式**：
  - A. 使用社区 `cef` / `cef-rs` 绑定（注意版本与维护状态）。
  - B. 直接对 CEF C API 做 `-sys` 绑定（`libcef`），自己封装一层安全接口。
  - C. 其他方案（如 `tauri-runtime` 生态内已有 Chromium 方案？需评估）。
  - 倾向：优先 B 或经过验证的 A，避免引入不稳定的高层封装；CEF 版本与 Chromium 版本绑定关系要写入文档。
- [ ] **CEF 二进制获取与构建**：
  - 从 CEF 官方构建（cef-builds）下载指定版本的标准分发，放入 `target/cef` 或通过环境变量 `CEF_PATH` 指定。
  - `build.rs` 检测/校验 CEF 目录（`libcef.so`、`icudtl.dat`、`resources/*.pak`、`locales/*.pak`、`v8_context_snapshot.bin`、`chrome-sandbox`）。
  - 开发环境（本机）安装方式；CI 缓存策略；是否随 crate 分发还是由应用打包。CEF 体积大（数百 MB 级），不能进 git。
- [ ] **feature 命名与兼容策略**：
  - 建议新增互斥 feature，例如 `linux-chromium`（默认 Linux 使用）与保留 `linux-webkitgtk` 用于过渡期；或将 `os-webview` 的含义按平台拆分。
  - 明确"移除 WebKitGTK"的完成定义：默认 Linux feature 不含任何 `webkit2gtk`/`gtk` 依赖，且 `#[cfg(gtk)]` 模块默认不编译；`linux-body`、`x11` 等对 WebKitGTK 的依赖要么改语义要么删除。
- [ ] **GTK 是否仍需保留**：`WebViewBuilderExtUnix::build_gtk` 依赖 `gtk::Container`。若 Linux 完全移除 GTK 依赖，需要为 Chromium 后端设计不依赖 `gtk` 的容器接口（原生 X11/Wayland 窗口句柄 / `HasWindowHandle`），或提供一个不依赖 `gtk` crate 的 `build_unix` 抽象。`winit` / `tao` 的集成方式要同步更新文档。

---

## 4. 核心工作拆解（按依赖顺序）

### 阶段 0：准备与验证环境（本机）
- [ ] 确认本机 X11 会话下能创建窗口并取得 `HasWindowHandle`（现有 `examples/simple.rs` 走 `winit`/`tao`）。
- [ ] 下载并验证 CEF 二进制可分发给本机：
  - 目标：`x86_64` Linux，CEF 标准发行包（含 `Debug`/`Release` 策略、沙箱文件）。
  - 验证 `libcef.so` 可被 `dlopen`，且与当前 glibc 兼容。
- [ ] 编写最小 CEF 探针（独立于 funxbrowser 的小程序或临时示例），在 X11 下：
  - 初始化 CEF（单进程/多进程两种模式）；
  - 创建 browser 并嵌入到指定 X11 子窗口；
  - 加载 `https://example.com` 与 `data:`/本地 HTML；
  - 确认关闭流程（`CefShutdown`）不崩溃。
- [ ] 记录探针结论：CEF 版本、启动参数、进程模型、是否需要 `--no-sandbox`（本机/snap 环境注意）。

### 阶段 1：依赖、feature 与 `build.rs`
- [ ] 新增 CEF 依赖（`cef`/`libcef-sys`/自建 `-sys`），按选型落位 `Cargo.toml` 的 Linux 分支。
- [ ] 设计并实现 feature 切换：
  - 例如 `default` 在 Linux 指向 `linux-chromium`；`webkitgtk` 相关依赖移入可选 feature。
  - 确保启用 Chromium 后端时 `cargo tree -e features` 不再出现 `webkit2gtk`、`gtk`、`soup3`、`javascriptcore-rs`。
- [ ] 调整 `build.rs`：
  - `alias("gtk", ...)` 不再默认在 Linux 生效；
  - CEF 路径检测、`cargo:rustc-link-search`、rpath（或文档说明运行时 `LD_LIBRARY_PATH`/打包方式）；
  - 更新 `Cargo.toml` 的 `check-cfg` 与 README 特性说明。
- [ ] 处理 `src/error.rs` 中 Glib/X11 错误项（Chromium 后端可返回新的 `CefError`/保留通用 `Error` 变体；避免无条件编译 gtk 类型）。

### 阶段 2：平台入口与事件循环（最大架构阻塞）
- [ ] 在 `src/lib.rs` 建立新的 Linux 后端模块（如 `src/chromium/` 或 `src/linux/`），并将 `#[cfg(gtk)]` 分支改为按 feature 选择：
  - `InnerWebView::new`、`new_as_child`、`new_gtk`（或替代 API）、`platform_webview_version`。
- [ ] 设计 CEF 应用初始化/消息循环集成：
  - `CefInitialize` 必须在主线程调用一次；`CefDoMessageLoopWork` / `CefRunMessageLoop` 与 tao/winit 事件循环的配合方式；
  - 子进程入口：`CefExecuteProcess` 必须在 `main`/应用启动早期执行（funxbrowser 作为库没有 `main`，需要提供公开初始化函数或宏，文档与 `examples`/Tauri 集成方式同步）。
  - 多 webview、多窗口下的 `CefBrowserHost` 创建/关闭、`CefShutdown` 的时机（进程退出前，需保证所有 browser 已销毁）。
- [ ] `WebContext`：Linux 的 Chromium 实现（`CefRequestContext`、缓存目录/`data_directory`、`incognito` → OTR context、persist session cookies 等）。判断 `WebContextImpl` 是否需要从 `src/web_context.rs` 改为 trait/条件编译。

### 阶段 3：窗口嵌入与基础交互
- [ ] 从 `HasWindowHandle` 获取 X11 窗口/显示（`RawWindowHandle::Xlib`，以及后续 Wayland 的 `Wayland` 处理策略），用 `CefWindowInfo`（`parent_window` 为 X11 XID / `SetAsChild`）创建 browser。
- [ ] 尺寸、位置、可见性、焦点、reparent：
  - `set_bounds`/`bounds`（物理/逻辑像素换算、DPI scale factor）；
  - `set_visible` → `WasHidden`/`SetWindowVisibility`；
  - `focus` → `SetFocus(true)`；
  - 窗口 resize 事件→`WasResized`、移动事件→`NotifyMoveOrResizeStarted`、销毁事件→`CloseBrowser`。
- [ ] 实现 `Drop` 清理顺序，避免 CEF 回调在对象释放后访问 Rust 状态（与现有 `webkitgtk`/`webview2`/`wkwebview` 的 `Drop` 对齐）。
- [ ] 确认 `build_as_child`、多 webview、透明背景（`CefWindowInfo` 透明/`SetAsWindowless` 的取舍）方案。

### 阶段 4：API 映射（`WebViewBuilder` / `WebView` → CEF）
- [ ] 导航：`with_url` / `with_url_and_headers` / `with_html` / `load_url` / `load_url_with_headers` / `load_html` / `reload` / `go_back` / `go_forward` / `can_go_back` / `can_go_forward`、`on_page_load_handler`。
- [ ] 脚本：`evaluate_script` / `evaluate_script_with_callback`（`CefFrame::ExecuteJavaScript` + 结果回调）、`with_initialization_script(_for_main_only)`（`CefRegisterExtension` 或 `OnContextCreated` 注入，注意主帧/子帧语义差异）。
- [ ] 自定义协议：`with_custom_protocol` / `with_asynchronous_custom_protocol` 映射到 `CefRegisterSchemeHandlerFactory`；
  - 保持 `Request<Vec<u8>>` + `RequestAsyncResponder` 的异步语义（CEF 回调在 IO/UI 线程，需回到正确线程并正确结束 `CefResourceHandler`）；
  - 明确 Chromium 后端的 Origin、CORS、POST body、重定向、`with_custom_protocol_host`（若保留 Android 专有 API 则评估 Linux 是否需要）行为，并更新 `src/lib.rs` / `README.md` 的平台文档。
  - 评估 `webview_id` 如何从 `CefBrowser` 反查（对应现有 `WEBVIEW_ID` 的 `webview.set_data` 做法）。
- [ ] IPC：`with_ipc_handler`（`CefMessageRouter` / `window.cefQuery` 或 `CefV8Handler` / 注入 JS），保持 `window.ipc.postMessage` 与 `Request<String>`（URL + body）的契约。
- [ ] 回调与权限：`with_navigation_handler`（`OnBeforeBrowse`）、`with_permission_handler`（`CefPermissionHandler`）、`with_new_window_req_handler`（`OnBeforePopup` → `Allow/Create/Deny`，注意 `NewWindowResponse::Create` 的跨平台类型无法直接给 Chromium 句柄，需要重新设计该枚举在 Linux 上的形态）、`with_document_title_changed_handler`、`with_download_started_handler`/`with_download_completed_handler`（`CefDownloadHandler`）。
- [ ] 设置类：`with_user_agent`、`with_autoplay`、`with_javascript_disabled`、`with_devtools`/`open_devtools`/`close_devtools`/`is_devtools_open`、`with_hotkeys_zoom`/`zoom`、`with_back_forward_navigation_gestures`、`with_background_color`/`with_transparent`、`with_background_throttling`、`with_clipboard`（`CefRequestHandler`/权限）、`with_proxy_config`（`CefRequestContextSettings`/命令行）、`with_incognito`、`with_general_autofill_enabled`（CEF 对应能力需确认）、`with_focused`。
- [ ] Cookie：`cookies` / `cookies_for_url` / `set_cookie` / `delete_cookie`（`CefCookieManager`）、`clear_all_browsing_data`。
- [ ] 其他：`print`、`webview_version()`（CEF/Chromium 版本）、`with_extensions_path`（CEF 扩展加载是否支持）、`new_gtk` 的替代容器接口、`reparent`。
- [ ] 明确不支持的属性清单与报错/警告行为（不要静默忽略）；同步更新 `src/lib.rs` 的 `## Platform-specific` 文档。

### 阶段 5：测试、CI、文档与清理
- [ ] 单元测试：沿用 `custom_protocol_workaround.rs`、`inject_initialization_scripts.rs` 中不依赖 WebKitGTK 的部分；为 Chromium 后端新增可自动化测试（协议路由、权限决策映射、bounds 换算等纯逻辑）。
- [ ] 集成/冒烟测试：X11 下（本机 `DISPLAY=:0` 或 CI 的 `xvfb-run`）跑 `examples/simple.rs`、`custom_protocol.rs`、`async_custom_protocol.rs`、`multiwebview.rs`、`permission_handler.rs`、`cookies.rs`。
- [ ] CI（`.github/workflows/build.yml`）：
  - Linux 步骤移除 `libwebkit2gtk-4.1-dev` 依赖；
  - 增加 CEF 下载/缓存步骤（注意体积与下载稳定性）；
  - 调整 `--ignored` GTK 布局测试（迁移或删除）；
  - 更新 `clippy-fmt.yml` 在 Linux 上的运行时间/缓存策略。
- [ ] 文档：`README.md`、`src/lib.rs` 的 Linux 章节与 Feature flags（`os-webview`、`linux-body`、`x11` 等）重写；说明 CEF 二进制分发和运行要求（沙箱、`chrome-sandbox` 权限、`--no-sandbox` 风险、多进程启动参数）。
- [ ] 删除/归档 `src/webkitgtk/`（及 `Cargo.toml` 相关依赖、`build.rs` 的 `gtk` 别名、`src/web_context.rs` 的 GTK 分支），或按选型保留为可选 feature 并明确弃用时间表。
- [ ] 回填本文件的完成状态与 ADR 结论。

### 阶段 6：后续（非本任务首批范围）
- [ ] Wayland 原生支持（CEF Ozone/Wayland）：验证 `RawWindowHandle::Wayland`、嵌入方式与窗口同步。
- [ ] GPU / 透明 / 离屏（OSR）方案、性能基准（`bench/`）。
- [ ] 兼容 `tao` 与 `winit` 的事件循环文档与示例。
- [ ] 兼容 Tauri 上层（`tauri-runtime-funxbrowser`）对 `WebViewBuilderExtUnix` / `WebViewExtUnix` 等 Linux 专属 API 的调用点（本仓库外，但会影响 API 设计）。

---

## 5. 验收标准（完成定义）

1. 在 Linux（本机 Ubuntu 24.04 / X11）上，使用默认 feature 编译 funxbrowser 时，`Cargo.toml` 不再需要 `webkit2gtk`、`webkit2gtk-sys`、`gtk`、`soup3`、`javascriptcore-rs`、`gdkx11`、`x11-dl`（或这些依赖仅在可选 WebKitGTK feature 下）。
2. `cargo build` 产出的示例能在本机启动 Chromium 内核窗口并加载页面；不安装 `libwebkit2gtk-4.1-dev` 也能构建与运行。
3. 公开 API 保持兼容（除明确需要在 Linux 调整的 `WebViewExtUnix`/`NewWindowResponse::Create`/`PlatformSpecificWebViewAttributes` 类型外，其余 `WebViewBuilder`/`WebView` 方法行为一致），Android/Windows/macOS/iOS 构建不受影响。
4. `custom_protocol`（同步+异步）、IPC、`evaluate_script_with_callback`、导航拦截、权限、下载、cookie、devtools、bounds/visible/focus 在 Linux Chromium 后端可用并有测试或冒烟验证。
5. CI Linux 任务不安装 WebKitGTK 依赖仍可通过（或按 feature 矩阵分别验证 Chromium 与可选 WebKitGTK 后端）。
6. 删除 WebKitGTK 代码后，仓库中不再存在指向它的编译入口（或明确置于可选 feature 并标注弃用）；README/lib.rs 文档与实现一致。
7. 本文件中的决策点（第 3 节）全部有结论并记录。

---

## 6. 风险与待决问题

| 风险/问题 | 影响 | 缓解方向 |
|---|---|---|
| CEF 二进制体积与分发 | 仓库不能内置；下载慢、CI 缓存大 | 固定版本 + 校验和；脚本化下载；文档说明由应用打包；`.gitignore` 排除 |
| CEF 版本与 Chromium 版本耦合、API 变动 | 升级成本 | 锁定版本并记录映射，封装最小 `-sys` 层 |
| 多进程与事件循环集成 | 与 tao/winit 的主循环冲突；`main` 入口需要处理子进程 | 提供明确的 `init`/`event_loop` 集成 API；先单进程模式验证再切多进程；文档给出子进程启动要求 |
| 沙箱（`chrome-sandbox` / `--no-sandbox`） | 本机或打包环境的权限问题 | 优先正确设置 sandbox 文件权限；仅在测试/受限环境提供显式开关，不默认禁用 |
| Wayland 支持 | 当前本机是 X11，但发行版普遍在迁 Wayland | 第一阶段只保 X11，接口预留 `HasWindowHandle` 的 Wayland 分支 |
| `WebViewExtUnix` / `NewWindowResponse::Create` / `NewWindowOpener` 类型泄漏 `webkit2gtk::WebView` | 公共 API 需要调整，可能影响 Tauri 等上层 | 设计平台无关/不透明句柄；评估在 Linux Chromium 下以 `CefBrowser` 类型或新 trait 暴露，并做 semver 变更说明 |
| 权限/协议 Origin/CSP 行为与 WebKitGTK 不同 | 现有 Linux 应用回归 | 逐项对照 `src/lib.rs` 平台文档与现有测试；为 Chromium 新增行为说明 |
| 离线构建环境 | 本机 cargo 缓存缺 `tao` 等 dev 依赖，无法直接 `cargo test --offline` | 先解决依赖获取/网络或 vendor 依赖；验证时至少 `cargo check --lib` 与示例构建 |
| 现有 `linux-body`、`x11`、`gtk` cfg 语义 | 误删导致功能缺失或其他平台构建失败 | feature 迁移用矩阵验证（`--no-default-features --features os-webview`、`--all-features` 等，对齐 CI 矩阵） |

---

## 7. 下一步立即行动（Ordered）

1. 确定第 3 节的选型（A/B/C 与 feature 命名），在本文件顶部补 ADR 记录。
2. 下载并跑通 CEF 最小探针（阶段 0），验证本机 X11 嵌入与关闭流程。
3. 在 `Cargo.toml` / `build.rs` 落地 CEF 依赖与 feature 切换（阶段 1），确保 `cargo check --lib` 在 Chromium 后端下能编译，且 `cargo tree` 不包含 WebKitGTK/GTK。
4. 在 `src/lib.rs` 接入新后端模块与事件循环初始化接口（阶段 2），先实现 `examples/simple.rs` 的等价路径。
5. 按阶段 4 的清单逐项补齐 API 映射，每完成一组就补示例/测试并更新 `## Platform-specific` 文档。
6. 最后完成阶段 5 的 CI/文档清理，并删除（或隔离弃用）`src/webkitgtk/`。
