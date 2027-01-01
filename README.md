<p align="center"><img height="100" src="https://raw.githubusercontent.com/funxdata/browser/dev/funxbrowser-logo.svg" alt="Funxbrowser WebView Rendering library" /></p>

[![](https://img.shields.io/crates/v/funxbrowser?style=flat-square)](https://crates.io/crates/funxbrowser) [![](https://img.shields.io/docsrs/funxbrowser?style=flat-square)](https://docs.rs/funxbrowser/)
[![License](https://img.shields.io/badge/License-MIT%20or%20Apache%202-green.svg)](https://opencollective.com/tauri)
[![Chat Server](https://img.shields.io/badge/chat-discord-7289da.svg)](https://discord.gg/SpmNs4S)
[![website](https://img.shields.io/badge/website-tauri.app-purple.svg)](https://tauri.app)
[![https://good-labs.github.io/greater-good-affirmation/assets/images/badge.svg](https://good-labs.github.io/greater-good-affirmation/assets/images/badge.svg)](https://good-labs.github.io/greater-good-affirmation)
[![support](https://img.shields.io/badge/sponsor-Open%20Collective-blue.svg)](https://opencollective.com/tauri)

Funxbrowser is a cross-platform WebView rendering library.

The webview requires a running event loop and a window type that implements [`HasWindowHandle`],
or a gtk container widget (GTK 3) on Linux. On Linux funxbrowser uses Chromium Embedded Framework (CEF)
and currently only supports X11. You can use a windowing library like [`tao`] or [`winit`].

### Examples

This example leverages the [`HasWindowHandle`] and supports Windows, macOS, iOS, Android and Linux (X11 Only).
See the following example using [`winit`]:

```rust
#[derive(Default)]
struct App {
  window: Option<Window>,
  webview: Option<funxbrowser::WebView>,
}

impl ApplicationHandler for App {
  fn resumed(&mut self, event_loop: &ActiveEventLoop) {
    let window = event_loop.create_window(Window::default_attributes()).unwrap();
    let webview = WebViewBuilder::new()
      .with_url("https://tauri.app")
      .build(&window)
      .unwrap();

    self.window = Some(window);
    self.webview = Some(webview);
  }

  fn window_event(&mut self, _event_loop: &ActiveEventLoop, _window_id: WindowId, event: WindowEvent) {}
}

let event_loop = EventLoop::new().unwrap();
let mut app = App::default();
event_loop.run_app(&mut app).unwrap();
```

On Linux you can also use [`WebViewBuilderExtUnix::build_gtk`] to embed the webview into a
GTK 3 container. The following example uses [`tao`]:

```rust
let event_loop = EventLoop::new();
let window = WindowBuilder::new().build(&event_loop).unwrap();

let builder = WebViewBuilder::new().with_url("https://tauri.app");

#[cfg(not(target_os = "linux"))]
let webview = builder.build(&window).unwrap();
#[cfg(target_os = "linux")]
let webview = builder.build_gtk(window.gtk_window()).unwrap();
```

### Child webviews

You can use [`WebViewBuilder::build_as_child`] to create the webview as a child inside another window. This is supported on
macOS, Windows and Linux (X11 Only).

```rust
#[derive(Default)]
struct App {
  window: Option<Window>,
  webview: Option<funxbrowser::WebView>,
}

impl ApplicationHandler for App {
  fn resumed(&mut self, event_loop: &ActiveEventLoop) {
    let window = event_loop.create_window(Window::default_attributes()).unwrap();
    let webview = WebViewBuilder::new()
      .with_url("https://tauri.app")
      .with_bounds(Rect {
        position: LogicalPosition::new(100, 100).into(),
        size: LogicalSize::new(200, 200).into(),
      })
      .build_as_child(&window)
      .unwrap();

    self.window = Some(window);
    self.webview = Some(webview);
  }

  fn window_event(&mut self, _event_loop: &ActiveEventLoop, _window_id: WindowId, event: WindowEvent) {}
}

let event_loop = EventLoop::new().unwrap();
let mut app = App::default();
event_loop.run_app(&mut app).unwrap();
```

If you want to place the webview inside a GTK layout, you can use
[`WebViewExtUnix::new_gtk`] or [`WebViewBuilderExtUnix::build_gtk`] with [`gtk::Fixed`].

```rust
let event_loop = EventLoop::new();
let window = WindowBuilder::new().build(&event_loop).unwrap();

let builder = WebViewBuilder::new()
  .with_url("https://tauri.app")
  .with_bounds(Rect {
    position: LogicalPosition::new(100, 100).into(),
    size: LogicalSize::new(200, 200).into(),
  });

#[cfg(not(target_os = "linux"))]
let webview = builder.build_as_child(&window).unwrap();
#[cfg(target_os = "linux")]
let webview = {
  let vbox = window.default_vbox().unwrap(); // tao adds a gtk::Box by default
  let fixed = gtk::Fixed::new();
  fixed.show_all();
  vbox.pack_start(&fixed, true, true, 0);
  builder.build_gtk(&fixed).unwrap()
};
```

### Platform Considerations

Here is the underlying web engine each platform uses, and some dependencies you might need to install.

#### Linux

On Linux funxbrowser uses Chromium Embedded Framework (CEF) to provide webviews. `cef-dll-sys`
downloads and builds CEF during the build (set `CEF_PATH` to use a pre-downloaded CEF
distribution). Applications must call `funxbrowser::cef_execute_process()` at the start of `main`
and exit when it returns `Some(code)`. CEF is initialized lazily when the first webview is
created; funxbrowser drives CEF's external message pump through a GLib timeout, so GLib/GTK based
event loops (such as `tao`'s or `gtk::main_iteration_do`) work automatically. Other event
loops must call `funxbrowser::cef_do_message_loop_work()` periodically. Only X11 window handles are
supported for now. `build_gtk` requires GTK 3 and `gtk::init` before creating a webview.

```rust
#[derive(Default)]
struct App {
  webview_window: Option<(Window, WebView)>,
}

impl ApplicationHandler for App {
  fn resumed(&mut self, event_loop: &ActiveEventLoop) {
    let window = event_loop.create_window(Window::default_attributes()).unwrap();
    let webview = WebViewBuilder::new()
      .with_url("https://tauri.app")
      .build(&window)
      .unwrap();

    self.webview_window = Some((window, webview));
  }

  fn window_event(&mut self, _event_loop: &ActiveEventLoop, _window_id: WindowId, event: WindowEvent) {}

  // Advance GTK event loop <!----- IMPORTANT
  fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
    #[cfg(target_os = "linux")]
    while gtk::events_pending() {
      gtk::main_iteration_do(false);
    }
  }
}

let event_loop = EventLoop::new().unwrap();
let mut app = App::default();
event_loop.run_app(&mut app).unwrap();
```

##### Linux Dependencies

###### Arch Linux / Manjaro:

```bash
sudo pacman -S gtk3 cmake ninja base-devel
```

###### Debian / Ubuntu:

```bash
sudo apt install libgtk-3-dev cmake ninja-build g++
```

###### Fedora

```bash
sudo dnf install gtk3-devel cmake ninja-build gcc-c++
```

###### Nix & NixOS

```nix
# shell.nix

let
   # Unstable Channel | Rolling Release
   pkgs = import (fetchTarball("channel:nixpkgs-unstable")) { };
   packages = with pkgs; [
     pkg-config
     gtk3
     cmake
     ninja
   ];
 in
 pkgs.mkShell {
   buildInputs = packages;
 }
```

```sh
nix-shell shell.nix
```

###### GUIX

```scheme
;; manifest.scm

(specifications->manifest
  '("pkg-config"                ; Helper tool used when compiling
    "gtk+@3"                    ; GTK 3 for the optional GTK container integration
    "cmake"
    "ninja"
 ))
```

```bash
guix shell -m manifest.scm
```

#### macOS

WebKit is native on macOS so everything should be fine.

If you are cross-compiling for macOS using [osxcross](https://github.com/tpoechtrager/osxcross) and encounter a runtime panic like `Class with name WKWebViewConfiguration could not be found` it's possible that `WebKit.framework` has not been linked correctly, to fix this set the `RUSTFLAGS` environment variable:

```bash
RUSTFLAGS="-l framework=WebKit" cargo build --target=x86_64-apple-darwin --release
```

#### Windows

WebView2 provided by Microsoft Edge Chromium is used. So funxbrowser supports Windows 7, 8, 10 and 11.

#### Android

In order for `funxbrowser` to be able to create webviews on Android, there are a few requirements that your application needs to uphold:

1. You need to set a few environment variables that will be used to generate the necessary kotlin
   files that you need to include in your Android application for funxbrowser to function properly.
   - `FUNXBROWSER_ANDROID_PACKAGE`: which is the reversed domain name of your android project and the app name in snake_case, for example, `com.funxbrowser.example.funxbrowser_app`
   - `FUNXBROWSER_ANDROID_LIBRARY`: for example, if your cargo project has a lib name `funxbrowser_app`, it will generate `libfunxbrowser_app.so` so you set this env var to `funxbrowser_app`
   - `FUNXBROWSER_ANDROID_KOTLIN_FILES_OUT_DIR`: for example, `path/to/app/src/main/kotlin/com/funxbrowser/example`
2. Your main Android Activity needs to inherit `AppCompatActivity`, preferably it should use the generated `FunxbrowserActivity` or inherit it.
3. Your Rust app needs to call `funxbrowser::android_setup` function to setup the necessary logic to be able to create webviews later on.
4. Your Rust app needs to call `funxbrowser::android_binding!` macro to setup the JNI functions that will be called by `FunxbrowserActivity` and various other places.

It is recommended to use the [`tao`](https://docs.rs/tao/latest/tao/) crate as it provides maximum compatibility with `funxbrowser`.

```rust
#[cfg(target_os = "android")]
{
  tao::android_binding!(
      com_example,
      funxbrowser_app,
      FunxbrowserActivity,
      funxbrowser::android_setup, // pass the funxbrowser::android_setup function to tao which will be invoked when the event loop is created
      _start_app
  );
  funxbrowser::android_binding!(com_example, ttt);
}
```

If this feels overwhelming, you can just use the preconfigured template from [`cargo-mobile2`](https://github.com/tauri-apps/cargo-mobile2).

For more information, check out [MOBILE.md](https://github.com/funxdata/browser/blob/dev/MOBILE.md).

### Feature flags

Funxbrowser uses a set of feature flags to toggle several advanced features.

- `os-webview` (default): Enables the default WebView framework on the platform. This must be enabled
  for the crate to work. On Linux this enables the Chromium Embedded Framework (CEF) backend.
- `x11` (default): Enables X11 support and tao's x11 feature. The Linux Chromium backend
  currently requires X11.
- `serde`: Enables `dpi`'s `serde` feature.
- `devtools`: Enables devtools on release builds. Devtools are always enabled in debug builds.
  On **macOS**, enabling devtools, requires calling private APIs so you should not enable this flag in release
  build if your app needs to publish to App Store.
- `mac-proxy`: Enables `WebViewBuilder::with_proxy_config` on macOS.
- `linux-body`: Kept for backwards compatibility. The Linux Chromium (CEF) backend always
  supports request bodies in custom protocols.
- `linux-cef`: Alias enabling `os-webview` (the Linux Chromium/CEF backend).
- `tracing`: enables [`tracing`] for `evaluate_script`, `ipc_handler`, and `custom_protocols`.

### Partners

<table>
  <tbody>
    <tr>
      <td align="center" valign="middle">
        <a href="https://crabnebula.dev" target="_blank">
          <img src=".github/sponsors/crabnebula.svg" alt="CrabNebula" width="283">
        </a>
      </td>
    </tr>
  </tbody>
</table>

For the complete list of sponsors please visit our [website](https://tauri.app#sponsors) and [Open Collective](https://opencollective.com/tauri).

### License

Apache-2.0/MIT

[`tao`]: https://docs.rs/tao
[`winit`]: https://docs.rs/winit
[`tracing`]: https://docs.rs/tracing
