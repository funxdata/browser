// Copyright 2020-2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Linux Chromium (CEF) backend.
//!
//! This backend replaces the previous WebKitGTK implementation. It embeds
//! Chromium Embedded Framework (CEF) into X11 windows (using a GTK
//! `EventBox` when created with `build_gtk`), and implements the funxbrowser API on
//! top of CEF's browser-process handlers.
//!
//! ## Lifecycle
//!
//! CEF runs a multi-process architecture. Applications must call
//! [`cef_execute_process`] at the very beginning of `main` and let any CEF
//! helper process exit immediately:
//!
//! ```no_run
//! # use funxbrowser::cef_execute_process;
//! fn main() {
//!   if let Some(code) = cef_execute_process() {
//!     std::process::exit(code);
//!   }
//!   // ... create windows/webviews, then run the event loop.
//! }
//! ```
//!
//! Browser-process CEF initialization is performed lazily by the first
//! [`WebViewBuilder`](crate::WebViewBuilder) build (or explicitly by calling
//! [`cef_initialize`]). Since funxbrowser integrates with an external event loop
//! (winit, tao, ...), `CefSettings.external_message_pump` is enabled and the
//! application must call [`cef_do_message_loop_work`] periodically from its
//! event loop (for example in `about_to_wait`).

mod context;
mod ipc;
mod protocol;

pub use context::WebContextImpl;

use std::{
  cell::{Cell, RefCell},
  collections::{HashMap, HashSet},
  ptr,
  rc::Rc,
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
  },
  time::{Duration, Instant},
};

use cef::*;
use dpi::{LogicalPosition, LogicalSize};
use http::Request as HttpRequest;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
  Error, InitializationScript, NewWindowFeatures, NewWindowOpener, NewWindowResponse,
  PageLoadEvent, PermissionKind, PermissionResponse, RGBA, Rect, Result, WebViewAttributes,
};

use self::ipc::{CommandLineOptions, FunxbrowserApp, cef_string_from_userfree};
use self::protocol::{ProtocolTable, revert_url, rewrite_url};

static CEF_INITIALIZED: AtomicBool = AtomicBool::new(false);
static PUMPING: AtomicBool = AtomicBool::new(false);
static WEBVIEW_ID_COUNTER: AtomicU32 = AtomicU32::new(1);

const CEF_TIMEOUT: Duration = Duration::from_secs(3);
const WINDOWS_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;

thread_local! {
  static CEF_APP: RefCell<Option<App>> = const { RefCell::new(None) };
  static CEF_ARGS: RefCell<Option<cef::args::Args>> = const { RefCell::new(None) };
}

const DEFAULT_ROOT_CACHE_FILE: &str = "funxbrowser-cef";

fn default_root_cache_dir() -> std::path::PathBuf {
  if let Ok(path) = std::env::var("FUNXBROWSER_CEF_ROOT_CACHE_PATH") {
    return std::path::PathBuf::from(path);
  }
  dirs::cache_dir()
    .map(|dir| dir.join(DEFAULT_ROOT_CACHE_FILE))
    .unwrap_or_else(|| std::env::temp_dir().join(DEFAULT_ROOT_CACHE_FILE))
}

fn find_resources_dir() -> Option<std::path::PathBuf> {
  if let Ok(path) = std::env::var("FUNXBROWSER_CEF_RESOURCES_PATH") {
    let path = std::path::PathBuf::from(path);
    if path.exists() {
      return Some(path);
    }
  }
  let exe = std::env::current_exe().ok()?;
  for ancestor in exe.ancestors().skip(1) {
    if ancestor.join("resources.pak").is_file() && ancestor.join("icudtl.dat").is_file() {
      return Some(ancestor.to_path_buf());
    }
  }
  None
}

/// Handles CEF child processes.
///
/// Call this at the very beginning of `main`. If the current process is a CEF
/// helper process (renderer, GPU, utility...), this returns the exit code that
/// the process should terminate with. In the browser process it returns `None`
/// and the application can continue normally.
#[cfg(chromium)]
pub fn cef_execute_process() -> Option<i32> {
  let hash = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
  debug_assert!(!hash.is_null());
  let args = cef::args::Args::new();
  let mut app = FunxbrowserApp::new();
  let code = cef::execute_process(Some(args.as_main_args()), Some(&mut app), ptr::null_mut());
  if code == -1 { None } else { Some(code) }
}

/// Initializes the CEF browser process.
///
/// This is called automatically when the first webview is built. Call it
/// explicitly if you want CEF to start before creating windows.
#[cfg(chromium)]
pub fn cef_initialize() -> Result<()> {
  ensure_initialized()
}

/// Processes pending CEF work.
///
/// Call this from your event loop (for example in winit's `about_to_wait`),
/// ideally at least every 5-10ms. By default funxbrowser creates CEF with
/// `external_message_pump` enabled so CEF does not block your own event loop.
#[cfg(chromium)]
pub fn cef_do_message_loop_work() {
  pump_once();
}

fn pump_once() {
  if !CEF_INITIALIZED.load(Ordering::SeqCst) {
    return;
  }
  // `CefDoMessageLoopWork` must not be called recursively. Keep a simple guard
  // so both the automatic GLib pump and explicit user calls are safe.
  if PUMPING.swap(true, Ordering::SeqCst) {
    return;
  }
  cef::do_message_loop_work();
  PUMPING.store(false, Ordering::SeqCst);
}

/// Shuts down CEF. Call this after all webviews have been destroyed and
/// before the process exits. It is also safe to let the process exit without
/// calling this function, but explicit shutdown avoids CEF logging warnings.
#[cfg(chromium)]
pub fn cef_shutdown() {
  if CEF_INITIALIZED.swap(false, Ordering::SeqCst) {
    cef::shutdown();
    CEF_APP.with(|app| {
      app.borrow_mut().take();
    });
  }
}

fn ensure_initialized() -> Result<()> {
  if CEF_INITIALIZED.load(Ordering::SeqCst) {
    return Ok(());
  }

  let hash = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
  debug_assert!(!hash.is_null());

  let root_cache_dir = default_root_cache_dir();
  let _ = std::fs::create_dir_all(&root_cache_dir);
  let cache_dir = root_cache_dir.join("cache");
  let _ = std::fs::create_dir_all(&cache_dir);

  // The sandbox is disabled by default so the library works without installing
  // a setuid `chrome-sandbox` helper. Applications can opt out by setting
  // FUNXBROWSER_CEF_NO_SANDBOX=0 when CEF was built with sandbox support enabled.
  let mut settings = Settings {
    no_sandbox: if std::env::var("FUNXBROWSER_CEF_NO_SANDBOX").as_deref() == Ok("0") {
      0
    } else {
      1
    },
    external_message_pump: 1,
    persist_session_cookies: 1,
    windowless_rendering_enabled: 0,
    root_cache_path: CefString::from(root_cache_dir.to_string_lossy().as_ref()),
    cache_path: CefString::from(cache_dir.to_string_lossy().as_ref()),
    ..Settings::default()
  };

  if let Some(resources_dir) = find_resources_dir() {
    settings.resources_dir_path = CefString::from(resources_dir.to_string_lossy().as_ref());
    let locales_dir = resources_dir.join("locales");
    if locales_dir.exists() {
      settings.locales_dir_path = CefString::from(locales_dir.to_string_lossy().as_ref());
    }
  }

  let args = cef::args::Args::new();
  let mut app = FunxbrowserApp::new();
  let ok = cef::initialize(
    Some(args.as_main_args()),
    Some(&settings),
    Some(&mut app),
    ptr::null_mut(),
  );
  if ok == 0 {
    let exit_code = cef::get_exit_code();
    return Err(Error::CefError(format!(
      "CefInitialize failed with exit code {exit_code}"
    )));
  }

  CEF_APP.with(|cell| {
    cell.replace(Some(app));
  });
  CEF_ARGS.with(|cell| {
    cell.replace(Some(args));
  });
  CEF_INITIALIZED.store(true, Ordering::SeqCst);

  // Drive CEF's external message pump from GLib's main context. This makes the
  // crates using tao (which runs a GLib loop on Linux) work without requiring
  // the application to call `cef_do_message_loop_work` manually. Applications
  // driving a non-GLib event loop can still call `cef_do_message_loop_work`
  // themselves.
  gtk::glib::timeout_add_local(Duration::from_millis(5), || {
    if !CEF_INITIALIZED.load(Ordering::SeqCst) {
      return gtk::glib::ControlFlow::Break;
    }
    pump_once();
    gtk::glib::ControlFlow::Continue
  });

  Ok(())
}

