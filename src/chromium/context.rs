// Copyright 2020-2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Chromium (CEF) implementation of [`WebContext`](crate::WebContext).

use std::{
  fmt,
  path::{Path, PathBuf},
};

use cef::{CefString, RequestContext, RequestContextSettings};

pub struct WebContextImpl {
  data_directory: Option<PathBuf>,
  ephemeral: bool,
  automation: bool,
  request_context: Option<RequestContext>,
}

impl fmt::Debug for WebContextImpl {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("WebContextImpl")
      .field("data_directory", &self.data_directory)
      .field("ephemeral", &self.ephemeral)
      .field("automation", &self.automation)
      .finish()
  }
}

impl WebContextImpl {
  pub fn new(data_directory: Option<&Path>) -> Self {
    Self {
      data_directory: data_directory.map(Path::to_path_buf),
      ephemeral: false,
      automation: false,
      request_context: None,
    }
  }

  pub fn new_ephemeral() -> Self {
    Self {
      data_directory: None,
      ephemeral: true,
      automation: false,
      request_context: None,
    }
  }

  pub fn set_allows_automation(&mut self, flag: bool) {
    self.automation = flag;
  }

  #[allow(dead_code)]
  pub fn allows_automation(&self) -> bool {
    self.automation
  }

  /// Returns the CEF request context shared by all webviews created with this
  /// [`WebContext`](crate::WebContext).
  ///
  /// `None` means "use the CEF global request context" which is the default
  /// when no data directory or incognito mode was requested.
  pub fn request_context(&mut self) -> Option<RequestContext> {
    if let Some(context) = &self.request_context {
      return Some(context.clone());
    }

    if self.data_directory.is_none() && !self.ephemeral {
      return None;
    }

    let mut settings = RequestContextSettings::default();
    if self.ephemeral {
      // An empty cache path creates an in-memory only context (incognito).
      settings.persist_session_cookies = 0;
    } else if let Some(dir) = &self.data_directory {
      let _ = std::fs::create_dir_all(dir);
      settings.cache_path = CefString::from(dir.to_string_lossy().as_ref());
      settings.persist_session_cookies = 1;
    }

    let context = cef::request_context_create_context(Some(&settings), None);
    self.request_context.clone_from(&context);
    context
  }
}
