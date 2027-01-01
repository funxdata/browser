// Copyright 2020-2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! CEF application, browser process and render process glue.
//!
//! The Linux port uses CEF's multi-process model. The browser process hosts the
//! [`FunxbrowserApp`], while the render processes use [`FunxbrowserRenderProcessHandler`] to
//! expose `window.ipc.postMessage` and to evaluate scripts with a result.

use std::{cell::RefCell, collections::HashMap, path::PathBuf, sync::Mutex};

use cef::*;

use crate::ProxyConfig;

pub(crate) const IPC_MESSAGE: &str = "funxbrowser_ipc";
pub(crate) const EVAL_MESSAGE: &str = "funxbrowser_eval";
pub(crate) const EVAL_RESULT_MESSAGE: &str = "funxbrowser_eval_result";

const IPC_DEFINE_SCRIPT: &str = r#"
(function () {
  if (!window.__funxbrowser_ipc) { return; }
  var post = function (s) { window.__funxbrowser_ipc.postMessage(String(s)); };
  Object.defineProperty(window, 'ipc', {
    value: Object.freeze({ postMessage: post }),
    configurable: false,
  });
})();
"#;

#[derive(Clone, Debug, Default)]
pub(crate) struct CommandLineOptions {
  pub(crate) autoplay: bool,
  pub(crate) proxy: Option<ProxyConfig>,
  pub(crate) extension_path: Option<PathBuf>,
}

static COMMAND_LINE_OPTIONS: Mutex<Option<CommandLineOptions>> = Mutex::new(None);

pub(crate) fn set_command_line_options(options: CommandLineOptions) {
  if let Ok(mut current) = COMMAND_LINE_OPTIONS.lock() {
    *current = Some(options);
  }
}

pub(crate) fn command_line_options() -> Option<CommandLineOptions> {
  COMMAND_LINE_OPTIONS.lock().ok().and_then(|o| o.clone())
}

cef::wrap_browser_process_handler! {
  pub(crate) struct FunxbrowserBrowserProcessHandler {}
  impl BrowserProcessHandler {}
}

#[derive(Default, Clone)]
struct RendererState {
  ipc_enabled: bool,
  init_scripts_main: Vec<String>,
  init_scripts_all: Vec<String>,
}

thread_local! {
  static RENDERER_STATES: RefCell<HashMap<i32, RendererState>> = RefCell::new(HashMap::new());
}

pub(crate) fn cef_string_from_userfree(value: CefStringUserfree) -> String {
  CefString::from(&value).to_string()
}

fn js_string_literal(input: &str) -> String {
  let mut out = String::with_capacity(input.len() + 2);
  out.push('"');
  for c in input.chars() {
    match c {
      '"' => out.push_str("\\\""),
      '\\' => out.push_str("\\\\"),
      '\n' => out.push_str("\\n"),
      '\r' => out.push_str("\\r"),
      '\t' => out.push_str("\\t"),
      c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
      c => out.push(c),
    }
  }
  out.push('"');
  out
}

// V8 handler exposed to the page as `window.__funxbrowser_ipc.postMessage`.
cef::wrap_v8_handler! {
  struct FunxbrowserIpcV8Handler {
    frame: Frame,
  }
  impl V8Handler {
    fn execute(
      &self,
      _name: Option<&CefString>,
      _object: Option<&mut V8Value>,
      arguments: Option<&[Option<V8Value>]>,
      _retval: Option<&mut Option<V8Value>>,
      _exception: Option<&mut CefString>,
    ) -> i32 {
      let Some(arguments) = arguments else {
        return 1;
      };
      let Some(Some(value)) = arguments.first() else {
        return 1;
      };
      if value.is_string() == 0 {
        return 1;
      }
      let body = cef_string_from_userfree(value.string_value());
      if let Some(mut message) = process_message_create(Some(&CefString::from(IPC_MESSAGE))) {
        if let Some(list) = message.argument_list() {
          list.set_size(1);
          list.set_string(0, Some(&CefString::from(body.as_str())));
        }
        self
          .frame
          .send_process_message(ProcessId::BROWSER, Some(&mut message));
      }
      1
    }
  }
}