fn base64_encode(input: &[u8]) -> String {
  const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
  for chunk in input.chunks(3) {
    let b0 = chunk[0] as u32;
    let b1 = *chunk.get(1).unwrap_or(&0) as u32;
    let b2 = *chunk.get(2).unwrap_or(&0) as u32;
    let triple = (b0 << 16) | (b1 << 8) | b2;
    out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
    out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
    if chunk.len() > 1 {
      out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
    } else {
      out.push('=');
    }
    if chunk.len() > 2 {
      out.push(ALPHABET[(triple & 0x3f) as usize] as char);
    } else {
      out.push('=');
    }
  }
  out
}

fn html_to_data_url(html: &str) -> String {
  format!("data:text/html;base64,{}", base64_encode(html.as_bytes()))
}

fn rect_to_i32(bounds: Rect) -> (i32, i32, i32, i32) {
  let position = bounds.position.to_logical::<i32>(1.0);
  let size = bounds.size.to_logical::<i32>(1.0);
  (
    position.x,
    position.y,
    size.width.max(1),
    size.height.max(1),
  )
}

fn bounds_from_i32(x: i32, y: i32, width: i32, height: i32) -> Rect {
  Rect {
    position: LogicalPosition::new(x, y).into(),
    size: LogicalSize::new(width.max(1), height.max(1)).into(),
  }
}

/// State shared between the [`InnerWebView`] and the CEF handler objects.
pub(crate) struct ViewState {
  pub(crate) id: String,
  pub(crate) protocols: Arc<ProtocolTable>,
  pub(crate) user_agent: Option<String>,
  pub(crate) ipc_handler: Option<Box<dyn Fn(HttpRequest<String>)>>,
  pub(crate) navigation_handler: Option<Box<dyn Fn(String) -> bool>>,
  pub(crate) on_page_load_handler: Option<Box<dyn Fn(PageLoadEvent, String)>>,
  pub(crate) document_title_changed_handler: Option<Box<dyn Fn(String)>>,
  pub(crate) permission_handler:
    Option<Box<dyn Fn(PermissionKind) -> PermissionResponse + Send + Sync>>,
  pub(crate) download_started_handler:
    RefCell<Option<Box<dyn FnMut(String, &mut std::path::PathBuf) -> bool>>>,
  pub(crate) download_completed_handler:
    Option<Rc<dyn Fn(String, Option<std::path::PathBuf>, bool)>>,
  pub(crate) new_window_req_handler:
    Option<Box<dyn Fn(String, NewWindowFeatures) -> NewWindowResponse>>,
  pub(crate) eval_callbacks: RefCell<HashMap<i32, EvalCallback>>,
  pub(crate) pending_evals: RefCell<Vec<(String, Option<EvalCallback>)>>,
  pub(crate) next_eval_id: Cell<i32>,
  pub(crate) browser: RefCell<Option<Browser>>,
  pub(crate) closed: Cell<bool>,
  pub(crate) loaded_once: Cell<bool>,
  pub(crate) visible: Cell<bool>,
  pub(crate) focused: Cell<bool>,
  pub(crate) downloads_done: RefCell<HashSet<u32>>,
}

type EvalCallback = Box<dyn Fn(String) + Send + 'static>;

impl ViewState {
  fn browser(&self) -> Option<Browser> {
    self
      .browser
      .borrow()
      .as_ref()
      .filter(|browser| browser.is_valid() != 0)
      .cloned()
  }

  fn host(&self) -> Option<BrowserHost> {
    self.browser().and_then(|browser| browser.host())
  }
}

struct Prepared {
  id: String,
  state: Rc<ViewState>,
  request_context: Option<RequestContext>,
  url: Option<String>,
  headers: Option<http::HeaderMap>,
  html: Option<String>,
  transparent: bool,
  background_color: Option<RGBA>,
  javascript_disabled: bool,
  visible: bool,
  initialization_scripts: Vec<InitializationScript>,
}

fn prepare(
  mut attributes: WebViewAttributes<'_>,
  pl_attrs: crate::PlatformSpecificWebViewAttributes,
) -> Result<Prepared> {
  let id = attributes.id.map(ToString::to_string).unwrap_or_else(|| {
    WEBVIEW_ID_COUNTER
      .fetch_add(1, Ordering::Relaxed)
      .to_string()
  });

  let custom_protocols = std::mem::take(&mut attributes.custom_protocols);
  let protocols: ProtocolTable = custom_protocols
    .into_iter()
    .map(|(name, handler)| {
      let handler: protocol::ProtocolHandler = Arc::from(handler);
      (name, handler)
    })
    .collect();
  let protocols = Arc::new(protocols);

  // Register the custom protocols on the context (when available) before
  // creating the request context. The context set is also used by the builder
  // to reject duplicate protocol registrations across shared contexts.
  let request_context = if attributes.incognito {
    let mut context = crate::WebContext::new_ephemeral();
    context.os.request_context()
  } else if let Some(context) = attributes.context.take() {
    for name in protocols.keys() {
      context.register_custom_protocol(name.clone())?;
    }
    context.os.request_context()
  } else {
    let mut context = crate::WebContext::default();
    for name in protocols.keys() {
      context.register_custom_protocol(name.clone())?;
    }
    context.os.request_context()
  };

  let ipc_enabled = attributes.ipc_handler.is_some();
  let _ = ipc_enabled;

  let visible = attributes.visible;
  let focused = attributes.focused;

  let state = Rc::new(ViewState {
    id: id.clone(),
    protocols: protocols.clone(),
    user_agent: attributes.user_agent.take(),
    ipc_handler: attributes.ipc_handler.take(),
    navigation_handler: attributes.navigation_handler.take(),
    on_page_load_handler: attributes.on_page_load_handler.take(),
    document_title_changed_handler: attributes.document_title_changed_handler.take(),
    permission_handler: attributes.permission_handler.take(),
    download_started_handler: RefCell::new(attributes.download_started_handler.take()),
    download_completed_handler: attributes.download_completed_handler.take(),
    new_window_req_handler: attributes.new_window_req_handler.take(),
    eval_callbacks: RefCell::new(HashMap::new()),
    pending_evals: RefCell::new(Vec::new()),
    next_eval_id: Cell::new(1),
    browser: RefCell::new(None),
    closed: Cell::new(false),
    loaded_once: Cell::new(false),
    visible: Cell::new(visible),
    focused: Cell::new(focused),
    downloads_done: RefCell::new(HashSet::new()),
  });

  let url = attributes
    .url
    .take()
    .map(|url| rewrite_url(&url, &protocols));
  let html = attributes.html.take();
  let initialization_scripts = std::mem::take(&mut attributes.initialization_scripts);
  let headers = attributes.headers.take();
  let transparent = attributes.transparent;
  let background_color = attributes.background_color;
  let javascript_disabled = attributes.javascript_disabled;

  ipc::set_command_line_options(CommandLineOptions {
    autoplay: attributes.autoplay,
    proxy: attributes.proxy_config.clone(),
    extension_path: pl_attrs.extension_path.clone(),
  });
  ensure_initialized()?;

  Ok(Prepared {
    id,
    state,
    request_context,
    url,
    headers,
    html,
    transparent,
    background_color,
    javascript_disabled,
    visible,
    initialization_scripts,
  })
}

