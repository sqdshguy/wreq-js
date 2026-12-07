use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use dashmap::DashMap;
use futures_util::{Stream, StreamExt};
use moka::sync::Cache;
use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wreq::cookie::Jar;
use wreq::dns::{Addrs, Name, Resolve, Resolving};
use wreq::header::OrigHeaderMap;
use wreq::tls::TlsInfo;
use wreq::tls::trust::CertStore;
use wreq::{Client as HttpClient, Method, Proxy, redirect};

use crate::custom_emulation::resolve_emulation;
use wreq_util::{Platform as BrowserEmulationOS, Profile as BrowserEmulation};

#[cfg(test)]
use std::sync::Mutex as StdMutex;

pub static HTTP_RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create shared HTTP runtime")
});

static SESSION_MANAGER: LazyLock<SessionManager> = LazyLock::new(SessionManager::new);
static EPHEMERAL_MANAGER: LazyLock<EphemeralClientManager> =
    LazyLock::new(EphemeralClientManager::new);
static TRANSPORT_MANAGER: LazyLock<TransportManager> = LazyLock::new(TransportManager::new);

// Responses at or below this size (bytes) are fully buffered in Rust and returned
// inline to Node, avoiding an extra round-trip to stream the body.
// Most API responses fit within 2 MiB; inlining them skips DashMap, Mutex, and an
// additional FFI round-trip that the streaming path would otherwise require.
const INLINE_BODY_MAX: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TrustStoreMode {
    #[default]
    Combined,
    Mozilla,
    DefaultPaths,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum RedirectMode {
    #[default]
    Follow,
    Manual,
    Error,
}

impl RedirectMode {
    fn as_policy(self, max_redirects: usize) -> redirect::Policy {
        match self {
            RedirectMode::Follow => redirect::Policy::limited(max_redirects),
            RedirectMode::Manual => redirect::Policy::custom(|attempt| attempt.stop()),
            RedirectMode::Error => redirect::Policy::custom(|attempt| {
                attempt.error("Redirects are disabled for this request")
            }),
        }
    }
}

#[derive(Clone, Copy)]
struct PublicUnicastResolver;

impl Resolve for PublicUnicastResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let hostname = name.as_str().to_owned();
        Box::pin(async move {
            let addresses = Iterator::filter(
                tokio::net::lookup_host((hostname.as_str(), 0)).await?,
                |address| is_public_unicast(address.ip()),
            )
            .collect::<Vec<_>>();
            if addresses.is_empty() {
                return Err(std::io::Error::other(format!(
                    "{name} does not resolve to a public unicast address"
                ))
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_public_unicast(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => match address.to_ipv4() {
            Some(address) => is_public_ipv4(address),
            None => is_public_ipv6(address),
        },
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    !(address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_multicast()
        || address.is_broadcast()
        || address.is_documentation()
        || address.is_unspecified()
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        || octets[0] >= 240)
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    !(address.is_loopback()
        || address.is_unspecified()
        || address.is_unique_local()
        || address.is_unicast_link_local()
        || address.is_multicast()
        || (segments[0] == 0x2001 && segments[1] == 0xdb8)
        || (segments[0] & 0xffc0) == 0xfec0)
}

pub type RequestEventSink = Arc<dyn Fn(RequestEvent) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum RequestEvent {
    RequestStart {
        timestamp_ms: u64,
    },
    RequestSent {
        timestamp_ms: u64,
    },
    ResponseHeaders {
        timestamp_ms: u64,
        status: u16,
        url: String,
        content_length: Option<u64>,
    },
    BodyProgress {
        timestamp_ms: u64,
        downloaded_bytes: u64,
        content_length: Option<u64>,
    },
    BodyComplete {
        timestamp_ms: u64,
        downloaded_bytes: u64,
        content_length: Option<u64>,
    },
    Done {
        timestamp_ms: u64,
        status: u16,
        url: String,
    },
    Error {
        timestamp_ms: u64,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct RequestDiagnostics {
    pub total_duration_ms: Option<u64>,
    pub headers_duration_ms: Option<u64>,
    pub status: Option<u16>,
    pub local_addr: Option<String>,
    pub remote_addr: Option<String>,
    pub tls_peer_certificate_present: bool,
    pub tls_peer_certificate_chain_length: Option<usize>,
}

#[derive(Clone)]
pub struct RequestOptions {
    pub url: String,
    pub browser: Option<BrowserEmulation>,
    pub browser_os: Option<BrowserEmulationOS>,
    pub emulation_json: Option<Arc<str>>,
    pub headers: Vec<(String, String)>,
    pub method: String,
    pub body: Option<Vec<u8>>,
    pub proxy: Option<Arc<str>>,
    pub timeout: u64,
    pub redirect: RedirectMode,
    pub max_redirects: usize,
    pub ssrf_protection: bool,
    pub max_response_body_size: Option<u64>,
    pub session_id: String,
    pub ephemeral: bool,
    pub disable_default_headers: bool,
    pub insecure: bool,
    pub trust_store: TrustStoreMode,
    pub transport_id: Option<String>,
    pub pool_idle_timeout: Option<u64>,
    pub pool_max_idle_per_host: Option<usize>,
    pub pool_max_size: Option<u32>,
    pub connect_timeout: Option<u64>,
    pub read_timeout: Option<u64>,
    pub compress: bool,
    pub capture_diagnostics: bool,
    pub resolve: Vec<(String, Vec<SocketAddr>)>,
    pub event_sink: Option<RequestEventSink>,
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body_handle: Option<u64>,
    pub body_bytes: Option<Bytes>,
    pub cookies: Vec<(String, String)>,
    pub url: String,
    pub content_length: Option<u64>,
    pub diagnostics: Option<RequestDiagnostics>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SessionConfig {
    browser: Option<BrowserEmulation>,
    browser_os: Option<BrowserEmulationOS>,
    emulation_json: Option<Arc<str>>,
    proxy: Option<Arc<str>>,
    insecure: bool,
    trust_store: TrustStoreMode,
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    capture_diagnostics: bool,
    ssrf_protection: bool,
    resolve: Vec<(String, Vec<SocketAddr>)>,
}

impl SessionConfig {
    #[inline]
    fn from_request(options: &RequestOptions) -> Self {
        Self {
            browser: options.browser,
            browser_os: options.browser_os,
            emulation_json: options.emulation_json.clone(),
            proxy: options.proxy.clone(),
            insecure: options.insecure,
            trust_store: options.trust_store,
            connect_timeout: options.connect_timeout.map(Duration::from_millis),
            read_timeout: options.read_timeout.map(Duration::from_millis),
            capture_diagnostics: options.capture_diagnostics,
            ssrf_protection: options.ssrf_protection,
            resolve: options.resolve.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct TransportConfig {
    ssrf_protection: bool,
    browser: Option<BrowserEmulation>,
    browser_os: Option<BrowserEmulationOS>,
    emulation_json: Option<Arc<str>>,
    proxy: Option<Arc<str>>,
    insecure: bool,
    trust_store: TrustStoreMode,
    pool_idle_timeout: Option<Duration>,
    pool_max_idle_per_host: Option<usize>,
    pool_max_size: Option<u32>,
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    capture_diagnostics: bool,
    resolve: Vec<(String, Vec<SocketAddr>)>,
}

impl TransportConfig {
    #[inline]
    fn from_request(options: &RequestOptions) -> Self {
        Self {
            ssrf_protection: options.ssrf_protection,
            browser: options.browser,
            browser_os: options.browser_os,
            emulation_json: options.emulation_json.clone(),
            proxy: options.proxy.clone(),
            insecure: options.insecure,
            trust_store: options.trust_store,
            pool_idle_timeout: options.pool_idle_timeout.map(Duration::from_millis),
            pool_max_idle_per_host: options.pool_max_idle_per_host,
            pool_max_size: options.pool_max_size,
            connect_timeout: options.connect_timeout.map(Duration::from_millis),
            read_timeout: options.read_timeout.map(Duration::from_millis),
            capture_diagnostics: options.capture_diagnostics,
            resolve: options.resolve.clone(),
        }
    }

    #[inline]
    fn new(
        browser: Option<BrowserEmulation>,
        browser_os: Option<BrowserEmulationOS>,
        emulation_json: Option<Arc<str>>,
        proxy: Option<Arc<str>>,
        insecure: bool,
        trust_store: TrustStoreMode,
        pool_idle_timeout: Option<u64>,
        pool_max_idle_per_host: Option<usize>,
        pool_max_size: Option<u32>,
        connect_timeout: Option<u64>,
        read_timeout: Option<u64>,
        capture_diagnostics: bool,
        ssrf_protection: bool,
        resolve: Vec<(String, Vec<SocketAddr>)>,
    ) -> Self {
        Self {
            ssrf_protection,
            browser,
            browser_os,
            emulation_json,
            proxy,
            insecure,
            trust_store,
            pool_idle_timeout: pool_idle_timeout.map(Duration::from_millis),
            pool_max_idle_per_host,
            pool_max_size,
            connect_timeout: connect_timeout.map(Duration::from_millis),
            read_timeout: read_timeout.map(Duration::from_millis),
            capture_diagnostics,
            resolve,
        }
    }
}

/// Bundles an HTTP client with the emulation-level OrigHeaderMap so that
/// per-request orig_headers can be merged (not replaced) when user headers
/// are present.
pub(crate) struct ResolvedClient {
    pub(crate) ssrf_protection: bool,
    pub(crate) http_client: HttpClient,
    pub(crate) emulation_orig_headers: OrigHeaderMap,
    pub(crate) handshake_cookie_policy: HandshakeCookiePolicy,
}

/// Which WebSocket handshake responses may set cookies, following the emulated
/// browser.
///
/// Chromium checks the handshake status before its cookie code runs and lets
/// only 101, 401 and 407 through (`ValidateResponse` in
/// net/websockets/websocket_basic_handshake_stream.cc), so it drops cookies
/// from any other rejected handshake. Firefox, Safari and OkHttp store cookies
/// from every response before checking for 101, as the Fetch spec does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandshakeCookiePolicy {
    AnyStatus,
    Chromium,
}

impl HandshakeCookiePolicy {
    fn for_browser(browser: Option<BrowserEmulation>) -> Self {
        let label = browser
            .and_then(|browser| serde_json::to_value(browser).ok())
            .and_then(|value| value.as_str().map(str::to_owned));
        match label.as_deref() {
            Some(label)
                if ["chrome_", "edge_", "opera_"]
                    .iter()
                    .any(|prefix| label.starts_with(prefix)) =>
            {
                Self::Chromium
            }
            _ => Self::AnyStatus,
        }
    }

    pub(crate) fn keeps_cookies_from(self, status: u16) -> bool {
        match self {
            Self::AnyStatus => true,
            Self::Chromium => matches!(status, 101 | 401 | 407),
        }
    }
}

#[derive(Clone)]
struct TransportEntry {
    client: Arc<ResolvedClient>,
}

#[derive(Clone)]
struct SessionEntry {
    cookie_jar: Arc<Jar>,
}

struct TransportManager {
    explicit: DashMap<String, Arc<TransportEntry>>,
}

struct SessionManager {
    cache: Cache<String, Arc<SessionEntry>>,
}

struct EphemeralClientManager {
    cache: Cache<SessionConfig, Arc<ResolvedClient>>,
}

pub type ResponseBodyStream = Pin<Box<dyn Stream<Item = wreq::Result<Bytes>> + Send>>;

#[derive(Clone)]
struct BodyEventState {
    sink: RequestEventSink,
    content_length: Option<u64>,
    downloaded_bytes: Arc<AtomicU64>,
    status: u16,
    url: String,
}

struct StoredBody {
    /// Taken out and dropped on cancel, which closes the connection. Dropping the map
    /// entry is not enough: moka keeps its own reference until its housekeeping runs on
    /// some later cache operation, and a read in progress holds another.
    stream: Mutex<Option<ResponseBodyStream>>,
    /// Fired by cancelBody() to wake a read that is waiting on the network.
    cancel: CancellationToken,
}

impl StoredBody {
    /// The next frame, or `None` once the body has ended or been cancelled; either way
    /// the stream is dropped.
    async fn next(&self, slot: &mut Option<ResponseBodyStream>) -> Option<wreq::Result<Bytes>> {
        let stream = slot.as_mut()?;
        let frame = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            frame = stream.next() => frame,
        };
        if frame.is_none() {
            *slot = None;
        }
        frame
    }
}

static BODY_STREAMS: LazyLock<Cache<u64, Arc<StoredBody>>> = LazyLock::new(|| {
    Cache::builder()
        .time_to_idle(Duration::from_secs(300))
        .build()
});
static BODY_EVENT_STATES: LazyLock<DashMap<u64, BodyEventState>> = LazyLock::new(DashMap::new);
static NEXT_BODY_HANDLE: AtomicU64 = AtomicU64::new(1);

fn emit_request_event(sink: &Option<RequestEventSink>, event: RequestEvent) {
    if let Some(sink) = sink {
        sink(event);
    }
}

fn emit_body_progress(state: &BodyEventState, chunk_len: u64) {
    let downloaded = state
        .downloaded_bytes
        .fetch_add(chunk_len, Ordering::Relaxed)
        + chunk_len;
    (state.sink)(RequestEvent::BodyProgress {
        timestamp_ms: 0,
        downloaded_bytes: downloaded,
        content_length: state.content_length,
    });
}

fn emit_body_complete(state: &BodyEventState) {
    let downloaded = state.downloaded_bytes.load(Ordering::Relaxed);
    (state.sink)(RequestEvent::BodyComplete {
        timestamp_ms: 0,
        downloaded_bytes: downloaded,
        content_length: state.content_length,
    });
    (state.sink)(RequestEvent::Done {
        timestamp_ms: 0,
        status: state.status,
        url: state.url.clone(),
    });
}

fn next_body_handle() -> u64 {
    NEXT_BODY_HANDLE.fetch_add(1, Ordering::Relaxed)
}

fn build_cert_store(mode: TrustStoreMode) -> Result<CertStore> {
    match mode {
        TrustStoreMode::Mozilla => CertStore::builder()
            .add_der_certs(webpki_root_certs::TLS_SERVER_ROOT_CERTS)
            .build()
            .context("Failed to build Mozilla trust store"),
        TrustStoreMode::DefaultPaths => CertStore::builder()
            .set_default_paths()
            .build()
            .context("Failed to build default-paths trust store"),
        TrustStoreMode::Combined => {
            let combined = CertStore::builder()
                .set_default_paths()
                .add_der_certs(webpki_root_certs::TLS_SERVER_ROOT_CERTS)
                .build();

            match combined {
                Ok(store) => Ok(store),
                Err(_) => CertStore::builder()
                    .add_der_certs(webpki_root_certs::TLS_SERVER_ROOT_CERTS)
                    .build()
                    .context("Failed to build combined trust store"),
            }
        }
    }
}

pub fn store_body_stream(stream: ResponseBodyStream) -> u64 {
    let handle = next_body_handle();
    BODY_STREAMS.insert(
        handle,
        Arc::new(StoredBody {
            stream: Mutex::new(Some(stream)),
            cancel: CancellationToken::new(),
        }),
    );
    handle
}

pub async fn read_body_chunk(handle: u64) -> Result<Option<Bytes>> {
    let stream = BODY_STREAMS
        .get(&handle)
        .ok_or_else(|| anyhow!("Body handle {} not found", handle))?;

    let mut guard = stream.stream.lock().await;
    let next = stream.next(&mut guard).await;

    match next {
        Some(Ok(bytes)) => {
            if let Some(state) = BODY_EVENT_STATES.get(&handle) {
                emit_body_progress(&state, bytes.len() as u64);
            }
            Ok(Some(bytes))
        }
        Some(Err(err)) => {
            BODY_STREAMS.invalidate(&handle);
            if let Some((_, state)) = BODY_EVENT_STATES.remove(&handle) {
                (state.sink)(RequestEvent::Error {
                    timestamp_ms: 0,
                    message: format!("{:#}", err),
                });
            }
            Err(err.into())
        }
        None => {
            BODY_STREAMS.invalidate(&handle);
            if let Some((_, state)) = BODY_EVENT_STATES.remove(&handle) {
                emit_body_complete(&state);
            }
            Ok(None)
        }
    }
}

/// Read entire body into a single buffer. More efficient than streaming for small bodies.
///
/// With `max_len`, the read fails as soon as the decoded body passes that many bytes:
/// the stream is dropped, which closes the connection, and nothing is handed to JS.
pub async fn read_body_all(handle: u64, max_len: Option<u64>) -> Result<Bytes> {
    // Left in the map until the body ends so cancelBody() can still reach it.
    let Some(stream) = BODY_STREAMS.get(&handle) else {
        // The body is gone (evicted after sitting idle), so nothing reads it again. JS does
        // not call cancelBody() once readBodyAll() has settled, so the event state has to
        // be released here or it pins the onRequestEvent callback for good.
        BODY_EVENT_STATES.remove(&handle);
        return Err(anyhow!("Body handle {} not found", handle));
    };

    let mut guard = stream.stream.lock().await;
    let mut chunks: Vec<Bytes> = Vec::new();
    // With a limit, frames are copied here and dropped instead of kept in `chunks`,
    // so a body sent as many tiny frames cannot pin more memory than the limit.
    let mut limited: Vec<u8> = Vec::new();
    let mut total_len = 0usize;

    while let Some(result) = stream.next(&mut guard).await {
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(err) => {
                BODY_STREAMS.remove(&handle);
                // Same as above: no later call releases the event state for this handle.
                BODY_EVENT_STATES.remove(&handle);
                return Err(err.into());
            }
        };
        total_len = total_len.saturating_add(bytes.len());
        if let Some(limit) = max_len {
            if total_len as u64 > limit {
                *guard = None;
                drop(guard);
                BODY_STREAMS.remove(&handle);
                let message = format!("Response body exceeds maxResponseBodySize ({limit} bytes)");
                if let Some((_, state)) = BODY_EVENT_STATES.remove(&handle) {
                    (state.sink)(RequestEvent::Error {
                        timestamp_ms: 0,
                        message: message.clone(),
                    });
                }
                return Err(anyhow!(message));
            }
        }
        if let Some(state) = BODY_EVENT_STATES.get(&handle) {
            emit_body_progress(&state, bytes.len() as u64);
        }
        if max_len.is_some() {
            limited.extend_from_slice(&bytes);
        } else {
            chunks.push(bytes);
        }
    }

    BODY_STREAMS.remove(&handle);
    if let Some((_, state)) = BODY_EVENT_STATES.remove(&handle) {
        emit_body_complete(&state);
    }

    if max_len.is_some() {
        return Ok(Bytes::from(limited));
    }

    // Fast path: single chunk or empty
    if chunks.is_empty() {
        return Ok(Bytes::new());
    }
    if chunks.len() == 1 {
        return Ok(chunks.into_iter().next().unwrap());
    }

    // Multiple chunks: consolidate
    let mut buf = Vec::with_capacity(total_len);
    for chunk in chunks {
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

pub fn drop_body_stream(handle: u64) {
    if let Some(body) = BODY_STREAMS.remove(&handle) {
        body.cancel.cancel();
        // A read holding the lock drops the stream itself once the token wakes it.
        if let Ok(mut slot) = body.stream.try_lock() {
            *slot = None;
        }
    }
    BODY_EVENT_STATES.remove(&handle);
}

impl TransportManager {
    fn new() -> Self {
        Self {
            explicit: DashMap::new(),
        }
    }

    fn create_transport(&self, config: TransportConfig) -> Result<String> {
        let resolved = Arc::new(build_client(&config)?);
        let entry = Arc::new(TransportEntry { client: resolved });
        let id = Uuid::new_v4().to_string();
        self.explicit.insert(id.clone(), entry);
        Ok(id)
    }

    fn get_transport(&self, transport_id: &str) -> Result<Arc<ResolvedClient>> {
        self.explicit
            .get(transport_id)
            .map(|entry| entry.client.clone())
            .ok_or_else(|| anyhow!("Transport '{}' not found", transport_id))
    }

    fn drop_transport(&self, transport_id: &str) {
        self.explicit.remove(transport_id);
    }
}

impl SessionManager {
    fn new() -> Self {
        Self {
            cache: Cache::builder()
                .time_to_idle(Duration::from_secs(300))
                .build(),
        }
    }

    fn jar_for(&self, session_id: &str) -> Result<Arc<Jar>> {
        if let Some(entry) = self.cache.get(session_id) {
            return Ok(entry.cookie_jar.clone());
        }

        let entry = Arc::new(SessionEntry {
            cookie_jar: Arc::new(Jar::default()),
        });
        self.cache.insert(session_id.to_string(), entry.clone());
        Ok(entry.cookie_jar.clone())
    }

    fn create_session(&self, session_id: String) -> Result<String> {
        let entry = Arc::new(SessionEntry {
            cookie_jar: Arc::new(Jar::default()),
        });
        self.cache.insert(session_id.clone(), entry);
        Ok(session_id)
    }

    fn clear_session(&self, session_id: &str) -> Result<()> {
        let entry = self
            .cache
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("Session '{}' not found", session_id))?;
        entry.cookie_jar.clear();
        Ok(())
    }

    fn drop_session(&self, session_id: &str) {
        self.cache.invalidate(session_id);
    }
}

impl EphemeralClientManager {
    fn new() -> Self {
        Self {
            cache: Cache::builder()
                .time_to_idle(Duration::from_secs(300))
                .build(),
        }
    }

    fn client_for(&self, config: SessionConfig) -> Result<Arc<ResolvedClient>> {
        if let Some(resolved) = self.cache.get(&config) {
            return Ok(resolved);
        }

        let resolved = Arc::new(build_ephemeral_client(&config)?);
        self.cache.insert(config, resolved.clone());
        Ok(resolved)
    }
}

/// Resolve client: explicit transport > ephemeral cache > fresh client.
fn client_for_request(options: &RequestOptions) -> Result<Arc<ResolvedClient>> {
    if let Some(ref tid) = options.transport_id {
        return TRANSPORT_MANAGER.get_transport(tid);
    }

    if options.ephemeral {
        let config = SessionConfig::from_request(options);
        // A pinned request gets a client of its own, like a sessionId request does.
        // Cached, every distinct pin would keep a client and its trust store alive for
        // the cache's idle timeout, and pinning each request to a freshly vetted
        // address is the main use of a per-request resolve.
        if !config.resolve.is_empty() {
            return Ok(Arc::new(build_ephemeral_client(&config)?));
        }
        return EPHEMERAL_MANAGER.client_for(config);
    }

    let config = TransportConfig::from_request(options);
    Ok(Arc::new(build_client(&config)?))
}

fn assert_ssrf_safe_request(options: &RequestOptions) -> Result<()> {
    if !options.ssrf_protection {
        return Ok(());
    }

    let uri = options
        .url
        .parse::<wreq::Uri>()
        .context("Invalid request URL")?;
    if uri.scheme_str() != Some("https") {
        return Err(anyhow!("SSRF protection requires HTTPS"));
    }

    if let Some(host) = uri.host() {
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        if let Ok(address) = host.parse::<IpAddr>() {
            if !is_public_unicast(address) {
                return Err(anyhow!("Request URL does not use a public unicast address"));
            }
        }
    }

    for (host, addresses) in &options.resolve {
        for address in addresses {
            if !is_public_unicast(address.ip()) {
                return Err(anyhow!(
                    "DNS override for {host} is not a public unicast address"
                ));
            }
        }
    }

    Ok(())
}

pub async fn make_request(options: RequestOptions) -> Result<Response> {
    assert_ssrf_safe_request(&options)?;
    let resolved = client_for_request(&options)?;
    if options.ssrf_protection && !resolved.ssrf_protection {
        return Err(anyhow!("Transport was created without SSRF protection"));
    }

    // Resolve cookie jar: ephemeral gets a fresh jar, sessions share one
    let cookie_jar = if options.ephemeral {
        Arc::new(Jar::default())
    } else {
        SESSION_MANAGER.jar_for(&options.session_id)?
    };

    make_request_inner(options, resolved, cookie_jar).await
}

async fn make_request_inner(
    options: RequestOptions,
    resolved: Arc<ResolvedClient>,
    cookie_jar: Arc<Jar>,
) -> Result<Response> {
    let RequestOptions {
        url,
        headers,
        method,
        body,
        timeout,
        redirect,
        max_redirects,
        max_response_body_size,
        disable_default_headers,
        compress,
        capture_diagnostics,
        event_sink,
        ..
    } = options;
    let start = Instant::now();
    emit_request_event(&event_sink, RequestEvent::RequestStart { timestamp_ms: 0 });

    // Methods are already normalized to uppercase in JS; default to GET when empty.
    let method = if method.is_empty() {
        Cow::Borrowed("GET")
    } else {
        Cow::Owned(method)
    };

    let request_method = match method.as_ref() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "DELETE" => Method::DELETE,
        "PATCH" => Method::PATCH,
        "HEAD" => Method::HEAD,
        "OPTIONS" => Method::OPTIONS,
        "CONNECT" => Method::CONNECT,
        "TRACE" => Method::TRACE,
        _ => Method::from_bytes(method.as_bytes())
            .with_context(|| format!("Unsupported HTTP method: {}", method))?,
    };

    // Build request
    let mut request = resolved.http_client.request(request_method, &url);

    // Apply custom headers and preserve their original casing.
    // Merge with emulation-level origHeaders so that custom emulation header
    // casing/order is preserved even when the request adds explicit headers.
    if !headers.is_empty() {
        let mut orig = resolved.emulation_orig_headers.clone();
        for (key, value) in headers.iter() {
            request = request.header(key, value);
            orig.insert(key.clone());
        }
        request = request.orig_headers(orig);
    }

    // Disable default headers if requested to prevent emulation headers from being appended
    if disable_default_headers {
        request = request.default_headers(false);
    }

    // Disable automatic decompression when compress is false
    if !compress {
        request = request.gzip(false).brotli(false).deflate(false).zstd(false);
    }

    // Apply redirect policy
    request = request.redirect(redirect.as_policy(max_redirects));

    // Apply body if present
    if let Some(body) = body {
        request = request.body(body);
    }

    // Apply timeout (0 means no timeout)
    if timeout > 0 {
        request = request.timeout(Duration::from_millis(timeout));
    }

    request = request.cookie_provider(cookie_jar);

    emit_request_event(
        &event_sink,
        RequestEvent::RequestSent {
            timestamp_ms: start.elapsed().as_millis() as u64,
        },
    );

    // Execute request
    let response = request
        .send()
        .await
        .with_context(|| format!("{} {}", method, url))?;

    // Extract response data
    let status = response.status().as_u16();
    let final_url = response.uri().to_string();

    // Extract headers into a pre-allocated Vec (avoids IndexMap hashing overhead)
    let raw_headers = response.headers();
    let mut response_headers = Vec::with_capacity(raw_headers.len());
    for (key, value) in raw_headers {
        response_headers.push((key.as_str().to_owned(), header_value_to_string(value)));
    }

    // Extract cookies into a Vec
    let cookies: Vec<(String, String)> = response
        .cookies()
        .map(|c| (c.name().to_owned(), c.value().to_owned()))
        .collect();

    let mut content_length = response.content_length();
    emit_request_event(
        &event_sink,
        RequestEvent::ResponseHeaders {
            timestamp_ms: start.elapsed().as_millis() as u64,
            status,
            url: final_url.clone(),
            content_length,
        },
    );

    let diagnostics = if capture_diagnostics {
        let tls_info = response.extensions().get::<TlsInfo>();
        Some(RequestDiagnostics {
            total_duration_ms: None,
            headers_duration_ms: Some(start.elapsed().as_millis() as u64),
            status: Some(status),
            local_addr: response.local_addr().map(|addr| addr.to_string()),
            remote_addr: response.remote_addr().map(|addr| addr.to_string()),
            tls_peer_certificate_present: tls_info
                .and_then(|info| info.peer_certificate())
                .is_some(),
            tls_peer_certificate_chain_length: tls_info
                .and_then(|info| info.peer_certificate_chain())
                .map(|chain| chain.count()),
        })
    } else {
        None
    };

    let allows_body = response_allows_body(status, method.as_ref());

    let (body_handle, body_bytes) = if allows_body {
        let inline_eligible = content_length
            .map(|len| {
                len <= INLINE_BODY_MAX && max_response_body_size.is_none_or(|limit| len <= limit)
            })
            .unwrap_or(false);

        if inline_eligible {
            let bytes = response.bytes().await?;
            content_length = Some(bytes.len() as u64);
            if let Some(sink) = event_sink.as_ref() {
                sink(RequestEvent::BodyProgress {
                    timestamp_ms: start.elapsed().as_millis() as u64,
                    downloaded_bytes: bytes.len() as u64,
                    content_length,
                });
                sink(RequestEvent::BodyComplete {
                    timestamp_ms: start.elapsed().as_millis() as u64,
                    downloaded_bytes: bytes.len() as u64,
                    content_length,
                });
                sink(RequestEvent::Done {
                    timestamp_ms: start.elapsed().as_millis() as u64,
                    status,
                    url: final_url.clone(),
                });
            }
            (None, Some(bytes))
        } else {
            let stream: ResponseBodyStream = Box::pin(response.bytes_stream());
            let handle = store_body_stream(stream);
            if let Some(sink) = event_sink.as_ref() {
                BODY_EVENT_STATES.insert(
                    handle,
                    BodyEventState {
                        sink: sink.clone(),
                        content_length,
                        downloaded_bytes: Arc::new(AtomicU64::new(0)),
                        status,
                        url: final_url.clone(),
                    },
                );
            }
            (Some(handle), None)
        }
    } else {
        if let Some(sink) = event_sink.as_ref() {
            sink(RequestEvent::Done {
                timestamp_ms: start.elapsed().as_millis() as u64,
                status,
                url: final_url.clone(),
            });
        }
        (None, None)
    };

    let diagnostics = diagnostics.map(|mut diagnostics| {
        diagnostics.total_duration_ms = Some(start.elapsed().as_millis() as u64);
        diagnostics
    });

    Ok(Response {
        status,
        headers: response_headers,
        body_handle,
        body_bytes,
        cookies,
        url: final_url,
        content_length,
        diagnostics,
    })
}

/// Build a client for explicit transports (full pooling config).
fn build_client(config: &TransportConfig) -> Result<ResolvedClient> {
    let emulation = resolve_emulation(
        config.browser,
        config.browser_os,
        config.emulation_json.as_deref(),
    )?;
    let emulation_orig_headers = emulation.orig_headers.clone();

    let mut client_builder = HttpClient::builder().emulation(emulation);

    if config.ssrf_protection {
        client_builder = client_builder.dns_resolver(PublicUnicastResolver);
    }

    if let Some(proxy_url) = config.proxy.as_deref() {
        let proxy = Proxy::all(proxy_url).context("Failed to create proxy")?;
        client_builder = client_builder.proxy(proxy);
    }

    if config.insecure {
        client_builder = client_builder.tls_cert_verification(false);
    } else {
        client_builder = client_builder.tls_cert_store(build_cert_store(config.trust_store)?);
    }

    for (domain, addrs) in &config.resolve {
        client_builder = client_builder.resolve_to_addrs(domain.clone(), addrs.iter().copied());
    }

    if let Some(pool_idle_timeout) = config.pool_idle_timeout {
        client_builder = client_builder.pool_idle_timeout(pool_idle_timeout);
    }

    if let Some(pool_max_idle_per_host) = config.pool_max_idle_per_host {
        client_builder = client_builder.pool_max_idle_per_host(pool_max_idle_per_host);
    }

    if let Some(pool_max_size) = config.pool_max_size {
        client_builder = client_builder.pool_max_size(pool_max_size as usize);
    }

    if let Some(connect_timeout) = config.connect_timeout {
        client_builder = client_builder.connect_timeout(connect_timeout);
    }

    if let Some(read_timeout) = config.read_timeout {
        client_builder = client_builder.read_timeout(read_timeout);
    }

    if config.capture_diagnostics {
        client_builder = client_builder.tls_info(true);
    }

    let http_client = client_builder
        .build()
        .context("Failed to build HTTP client")?;
    Ok(ResolvedClient {
        ssrf_protection: config.ssrf_protection,
        http_client,
        emulation_orig_headers,
        handshake_cookie_policy: HandshakeCookiePolicy::for_browser(config.browser),
    })
}

/// Build a client for ephemeral (stateless) requests - no connection pooling.
fn build_ephemeral_client(config: &SessionConfig) -> Result<ResolvedClient> {
    let emulation = resolve_emulation(
        config.browser,
        config.browser_os,
        config.emulation_json.as_deref(),
    )?;
    let emulation_orig_headers = emulation.orig_headers.clone();

    let mut client_builder = HttpClient::builder()
        .emulation(emulation)
        .pool_max_idle_per_host(0);

    if config.ssrf_protection {
        client_builder = client_builder.dns_resolver(PublicUnicastResolver);
    }

    if let Some(proxy_url) = config.proxy.as_deref() {
        let proxy = Proxy::all(proxy_url).context("Failed to create proxy")?;
        client_builder = client_builder.proxy(proxy);
    }

    if config.insecure {
        client_builder = client_builder.tls_cert_verification(false);
    } else {
        client_builder = client_builder.tls_cert_store(build_cert_store(config.trust_store)?);
    }

    if let Some(connect_timeout) = config.connect_timeout {
        client_builder = client_builder.connect_timeout(connect_timeout);
    }

    if let Some(read_timeout) = config.read_timeout {
        client_builder = client_builder.read_timeout(read_timeout);
    }

    if config.capture_diagnostics {
        client_builder = client_builder.tls_info(true);
    }

    for (domain, addrs) in &config.resolve {
        client_builder = client_builder.resolve_to_addrs(domain.clone(), addrs.iter().copied());
    }

    let http_client = client_builder
        .build()
        .context("Failed to build HTTP client")?;
    Ok(ResolvedClient {
        ssrf_protection: config.ssrf_protection,
        http_client,
        emulation_orig_headers,
        handshake_cookie_policy: HandshakeCookiePolicy::for_browser(config.browser),
    })
}

// Header values are bytes, not text. Decode them as latin1 like the fetch
// spec (and undici) do, so non-ASCII values such as a raw UTF-8 Location
// survive instead of being dropped.
fn header_value_to_string(value: &wreq::header::HeaderValue) -> String {
    match value.to_str() {
        Ok(s) => s.to_owned(),
        Err(_) => value.as_bytes().iter().map(|&b| b as char).collect(),
    }
}

fn response_allows_body(status: u16, method: &str) -> bool {
    if method.eq_ignore_ascii_case("HEAD") {
        return false;
    }

    match status {
        101 | 204 | 205 | 304 => false,
        _ => true,
    }
}

pub fn create_managed_session(session_id: String) -> Result<String> {
    SESSION_MANAGER.create_session(session_id)
}

pub fn clear_managed_session(session_id: &str) -> Result<()> {
    SESSION_MANAGER.clear_session(session_id)
}

pub fn drop_managed_session(session_id: &str) {
    SESSION_MANAGER.drop_session(session_id);
}

pub fn create_managed_transport(
    browser: Option<BrowserEmulation>,
    browser_os: Option<BrowserEmulationOS>,
    emulation_json: Option<Arc<str>>,
    proxy: Option<Arc<str>>,
    insecure: bool,
    trust_store: TrustStoreMode,
    pool_idle_timeout: Option<u64>,
    pool_max_idle_per_host: Option<usize>,
    pool_max_size: Option<u32>,
    connect_timeout: Option<u64>,
    read_timeout: Option<u64>,
    capture_diagnostics: bool,
    ssrf_protection: bool,
    resolve: Vec<(String, Vec<SocketAddr>)>,
) -> Result<String> {
    let config = TransportConfig::new(
        browser,
        browser_os,
        emulation_json,
        proxy,
        insecure,
        trust_store,
        pool_idle_timeout,
        pool_max_idle_per_host,
        pool_max_size,
        connect_timeout,
        read_timeout,
        capture_diagnostics,
        ssrf_protection,
        resolve,
    );
    TRANSPORT_MANAGER.create_transport(config)
}

pub fn drop_managed_transport(transport_id: &str) {
    TRANSPORT_MANAGER.drop_transport(transport_id);
}

pub fn generate_session_id() -> String {
    Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use btls::stack::Stack;
    use btls::x509::store::X509StoreBuilder;
    use btls::x509::{X509, X509StoreContext};
    use std::env;
    use std::ffi::OsString;
    use std::fs;

    const BUNDLED_ROOT_PEM: &str = include_str!("../../src/test/helpers/certs/bundled-root.crt");
    const BUNDLED_LEAF_PEM: &str = include_str!("../../src/test/helpers/certs/bundled-leaf.crt");
    const DEFAULT_PATHS_ROOT_PEM: &str =
        include_str!("../../src/test/helpers/certs/default-paths-root.crt");
    const DEFAULT_PATHS_LEAF_PEM: &str =
        include_str!("../../src/test/helpers/certs/default-paths-leaf.crt");

    static ENV_LOCK: LazyLock<StdMutex<()>> = LazyLock::new(|| StdMutex::new(()));

    #[test]
    fn handshake_cookie_policy_follows_browser_family() {
        let parse = |label: &str| {
            serde_json::from_value::<BrowserEmulation>(serde_json::Value::String(label.into()))
                .unwrap_or_else(|_| panic!("unknown profile {label}"))
        };
        for label in ["chrome_142", "edge_148", "opera_131"] {
            assert_eq!(
                HandshakeCookiePolicy::for_browser(Some(parse(label))),
                HandshakeCookiePolicy::Chromium,
                "{label}"
            );
        }
        for label in [
            "firefox_151",
            "firefox_android_135",
            "safari_26.4",
            "safari_ios_26.2",
            "okhttp_5",
        ] {
            assert_eq!(
                HandshakeCookiePolicy::for_browser(Some(parse(label))),
                HandshakeCookiePolicy::AnyStatus,
                "{label}"
            );
        }
        assert_eq!(
            HandshakeCookiePolicy::for_browser(None),
            HandshakeCookiePolicy::AnyStatus
        );

        let chromium = HandshakeCookiePolicy::Chromium;
        assert!(
            [101, 401, 407]
                .iter()
                .all(|&status| chromium.keeps_cookies_from(status))
        );
        assert!(
            [200, 302, 403, 404, 500]
                .iter()
                .all(|&status| !chromium.keeps_cookies_from(status))
        );
        assert!(HandshakeCookiePolicy::AnyStatus.keeps_cookies_from(403));
    }

    #[test]
    fn cookie_origin_uri_maps_websocket_schemes_to_http() {
        let cases = [
            (
                "ws://127.0.0.1:8080/socket?a=1",
                "http://127.0.0.1:8080/socket?a=1",
            ),
            ("wss://example.com/socket", "https://example.com/socket"),
            ("http://example.com/", "http://example.com/"),
            ("https://example.com/", "https://example.com/"),
        ];

        for (input, expected) in cases {
            let uri: wreq::Uri = input.parse().unwrap();
            assert_eq!(cookie_origin_uri(&uri).to_string(), expected);
        }
    }

    #[test]
    fn websocket_uris_select_cookies_stored_for_the_http_origin() {
        use wreq::cookie::CookieStore;

        let jar = Jar::default();
        jar.add("sessionCookie=jar; Path=/", "http://127.0.0.1:8080/");

        let ws: wreq::Uri = "ws://127.0.0.1:8080/socket".parse().unwrap();
        let cookies = jar.cookies(&cookie_origin_uri(&ws), wreq::Version::HTTP_11);

        match cookies {
            wreq::cookie::Cookies::Compressed(value) => {
                assert_eq!(value.to_str().unwrap(), "sessionCookie=jar");
            }
            other => panic!("expected cookies for the ws origin, got {other:?}"),
        }
    }

    fn watch_body_events(handle: u64) {
        BODY_EVENT_STATES.insert(
            handle,
            BodyEventState {
                sink: Arc::new(|_| {}),
                content_length: None,
                downloaded_bytes: Arc::new(AtomicU64::new(0)),
                status: 200,
                url: "http://127.0.0.1/".to_string(),
            },
        );
    }

    #[test]
    fn read_body_all_releases_event_state_when_the_body_fails() {
        // wreq::Error has no public constructor; a rejected proxy URI yields one offline.
        let Err(body_error) = Proxy::all("/") else {
            panic!("a proxy URI without a scheme should be rejected");
        };
        let frames = [Ok(Bytes::from_static(b"partial")), Err(body_error)];
        let handle = store_body_stream(Box::pin(futures_util::stream::iter(frames)));
        watch_body_events(handle);

        assert!(HTTP_RUNTIME.block_on(read_body_all(handle, None)).is_err());
        assert!(!BODY_EVENT_STATES.contains_key(&handle));
    }

    #[test]
    fn read_body_all_releases_event_state_when_the_body_is_gone() {
        let body = futures_util::stream::empty::<wreq::Result<Bytes>>();
        let handle = store_body_stream(Box::pin(body));
        watch_body_events(handle);
        // Stands in for the cache evicting a body that sat idle past its time-to-idle.
        BODY_STREAMS.invalidate(&handle);

        assert!(HTTP_RUNTIME.block_on(read_body_all(handle, None)).is_err());
        assert!(!BODY_EVENT_STATES.contains_key(&handle));
    }

    /// Response `Set-Cookie` headers reach the session jar through `CookieStore::set_cookies`,
    /// for HTTP responses (wreq calls it on every hop) and WebSocket handshakes alike.
    #[test]
    fn session_jar_refuses_response_cookies_scoped_to_a_public_suffix() {
        use wreq::cookie::{CookieStore, Cookies};
        use wreq::header::HeaderValue;

        let sent_to = |jar: &Jar, url: &str| {
            let uri: wreq::Uri = url.parse().unwrap();
            match jar.cookies(&uri, wreq::Version::HTTP_11) {
                Cookies::Compressed(value) => value.to_str().unwrap().to_owned(),
                Cookies::Empty => String::new(),
                other => panic!("unexpected cookies for {url}: {other:?}"),
            }
        };

        // One tenant of a shared suffix must not plant a cookie on its neighbours.
        let jar = Jar::default();
        let attacker: wreq::Uri = "https://attacker.github.io/".parse().unwrap();
        let set_cookie = [
            HeaderValue::from_static("sid=fixed; Domain=github.io; Path=/"),
            HeaderValue::from_static("tld=fixed; Domain=io; Path=/"),
            HeaderValue::from_static("own=kept; Path=/"),
        ];
        jar.set_cookies(&mut set_cookie.iter(), &attacker);

        assert_eq!(sent_to(&jar, "https://victim.github.io/"), "");
        assert_eq!(sent_to(&jar, "https://github.io/"), "");
        assert_eq!(sent_to(&jar, "https://attacker.github.io/"), "own=kept");

        // A registrable domain may still share a cookie with its own subdomains.
        let jar = Jar::default();
        let site: wreq::Uri = "https://www.example.com/".parse().unwrap();
        let set_cookie = HeaderValue::from_static("pref=dark; Domain=example.com; Path=/");
        jar.set_cookies(&mut std::iter::once(&set_cookie), &site);

        assert_eq!(sent_to(&jar, "https://api.example.com/"), "pref=dark");
    }

    fn base_request_options() -> RequestOptions {
        RequestOptions {
            url: "http://127.0.0.1".to_string(),
            browser: Some(BrowserEmulation::Chrome142),
            browser_os: Some(BrowserEmulationOS::MacOS),
            emulation_json: None,
            headers: Vec::new(),
            method: "GET".to_string(),
            body: None,
            proxy: None,
            timeout: 5_000,
            redirect: RedirectMode::Follow,
            max_redirects: 10,
            ssrf_protection: false,
            max_response_body_size: None,
            session_id: "test-session".to_string(),
            ephemeral: true,
            disable_default_headers: false,
            insecure: false,
            trust_store: TrustStoreMode::Combined,
            transport_id: None,
            pool_idle_timeout: None,
            pool_max_idle_per_host: None,
            pool_max_size: None,
            connect_timeout: None,
            read_timeout: None,
            compress: true,
            capture_diagnostics: false,
            resolve: Vec::new(),
            event_sink: None,
        }
    }

    #[test]
    fn ephemeral_session_cache_key_includes_socket_timeouts() {
        let base = base_request_options();

        let mut with_connect_timeout = base_request_options();
        with_connect_timeout.connect_timeout = Some(250);

        let mut with_read_timeout = base_request_options();
        with_read_timeout.read_timeout = Some(250);

        let base_config = SessionConfig::from_request(&base);
        let connect_config = SessionConfig::from_request(&with_connect_timeout);
        let read_config = SessionConfig::from_request(&with_read_timeout);

        assert_ne!(base_config, connect_config);
        assert_ne!(base_config, read_config);
        assert_ne!(connect_config, read_config);
    }

    #[test]
    fn pinned_ephemeral_requests_are_not_cached() {
        let mut pinned = base_request_options();
        pinned.resolve = vec![(
            "pinned.invalid".to_string(),
            vec!["127.0.0.1:0".parse().unwrap()],
        )];
        client_for_request(&pinned).expect("pinned client");
        assert!(
            !EPHEMERAL_MANAGER
                .cache
                .contains_key(&SessionConfig::from_request(&pinned))
        );

        let unpinned = base_request_options();
        client_for_request(&unpinned).expect("unpinned client");
        assert!(
            EPHEMERAL_MANAGER
                .cache
                .contains_key(&SessionConfig::from_request(&unpinned))
        );
    }

    #[test]
    fn ephemeral_session_cache_key_includes_trust_store() {
        let base = base_request_options();

        let mut mozilla = base_request_options();
        mozilla.trust_store = TrustStoreMode::Mozilla;

        let base_config = SessionConfig::from_request(&base);
        let mozilla_config = SessionConfig::from_request(&mozilla);

        assert_ne!(base_config, mozilla_config);
    }

    #[test]
    fn mozilla_mode_trusts_bundled_roots_only() {
        let store = build_test_store(TrustStoreMode::Mozilla);

        assert!(verify_leaf(&store, BUNDLED_LEAF_PEM));
        assert!(!verify_leaf(&store, DEFAULT_PATHS_LEAF_PEM));
    }

    #[test]
    fn default_paths_mode_trusts_default_paths_roots_only() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        with_default_paths_env(DEFAULT_PATHS_ROOT_PEM, || {
            let store = build_test_store(TrustStoreMode::DefaultPaths);

            assert!(verify_leaf(&store, DEFAULT_PATHS_LEAF_PEM));
            assert!(!verify_leaf(&store, BUNDLED_LEAF_PEM));
        });
    }

    #[test]
    fn combined_mode_trusts_both_sources() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        with_default_paths_env(DEFAULT_PATHS_ROOT_PEM, || {
            let store = build_test_store(TrustStoreMode::Combined);

            assert!(verify_leaf(&store, DEFAULT_PATHS_LEAF_PEM));
            assert!(verify_leaf(&store, BUNDLED_LEAF_PEM));
        });
    }

    fn build_test_store(mode: TrustStoreMode) -> btls::x509::store::X509Store {
        match mode {
            TrustStoreMode::Mozilla => {
                let mut builder = X509StoreBuilder::new().expect("mozilla builder");
                builder
                    .add_cert(X509::from_pem(BUNDLED_ROOT_PEM.as_bytes()).expect("bundled root"))
                    .expect("add bundled root");
                builder.build()
            }
            TrustStoreMode::DefaultPaths => {
                let mut builder = X509StoreBuilder::new().expect("default-paths builder");
                builder
                    .set_default_paths()
                    .expect("load default verify paths");
                builder.build()
            }
            TrustStoreMode::Combined => {
                let mut builder = X509StoreBuilder::new().expect("combined builder");
                if builder.set_default_paths().is_err() {
                    let mut fallback = X509StoreBuilder::new().expect("fallback builder");
                    fallback
                        .add_cert(
                            X509::from_pem(BUNDLED_ROOT_PEM.as_bytes()).expect("bundled root"),
                        )
                        .expect("add bundled root");
                    return fallback.build();
                }

                builder
                    .add_cert(X509::from_pem(BUNDLED_ROOT_PEM.as_bytes()).expect("bundled root"))
                    .expect("add bundled root");
                builder.build()
            }
        }
    }

    fn verify_leaf(store: &btls::x509::store::X509Store, leaf_pem: &str) -> bool {
        let cert = X509::from_pem(leaf_pem.as_bytes()).expect("leaf cert");
        let chain = Stack::new().expect("empty chain");
        let mut context = X509StoreContext::new().expect("store context");

        context
            .init(store, &cert, &chain, |ctx| ctx.verify_cert())
            .expect("verify leaf")
    }

    fn with_default_paths_env(root_pem: &str, test: impl FnOnce()) {
        let temp_dir = env::temp_dir().join(format!("wreq-js-trust-store-{}", Uuid::new_v4()));
        fs::create_dir_all(&temp_dir).expect("create temp cert dir");
        let cert_file = temp_dir.join("ca.pem");
        fs::write(&cert_file, root_pem).expect("write cert file");

        let old_cert_file = env::var_os("SSL_CERT_FILE");
        let old_cert_dir = env::var_os("SSL_CERT_DIR");

        unsafe {
            env::set_var("SSL_CERT_FILE", &cert_file);
            env::set_var("SSL_CERT_DIR", &temp_dir);
        }

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test));

        restore_env_var("SSL_CERT_FILE", old_cert_file);
        restore_env_var("SSL_CERT_DIR", old_cert_dir);
        fs::remove_file(cert_file).ok();
        fs::remove_dir_all(temp_dir).ok();

        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    fn restore_env_var(name: &str, value: Option<OsString>) {
        match value {
            Some(value) => unsafe {
                env::set_var(name, value);
            },
            None => unsafe {
                env::remove_var(name);
            },
        }
    }
}

/// Map a WebSocket URI onto its HTTP origin for cookie-jar lookups.
///
/// wreq's cookie store follows RFC 6265 and only matches `http`/`https` URIs, so a `ws://` or
/// `wss://` URI would never select a cookie. Browsers scope WebSocket cookies to the equivalent
/// HTTP origin, so rewrite the scheme before consulting the jar. Non-WebSocket URIs pass through.
pub(crate) fn cookie_origin_uri(uri: &wreq::Uri) -> Cow<'_, wreq::Uri> {
    // Dropping the leading "ws" turns ws://host into http://host and wss://host into https://host.
    let rewritten = match uri.scheme_str() {
        Some("ws") | Some("wss") => format!("http{}", &uri.to_string()["ws".len()..]),
        _ => return Cow::Borrowed(uri),
    };

    match rewritten.parse() {
        Ok(uri) => Cow::Owned(uri),
        Err(_) => Cow::Borrowed(uri),
    }
}

/// Get cookies from a session's jar that would be sent to the given URL
/// (RFC 6265 domain/path matching, secure filtering, expiry check).
pub fn get_session_cookies(session_id: &str, url: &str) -> Result<Vec<(String, String)>> {
    use wreq::cookie::CookieStore;

    let jar = SESSION_MANAGER.jar_for(session_id)?;
    let uri: wreq::Uri = url
        .parse()
        .with_context(|| format!("Invalid URL: {}", url))?;
    let cookie_header = jar.cookies(&cookie_origin_uri(&uri), wreq::Version::HTTP_11);

    let pairs = match cookie_header {
        wreq::cookie::Cookies::Compressed(header_value) => {
            let s = header_value.to_str().unwrap_or("");
            parse_cookie_pairs(s)
        }
        wreq::cookie::Cookies::Uncompressed(values) => {
            let mut all = Vec::new();
            for hv in &values {
                if let Ok(s) = hv.to_str() {
                    all.extend(parse_cookie_pairs(s));
                }
            }
            all
        }
        wreq::cookie::Cookies::Empty => Vec::new(),
        _ => Vec::new(),
    };
    Ok(pairs)
}

#[derive(Debug, Clone)]
pub struct SessionCookieInfo {
    pub name: String,
    pub value: String,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<String>,
    pub expires_at_ms: Option<f64>,
    /// The canonical host used to store this cookie.
    pub host: Option<String>,
}

pub fn get_all_session_cookies(session_id: &str) -> Result<Vec<SessionCookieInfo>> {
    let jar = SESSION_MANAGER.jar_for(session_id)?;

    Ok(jar
        .get_all()
        .map(|cookie| {
            let host = cookie.host().map(|host| host.to_string());

            // wreq's wrapper only answers "is it Lax?" and "is it Strict?", which cannot tell
            // `SameSite=None` apart from an absent attribute. The raw cookie reports the attribute
            // itself.
            let cookie = cookie::Cookie::from(cookie);

            let same_site = cookie.same_site().map(|same_site| match same_site {
                cookie::SameSite::Lax => "lax".to_owned(),
                cookie::SameSite::Strict => "strict".to_owned(),
                cookie::SameSite::None => "none".to_owned(),
            });

            let expires_at_ms = cookie
                .expires_datetime()
                .map(std::time::SystemTime::from)
                .and_then(|expires| expires.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as f64);

            SessionCookieInfo {
                name: cookie.name().to_owned(),
                value: cookie.value().to_owned(),
                domain: cookie.domain().map(ToOwned::to_owned),
                path: cookie.path().map(ToOwned::to_owned),
                secure: cookie.secure().unwrap_or(false),
                http_only: cookie.http_only().unwrap_or(false),
                same_site,
                expires_at_ms,
                host,
            }
        })
        .collect())
}

fn parse_cookie_pairs(s: &str) -> Vec<(String, String)> {
    s.split("; ")
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let name = parts.next()?.trim();
            let value = parts.next().unwrap_or("").trim();
            if name.is_empty() {
                None
            } else {
                Some((name.to_owned(), value.to_owned()))
            }
        })
        .collect()
}

/// Add a cookie to a session's jar, scoped to the domain/path of the given URL.
pub fn set_session_cookie(session_id: &str, name: &str, value: &str, url: &str) -> Result<()> {
    use wreq::cookie::IntoCookie;

    let cookie_str = format!("{}={}", name, value);
    let cookie = cookie_str
        .as_str()
        .into_cookie()
        .ok_or_else(|| anyhow!("Invalid cookie string: {}", cookie_str))?;
    let uri: wreq::Uri = url
        .parse()
        .with_context(|| format!("Invalid URL: {}", url))?;

    let jar = SESSION_MANAGER.jar_for(session_id)?;
    jar.add(cookie, cookie_origin_uri(&uri).into_owned());
    Ok(())
}

/// Extract the cookie-scoping host from a URL.
fn host_from_url(url: &str) -> Result<String> {
    let uri: wreq::Uri = url
        .parse()
        .with_context(|| format!("Invalid URL: {}", url))?;
    cookie_origin_uri(&uri)
        .host()
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow!("URL has no host: {}", url))
}

/// Check a cookie's `host`: a bare hostname, the way `get_all_session_cookies` exports it.
/// A port, a path, user info or anything else a URL could carry is refused, because the
/// value would otherwise scope the cookie to a host other than the one written.
fn cookie_host(name: &str, host: &str) -> Result<String> {
    let invalid = || {
        anyhow!(
            "Cookie \"{}\" has an invalid host {:?}. Expected a hostname such as \"example.com\"",
            name,
            host
        )
    };

    let uri: wreq::Uri = format!("https://{}/", host)
        .parse()
        .map_err(|_| invalid())?;
    // The parsed host is the whole input only when nothing else (user info, port) was in it.
    let is_bare_host = uri.host().is_some_and(|parsed| parsed == host)
        && uri.path() == "/"
        && uri.query().is_none();
    if !is_bare_host {
        return Err(invalid());
    }

    Ok(host.to_ascii_lowercase())
}

/// A cookie to restore into a session jar, mirroring `SessionCookieInfo`.
#[derive(Debug, Clone)]
pub struct SessionCookieInput {
    pub name: String,
    pub value: String,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: Option<String>,
    pub expires_at_ms: Option<f64>,
    /// Origin for this cookie alone, overriding the batch URL. Only consulted for host-only
    /// cookies (those without a `domain`).
    pub url: Option<String>,
    /// The canonical host used to store this cookie.
    pub host: Option<String>,
}

/// Restore a batch of cookies (as exported by `get_all_session_cookies`) into a session jar.
///
/// Cookies that carry a `domain` are self-describing and scope themselves. Host-only cookies have
/// no `domain` attribute, so `default_url`, or their exported `host`, says which host they
/// belong to.
///
/// The whole batch is validated before anything is stored, so a rejected cookie leaves the jar
/// untouched instead of applying a partial restore.
pub fn set_session_cookies(
    session_id: &str,
    cookies: &[SessionCookieInput],
    default_url: Option<&str>,
) -> Result<()> {
    let default_host = match default_url {
        Some(url) => Some(host_from_url(url)?),
        None => None,
    };

    let mut prepared = Vec::with_capacity(cookies.len());
    for (index, input) in cookies.iter().enumerate() {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(anyhow!("Cookie at index {} has an empty name", index));
        }

        let domain = input
            .domain
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty());
        let host = match domain {
            // A leading dot is legal in Set-Cookie but not in a URI authority.
            Some(domain) => domain.trim_start_matches('.').to_owned(),
            None => match input.url.as_deref() {
                Some(url) => host_from_url(url)?,
                // What the cookie says about itself wins over the batch URL, so a restore
                // cannot move a cookie that one host set onto another.
                None => match input.host.as_deref() {
                    Some(host) => cookie_host(name, host)?,
                    None => default_host.clone().ok_or_else(|| {
                        anyhow!(
                            "Cookie \"{}\" has no domain. Pass a URL or host to scope it",
                            name
                        )
                    })?,
                },
            },
        };

        let path = input
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| path.starts_with('/'))
            .unwrap_or("/");

        // The jar drops a Secure cookie arriving from an insecure origin, and only a secure origin
        // may overwrite a stored Secure cookie, so restore every cookie over https.
        let uri: wreq::Uri = format!("https://{}{}", host, path)
            .parse()
            .with_context(|| format!("Cookie \"{}\" has an invalid domain or path", name))?;

        let mut builder = cookie::Cookie::build((name.to_owned(), input.value.clone()))
            .path(path.to_owned())
            .secure(input.secure)
            .http_only(input.http_only);

        if let Some(domain) = domain {
            builder = builder.domain(domain.to_owned());
        }

        if let Some(same_site) = input.same_site.as_deref() {
            let same_site = match same_site.trim().to_ascii_lowercase().as_str() {
                "lax" => cookie::SameSite::Lax,
                "strict" => cookie::SameSite::Strict,
                "none" => cookie::SameSite::None,
                other => {
                    return Err(anyhow!(
                        "Cookie \"{}\" has an invalid sameSite value: {}",
                        name,
                        other
                    ));
                }
            };
            builder = builder.same_site(same_site);
        }

        if let Some(expires_at_ms) = input.expires_at_ms {
            if !expires_at_ms.is_finite() {
                return Err(anyhow!(
                    "Cookie \"{}\" has a non-finite expiresAtMs value",
                    name
                ));
            }
            // f64 cannot hold epoch nanoseconds exactly, so scale the whole and fractional
            // milliseconds separately to keep the exported timestamp to the millisecond.
            let whole_ms = expires_at_ms.trunc();
            let nanos =
                (whole_ms as i128) * 1_000_000 + ((expires_at_ms - whole_ms) * 1_000_000.0) as i128;
            let expires =
                cookie::time::OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(|_| {
                    anyhow!("Cookie \"{}\" has an out-of-range expiresAtMs value", name)
                })?;
            builder = builder.expires(expires);
        }

        prepared.push((builder.build(), uri));
    }

    let jar = SESSION_MANAGER.jar_for(session_id)?;
    for (cookie, uri) in prepared {
        jar.add(cookie, uri);
    }
    Ok(())
}

/// Get the cookie jar for a session. Used by websocket to share cookies.
pub(crate) fn get_session_cookie_jar(session_id: &str) -> Result<Arc<Jar>> {
    SESSION_MANAGER.jar_for(session_id)
}

/// Get the resolved client for a transport. Used by websocket to share TLS config.
pub(crate) fn get_transport_resolved(transport_id: &str) -> Result<Arc<ResolvedClient>> {
    TRANSPORT_MANAGER.get_transport(transport_id)
}