cef::wrap_render_process_handler! {
  pub(crate) struct FunxbrowserRenderProcessHandler {}
  impl RenderProcessHandler {
    fn on_browser_created(
      &self,
      browser: Option<&mut Browser>,
      extra_info: Option<&mut DictionaryValue>,
    ) {
      let Some(browser) = browser else {
        return;
      };
      let id = browser.identifier();
      let mut state = RendererState::default();

      if let Some(info) = extra_info {
        state.ipc_enabled = info.int(Some(&CefString::from("ipc"))) != 0;
        for (key, target) in [
          ("init_scripts_main", &mut state.init_scripts_main),
          ("init_scripts_all", &mut state.init_scripts_all),
        ] {
          if let Some(list) = info.list(Some(&CefString::from(key))) {
            for index in 0..list.size() {
              target.push(cef_string_from_userfree(list.string(index)));
            }
          }
        }
      }

      RENDERER_STATES.with(|states| {
        states.borrow_mut().insert(id, state);
      });
    }

    fn on_browser_destroyed(&self, browser: Option<&mut Browser>) {
      if let Some(browser) = browser {
        let id = browser.identifier();
        RENDERER_STATES.with(|states| {
          states.borrow_mut().remove(&id);
        });
      }
    }

    fn on_context_created(
      &self,
      browser: Option<&mut Browser>,
      frame: Option<&mut Frame>,
      context: Option<&mut V8Context>,
    ) {
      let (Some(browser), Some(frame), Some(context)) = (browser, frame, context) else {
        return;
      };
      let browser_id = browser.identifier();
      let Some(state) = RENDERER_STATES.with(|states| states.borrow().get(&browser_id).cloned())
      else {
        return;
      };

      let frame_obj: Frame = frame.clone();
      let is_main_frame = frame_obj.is_main() != 0;
      let entered = context.enter() != 0;

      if state.ipc_enabled {
        let mut handler = FunxbrowserIpcV8Handler::new(frame_obj.clone());
        let function = v8_value_create_function(
          Some(&CefString::from("postMessage")),
          Some(&mut handler),
        );
        let object = v8_value_create_object(None, None);
        if let (Some(mut function), Some(mut object)) = (function, object) {
          object.set_value_bykey(
            Some(&CefString::from("postMessage")),
            Some(&mut function),
            V8Propertyattribute::default(),
          );
          if let Some(global) = context.global() {
            global.set_value_bykey(
              Some(&CefString::from("__funxbrowser_ipc")),
              Some(&mut object),
              V8Propertyattribute::default(),
            );
          }
          let mut retval: Option<V8Value> = None;
          let mut exception: Option<V8Exception> = None;
          let _ = context.eval(
            Some(&CefString::from(IPC_DEFINE_SCRIPT)),
            None,
            0,
            Some(&mut retval),
            Some(&mut exception),
          );
        }
      }

      if is_main_frame {
        for script in &state.init_scripts_main {
          let mut retval: Option<V8Value> = None;
          let mut exception: Option<V8Exception> = None;
          let _ = context.eval(Some(&CefString::from(script.as_str())), None, 0, Some(&mut retval), Some(&mut exception));
        }
      }
      for script in &state.init_scripts_all {
        let mut retval: Option<V8Value> = None;
        let mut exception: Option<V8Exception> = None;
        let _ = context.eval(Some(&CefString::from(script.as_str())), None, 0, Some(&mut retval), Some(&mut exception));
      }

      if entered {
        context.exit();
      }
    }

    fn on_process_message_received(
      &self,
      browser: Option<&mut Browser>,
      frame: Option<&mut Frame>,
      source_process: ProcessId,
      message: Option<&mut ProcessMessage>,
    ) -> i32 {
      if source_process != ProcessId::BROWSER {
        return 0;
      }
      let Some(message) = message else {
        return 0;
      };
      let name = cef_string_from_userfree(message.name());
      if name != EVAL_MESSAGE {
        return 0;
      }
      let Some(frame) = frame else {
        return 1;
      };
      let Some(arguments) = message.argument_list() else {
        return 1;
      };
      if arguments.size() < 2 {
        return 1;
      }
      let id = arguments.int(0);
      let script = cef_string_from_userfree(arguments.string(1));

      let mut result = String::new();
      if let Some(context) = frame.v8_context() {
        let expression = format!(
          "(function(){{try{{return JSON.stringify(eval({}));}}catch(e){{return JSON.stringify(null);}}}})()",
          js_string_literal(&script)
        );
        let entered = context.enter() != 0;
        let mut retval: Option<V8Value> = None;
        let mut exception: Option<V8Exception> = None;
        let ok = context.eval(
          Some(&CefString::from(expression.as_str())),
          None,
          0,
          Some(&mut retval),
          Some(&mut exception),
        );
        if entered {
          context.exit();
        }
        if ok != 0
          && let Some(value) = retval
          && value.is_string() != 0
        {
          result = cef_string_from_userfree(value.string_value());
        }
      }

      if let Some(mut reply) =
        process_message_create(Some(&CefString::from(EVAL_RESULT_MESSAGE)))
      {
        if let Some(list) = reply.argument_list() {
          list.set_size(2);
          list.set_int(0, id);
          list.set_string(1, Some(&CefString::from(result.as_str())));
        }
        frame.send_process_message(ProcessId::BROWSER, Some(&mut reply));
      }
      let _ = browser;
      1
    }
  }
}

cef::wrap_app! {
  pub(crate) struct FunxbrowserApp {}
  impl App {
    fn on_before_command_line_processing(
      &self,
      process_type: Option<&CefString>,
      command_line: Option<&mut CommandLine>,
    ) {
      if process_type.is_some() {
        return;
      }
      let Some(command_line) = command_line else {
        return;
      };
      let Some(options) = command_line_options() else {
        return;
      };

      if options.autoplay {
        command_line.append_switch_with_value(
          Some(&CefString::from("autoplay-policy")),
          Some(&CefString::from("no-user-gesture-required")),
        );
      }

      // Software compositing is the most portable default (GPU acceleration
      // frequently fails on headless servers, VMs and some drivers). Set
      // FUNXBROWSER_CEF_ENABLE_GPU=1 to keep the GPU process enabled.
      if std::env::var("FUNXBROWSER_CEF_ENABLE_GPU").as_deref() != Ok("1") {
        command_line.append_switch(Some(&CefString::from("disable-gpu")));
      }

      if let Some(proxy) = &options.proxy {
        let server = match proxy {
          ProxyConfig::Http(endpoint) => {
            format!("http://{}:{}", endpoint.host, endpoint.port)
          }
          ProxyConfig::Socks5(endpoint) => {
            format!("socks5://{}:{}", endpoint.host, endpoint.port)
          }
        };
        command_line.append_switch_with_value(
          Some(&CefString::from("proxy-server")),
          Some(&CefString::from(server.as_str())),
        );
      }

      if let Some(path) = &options.extension_path {
        command_line.append_switch_with_value(
          Some(&CefString::from("load-extension")),
          Some(&CefString::from(path.to_string_lossy().as_ref())),
        );
      }
    }

    fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
      Some(FunxbrowserBrowserProcessHandler::new())
    }

    fn render_process_handler(&self) -> Option<RenderProcessHandler> {
      Some(FunxbrowserRenderProcessHandler::new())
    }
  }
}