fn build_extra_info(
  id: &str,
  ipc_enabled: bool,
  scripts: &[InitializationScript],
) -> Option<DictionaryValue> {
  let info = dictionary_value_create()?;
  info.set_string(
    Some(&CefString::from("webview_id")),
    Some(&CefString::from(id)),
  );
  info.set_int(
    Some(&CefString::from("ipc")),
    if ipc_enabled { 1 } else { 0 },
  );

  let main_scripts: Vec<&str> = scripts
    .iter()
    .filter(|s| s.for_main_frame_only)
    .map(|s| s.script.as_str())
    .collect();
  let all_scripts: Vec<&str> = scripts
    .iter()
    .filter(|s| !s.for_main_frame_only)
    .map(|s| s.script.as_str())
    .collect();

  let mut main_list = list_value_create()?;
  main_list.set_size(main_scripts.len());
  for (index, script) in main_scripts.iter().enumerate() {
    main_list.set_string(index, Some(&CefString::from(*script)));
  }
  let mut all_list = list_value_create()?;
  all_list.set_size(all_scripts.len());
  for (index, script) in all_scripts.iter().enumerate() {
    all_list.set_string(index, Some(&CefString::from(*script)));
  }
  info.set_list(
    Some(&CefString::from("init_scripts_main")),
    Some(&mut main_list),
  );
  info.set_list(
    Some(&CefString::from("init_scripts_all")),
    Some(&mut all_list),
  );
  Some(info)
}

// ---------------------------------------------------------------------------
// CEF handlers
// ---------------------------------------------------------------------------

cef::wrap_life_span_handler! {
  struct FunxbrowserLifeSpanHandler {
    state: Rc<ViewState>,
  }
  impl LifeSpanHandler {
    fn on_after_created(&self, browser: Option<&mut Browser>) {
      let Some(browser) = browser else {
        return;
      };
      let is_primary = self.state.browser.borrow().is_none();
      if is_primary {
        *self.state.browser.borrow_mut() = Some(browser.clone());
        if let Some(host) = browser.host() {
          if !self.state.visible.get() {
            host.was_hidden(1);
          }
          if self.state.focused.get() {
            host.set_focus(1);
          }
        }
      }
    }

    fn on_before_popup(
      &self,
      browser: Option<&mut Browser>,
      frame: Option<&mut Frame>,
      _popup_id: i32,
      target_url: Option<&CefString>,
      _target_frame_name: Option<&CefString>,
      _target_disposition: WindowOpenDisposition,
      _user_gesture: i32,
      popup_features: Option<&PopupFeatures>,
      _window_info: Option<&mut WindowInfo>,
      _client: Option<&mut Option<Client>>,
      _settings: Option<&mut BrowserSettings>,
      _extra_info: Option<&mut Option<DictionaryValue>>,
      _no_javascript_access: Option<&mut i32>,
    ) -> i32 {
      let Some(handler) = &self.state.new_window_req_handler else {
        return 0;
      };
      let url = match target_url {
        Some(url) => url.to_string(),
        None => match frame.map(|frame| frame.url()) {
          Some(url) => cef_string_from_userfree(url),
          None => String::new(),
        },
      };
      let url = revert_url(&url, &self.state.protocols);
      let (size, position) = match popup_features {
        Some(features) => {
          let size = if features.width_set != 0 && features.height_set != 0 {
            Some(LogicalSize::new(features.width as f64, features.height as f64))
          } else {
            None
          };
          let position = if features.x_set != 0 && features.y_set != 0 {
            Some(LogicalPosition::new(features.x as f64, features.y as f64))
          } else {
            None
          };
          (size, position)
        }
        None => (None, None),
      };
      let Some(browser) = browser else {
        return 1;
      };
      let features = NewWindowFeatures {
        size,
        position,
        opener: NewWindowOpener {
          webview: browser.clone(),
        },
      };
      match handler(url, features) {
        NewWindowResponse::Allow => 0,
        NewWindowResponse::Deny => 1,
        NewWindowResponse::Create { .. } => {
          // CEF cannot adopt an already-created browser for a popup request.
          #[cfg(feature = "tracing")]
          tracing::warn!(
            "NewWindowResponse::Create is not supported by the Linux Chromium backend; denying popup"
          );
          1
        }
      }
    }

    fn do_close(&self, _browser: Option<&mut Browser>) -> i32 {
      1
    }

    fn on_before_close(&self, _browser: Option<&mut Browser>) {
      self.state.closed.set(true);
    }
  }
}

cef::wrap_load_handler! {
  struct FunxbrowserLoadHandler {
    state: Rc<ViewState>,
  }
  impl LoadHandler {
    fn on_load_start(
      &self,
      browser: Option<&mut Browser>,
      frame: Option<&mut Frame>,
      _transition_type: TransitionType,
    ) {
      let Some(frame) = frame else {
        return;
      };
      if frame.is_main() == 0 {
        return;
      }
      if let Some(handler) = &self.state.on_page_load_handler {
        let url = cef_string_from_userfree(frame.url());
        let url = revert_url(&url, &self.state.protocols);
        handler(PageLoadEvent::Started, url);
      }

      if !self.state.loaded_once.replace(true) {
        let pending = std::mem::take(&mut *self.state.pending_evals.borrow_mut());
        let state = self.state.clone();
        for (script, callback) in pending {
          eval_on_frame(frame, &state, &script, callback);
        }
      }
      let _ = browser;
    }

    fn on_load_end(
      &self,
      _browser: Option<&mut Browser>,
      frame: Option<&mut Frame>,
      _http_status_code: i32,
    ) {
      let Some(frame) = frame else {
        return;
      };
      if frame.is_main() == 0 {
        return;
      }
      if let Some(handler) = &self.state.on_page_load_handler {
        let url = cef_string_from_userfree(frame.url());
        let url = revert_url(&url, &self.state.protocols);
        handler(PageLoadEvent::Finished, url);
      }
    }
  }
}

cef::wrap_display_handler! {
  struct FunxbrowserDisplayHandler {
    state: Rc<ViewState>,
  }
  impl DisplayHandler {
    fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
      if let Some(handler) = &self.state.document_title_changed_handler {
        let title = title.map(ToString::to_string).unwrap_or_default();
        handler(title);
      }
    }
  }
}

cef::wrap_permission_handler! {
  struct FunxbrowserPermissionHandler {
    state: Rc<ViewState>,
  }
  impl PermissionHandler {
    fn on_request_media_access_permission(
      &self,
      _browser: Option<&mut Browser>,
      _frame: Option<&mut Frame>,
      _requesting_origin: Option<&CefString>,
      requested_permissions: u32,
      callback: Option<&mut MediaAccessCallback>,
    ) -> i32 {
      let Some(handler) = &self.state.permission_handler else {
        return 0;
      };
      let Some(callback) = callback else {
        return 0;
      };

      let mut allowed = 0u32;
      let mut any_default = false;
      let mut any = false;
      let mut check = |bit: u32, kind: PermissionKind, allowed: &mut u32| {
        if requested_permissions & bit != 0 {
          any = true;
          match handler(kind) {
            PermissionResponse::Allow => *allowed |= bit,
            PermissionResponse::Deny => {}
            PermissionResponse::Default => any_default = true,
          }
        }
      };

      check(
        MediaAccessPermissionTypes::DEVICE_AUDIO_CAPTURE.get_raw(),
        PermissionKind::Microphone,
        &mut allowed,
      );
      check(
        MediaAccessPermissionTypes::DEVICE_VIDEO_CAPTURE.get_raw(),
        PermissionKind::Camera,
        &mut allowed,
      );
      check(
        MediaAccessPermissionTypes::DESKTOP_AUDIO_CAPTURE.get_raw(),
        PermissionKind::DisplayCapture,
        &mut allowed,
      );
      check(
        MediaAccessPermissionTypes::DESKTOP_VIDEO_CAPTURE.get_raw(),
        PermissionKind::DisplayCapture,
        &mut allowed,
      );

      if !any {
        match handler(PermissionKind::Other) {
          PermissionResponse::Allow => {
            callback.cont(requested_permissions);
            return 1;
          }
          PermissionResponse::Deny => {
            callback.cont(0);
            return 1;
          }
          PermissionResponse::Default => return 0,
        }
      }

      if any_default && allowed == 0 && requested_permissions != 0 {
        // Let CEF use its default prompt/behavior when the handler could not
        // decide for any requested permission.
        return 0;
      }

      callback.cont(allowed);
      1
    }

    fn on_show_permission_prompt(
      &self,
      _browser: Option<&mut Browser>,
      _prompt_id: u64,
      _requesting_origin: Option<&CefString>,
      requested_permissions: u32,
      callback: Option<&mut PermissionPromptCallback>,
    ) -> i32 {
      let Some(handler) = &self.state.permission_handler else {
        return 0;
      };
      let Some(callback) = callback else {
        return 0;
      };
      let response = permission_mask_response(requested_permissions, handler.as_ref());
      match response {
        PermissionResponse::Allow => {
          callback.cont(PermissionRequestResult::ACCEPT);
          1
        }
        PermissionResponse::Deny => {
          callback.cont(PermissionRequestResult::DENY);
          1
        }
        PermissionResponse::Default => 0,
      }
    }
  }
}

