// Copyright 2020-2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Custom protocol support for the Linux Chromium (CEF) backend.
//!
//! CEF only allows custom schemes that were registered through
//! `CefApp::OnRegisterCustomSchemes` before initialization. funxbrowser registers custom
//! protocols dynamically per webview, so the backend reuses the same approach
//! as the Windows WebView2 backend: `{scheme}://{rest}` is rewritten to
//! `http://{scheme}.{rest}` and intercepted in the resource request handler.

use std::{
  borrow::Cow,
  collections::HashMap,
  rc::Rc,
  sync::{Arc, Mutex},
};

use cef::*;
use http::{
  Request as HttpRequest, Response as HttpResponse,
  header::{CONTENT_LENGTH, CONTENT_TYPE},
};

use super::{ViewState, ipc::cef_string_from_userfree};
use crate::RequestAsyncResponder;

pub(crate) const HTTP_SCHEME: &str = "http";

pub(crate) type ProtocolHandler = Arc<
  dyn for<'a> Fn(crate::WebViewId<'a>, HttpRequest<Vec<u8>>, RequestAsyncResponder) + Send + Sync,
>;
pub(crate) type ProtocolTable = HashMap<String, ProtocolHandler>;

/// Rewrites `{protocol}://...` to `http://{protocol}...` when `protocol` is a
/// custom protocol registered on the webview.
pub(crate) fn rewrite_url(url: &str, protocols: &ProtocolTable) -> String {
  if let Some((scheme, _)) = url.split_once("://")
    && protocols.contains_key(scheme)
  {
    return crate::custom_protocol_workaround::apply_uri_work_around(url, HTTP_SCHEME, scheme);
  }
  url.to_string()
}

/// Reverts `http://{protocol}...` back to `{protocol}://...` for URLs reported
/// to funxbrowser callbacks.
pub(crate) fn revert_url(url: &str, protocols: &ProtocolTable) -> String {
  for protocol in protocols.keys() {
    if crate::custom_protocol_workaround::is_work_around_uri(url, HTTP_SCHEME, protocol) {
      return crate::custom_protocol_workaround::revert_uri_work_around(url, HTTP_SCHEME, protocol);
    }
  }
  url.to_string()
}

/// Extracts an HTTP request from CEF and converts the workaround URL back into
/// the custom protocol URL that funxbrowser handlers expect.
fn cef_request_to_http(
  request: Option<&mut Request>,
  protocol: &str,
) -> Option<HttpRequest<Vec<u8>>> {
  let request = request?;
  let url = cef_string_from_userfree(request.url());
  let url = crate::custom_protocol_workaround::revert_uri_work_around(&url, HTTP_SCHEME, protocol);
  let method = cef_string_from_userfree(request.method());
  let method = if method.is_empty() {
    "GET".to_string()
  } else {
    method
  };

  let mut builder = HttpRequest::builder()
    .method(method.as_str())
    .uri(url.as_str());

  let mut header_map = CefStringMultimap::new();
  request.header_map(Some(&mut header_map));
  for (name, values) in header_map {
    for value in values {
      builder = builder.header(name.as_str(), value.as_str());
    }
  }

  let mut body = Vec::new();
  if let Some(post_data) = request.post_data() {
    let mut elements = Vec::new();
    post_data.elements(Some(&mut elements));
    for element in elements.into_iter().flatten() {
      if element.get_type() == PostdataelementType::BYTES {
        let count = element.bytes_count();
        if count > 0 {
          let mut buffer = vec![0u8; count];
          let read = element.bytes(count, buffer.as_mut_ptr());
          buffer.truncate(read);
          body.extend_from_slice(&buffer);
        }
      } else if element.get_type() == PostdataelementType::FILE {
        let path = cef_string_from_userfree(element.file());
        if let Ok(bytes) = std::fs::read(path) {
          body.extend_from_slice(&bytes);
        }
      }
    }
  }

  builder.body(body).ok()
}

cef::wrap_request_handler! {
  pub(crate) struct FunxbrowserRequestHandler {
    pub(crate) state: Rc<ViewState>,
  }
  impl RequestHandler {
    fn on_before_browse(
      &self,
      _browser: Option<&mut Browser>,
      _frame: Option<&mut Frame>,
      request: Option<&mut Request>,
      _user_gesture: i32,
      _is_redirect: i32,
    ) -> i32 {
      if let (Some(handler), Some(request)) = (&self.state.navigation_handler, request) {
        let url = cef_string_from_userfree(request.url());
        let url = revert_url(&url, &self.state.protocols);
        if !handler(url) {
          return 1;
        }
      }
      0
    }

    fn resource_request_handler(
      &self,
      _browser: Option<&mut Browser>,
      _frame: Option<&mut Frame>,
      _request: Option<&mut Request>,
      _is_navigation: i32,
      _is_download: i32,
      _request_initiator: Option<&CefString>,
      _disable_default_handling: Option<&mut i32>,
    ) -> Option<ResourceRequestHandler> {
      Some(FunxbrowserResourceRequestHandler::new(
        self.state.protocols.clone(),
        self.state.id.clone(),
        self.state.user_agent.clone(),
      ))
    }
  }
}

