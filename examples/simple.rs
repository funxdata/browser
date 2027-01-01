// Copyright 2020-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

use funxbrowser::WebViewBuilder;
use tao::{
  event::{Event, WindowEvent},
  event_loop::{ControlFlow, EventLoop},
  window::WindowBuilder,
};

fn main() -> funxbrowser::Result<()> {
  #[cfg(target_os = "linux")]
  if let Some(code) = funxbrowser::cef_execute_process() {
    std::process::exit(code);
  }
  let event_loop = EventLoop::new();
  let window = WindowBuilder::new().build(&event_loop).unwrap();

  let builder = WebViewBuilder::new()
    .with_url("http://tauri.app")
    .with_new_window_req_handler(|url, features| {
      println!("new window req: {url} {features:?}");
      funxbrowser::NewWindowResponse::Allow
    });

  let builder = builder.with_drag_drop_handler(|e| {
    match e {
      funxbrowser::DragDropEvent::Enter { paths, position } => {
        println!("DragEnter: {position:?} {paths:?} ")
      }
      funxbrowser::DragDropEvent::Over { position } => println!("DragOver: {position:?} "),
      funxbrowser::DragDropEvent::Drop { paths, position } => {
        println!("DragDrop: {position:?} {paths:?} ")
      }
      funxbrowser::DragDropEvent::Leave => println!("DragLeave"),
      _ => {}
    }

    true
  });

  #[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
  ))]
  let _webview = builder.build(&window)?;
  #[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
  )))]
  let _webview = {
    use funxbrowser::WebViewBuilderExtUnix;
    use tao::platform::unix::WindowExtUnix;
    let vbox = window.default_vbox().unwrap();
    builder.build_gtk(vbox)?
  };

  event_loop.run(move |event, _, control_flow| {
    *control_flow = ControlFlow::Wait;

    if let Event::WindowEvent {
      event: WindowEvent::CloseRequested,
      ..
    } = event
    {
      *control_flow = ControlFlow::Exit;
    }
  });
}