fn permission_mask_response(
  mask: u32,
  handler: &(dyn Fn(PermissionKind) -> PermissionResponse + Send + Sync),
) -> PermissionResponse {
  let table: &[(u32, PermissionKind)] = &[
    (
      PermissionRequestTypes::CAMERA_STREAM.get_raw(),
      PermissionKind::Camera,
    ),
    (
      PermissionRequestTypes::CAMERA_PAN_TILT_ZOOM.get_raw(),
      PermissionKind::Camera,
    ),
    (
      PermissionRequestTypes::MIC_STREAM.get_raw(),
      PermissionKind::Microphone,
    ),
    (
      PermissionRequestTypes::GEOLOCATION.get_raw(),
      PermissionKind::Geolocation,
    ),
    (
      PermissionRequestTypes::NOTIFICATIONS.get_raw(),
      PermissionKind::Notifications,
    ),
    (
      PermissionRequestTypes::CLIPBOARD.get_raw(),
      PermissionKind::ClipboardRead,
    ),
    (
      PermissionRequestTypes::CAPTURED_SURFACE_CONTROL.get_raw(),
      PermissionKind::DisplayCapture,
    ),
    (
      PermissionRequestTypes::MIDI_SYSEX.get_raw(),
      PermissionKind::Midi,
    ),
    (
      PermissionRequestTypes::SENSORS.get_raw(),
      PermissionKind::Sensors,
    ),
    (
      PermissionRequestTypes::LOCAL_FONTS.get_raw(),
      PermissionKind::LocalFonts,
    ),
    (
      PermissionRequestTypes::WINDOW_MANAGEMENT.get_raw(),
      PermissionKind::WindowManagement,
    ),
    (
      PermissionRequestTypes::POINTER_LOCK.get_raw(),
      PermissionKind::PointerLock,
    ),
    (
      PermissionRequestTypes::MULTIPLE_DOWNLOADS.get_raw(),
      PermissionKind::AutomaticDownloads,
    ),
    (
      PermissionRequestTypes::FILE_SYSTEM_ACCESS.get_raw(),
      PermissionKind::FileSystemAccess,
    ),
    (
      PermissionRequestTypes::PROTECTED_MEDIA_IDENTIFIER.get_raw(),
      PermissionKind::MediaKeySystemAccess,
    ),
  ];

  let mut any = false;
  let mut any_default = false;
  for (bit, kind) in table {
    if mask & bit != 0 {
      any = true;
      match handler(*kind) {
        PermissionResponse::Allow => {}
        PermissionResponse::Deny => return PermissionResponse::Deny,
        PermissionResponse::Default => any_default = true,
      }
    }
  }

  if !any {
    return handler(PermissionKind::Other);
  }
  if any_default {
    PermissionResponse::Default
  } else {
    PermissionResponse::Allow
  }
}

cef::wrap_download_handler! {
  struct FunxbrowserDownloadHandler {
    state: Rc<ViewState>,
  }
  impl DownloadHandler {
    fn can_download(
      &self,
      _browser: Option<&mut Browser>,
      _url: Option<&CefString>,
      _request_method: Option<&CefString>,
    ) -> i32 {
      1
    }

    fn on_before_download(
      &self,
      _browser: Option<&mut Browser>,
      download_item: Option<&mut DownloadItem>,
      suggested_name: Option<&CefString>,
      callback: Option<&mut BeforeDownloadCallback>,
    ) -> i32 {
      let Some(callback) = callback else {
        return 0;
      };
      let url = download_item
        .map(|item| cef_string_from_userfree(item.url()))
        .unwrap_or_default();
      let suggested_name = suggested_name
        .map(ToString::to_string)
        .unwrap_or_else(|| "download".to_string());

      let mut destination = dirs::download_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(std::env::temp_dir);
      destination.push(&suggested_name);
      let (base, ext) = suggested_name
        .split_once('.')
        .map(|(base, ext)| (base.to_string(), format!(".{ext}")))
        .unwrap_or((suggested_name.clone(), String::new()));
      let mut counter = 1;
      while destination.exists() {
        destination.set_file_name(format!("{base} ({counter}){ext}"));
        counter += 1;
      }

      let allowed = match self.state.download_started_handler.borrow_mut().as_mut() {
        Some(handler) => handler(url, &mut destination),
        None => true,
      };

      if !allowed {
        return 0;
      }
      let path = destination.to_string_lossy().to_string();
      callback.cont(Some(&CefString::from(path.as_str())), 0);
      1
    }

    fn on_download_updated(
      &self,
      _browser: Option<&mut Browser>,
      download_item: Option<&mut DownloadItem>,
      _callback: Option<&mut DownloadItemCallback>,
    ) {
      let Some(item) = download_item else {
        return;
      };
      let complete = item.is_complete() != 0;
      let canceled = item.is_canceled() != 0;
      let interrupted = item.is_interrupted() != 0;
      if !(complete || canceled || interrupted) {
        return;
      }
      let id = item.id();
      if !self.state.downloads_done.borrow_mut().insert(id) {
        return;
      }
      if let Some(handler) = &self.state.download_completed_handler {
        let url = cef_string_from_userfree(item.url());
        let success = complete && !canceled && !interrupted;
        let path = if success {
          let path = cef_string_from_userfree(item.full_path());
          if path.is_empty() {
            None
          } else {
            Some(std::path::PathBuf::from(path))
          }
        } else {
          None
        };
        handler(url, path, success);
      }
    }
  }
}