cef::wrap_resource_request_handler! {
  struct FunxbrowserResourceRequestHandler {
    protocols: Arc<ProtocolTable>,
    webview_id: String,
    user_agent: Option<String>,
  }
  impl ResourceRequestHandler {
    fn on_before_resource_load(
      &self,
      _browser: Option<&mut Browser>,
      _frame: Option<&mut Frame>,
      request: Option<&mut Request>,
      _callback: Option<&mut Callback>,
    ) -> ReturnValue {
      if let (Some(user_agent), Some(request)) = (&self.user_agent, request) {
        // CEF does not expose a per-browser user agent, so apply it on every
        // outgoing request instead.
        request.set_header_by_name(
          Some(&CefString::from("User-Agent")),
          Some(&CefString::from(user_agent.as_str())),
          1,
        );
      }
      ReturnValue::CONTINUE
    }

    fn resource_handler(
      &self,
      _browser: Option<&mut Browser>,
      _frame: Option<&mut Frame>,
      request: Option<&mut Request>,
    ) -> Option<ResourceHandler> {
      let request = request?;
      let url = cef_string_from_userfree(request.url());
      for (protocol, handler) in self.protocols.iter() {
        if crate::custom_protocol_workaround::is_work_around_uri(&url, HTTP_SCHEME, protocol) {
          return Some(FunxbrowserProtocolResourceHandler::new(
            handler.clone(),
            protocol.clone(),
            self.webview_id.clone(),
            Arc::new(Mutex::new(ProtocolState {
              response: None,
              offset: 0,
              open_returned: false,
              callback: None,
              cancelled: false,
            })),
          ));
        }
      }
      None
    }
  }
}

struct ResponseData {
  status: i32,
  status_text: String,
  mime_type: String,
  charset: Option<String>,
  headers: Vec<(String, String)>,
  body: Vec<u8>,
}

impl ResponseData {
  fn from_http(response: HttpResponse<Cow<'static, [u8]>>) -> Self {
    let (parts, body) = response.into_parts();
    let status = parts.status;
    let mut mime_type = String::new();
    let mut charset = None;
    let mut headers = Vec::new();
    for (name, value) in parts.headers.iter() {
      if name == CONTENT_TYPE {
        if let Ok(content_type) = value.to_str() {
          let mut tokens = content_type.split(';');
          mime_type = tokens.next().unwrap_or_default().trim().to_string();
          for token in tokens {
            let token = token.trim();
            if let Some(value) = token.strip_prefix("charset=") {
              charset = Some(value.trim_matches('"').to_string());
              break;
            }
          }
        }
        continue;
      }
      if name == CONTENT_LENGTH {
        continue;
      }
      if let Ok(value) = value.to_str() {
        headers.push((name.as_str().to_string(), value.to_string()));
      }
    }
    Self {
      status: status.as_u16() as i32,
      status_text: status.canonical_reason().unwrap_or("").to_string(),
      mime_type,
      charset,
      headers,
      body: body.into_owned(),
    }
  }
}

struct ProtocolState {
  response: Option<ResponseData>,
  offset: usize,
  open_returned: bool,
  callback: Option<Callback>,
  cancelled: bool,
}

