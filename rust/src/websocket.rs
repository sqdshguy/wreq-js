use anyhow::{Context, Result, anyhow};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use neon::prelude::*;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use wreq::cookie::{CookieStore, Cookies, Jar};
use wreq::header::{HeaderMap, OrigHeaderMap, SET_COOKIE};
use wreq::ws::message::{CloseCode, CloseFrame, Message};
use wreq::ws::{WebSocket, WebSocketRequestBuilder};

use crate::client::{
    HandshakeCookiePolicy, cookie_origin_uri, get_session_cookie_jar, get_transport_resolved,
};
use crate::custom_emulation::resolve_emulation;
use wreq_util::{Platform as BrowserEmulationOS, Profile as BrowserEmulation};

// Global storage for WebSocket connections
static WS_CONNECTIONS: LazyLock<DashMap<u64, Arc<WsConnection>>> = LazyLock::new(DashMap::new);

static NEXT_WS_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct WebSocketOptions {
    pub url: String,
    pub browser: Option<BrowserEmulation>,
    pub browser_os: Option<BrowserEmulationOS>,
    pub emulation_json: Option<Arc<str>>,
    pub headers: Vec<(String, String)>,
    pub protocols: Vec<String>,
    pub proxy: Option<Arc<str>>,
    pub max_frame_size: Option<usize>,
    pub max_message_size: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct WebSocketUpgradeMetadata {
    pub protocol: Option<String>,
    pub extensions: Option<String>,
}

/// WebSocket connection wrapper
pub struct WsConnection {
    sender: Arc<Mutex<futures_util::stream::SplitSink<WebSocket, Message>>>,
    /// Cancelled by `close()`'s timer when the peer never answers the Close frame. It
    /// stops the reader and any send still waiting on a peer that stopped reading, so
    /// both halves of the socket are dropped and the connection is torn down.
    shutdown: CancellationToken,
    /// Cancelled by the reader when it ends, which lets that timer stop early.
    reader_done: CancellationToken,
}

#[derive(Clone, Debug)]
pub struct WsClosePayload {
    pub code: u16,
    pub reason: String,
}

impl WsConnection {
    pub fn new(sender: futures_util::stream::SplitSink<WebSocket, Message>) -> Self {
        Self {
            sender: Arc::new(Mutex::new(sender)),
            shutdown: CancellationToken::new(),
            reader_done: CancellationToken::new(),
        }
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub fn reader_done_token(&self) -> CancellationToken {
        self.reader_done.clone()
    }

    /// Queue one message, giving up if the connection is shut down first.
    async fn send(&self, message: Message, what: &'static str) -> Result<()> {
        let deliver = async {
            let mut sender = self.sender.lock().await;
            sender.send(message).await
        };
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => Err(anyhow!("WebSocket connection is closed")),
            sent = deliver => sent.context(what),
        }
    }

    /// Send a text message
    pub async fn send_text(&self, text: String) -> Result<()> {
        self.send(Message::text(text), "Failed to send text message")
            .await
    }

    /// Send a binary message
    pub async fn send_binary(&self, data: Vec<u8>) -> Result<()> {
        self.send(Message::binary(data), "Failed to send binary message")
            .await
    }

    /// Write out what the protocol layer queued on its own, such as the answer to the
    /// peer's Close frame.
    pub async fn flush(&self) -> Result<()> {
        let mut sender = self.sender.lock().await;
        sender
            .flush()
            .await
            .context("Failed to flush the WebSocket")
    }

    /// Send the Close frame. The peer's answer arrives through the reader.
    pub async fn close(&self, close_payload: Option<WsClosePayload>) -> Result<()> {
        let close_message = match close_payload {
            Some(payload) => Message::close(Some(CloseFrame {
                code: CloseCode::from(payload.code),
                reason: payload.reason.into(),
            })),
            None => Message::close(None),
        };

        self.send(close_message, "Failed to close WebSocket").await
    }
}

// Finalize implementation for proper cleanup
impl Finalize for WsConnection {}

/// Store a WebSocket connection and return its ID
pub fn store_connection(connection: WsConnection) -> u64 {
    let id = NEXT_WS_ID.fetch_add(1, Ordering::Relaxed);
    WS_CONNECTIONS.insert(id, Arc::new(connection));
    id
}

/// Get a WebSocket connection by ID
pub fn get_connection(id: u64) -> Option<Arc<WsConnection>> {
    WS_CONNECTIONS.get(&id).map(|entry| entry.value().clone())
}

/// Remove a WebSocket connection
pub fn remove_connection(id: u64) {
    WS_CONNECTIONS.remove(&id);
}

/// Create WebSocket connection
pub async fn connect_websocket(
    options: WebSocketOptions,
) -> Result<(
    WsConnection,
    futures_util::stream::SplitStream<WebSocket>,
    WebSocketUpgradeMetadata,
)> {
    // Build client with emulation and proxy
    let emulation = resolve_emulation(
        options.browser,
        options.browser_os,
        options.emulation_json.as_deref(),
    )?;
    let emulation_orig_headers = emulation.orig_headers.clone();
    let mut client_builder = wreq::Client::builder().emulation(emulation);

    // Apply proxy if present
    if let Some(proxy_url) = options.proxy.as_deref() {
        let proxy = wreq::Proxy::all(proxy_url).context("Failed to create proxy")?;
        client_builder = client_builder.proxy(proxy);
    }

    // Build the client
    let client = client_builder
        .build()
        .context("Failed to build HTTP client")?;

    connect_websocket_with_client(
        client.get(&options.url),
        &options.headers,
        &options.protocols,
        &emulation_orig_headers,
        options.max_frame_size,
        options.max_message_size,
        None,
    )
    .await
}

/// Create WebSocket connection using a session's cookies and transport's TLS config.
pub async fn connect_websocket_with_session(
    session_id: &str,
    transport_id: &str,
    url: &str,
    headers: &[(String, String)],
    protocols: &[String],
    max_frame_size: Option<usize>,
    max_message_size: Option<usize>,
) -> Result<(
    WsConnection,
    futures_util::stream::SplitStream<WebSocket>,
    WebSocketUpgradeMetadata,
)> {
    let resolved = get_transport_resolved(transport_id)?;
    let cookie_jar = get_session_cookie_jar(session_id)?;

    // Extract cookies from the jar for this URL and inject as a Cookie header
    let uri: wreq::Uri = url.parse().context("Failed to parse WebSocket URL")?;
    // WebSocket upgrades go out over HTTP/1.1, which folds cookies into a single header.
    // The jar only matches http/https URIs, so look the cookies up against the HTTP origin.
    let cookies = cookie_jar.cookies(&cookie_origin_uri(&uri), wreq::Version::HTTP_11);

    let mut all_headers: Vec<(String, String)> = Vec::with_capacity(headers.len() + 1);
    let mut cookie_segments: Vec<String> = Vec::new();

    for (key, value) in headers.iter() {
        if key.eq_ignore_ascii_case("cookie") {
            if !value.trim().is_empty() {
                cookie_segments.push(value.trim().to_string());
            }
            continue;
        }

        all_headers.push((key.clone(), value.clone()));
    }

    match cookies {
        Cookies::Compressed(header_value) => {
            if let Ok(cookie_str) = header_value.to_str() {
                let trimmed = cookie_str.trim();
                if !trimmed.is_empty() {
                    cookie_segments.push(trimmed.to_string());
                }
            }
        }
        Cookies::Uncompressed(header_values) => {
            for hv in header_values {
                if let Ok(cookie_str) = hv.to_str() {
                    let trimmed = cookie_str.trim();
                    if !trimmed.is_empty() {
                        cookie_segments.push(trimmed.to_string());
                    }
                }
            }
        }
        Cookies::Empty => {}
        _ => {}
    }

    if !cookie_segments.is_empty() {
        all_headers.push(("Cookie".to_string(), cookie_segments.join("; ")));
    }

    let handshake_cookies = HandshakeCookies {
        origin: cookie_origin_uri(&uri).into_owned(),
        jar: cookie_jar,
        policy: resolved.handshake_cookie_policy,
    };

    connect_websocket_with_client(
        resolved.http_client.get(url),
        &all_headers,
        protocols,
        &resolved.emulation_orig_headers,
        max_frame_size,
        max_message_size,
        Some(handshake_cookies),
    )
    .await
}

/// Where a session WebSocket stores cookies from its handshake response.
struct HandshakeCookies {
    jar: Arc<Jar>,
    /// HTTP origin of the WebSocket URL; the jar only matches http/https.
    origin: wreq::Uri,
    policy: HandshakeCookiePolicy,
}

impl HandshakeCookies {
    /// Store `Set-Cookie` from the handshake response if the emulated browser
    /// would. Runs before the 101 check, so rejected handshakes count too.
    fn store(&self, status: u16, headers: &HeaderMap) {
        if !self.policy.keeps_cookies_from(status) {
            return;
        }
        let mut cookies = headers.get_all(SET_COOKIE).iter().peekable();
        if cookies.peek().is_some() {
            self.jar.set_cookies(&mut cookies, &self.origin);
        }
    }
}

/// Build an OrigHeaderMap with Title-Case header names for HTTP/1.1 WebSocket
/// upgrade requests. Starts from any emulation-level origHeaders so that custom
/// emulation casing/order is preserved, then appends standard WS protocol
/// headers and user-provided headers.
fn build_ws_orig_headers(
    emulation_orig_headers: &OrigHeaderMap,
    user_headers: &[(String, String)],
) -> OrigHeaderMap {
    let mut orig = emulation_orig_headers.clone();

    // Standard headers in browser-typical order with Title-Case.
    // These cover both emulation-injected and wreq-internal WS headers.
    for name in [
        "Host",
        "Connection",
        "Pragma",
        "Cache-Control",
        "User-Agent",
        "Upgrade",
        "Origin",
        "Sec-WebSocket-Version",
        "Accept-Encoding",
        "Accept-Language",
        "Accept",
        "Cookie",
        "Sec-WebSocket-Key",
        "Sec-WebSocket-Extensions",
        "Sec-WebSocket-Protocol",
        "Sec-Fetch-Dest",
        "Sec-Fetch-Mode",
        "Sec-Fetch-Site",
        "Sec-Fetch-User",
    ] {
        orig.insert(name);
    }

    // User-provided headers with their original casing.
    for (key, _) in user_headers {
        orig.insert(key.clone());
    }

    orig
}

/// Internal: perform the WebSocket handshake for a prepared GET request.
async fn connect_websocket_with_client(
    request: wreq::RequestBuilder,
    headers: &[(String, String)],
    protocols: &[String],
    emulation_orig_headers: &OrigHeaderMap,
    max_frame_size: Option<usize>,
    max_message_size: Option<usize>,
    handshake_cookies: Option<HandshakeCookies>,
) -> Result<(
    WsConnection,
    futures_util::stream::SplitStream<WebSocket>,
    WebSocketUpgradeMetadata,
)> {
    // Create WebSocket request
    let mut request = WebSocketRequestBuilder::new(request);

    // Apply custom headers
    for (key, value) in headers.iter() {
        request = request.header(key, value);
    }

    if !protocols.is_empty() {
        request = request.protocols(protocols.iter().cloned());
    }

    if let Some(value) = max_frame_size {
        request = request.max_frame_size(value);
    }

    if let Some(value) = max_message_size {
        request = request.max_message_size(value);
    }

    // Set original header casing for HTTP/1.1 (Cloudflare rejects lowercase).
    // Merges emulation-level origHeaders with standard WS headers and user headers.
    request = request.orig_headers(build_ws_orig_headers(emulation_orig_headers, headers));

    // Send upgrade request
    let ws_response = request
        .send()
        .await
        .context("Failed to send WebSocket upgrade request")?;

    if let Some(handshake_cookies) = &handshake_cookies {
        handshake_cookies.store(ws_response.status().as_u16(), ws_response.headers());
    }

    let protocol = ws_response
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let extensions = ws_response
        .headers()
        .get("sec-websocket-extensions")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());

    // Upgrade to WebSocket
    let websocket = ws_response.into_websocket().await?;

    // Split into sender and receiver
    let (sender, receiver) = websocket.split();

    let connection = WsConnection::new(sender);

    Ok((
        connection,
        receiver,
        WebSocketUpgradeMetadata {
            protocol,
            extensions,
        },
    ))
}