cef::wrap_client! {
  struct FunxbrowserClient {
    state: Rc<ViewState>,
  }
  impl Client {
    fn life_span_handler(&self) -> Option<LifeSpanHandler> {
      Some(FunxbrowserLifeSpanHandler::new(self.state.clone()))
    }

    fn load_handler(&self) -> Option<LoadHandler> {
      if self.state.on_page_load_handler.is_some() {
        Some(FunxbrowserLoadHandler::new(self.state.clone()))
      } else {
        None
      }
    }

    fn display_handler(&self) -> Option<DisplayHandler> {
      if self.state.document_title_changed_handler.is_some() {
        Some(FunxbrowserDisplayHandler::new(self.state.clone()))
      } else {
        None
      }
    }

    fn permission_handler(&self) -> Option<PermissionHandler> {
      if self.state.permission_handler.is_some() {
        Some(FunxbrowserPermissionHandler::new(self.state.clone()))
      } else {
        None
      }
    }

    fn download_handler(&self) -> Option<DownloadHandler> {
      if self.state.download_started_handler.borrow().is_some()
        || self.state.download_completed_handler.is_some()
      {
        Some(FunxbrowserDownloadHandler::new(self.state.clone()))
      } else {
        None
      }
    }

    fn request_handler(&self) -> Option<RequestHandler> {
      Some(FunxbrowserRequestHandler::new(self.state.clone()))
    }

    fn on_process_message_received(
      &self,
      _browser: Option<&mut Browser>,
      frame: Option<&mut Frame>,
      source_process: ProcessId,
      message: Option<&mut ProcessMessage>,
    ) -> i32 {
      if source_process != ProcessId::RENDERER {
        return 0;
      }
      let Some(message) = message else {
        return 0;
      };
      let name = cef_string_from_userfree(message.name());
      match name.as_str() {
        ipc::IPC_MESSAGE => {
          let Some(handler) = &self.state.ipc_handler else {
            return 1;
          };
          let Some(arguments) = message.argument_list() else {
            return 1;
          };
          if arguments.size() == 0 {
            return 1;
          }
          let body = cef_string_from_userfree(arguments.string(0));
          let url = frame
            .map(|frame| {
              let url = cef_string_from_userfree(frame.url());
              revert_url(&url, &self.state.protocols)
            })
            .unwrap_or_default();
          if let Ok(request) = HttpRequest::builder().uri(url).body(body) {
            handler(request);
          }
          1
        }
        ipc::EVAL_RESULT_MESSAGE => {
          let Some(arguments) = message.argument_list() else {
            return 1;
          };
          if arguments.size() < 2 {
            return 1;
          }
          let id = arguments.int(0);
          let result = cef_string_from_userfree(arguments.string(1));
          let callback = self.state.eval_callbacks.borrow_mut().remove(&id);
          if let Some(callback) = callback {
            callback(result);
          }
          1
        }
        _ => 0,
      }
    }
  }
}

// The request handler lives in the protocol module because it owns the custom
// protocol table.
use self::protocol::FunxbrowserRequestHandler;

// ---------------------------------------------------------------------------
// Evaluation helpers
// ---------------------------------------------------------------------------

fn eval_on_frame(
  frame: &mut Frame,
  state: &Rc<ViewState>,
  script: &str,
  callback: Option<EvalCallback>,
) {
  match callback {
    None => {
      frame.execute_java_script(Some(&CefString::from(script)), None, 0);
    }
    Some(callback) => {
      let id = state.next_eval_id.get();
      state.next_eval_id.set(id.wrapping_add(1));
      state.eval_callbacks.borrow_mut().insert(id, callback);

      if let Some(mut message) = process_message_create(Some(&CefString::from(ipc::EVAL_MESSAGE))) {
        if let Some(list) = message.argument_list() {
          list.set_size(2);
          list.set_int(0, id);
          list.set_string(1, Some(&CefString::from(script)));
        }
        frame.send_process_message(ProcessId::RENDERER, Some(&mut message));
      }
    }
  }
}

fn dispatch_eval(
  frame: Option<Frame>,
  state: &Rc<ViewState>,
  script: &str,
  callback: Option<EvalCallback>,
) {
  match frame {
    Some(mut frame) => eval_on_frame(&mut frame, state, script, callback),
    None => {
      state
        .pending_evals
        .borrow_mut()
        .push((script.to_string(), callback));
    }
  }
}

// ---------------------------------------------------------------------------
// Embedding
// ---------------------------------------------------------------------------

mod embedding {
  use super::*;
  use gtk::prelude::*;
  use x11_dl::xlib::Xlib;

  pub(super) struct X11Embed {
    xlib: Xlib,
    display: *mut x11_dl::xlib::Display,
    container: x11_dl::xlib::Window,
    bounds: Cell<Rect>,
  }

  impl X11Embed {
    pub(super) fn new(
      parent: u64,
      attributes_bounds: Option<Rect>,
      is_child: bool,
      visible: bool,
    ) -> Result<Self> {
      let xlib = Xlib::open()?;
      let display = unsafe { (xlib.XOpenDisplay)(ptr::null()) };
      if display.is_null() {
        return Err(Error::X11DisplayNotFound);
      }

      let (bounds, x, y, width, height) = if is_child {
        let bounds = attributes_bounds.unwrap_or_else(|| bounds_from_i32(0, 0, 200, 200));
        let (x, y, width, height) = rect_to_i32(bounds);
        (bounds, x, y, width, height)
      } else {
        let mut attrs = unsafe { std::mem::zeroed() };
        let ok = unsafe {
          (xlib.XGetWindowAttributes)(display, parent as x11_dl::xlib::Window, &mut attrs)
        };
        let width = if ok != 0 && attrs.width > 0 {
          attrs.width as i32
        } else {
          800
        };
        let height = if ok != 0 && attrs.height > 0 {
          attrs.height as i32
        } else {
          600
        };
        (bounds_from_i32(0, 0, width, height), 0, 0, width, height)
      };

      let container = unsafe {
        (xlib.XCreateSimpleWindow)(
          display,
          parent as x11_dl::xlib::Window,
          x,
          y,
          width.max(1) as u32,
          height.max(1) as u32,
          0,
          0,
          0,
        )
      };
      if container == 0 {
        unsafe {
          (xlib.XCloseDisplay)(display);
        }
        return Err(Error::CefError(
          "failed to create X11 container window".into(),
        ));
      }

      if visible {
        unsafe {
          (xlib.XMapWindow)(display, container);
          (xlib.XFlush)(display);
        }
      }

      Ok(Self {
        xlib,
        display,
        container,
        bounds: Cell::new(bounds),
      })
    }

    #[allow(clippy::unnecessary_cast)]
    pub(super) fn xid(&self) -> u64 {
      self.container as u64
    }

    pub(super) fn bounds(&self) -> Rect {
      self.bounds.get()
    }

    pub(super) fn set_bounds(&self, bounds: Rect) {
      let (x, y, width, height) = rect_to_i32(bounds);
      unsafe {
        (self.xlib.XMoveResizeWindow)(
          self.display,
          self.container,
          x,
          y,
          width as u32,
          height as u32,
        );
        (self.xlib.XFlush)(self.display);
      }
      self.bounds.set(bounds);
    }

    pub(super) fn set_visible(&self, visible: bool) {
      unsafe {
        if visible {
          (self.xlib.XMapWindow)(self.display, self.container);
        } else {
          (self.xlib.XUnmapWindow)(self.display, self.container);
        }
        (self.xlib.XFlush)(self.display);
      }
    }

    pub(super) fn destroy(&self) {
      unsafe {
        if self.container != 0 {
          (self.xlib.XDestroyWindow)(self.display, self.container);
          (self.xlib.XFlush)(self.display);
        }
      }
    }
  }

  impl Drop for X11Embed {
    fn drop(&mut self) {
      if !self.display.is_null() {
        self.destroy();
        unsafe {
          (self.xlib.XCloseDisplay)(self.display);
        }
      }
    }
  }

  pub(super) struct GtkEmbed {
    pub(super) event_box: gtk::EventBox,
    pub(super) parent: gtk::Container,
    bounds: Rc<RefCell<Rect>>,
    xid: u64,
  }