cef::wrap_resource_handler! {
  struct FunxbrowserProtocolResourceHandler {
    handler: ProtocolHandler,
    protocol: String,
    webview_id: String,
    shared: Arc<Mutex<ProtocolState>>,
  }
  impl ResourceHandler {
    fn open(
      &self,
      request: Option<&mut Request>,
      handle_request: Option<&mut i32>,
      callback: Option<&mut Callback>,
    ) -> i32 {
      let Some(http_request) = cef_request_to_http(request, &self.protocol) else {
        if let Some(handle_request) = handle_request {
          *handle_request = 1;
        }
        return 0;
      };

      if let Some(callback) = callback
        && let Ok(mut state) = self.shared.lock()
      {
        state.callback = Some(callback.clone());
      }

      let shared = self.shared.clone();
      let responder = RequestAsyncResponder {
        responder: Box::new(move |response| {
          let data = ResponseData::from_http(response);
          let callback = match shared.lock() {
            Ok(mut state) => {
              state.response = Some(data);
              if state.open_returned {
                state.callback.take()
              } else {
                None
              }
            }
            Err(_) => None,
          };
          if let Some(callback) = callback {
            callback.cont();
          }
        }),
      };

      (self.handler)(&self.webview_id, http_request, responder);

      let (ready, has_callback) = match self.shared.lock() {
        Ok(mut state) => {
          if state.response.is_some() {
            (true, true)
          } else {
            state.open_returned = true;
            (false, state.callback.is_some())
          }
        }
        Err(_) => (false, false),
      };

      if ready {
        if let Some(handle_request) = handle_request {
          *handle_request = 1;
        }
        return 1;
      }

      if !has_callback {
        // No way to notify CEF when the response arrives; cancel the request.
        if let Some(handle_request) = handle_request {
          *handle_request = 1;
        }
        return 0;
      }

      if let Some(handle_request) = handle_request {
        *handle_request = 0;
      }
      1
    }

    fn response_headers(
      &self,
      response: Option<&mut Response>,
      response_length: Option<&mut i64>,
      _redirect_url: Option<&mut CefString>,
    ) {
      let state = match self.shared.lock() {
        Ok(state) => state,
        Err(_) => return,
      };
      let Some(data) = &state.response else {
        if let Some(length) = response_length {
          *length = 0;
        }
        return;
      };

      if let Some(response) = response {
        response.set_status(data.status);
        response.set_status_text(Some(&CefString::from(data.status_text.as_str())));
        if !data.mime_type.is_empty() {
          response.set_mime_type(Some(&CefString::from(data.mime_type.as_str())));
        }
        if let Some(charset) = &data.charset {
          response.set_charset(Some(&CefString::from(charset.as_str())));
        }
        if !data.headers.is_empty() {
          let mut headers = CefStringMultimap::new();
          for (name, value) in &data.headers {
            headers.append(name, value);
          }
          response.set_header_map(Some(&mut headers));
        }
      }
      if let Some(length) = response_length {
        *length = data.body.len() as i64;
      }
    }

    fn skip(
      &self,
      bytes_to_skip: i64,
      bytes_skipped: Option<&mut i64>,
      _callback: Option<&mut ResourceSkipCallback>,
    ) -> i32 {
      let Some(bytes_skipped) = bytes_skipped else {
        return 0;
      };
      if bytes_to_skip < 0 {
        *bytes_skipped = -2;
        return 0;
      }
      let mut state = match self.shared.lock() {
        Ok(state) => state,
        Err(_) => return 0,
      };
      let Some(data) = &state.response else {
        *bytes_skipped = -2;
        return 0;
      };
      let remaining = data.body.len().saturating_sub(state.offset);
      let skipped = (bytes_to_skip as usize).min(remaining);
      state.offset += skipped;
      *bytes_skipped = skipped as i64;
      1
    }

    fn read(
      &self,
      data_out: *mut u8,
      bytes_to_read: i32,
      bytes_read: Option<&mut i32>,
      _callback: Option<&mut ResourceReadCallback>,
    ) -> i32 {
      let Some(bytes_read) = bytes_read else {
        return 0;
      };
      if bytes_to_read <= 0 {
        *bytes_read = 0;
        return 0;
      }
      let mut state = match self.shared.lock() {
        Ok(state) => state,
        Err(_) => {
          *bytes_read = 0;
          return 0;
        }
      };
      if state.cancelled {
        *bytes_read = 0;
        return 0;
      }
      let Some(data) = &state.response else {
        *bytes_read = 0;
        return 0;
      };
      let remaining = data.body.len().saturating_sub(state.offset);
      let to_copy = remaining.min(bytes_to_read as usize);
      if to_copy == 0 {
        *bytes_read = 0;
        return 0;
      }
      unsafe {
        std::ptr::copy_nonoverlapping(
          data.body.as_ptr().add(state.offset),
          data_out,
          to_copy,
        );
      }
      state.offset += to_copy;
      *bytes_read = to_copy as i32;
      1
    }

    fn cancel(&self) {
      if let Ok(mut state) = self.shared.lock() {
        state.cancelled = true;
        state.callback = None;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn table(names: &[&str]) -> ProtocolTable {
    names
      .iter()
      .map(|name| {
        let handler: ProtocolHandler = Arc::new(|_, _, _| {});
        ((*name).to_string(), handler)
      })
      .collect()
  }

  #[test]
  fn rewrites_registered_protocol_urls() {
    let protocols = table(&["funxbrowser"]);
    assert_eq!(
      rewrite_url("funxbrowser://localhost/index.html", &protocols),
      "http://funxbrowser.localhost/index.html"
    );
    assert_eq!(
      rewrite_url("funxbrowser://path/to/page", &protocols),
      "http://funxbrowser.path/to/page"
    );
    assert_eq!(
      rewrite_url("https://example.com/index.html", &protocols),
      "https://example.com/index.html"
    );
    assert_eq!(rewrite_url("about:blank", &protocols), "about:blank");
  }

  #[test]
  fn reverts_work_around_urls() {
    let protocols = table(&["funxbrowser"]);
    assert_eq!(
      revert_url("http://funxbrowser.localhost/index.html", &protocols),
      "funxbrowser://localhost/index.html"
    );
    assert_eq!(
      revert_url("http://funxbrowser.path/to/page?q=1", &protocols),
      "funxbrowser://path/to/page?q=1"
    );
    assert_eq!(
      revert_url("https://example.com/", &protocols),
      "https://example.com/"
    );
  }
}