  impl GtkEmbed {
    #[allow(clippy::unnecessary_cast)]
    pub(super) fn new<W: gtk::prelude::IsA<gtk::Container>>(
      container: &W,
      bounds: Option<Rect>,
      visible: bool,
      state: Rc<ViewState>,
    ) -> Result<Self> {
      gtk::init().map_err(|e| Error::CefError(format!("failed to initialize GTK: {e}")))?;

      let display = gtk::gdk::Display::default().ok_or(Error::X11DisplayNotFound)?;
      if display.downcast_ref::<gdkx11::X11Display>().is_none() {
        return Err(Error::UnsupportedWindowHandle);
      }

      let event_box = gtk::EventBox::new();
      let initial_bounds = bounds.unwrap_or_else(|| bounds_from_i32(0, 0, 200, 200));
      let (x, y, width, height) = rect_to_i32(initial_bounds);

      if let Some(fixed) = container.dynamic_cast_ref::<gtk::Fixed>() {
        event_box.set_size_request(width, height);
        fixed.put(&event_box, x, y);
      } else if let Some(box_container) = container.dynamic_cast_ref::<gtk::Box>() {
        box_container.pack_start(&event_box, true, true, 0);
      } else {
        container.add(&event_box);
      }

      if visible {
        event_box.show_all();
      }
      event_box.realize();
      let gdk_window = event_box.window().ok_or_else(|| {
        Error::CefError(
          "GTK container is not realized; show the window before creating the webview".into(),
        )
      })?;
      let x11_window = gdk_window
        .downcast::<gdkx11::X11Window>()
        .map_err(|_| Error::UnsupportedWindowHandle)?;
      let xid = x11_window.xid() as u64;

      let bounds = Rc::new(RefCell::new(initial_bounds));
      let bounds_for_alloc = bounds.clone();
      let state_for_alloc = state.clone();
      event_box.connect_size_allocate(move |_, allocation| {
        let width = allocation.width().max(1);
        let height = allocation.height().max(1);
        {
          let mut current = bounds_for_alloc.borrow_mut();
          current.size = LogicalSize::new(width, height).into();
        }
        if let Some(host) = state_for_alloc.host() {
          host.was_resized();
        }
      });

      let parent: gtk::Container = container.clone().upcast::<gtk::Container>();
      Ok(Self {
        event_box,
        parent,
        bounds,
        xid,
      })
    }

    pub(super) fn xid(&self) -> u64 {
      self.xid
    }

    pub(super) fn bounds(&self) -> Rect {
      *self.bounds.borrow()
    }

    pub(super) fn set_bounds(&self, new_bounds: Rect) {
      let (x, y, width, height) = rect_to_i32(new_bounds);
      if let Some(fixed) = self.parent.dynamic_cast_ref::<gtk::Fixed>() {
        self.event_box.set_size_request(width, height);
        fixed.move_(&self.event_box, x, y);
      } else {
        self.event_box.set_size_request(width, height);
      }
      *self.bounds.borrow_mut() = new_bounds;
      self.event_box.queue_resize();
    }

    pub(super) fn set_visible(&self, visible: bool) {
      if visible {
        self.event_box.show_all();
      } else {
        self.event_box.hide();
      }
    }

    pub(super) fn destroy(&self) {
      self.event_box.hide();
      if self.event_box.parent().is_some() {
        self.parent.remove(&self.event_box);
      }
    }
  }

  impl Drop for GtkEmbed {
    fn drop(&mut self) {
      self.destroy();
    }
  }
}

enum Embed {
  X11(Box<embedding::X11Embed>),
  Gtk(Box<embedding::GtkEmbed>),
}

impl Embed {
  fn xid(&self) -> u64 {
    match self {
      Embed::X11(embed) => embed.xid(),
      Embed::Gtk(embed) => embed.xid(),
    }
  }

  fn bounds(&self) -> Rect {
    match self {
      Embed::X11(embed) => embed.bounds(),
      Embed::Gtk(embed) => embed.bounds(),
    }
  }

  fn set_bounds(&self, bounds: Rect) {
    match self {
      Embed::X11(embed) => embed.set_bounds(bounds),
      Embed::Gtk(embed) => embed.set_bounds(bounds),
    }
  }

  fn set_visible(&self, visible: bool) {
    match self {
      Embed::X11(embed) => embed.set_visible(visible),
      Embed::Gtk(embed) => embed.set_visible(visible),
    }
  }
}

// ---------------------------------------------------------------------------
// InnerWebView
// ---------------------------------------------------------------------------

pub(crate) struct InnerWebView {
  pub(crate) webview: Browser,
  embed: Embed,
  state: Rc<ViewState>,
  request_context: Option<RequestContext>,
}

impl Drop for InnerWebView {
  fn drop(&mut self) {
    if !self.state.closed.get()
      && let Some(host) = self.webview.host()
    {
      host.close_browser(1);
    }
    self.state.browser.borrow_mut().take();
  }
}

impl InnerWebView {
  pub fn new<W: HasWindowHandle>(
    window: &W,
    attributes: WebViewAttributes,
    pl_attrs: crate::PlatformSpecificWebViewAttributes,
  ) -> Result<Self> {
    let raw = window.window_handle()?.as_raw();
    Self::new_x11(raw, attributes, pl_attrs, false)
  }

  pub fn new_as_child<W: HasWindowHandle>(
    parent: &W,
    attributes: WebViewAttributes,
    pl_attrs: crate::PlatformSpecificWebViewAttributes,
  ) -> Result<Self> {
    let raw = parent.window_handle()?.as_raw();
    Self::new_x11(raw, attributes, pl_attrs, true)
  }

  #[allow(clippy::unnecessary_cast)]
  fn new_x11(
    raw: RawWindowHandle,
    attributes: WebViewAttributes,
    pl_attrs: crate::PlatformSpecificWebViewAttributes,
    is_child: bool,
  ) -> Result<Self> {
    let parent = match raw {
      RawWindowHandle::Xlib(handle) => handle.window as u64,
      RawWindowHandle::Xcb(handle) => handle.window.get() as u64,
      _ => return Err(Error::UnsupportedWindowHandle),
    };

    let attributes_bounds = attributes.bounds;
    let prepared = prepare(attributes, pl_attrs)?;
    let embed = embedding::X11Embed::new(parent, attributes_bounds, is_child, prepared.visible)?;
    let embed = Embed::X11(Box::new(embed));
    Self::finish(prepared, embed)
  }

  pub fn new_gtk<W>(
    container: &W,
    attributes: WebViewAttributes,
    pl_attrs: crate::PlatformSpecificWebViewAttributes,
  ) -> Result<Self>
  where
    W: gtk::prelude::IsA<gtk::Container>,
  {
    let attributes_bounds = attributes.bounds;
    let prepared = prepare(attributes, pl_attrs)?;
    let embed = embedding::GtkEmbed::new(
      container,
      attributes_bounds,
      prepared.visible,
      prepared.state.clone(),
    )?;
    let embed = Embed::Gtk(Box::new(embed));
    Self::finish(prepared, embed)
  }

  fn finish(prepared: Prepared, embed: Embed) -> Result<Self> {
    let bounds = embed.bounds();
    let (_, _, width, height) = rect_to_i32(bounds);

    let mut window_info = WindowInfo::default().set_as_child(
      embed.xid(),
      &cef::Rect {
        x: 0,
        y: 0,
        width,
        height,
      },
    );
    window_info.runtime_style = RuntimeStyle::ALLOY;

    let mut browser_settings = BrowserSettings::default();
    if prepared.javascript_disabled {
      browser_settings.javascript = State::DISABLED;
    }
    let background_color = if prepared.transparent {
      Some((0, 0, 0, 0))
    } else {
      prepared.background_color
    };
    if let Some((r, g, b, a)) = background_color {
      browser_settings.background_color =
        ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
    }

    let initial_url = if let Some(url) = &prepared.url {
      url.clone()
    } else if let Some(html) = &prepared.html {
      html_to_data_url(html)
    } else {
      "about:blank".to_string()
    };

    let load_headers_after = if prepared.url.is_some() {
      prepared.headers.clone()
    } else {
      None
    };

    let mut extra_info = build_extra_info(
      &prepared.id,
      prepared.state.ipc_handler.is_some(),
      &prepared.initialization_scripts,
    );

    let mut client = FunxbrowserClient::new(prepared.state.clone());
    let mut request_context = prepared.request_context.clone();

    let browser = browser_host_create_browser_sync(
      Some(&window_info),
      Some(&mut client),
      Some(&CefString::from(initial_url.as_str())),
      Some(&browser_settings),
      extra_info.as_mut(),
      request_context.as_mut(),
    )
    .ok_or_else(|| Error::CefError("failed to create CEF browser".into()))?;

    if prepared.state.browser.borrow().is_none() {
      *prepared.state.browser.borrow_mut() = Some(browser.clone());
    }

    if let Some(headers) = load_headers_after {
      load_url_with_headers(&browser, &initial_url, headers)?;
    }

    Ok(Self {
      webview: browser,
      embed,
      state: prepared.state,
      request_context,
    })
  }

  pub fn id(&self) -> crate::WebViewId<'_> {
    &self.state.id
  }

  pub fn url(&self) -> Result<String> {
    let Some(frame) = self.webview.main_frame() else {
      return Err(Error::CefError("no main frame".into()));
    };
    let url = cef_string_from_userfree(frame.url());
    Ok(revert_url(&url, &self.state.protocols))
  }

  pub fn eval(&self, js: &str, callback: Option<impl Fn(String) + Send + 'static>) -> Result<()> {
    let callback: Option<EvalCallback> = callback.map(|c| Box::new(c) as EvalCallback);
    if !self.state.loaded_once.get() {
      self
        .state
        .pending_evals
        .borrow_mut()
        .push((js.to_string(), callback));
      return Ok(());
    }
    let frame = self.webview.main_frame();
    dispatch_eval(frame, &self.state, js, callback);
    Ok(())
  }

  pub fn print(&self) -> Result<()> {
    if let Some(host) = self.host() {
      host.print();
    }
    Ok(())
  }

  pub fn cookies_for_url(&self, url: &str) -> Result<Vec<cookie::Cookie<'static>>> {
    let Some(manager) = self.cookie_manager() else {
      return Ok(Vec::new());
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let mut visitor = CookieCollector::new(tx, RefCell::new(Vec::new()), Cell::new(false));
    manager.visit_url_cookies(Some(&CefString::from(url)), 1, Some(&mut visitor));
    // CEF does not invoke the visitor when there are no cookies, so use a
    // short grace period for the empty case instead of the full timeout.
    Ok(wait_with_pump_timeout(rx, Duration::from_millis(250))?.unwrap_or_default())
  }

  pub fn cookies(&self) -> Result<Vec<cookie::Cookie<'static>>> {
    let Some(manager) = self.cookie_manager() else {
      return Ok(Vec::new());
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let mut visitor = CookieCollector::new(tx, RefCell::new(Vec::new()), Cell::new(false));
    manager.visit_all_cookies(Some(&mut visitor));
    // See `cookies_for_url` above: no visitor call is made for an empty store.
    Ok(wait_with_pump_timeout(rx, Duration::from_millis(250))?.unwrap_or_default())
  }

  pub fn set_cookie(&self, cookie: &cookie::Cookie<'_>) -> Result<()> {
    let Some(manager) = self.cookie_manager() else {
      return Ok(());
    };
    let url = cookie_url(cookie);
    let cef_cookie = cookie_into_cef(cookie);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut callback = FunxbrowserSetCookieCallback::new(tx);
    manager.set_cookie(
      Some(&CefString::from(url.as_str())),
      Some(&cef_cookie),
      Some(&mut callback),
    );
    let success = wait_with_pump(rx)?;
    if success {
      Ok(())
    } else {
      Err(Error::CefError("failed to set cookie".into()))
    }
  }

  pub fn delete_cookie(&self, cookie: &cookie::Cookie<'_>) -> Result<()> {
    let Some(manager) = self.cookie_manager() else {
      return Ok(());
    };
    let url = cookie_url(cookie);
    let name = cookie.name();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut callback = FunxbrowserDeleteCookiesCallback::new(tx);
    manager.delete_cookies(
      Some(&CefString::from(url.as_str())),
      Some(&CefString::from(name)),
      Some(&mut callback),
    );
    let _ = wait_with_pump(rx)?;
    Ok(())
  }

  pub fn clear_all_browsing_data(&self) -> Result<()> {
    if let Some(manager) = self.cookie_manager() {
      manager.delete_cookies(None, None, None);
    }
    if let Some(context) = self
      .request_context
      .as_ref()
      .or(cef::request_context_get_global_context().as_ref())
    {
      context.clear_http_cache(None);
    }
    Ok(())
  }

  pub fn load_url(&self, url: &str) -> Result<()> {
    let url = rewrite_url(url, &self.state.protocols);
    if let Some(frame) = self.webview.main_frame() {
      frame.load_url(Some(&CefString::from(url.as_str())));
    }
    Ok(())
  }

  pub fn load_url_with_headers(&self, url: &str, headers: http::HeaderMap) -> Result<()> {
    let url = rewrite_url(url, &self.state.protocols);
    load_url_with_headers(&self.webview, &url, headers)
  }

  pub fn load_html(&self, html: &str) -> Result<()> {
    let url = html_to_data_url(html);
    if let Some(frame) = self.webview.main_frame() {
      frame.load_url(Some(&CefString::from(url.as_str())));
    }
    Ok(())
  }

  pub fn reload(&self) -> Result<()> {
    self.webview.reload();
    Ok(())
  }

  pub fn go_forward(&self) -> Result<()> {
    self.webview.go_forward();
    Ok(())
  }

  pub fn go_back(&self) -> Result<()> {
    self.webview.go_back();
    Ok(())
  }

  pub fn can_go_forward(&self) -> Result<bool> {
    Ok(self.webview.can_go_forward() != 0)
  }

  pub fn can_go_back(&self) -> Result<bool> {
    Ok(self.webview.can_go_back() != 0)
  }

  pub fn zoom(&self, scale_factor: f64) -> Result<()> {
    if let Some(host) = self.host() {
      let level = if scale_factor > 0.0 {
        scale_factor.ln() / 1.2_f64.ln()
      } else {
        0.0
      };
      host.set_zoom_level(level);
    }
    Ok(())
  }

  pub fn set_background_color(&self, _background_color: RGBA) -> Result<()> {
    // CEF windowed browsers only allow configuring the background color at
    // creation time through CefBrowserSettings.
    Ok(())
  }

  pub fn bounds(&self) -> Result<Rect> {
    Ok(self.embed.bounds())
  }

  pub fn set_bounds(&self, bounds: Rect) -> Result<()> {
    self.embed.set_bounds(bounds);
    if let Some(host) = self.host() {
      host.was_resized();
    }
    Ok(())
  }

  pub fn set_visible(&self, visible: bool) -> Result<()> {
    let was_visible = self.state.visible.replace(visible);
    if was_visible == visible {
      return Ok(());
    }
    self.embed.set_visible(visible);
    if let Some(host) = self.host() {
      host.was_hidden(if visible { 0 } else { 1 });
    }
    Ok(())
  }

  pub fn focus(&self) -> Result<()> {
    if let Some(host) = self.host() {
      host.set_focus(1);
    }
    Ok(())
  }

  pub fn focus_parent(&self) -> Result<()> {
    if let Some(host) = self.host() {
      host.set_focus(0);
    }
    Ok(())
  }

  #[cfg(any(debug_assertions, feature = "devtools"))]
  pub fn open_devtools(&self) {
    if let Some(host) = self.host() {
      host.show_dev_tools(None, None, None, None);
    }
  }

  #[cfg(any(debug_assertions, feature = "devtools"))]
  pub fn close_devtools(&self) {
    if let Some(host) = self.host() {
      host.close_dev_tools();
    }
  }

  #[cfg(any(debug_assertions, feature = "devtools"))]
  pub fn is_devtools_open(&self) -> bool {
    self
      .host()
      .map(|host| host.has_dev_tools() != 0)
      .unwrap_or(false)
  }

  pub fn reparent<W>(&self, container: &W) -> Result<()>
  where
    W: gtk::prelude::IsA<gtk::Container>,
  {
    use gtk::prelude::*;
    match &self.embed {
      Embed::Gtk(embed) => {
        if embed.event_box.parent().is_some() {
          embed.parent.remove(&embed.event_box);
        }
        if let Some(fixed) = container.dynamic_cast_ref::<gtk::Fixed>() {
          let bounds = embed.bounds();
          let (x, y, width, height) = rect_to_i32(bounds);
          fixed.put(&embed.event_box, x, y);
          embed.event_box.set_size_request(width, height);
        } else if let Some(box_container) = container.dynamic_cast_ref::<gtk::Box>() {
          box_container.pack_start(&embed.event_box, true, true, 0);
        } else {
          container.add(&embed.event_box);
        }
        embed.event_box.show_all();
        if let Some(host) = self.host() {
          host.was_resized();
        }
        Ok(())
      }
      Embed::X11(_) => Err(Error::CefError(
        "reparent is only supported for webviews created with build_gtk".into(),
      )),
    }
  }

  fn host(&self) -> Option<BrowserHost> {
    self.webview.host().filter(|_| self.webview.is_valid() != 0)
  }

  fn cookie_manager(&self) -> Option<CookieManager> {
    if let Some(context) = &self.request_context
      && let Some(manager) = context.cookie_manager(None)
    {
      return Some(manager);
    }
    cookie_manager_get_global_manager(None)
  }
}

fn load_url_with_headers(browser: &Browser, url: &str, headers: http::HeaderMap) -> Result<()> {
  let Some(frame) = browser.main_frame() else {
    return Err(Error::CefError("no main frame".into()));
  };
  let Some(mut request) = request_create() else {
    return Err(Error::CefError("failed to create CEF request".into()));
  };
  request.set_url(Some(&CefString::from(url)));
  request.set_method(Some(&CefString::from("GET")));
  let mut header_map = CefStringMultimap::new();
  for (name, value) in headers.iter() {
    if let Ok(value) = value.to_str() {
      header_map.append(name.as_str(), value);
    }
  }
  request.set_header_map(Some(&mut header_map));
  frame.load_request(Some(&mut request));
  Ok(())
}

fn wait_with_pump_timeout<T>(
  rx: std::sync::mpsc::Receiver<T>,
  timeout: Duration,
) -> Result<Option<T>> {
  let start = Instant::now();
  loop {
    pump_once();
    match rx.try_recv() {
      Ok(value) => return Ok(Some(value)),
      Err(std::sync::mpsc::TryRecvError::Empty) => {}
      Err(std::sync::mpsc::TryRecvError::Disconnected) => {
        return Err(Error::CefError("CEF callback channel disconnected".into()));
      }
    }
    if start.elapsed() >= timeout {
      return Ok(None);
    }
    std::thread::sleep(Duration::from_millis(2));
  }
}

fn wait_with_pump<T>(rx: std::sync::mpsc::Receiver<T>) -> Result<T> {
  wait_with_pump_timeout(rx, CEF_TIMEOUT)?.ok_or_else(|| {
    Error::Io(std::io::Error::new(
      std::io::ErrorKind::TimedOut,
      "timed out waiting for CEF callback",
    ))
  })
}

// ---------------------------------------------------------------------------
// Cookies
// ---------------------------------------------------------------------------

cef::wrap_cookie_visitor! {
  struct CookieCollector {
    tx: std::sync::mpsc::Sender<Vec<cookie::Cookie<'static>>>,
    cookies: RefCell<Vec<cookie::Cookie<'static>>>,
    done: Cell<bool>,
  }
  impl CookieVisitor {
    fn visit(
      &self,
      cookie: Option<&Cookie>,
      count: i32,
      total: i32,
      _delete_cookie: Option<&mut i32>,
    ) -> i32 {
      if let Some(cookie) = cookie {
        self.cookies.borrow_mut().push(cookie_from_cef(cookie));
      }
      let finished = cookie.is_none() || count + 1 >= total;
      if finished && !self.done.replace(true) {
        let _ = self.tx.send(self.cookies.borrow().clone());
        return 0;
      }
      1
    }
  }
}

cef::wrap_set_cookie_callback! {
  struct FunxbrowserSetCookieCallback {
    tx: std::sync::mpsc::Sender<bool>,
  }
  impl SetCookieCallback {
    fn on_complete(&self, success: i32) {
      let _ = self.tx.send(success != 0);
    }
  }
}

cef::wrap_delete_cookies_callback! {
  struct FunxbrowserDeleteCookiesCallback {
    tx: std::sync::mpsc::Sender<i32>,
  }
  impl DeleteCookiesCallback {
    fn on_complete(&self, num_deleted: i32) {
      let _ = self.tx.send(num_deleted);
    }
  }
}

fn cookie_url(cookie: &cookie::Cookie<'_>) -> String {
  let secure = cookie.secure().unwrap_or(false);
  let domain = cookie.domain().unwrap_or("").trim_start_matches('.');
  let host = if domain.is_empty() {
    "localhost"
  } else {
    domain
  };
  let path = cookie.path().unwrap_or("/");
  let path = if path.starts_with('/') {
    path.to_string()
  } else {
    format!("/{path}")
  };
  format!(
    "{}://{}{}",
    if secure { "https" } else { "http" },
    host,
    path
  )
}

fn cookie_from_cef(cookie: &Cookie) -> cookie::Cookie<'static> {
  let name = cookie.name.to_string();
  let value = cookie.value.to_string();
  let mut builder = cookie::CookieBuilder::new(name, value);
  let domain = cookie.domain.to_string();
  if !domain.is_empty() {
    builder = builder.domain(domain);
  }
  let path = cookie.path.to_string();
  if !path.is_empty() {
    builder = builder.path(path);
  }
  builder = builder.http_only(cookie.httponly != 0);
  builder = builder.secure(cookie.secure != 0);
  let same_site = if cookie.same_site == CookieSameSite::LAX_MODE {
    cookie::SameSite::Lax
  } else if cookie.same_site == CookieSameSite::STRICT_MODE {
    cookie::SameSite::Strict
  } else {
    cookie::SameSite::None
  };
  builder = builder.same_site(same_site);

  let expires = if cookie.has_expires != 0 {
    let secs = cookie.expires.val / 1_000_000 - WINDOWS_EPOCH_OFFSET_SECS;
    cookie::time::OffsetDateTime::from_unix_timestamp(secs)
      .ok()
      .map(cookie::Expiration::DateTime)
  } else {
    Some(cookie::Expiration::Session)
  };
  if let Some(expires) = expires {
    builder = builder.expires(expires);
  }
  builder.build()
}

fn cookie_into_cef(cookie: &cookie::Cookie<'_>) -> Cookie {
  let mut cef_cookie = Cookie {
    name: CefString::from(cookie.name()),
    value: CefString::from(cookie.value()),
    domain: cookie.domain().map(CefString::from).unwrap_or_default(),
    path: CefString::from(cookie.path().unwrap_or("/")),
    secure: cookie.secure().unwrap_or(false) as i32,
    httponly: cookie.http_only().unwrap_or(false) as i32,
    ..Cookie::default()
  };
  if let Some(same_site) = cookie.same_site() {
    cef_cookie.same_site = match same_site {
      cookie::SameSite::Lax => CookieSameSite::LAX_MODE,
      cookie::SameSite::Strict => CookieSameSite::STRICT_MODE,
      cookie::SameSite::None => CookieSameSite::NO_RESTRICTION,
    };
  }
  let expires = if let Some(max_age) = cookie.max_age() {
    Some(cookie::time::OffsetDateTime::now_utc() + max_age)
  } else {
    cookie.expires_datetime()
  };
  if let Some(expires) = expires {
    let unix = expires.unix_timestamp();
    cef_cookie.expires = Basetime {
      val: (unix + WINDOWS_EPOCH_OFFSET_SECS) * 1_000_000,
    };
    cef_cookie.has_expires = 1;
  }
  cef_cookie
}

pub fn platform_webview_version() -> Result<String> {
  // The CEF C API exposes the API version rather than the full version
  // string; build a human readable version from it.
  let api_version = cef::api_version();
  let major = api_version / 10000;
  let minor = (api_version % 10000) / 100;
  let patch = api_version % 100;
  Ok(format!("{major}.{minor}.{patch}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn base64_encodes_html_data_urls() {
    assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    assert_eq!(base64_encode(b"<html></html>"), "PGh0bWw+PC9odG1sPg==");
    assert_eq!(base64_encode(b""), "");
    assert!(html_to_data_url("<p>hi</p>").starts_with("data:text/html;base64,"));
  }
}
