//! fetch: HTTP and HTTPS, with bodies that stream both ways.
//!
//! The JavaScript half gives fetch the web's shape (Request, Response, Headers, AbortSignal). This is what it
//! stands on: an exchange is opened with the request's head, a streamed request body is written to it chunk by
//! chunk, and its response arrives as a live psychoscript response whose body the host feeds as the program reads.
//! The HTTP client is blocking, so every exchange has a thread of its own, and bounded queues carry the bodies:
//! neither an upload nor a download has to fit in the VM's memory, or in the host's.
//!
//! A handle in the URL, in a header or in the body goes out as its bytes, written the way the text around it takes
//! them: percent-encoded in the URL, and in the body as the request's Content-Type says (crate::secrets::Syntax).
//! A streamed body goes out chunk by chunk, with its handles' bytes as they are. With the "seal" option the named
//! paths of a JSON response come back as handles, so a secret an API returns never enters the VM either.
//!
//! Redirects are followed one hop at a time here, not inside the client, so that every hop is checked against the
//! request's [HttpScope](crate::HttpScope) before a byte of it leaves: a redirect cannot lead a request out of the
//! hosts and addresses it was allowed to reach. The client's own redirect following is off for that reason; the
//! embedder's download() keeps it, because it is not a program's request.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use psychoscript::{
    HostFunction, HostResult, HostValue, HttpBody, Returned, StreamingResponse, SuspendGuard,
};
use serde_json::Value;
use ureq::config::Config;
use ureq::tls::{TlsConfig, TlsProvider};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver as UreqResolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use ureq::{Agent, Proxy, http};
use zeroize::Zeroizing;

use crate::HttpScope;
use crate::convert::{bytes, field, items, number, object, text, thrown, type_error};
use crate::secrets::{Secrets, Syntax};
use crate::task::{Promise, Resolver, promise};

/// The longest a connection takes to set up: name resolution, TCP and TLS.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest a server takes to answer with the head of its response once the request is sent.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The longest one read or one write on the socket takes. A body may take any time as long as it keeps moving.
const IO_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How many redirects a "follow" request follows, as the fetch standard has it.
const MAX_REDIRECTS: u32 = 20;
/// The size of the pieces a response body is handed to the program in.
const BODY_CHUNK: usize = 64 * 1024;
/// How many pieces of a body wait between the socket and the program, each way, before the faster side waits.
const BODY_QUEUE: usize = 8;
/// The largest response whose paths can be sealed: it is parsed as a whole.
const MAX_SEALED_BODY: u64 = 64 * 1024 * 1024;
/// How often a thread that waits for room in a queue looks whether anyone still wants the body.
const QUEUE_POLL: Duration = Duration::from_millis(100);
/// Where an embedder's proxy is read from, in the order they are looked at.
const PROXY_VARIABLES: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

#[expect(
    deprecated,
    reason = "ring is the one crypto library in the binary, under TLS and under crypto.subtle. rustls deprecates its provider for having no post-quantum key exchange, which no API a driver reaches requires"
)]
fn tls() -> TlsConfig {
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build()
}

/// The proxy the environment an embedder handed in names, not one this process's environment names behind its back.
fn proxy_from_env(env: &BTreeMap<String, String>) -> Option<Proxy> {
    PROXY_VARIABLES
        .iter()
        .find_map(|name| env.get(*name).filter(|value| !value.is_empty()))
        .and_then(|url| Proxy::new(url).ok())
}

/// The client configuration both kinds of agent share: its TLS, its timeouts and its User-Agent.
fn config(user_agent: &str, proxy: Option<Proxy>, redirects: u32) -> Config {
    Config::builder()
        .tls_config(tls())
        .proxy(proxy)
        .http_status_as_error(false)
        .max_redirects(redirects)
        .timeout_resolve(Some(CONNECT_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(RESPONSE_TIMEOUT))
        .timeout_per_read(Some(IO_TIMEOUT))
        .timeout_per_write(Some(IO_TIMEOUT))
        .user_agent(user_agent)
        .build()
}

/// The embedder's HTTP client: the environment's proxy, and redirects followed by the client itself.
fn unrestricted_agent(user_agent: &str, env: &BTreeMap<String, String>) -> Agent {
    config(user_agent, proxy_from_env(env), MAX_REDIRECTS).into()
}

/// A resolver that refuses a host or an address the request's scope does not allow, before any connection is
/// made. It vets every address a name resolves to, so a name that answers with a forbidden address reaches none.
struct ScopedResolver {
    inner: DefaultResolver,
    scope: HttpScope,
}

impl fmt::Debug for ScopedResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopedResolver").finish_non_exhaustive()
    }
}

/// A refused host or address, as the client reports a name that cannot be resolved.
fn denied(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> ureq::Error {
    ureq::Error::Io(io::Error::new(io::ErrorKind::PermissionDenied, message))
}

impl UreqResolver for ScopedResolver {
    fn resolve(
        &self,
        uri: &http::Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let host = uri
            .host()
            .ok_or_else(|| denied("the URL has no host to resolve"))?;
        self.scope.check_host(host).map_err(denied)?;
        let resolved = self.inner.resolve(uri, config, timeout)?;
        if resolved.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        for address in resolved.iter() {
            self.scope.check_ip(address.ip()).map_err(denied)?;
        }
        Ok(resolved)
    }
}

/// The HTTP client of the library: one for an embedder, so connections are reused across runs. A restricted scope
/// turns the client's proxy off and vets every hop it takes; an unrestricted one is the default client.
pub(crate) fn agent(user_agent: &str, env: &BTreeMap<String, String>, scope: &HttpScope) -> Agent {
    // An ambient proxy is a way around a scope: a restricted client never gets one.
    let proxy = if scope.is_restricted() {
        None
    } else {
        proxy_from_env(env)
    };
    let config = config(user_agent, proxy, 0);
    if scope.is_restricted() {
        Agent::with_parts(
            config,
            DefaultConnector::new(),
            ScopedResolver {
                inner: DefaultResolver::default(),
                scope: scope.clone(),
            },
        )
    } else {
        config.into()
    }
}

/// What went wrong with a download.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    /// No answer: the name, the connection, TLS, a timeout.
    #[error("{0}")]
    Transport(String),
    /// An answer that is not a success.
    #[error("the server answered {0}")]
    Status(u16),
    #[error("the body is larger than {0} bytes")]
    TooLarge(u64),
}

/// Downloads the body of a URL with the library's HTTP client: its TLS, the proxy of the environment it is given
/// and its timeouts. Redirects are followed, and a header that authenticates is not sent on to another host. This
/// is for an embedder's own fetching, such as the code of a plugin: a program's requests are fetch.
pub fn download(
    url: &str,
    headers: &[(&str, &str)],
    env: &BTreeMap<String, String>,
    user_agent: &str,
    limit: u64,
) -> Result<Vec<u8>, DownloadError> {
    let mut request = unrestricted_agent(user_agent, env).get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .call()
        .map_err(|error| DownloadError::Transport(error.to_string()))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(DownloadError::Status(status));
    }
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(limit.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|error| DownloadError::Transport(error.to_string()))?;
    if body.len() as u64 > limit {
        return Err(DownloadError::TooLarge(limit));
    }
    Ok(body)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---- the response body, from the socket to the program ---------------------------------------------------------

enum QueueEnd {
    Eof,
    Error(String),
    Aborted,
}

#[derive(Default)]
struct QueueState {
    chunks: VecDeque<Vec<u8>>,
    /// Set when the body ended: cleanly, with a transport error, or by abort.
    ended: Option<QueueEnd>,
    waker: Option<Waker>,
    /// The program no longer wants the body.
    closed: bool,
}

#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    room: Condvar,
}

impl Queue {
    /// Hands a chunk to the program, waiting while it has enough. False when nobody wants the body any more.
    fn push(&self, chunk: Vec<u8>, cancelled: &AtomicBool) -> bool {
        let mut state = lock(&self.state);
        while state.chunks.len() >= BODY_QUEUE && !state.closed && !cancelled.load(Ordering::SeqCst)
        {
            state = match self.room.wait_timeout(state, QUEUE_POLL) {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        if state.closed || cancelled.load(Ordering::SeqCst) {
            return false;
        }
        state.chunks.push_back(chunk);
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
        true
    }

    fn end(&self, how: Result<(), String>) {
        let mut state = lock(&self.state);
        if state.closed || state.ended.is_some() {
            return;
        }
        state.ended = Some(match how {
            Ok(()) => QueueEnd::Eof,
            Err(message) => QueueEnd::Error(message),
        });
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn abort(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.chunks.clear();
        state.ended = Some(QueueEnd::Aborted);
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
        self.room.notify_all();
    }

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.chunks.clear();
        state.ended = None;
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
        self.room.notify_all();
    }
}

/// The program's end of a response body.
struct ResponseBody(Arc<Queue>);

impl HttpBody for ResponseBody {
    fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Vec<u8>, HostValue>>> {
        let mut state = lock(&self.0.state);
        if let Some(chunk) = state.chunks.pop_front() {
            self.0.room.notify_one();
            return Poll::Ready(Some(Ok(chunk)));
        }
        match state.ended.take() {
            Some(QueueEnd::Eof) => {
                state.ended = Some(QueueEnd::Eof);
                Poll::Ready(None)
            }
            Some(QueueEnd::Error(message)) => {
                // The failure is the read's error once. After it the body is over.
                state.ended = Some(QueueEnd::Eof);
                Poll::Ready(Some(Err(type_error(message))))
            }
            Some(QueueEnd::Aborted) => {
                state.ended = Some(QueueEnd::Eof);
                Poll::Ready(Some(Err(thrown("AbortError", "the request was aborted"))))
            }
            None if state.closed => Poll::Ready(None),
            None => {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    fn cancel(&mut self, _reason: HostValue) {
        self.0.close();
    }
}

impl Drop for ResponseBody {
    fn drop(&mut self) {
        self.0.close();
    }
}

// ---- the request body, from the program to the socket ----------------------------------------------------------

enum Piece {
    Chunk(Vec<u8>),
    End,
}

/// The socket's end of a streamed request body. A body the program abandons without ending it is an error, so a
/// half-sent upload is never taken for a whole one.
struct RequestStream {
    pieces: Receiver<Piece>,
    current: Vec<u8>,
    at: usize,
    ended: bool,
}

impl Read for RequestStream {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.at >= self.current.len() {
            if self.ended {
                return Ok(0);
            }
            match self.pieces.recv() {
                Ok(Piece::Chunk(chunk)) => {
                    self.current = chunk;
                    self.at = 0;
                }
                Ok(Piece::End) => self.ended = true,
                Err(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "the request body was abandoned before it ended",
                    ));
                }
            }
        }
        let count = out.len().min(self.current.len() - self.at);
        out[..count].copy_from_slice(&self.current[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

/// A request body that is in memory as a whole. It may hold a secret's bytes, so it is zeroed when dropped.
struct Whole {
    data: Zeroizing<Vec<u8>>,
    at: usize,
}

impl Read for Whole {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let count = out.len().min(self.data.len() - self.at);
        out[..count].copy_from_slice(&self.data[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

enum Body {
    None,
    Bytes(Zeroizing<Vec<u8>>),
    Stream(RequestStream),
}

// ---- one exchange ----------------------------------------------------------------------------------------------

enum Redirect {
    Follow,
    Manual,
    Error,
}

struct Request {
    method: String,
    url: Zeroizing<String>,
    /// Secret byte forms that went into the URL, so they are redacted before `response.url` returns to the VM.
    url_secrets: Vec<Zeroizing<Vec<u8>>>,
    headers: Vec<(String, Zeroizing<Vec<u8>>)>,
    redirect: Redirect,
    timeout: Option<Duration>,
    /// The paths of a JSON response that come back as handles.
    seal: Vec<Vec<Step>>,
}

/// How an exchange failed before it had a response.
enum Failed {
    /// The request never got an answer: a TypeError, as fetch has it.
    Network(String),
    Timeout,
    Aborted,
}

type Head = Result<StreamingResponse, Failed>;

/// One step of a path into a JSON document: "$.a.b[0].*".
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Key(String),
    Index(usize),
    Any,
}

fn parse_path(path: &str) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    let rest = path.strip_prefix('$')?;
    for part in rest.split('.').skip(1) {
        let (name, indexes) = match part.find('[') {
            Some(at) => part.split_at(at),
            None => (part, ""),
        };
        match name {
            "" if indexes.is_empty() => return None,
            "" => {}
            "*" => steps.push(Step::Any),
            key => steps.push(Step::Key(key.to_owned())),
        }
        for index in indexes.split('[').skip(1) {
            match index.strip_suffix(']')? {
                "*" => steps.push(Step::Any),
                number => steps.push(Step::Index(number.parse().ok()?)),
            }
        }
    }
    Some(steps)
}

/// Seals every string at or under a path.
fn seal_at(value: &mut Value, path: &[Step], secrets: &dyn Secrets) {
    let Some((step, rest)) = path.split_first() else {
        match value {
            Value::String(text) => {
                let secret = Zeroizing::new(std::mem::take(text).into_bytes());
                *text = secrets.seal(secret);
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| seal_at(item, &[], secrets)),
            Value::Object(map) => map
                .values_mut()
                .for_each(|item| seal_at(item, &[], secrets)),
            _ => {}
        }
        return;
    };
    match (step, value) {
        (Step::Key(key), Value::Object(map)) => {
            if let Some(inner) = map.get_mut(key) {
                seal_at(inner, rest, secrets);
            }
        }
        (Step::Index(index), Value::Array(items)) => {
            if let Some(inner) = items.get_mut(*index) {
                seal_at(inner, rest, secrets);
            }
        }
        (Step::Any, Value::Object(map)) => map
            .values_mut()
            .for_each(|inner| seal_at(inner, rest, secrets)),
        (Step::Any, Value::Array(items)) => items
            .iter_mut()
            .for_each(|inner| seal_at(inner, rest, secrets)),
        _ => {}
    }
}

fn failure(error: &ureq::Error) -> Failed {
    match error {
        ureq::Error::Timeout(_) => Failed::Timeout,
        other => Failed::Network(other.to_string()),
    }
}

/// Whether a response has no body by its status or its request's method.
fn bodiless(method: &str, status: u16) -> bool {
    method.eq_ignore_ascii_case("HEAD") || matches!(status, 101 | 103 | 204 | 205 | 304)
}

/// Whether a method is one a 303 redirect keeps, as the fetch standard has it.
fn get_or_head(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
}

/// Where a redirect's Location leads, as an absolute http or https URL with no fragment.
fn redirect_target(current: &str, location: &str) -> Result<String, Failed> {
    let base = url::Url::parse(current).map_err(|error| Failed::Network(error.to_string()))?;
    let mut target = base
        .join(location)
        .map_err(|error| Failed::Network(error.to_string()))?;
    target.set_fragment(None);
    if !matches!(target.scheme(), "http" | "https") {
        return Err(Failed::Network(format!(
            "the server redirected to {}, which fetch does not reach",
            target.scheme()
        )));
    }
    Ok(target.to_string())
}

/// Whether two URLs name the same origin: the same scheme, host and port.
fn same_origin(current: &str, target: &str) -> bool {
    match (url::Url::parse(current), url::Url::parse(target)) {
        (Ok(current), Ok(target)) => current.origin() == target.origin(),
        _ => false,
    }
}

/// Replaces any revealed secret bytes with `[secret]` before a URL or error message returns to the VM.
fn redact_text(input: &str, secrets: &[Zeroizing<Vec<u8>>]) -> String {
    let mut output = input.as_bytes().to_vec();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        let mut out = Vec::with_capacity(output.len());
        let mut rest = output.as_slice();
        while let Some(at) = rest
            .windows(secret.len())
            .position(|window| window == secret.as_slice())
        {
            out.extend_from_slice(&rest[..at]);
            out.extend_from_slice(b"[secret]");
            rest = &rest[at + secret.len()..];
        }
        out.extend_from_slice(rest);
        output = out;
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// Extracts the host portion of a `Host` header value, stripping any optional `:port`.
fn header_host(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return &trimmed[..=end + 1];
    }
    trimmed.split(':').next().unwrap_or(trimmed)
}

/// Runs one request through every redirect it follows, to the end of its response's body. It is the whole life of
/// the exchange's thread.
#[allow(
    clippy::too_many_arguments,
    reason = "the pieces of one exchange are its arguments"
)]
fn exchange(
    agent: &Agent,
    request: Request,
    body: Body,
    secrets: &dyn Secrets,
    head: Resolver<Head>,
    queue: Arc<Queue>,
    cancelled: &AtomicBool,
    scope: &HttpScope,
) {
    let started = Instant::now();
    let mut method = request.method.clone();
    let mut current_url = request.url.clone();
    let mut headers = request.headers.clone();
    let mut body = body;
    let mut hops = 0u32;
    let mut redirected = false;
    // A stream is sent as it is read: once one hop has taken it, no later hop can have it.
    let mut stream_sent = false;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return;
        }
        // A hop is vetted before anything is sent on it, so a redirect can't carry the request past its scope.
        if scope.is_restricted() {
            let checked = url::Url::parse(current_url.as_str())
                .map_err(|error| error.to_string())
                .and_then(|parsed| match parsed.host_str() {
                    Some(host) => scope
                        .check_host(host)
                        .map_err(|message| message.to_string()),
                    None => Err(format!("{} has no host", current_url.as_str())),
                });
            if let Err(message) = checked {
                return head.resolve(Err(Failed::Network(redact_text(
                    &message,
                    &request.url_secrets,
                ))));
            }
            // A caller-supplied Host header cannot address a host outside the scope either.
            for (name, value) in &headers {
                if name.eq_ignore_ascii_case("host") {
                    let raw = String::from_utf8_lossy(value);
                    if let Err(message) = scope.check_host(header_host(&raw)) {
                        return head.resolve(Err(Failed::Network(message)));
                    }
                }
            }
        }
        // The budget is the whole exchange's, not one hop's: what earlier hops took is gone.
        let remaining = match request.timeout {
            Some(limit) => match limit.checked_sub(started.elapsed()) {
                Some(left) if !left.is_zero() => Some(left),
                _ => return head.resolve(Err(Failed::Timeout)),
            },
            None => None,
        };
        let mut builder = http::Request::builder()
            .method(method.as_str())
            .uri(current_url.as_str());
        for (name, value) in &headers {
            builder = builder.header(name.as_str(), value.as_slice());
        }
        let taken = std::mem::replace(&mut body, Body::None);
        let built = match taken {
            Body::None => builder.body(ureq::SendBody::none()),
            Body::Bytes(data) => {
                // The length is known, so the body goes out with it and not in chunks. The copy stays here for a
                // redirect that has to send the same body again.
                let length = data.len();
                let reader = Whole {
                    data: data.clone(),
                    at: 0,
                };
                body = Body::Bytes(data);
                builder
                    .header(http::header::CONTENT_LENGTH, length)
                    .body(ureq::SendBody::from_owned_reader(reader))
            }
            Body::Stream(stream) => {
                stream_sent = true;
                builder.body(ureq::SendBody::from_owned_reader(stream))
            }
        };
        let built = match built {
            Ok(built) => built,
            Err(error) => return head.resolve(Err(Failed::Network(error.to_string()))),
        };
        let response = agent
            .run(
                agent
                    .configure_request(built)
                    .timeout_global(remaining)
                    .build(),
            )
            .map_err(|error| failure(&error));
        let response = match response {
            Ok(response) => response,
            Err(failed) => return head.resolve(Err(failed)),
        };
        if cancelled.load(Ordering::SeqCst) {
            return;
        }
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            match &request.redirect {
                Redirect::Manual => {}
                Redirect::Error => {
                    return head.resolve(Err(Failed::Network(format!(
                        "the server redirected with {status}, and the request says a redirect is an error"
                    ))));
                }
                Redirect::Follow => {
                    let Some(location) = response.headers().get(http::header::LOCATION) else {
                        // Nothing says where to go: the 3xx is the answer.
                        let safe_url = redact_text(&current_url, &request.url_secrets);
                        return answer(
                            &method,
                            &safe_url,
                            redirected,
                            response,
                            &request.seal,
                            secrets,
                            head,
                            queue,
                            cancelled,
                        );
                    };
                    let location = match location.to_str() {
                        Ok(location) => location.to_owned(),
                        Err(_) => {
                            return head.resolve(Err(Failed::Network(
                                "the server's Location header is not text".to_owned(),
                            )));
                        }
                    };
                    hops += 1;
                    if hops > MAX_REDIRECTS {
                        return head.resolve(Err(Failed::Network("too many redirects".to_owned())));
                    }
                    let target = match redirect_target(current_url.as_str(), &location) {
                        Ok(target) => target,
                        Err(failed) => return head.resolve(Err(failed)),
                    };
                    // The fetch standard's rules for what a redirect keeps: 303 makes anything but GET or HEAD a
                    // GET, 301 and 302 turn a POST into a GET, and 307 and 308 keep the method and the body.
                    let to_get = match status {
                        303 => !get_or_head(&method),
                        301 | 302 => method.eq_ignore_ascii_case("POST"),
                        _ => false,
                    };
                    if to_get {
                        method = "GET".to_owned();
                        body = Body::None;
                        headers.retain(|(name, _)| {
                            !matches!(
                                name.to_ascii_lowercase().as_str(),
                                "content-length"
                                    | "content-type"
                                    | "transfer-encoding"
                                    | "content-encoding"
                            )
                        });
                    } else if stream_sent {
                        return head.resolve(Err(Failed::Network(
                            "the request body was streamed, so it cannot be sent again after a redirect"
                                .to_owned(),
                        )));
                    }
                    // A header that authenticates belongs to the origin it was meant for, not to the next one.
                    if !same_origin(current_url.as_str(), &target) {
                        headers.retain(|(name, _)| {
                            !matches!(
                                name.to_ascii_lowercase().as_str(),
                                "authorization" | "cookie" | "proxy-authorization" | "host"
                            )
                        });
                    }
                    current_url = Zeroizing::new(target);
                    redirected = true;
                    continue;
                }
            }
        }
        let safe_url = redact_text(&current_url, &request.url_secrets);
        return answer(
            &method,
            &safe_url,
            redirected,
            response,
            &request.seal,
            secrets,
            head,
            queue,
            cancelled,
        );
    }
}

/// Hands one response to the program: its head at once, and its body as the program reads.
#[allow(
    clippy::too_many_arguments,
    reason = "the pieces of one answered exchange are its arguments"
)]
fn answer(
    method: &str,
    url: &str,
    redirected: bool,
    response: http::Response<ureq::Body>,
    seal: &[Vec<Step>],
    secrets: &dyn Secrets,
    head: Resolver<Head>,
    queue: Arc<Queue>,
    cancelled: &AtomicBool,
) {
    let (parts, incoming) = response.into_parts();
    let status = parts.status.as_u16();
    let sealing = !seal.is_empty();
    let body: Option<Box<dyn HttpBody>> = if bodiless(method, status) {
        None
    } else {
        Some(Box::new(ResponseBody(queue.clone())))
    };
    let mut answer = StreamingResponse::new(status, body)
        .with_status_text(parts.status.canonical_reason().unwrap_or_default())
        .with_redirected(redirected)
        .with_url(url);
    for (name, value) in &parts.headers {
        // A sealed body is another body: its length and its encoding are no longer the wire's.
        let stale = sealing && matches!(name.as_str(), "content-length" | "content-encoding");
        if !stale {
            answer = answer.with_header(name.as_str(), String::from_utf8_lossy(value.as_bytes()));
        }
    }
    let has_body = answer.has_body();
    head.resolve(Ok(answer));
    // The response now belongs to the program. Dropping this end lets the body go when the program lets go of it.
    drop(head);
    if !has_body || cancelled.load(Ordering::SeqCst) {
        return;
    }
    let mut reader = incoming.into_reader();
    if sealing {
        let mut whole = Vec::new();
        let read = (&mut reader)
            .take(MAX_SEALED_BODY + 1)
            .read_to_end(&mut whole);
        let sealed = match read {
            Err(error) => Err(error.to_string()),
            Ok(_) if whole.len() as u64 > MAX_SEALED_BODY => {
                Err("the response is too large to seal paths of".to_owned())
            }
            Ok(_) => match serde_json::from_slice::<Value>(&whole) {
                Ok(mut document) => {
                    for path in seal {
                        seal_at(&mut document, path, secrets);
                    }
                    Ok(document.to_string().into_bytes())
                }
                // Secrets were asked to be sealed and can't be found: the body is withheld, not passed on.
                Err(_) => Err("the response is not JSON, so its paths can't be sealed".to_owned()),
            },
        };
        whole.fill(0);
        match sealed {
            Ok(document) => {
                if queue.push(document, cancelled) {
                    queue.end(Ok(()));
                }
            }
            Err(message) => queue.end(Err(message)),
        }
        return;
    }
    loop {
        let mut chunk = vec![0u8; BODY_CHUNK];
        match reader.read(&mut chunk) {
            Ok(0) => return queue.end(Ok(())),
            Ok(read) => {
                chunk.truncate(read);
                if !queue.push(chunk, cancelled) {
                    return;
                }
            }
            Err(error) => return queue.end(Err(error.to_string())),
        }
    }
}

/// One exchange as the program's run holds it. It goes when the object open() returned does, which drops the
/// body's sender and leaves the thread to finish or fail its read.
struct ExchangeHandle {
    body: Option<SyncSender<Piece>>,
    head: Option<Promise<Head>>,
    abort: Resolver<Head>,
    queue: Arc<Queue>,
    cancelled: Arc<AtomicBool>,
    head_done: bool,
    body_done: bool,
    guard: SuspendGuard,
}

impl ExchangeHandle {
    /// Lets the run suspend once nothing of the exchange is still in flight.
    fn maybe_release(&self) {
        if self.head_done && self.body_done {
            self.guard.release();
        }
    }
}

impl Drop for ExchangeHandle {
    fn drop(&mut self) {
        // Once headers arrive, ResponseBody owns the body lifetime; GC dropping the handle must not stall reads.
        if !self.head_done {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) fn namespace(agent: &Agent, secrets: &Arc<dyn Secrets>, scope: &HttpScope) -> HostValue {
    // Material, a URL or a body as the program passed it: a handle in it becomes its bytes here.
    let reveal = {
        let secrets = secrets.clone();
        move |data: &[u8], syntax: &Syntax| {
            secrets
                .reveal_as(data, syntax)
                .map(|revealed| revealed.bytes)
                .map_err(|error| type_error(error.to_string()))
        }
    };
    let open = {
        let (agent, secrets, reveal, scope) = (
            agent.clone(),
            secrets.clone(),
            reveal.clone(),
            scope.clone(),
        );
        HostFunction::new(move |args, _| -> HostResult {
            let given = args.first();
            let raw_url =
                text(field(given, "url")).ok_or_else(|| type_error("fetch needs a URL"))?;
            let revealed_url = secrets
                .reveal_as(raw_url.as_bytes(), &Syntax::Url)
                .map_err(|error| type_error(error.to_string()))?;
            let url_secrets = revealed_url.secrets;
            let url = String::from_utf8(revealed_url.bytes.to_vec())
                .map_err(|_| type_error("the URL is not text"))?;
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                let safe = redact_text(&url, &url_secrets);
                return Err(type_error(format!(
                    "fetch reaches http: and https: URLs, not {}",
                    safe.split(':').next().unwrap_or_default()
                )));
            }
            let mut headers = Vec::new();
            for pair in items(field(given, "headers")) {
                let pair = items(Some(pair));
                let (Some(name), Some(value)) =
                    (text(pair.first().copied()), text(pair.get(1).copied()))
                else {
                    return Err(type_error("a header is a name and a value"));
                };
                headers.push((name, reveal(value.as_bytes(), &Syntax::Raw)?));
            }
            // What the body is, by the request's own word: it says how a secret is written into it.
            let syntax = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map_or(Syntax::Raw, |(_, value)| {
                    Syntax::of_content_type(&String::from_utf8_lossy(value))
                });
            let mut seal = Vec::new();
            for path in items(field(given, "seal")) {
                let path = text(Some(path)).unwrap_or_default();
                seal.push(parse_path(&path).ok_or_else(|| {
                    type_error(format!(
                        "{path:?} is not a path such as $.a.b[0] or $.items[*].secret"
                    ))
                })?);
            }
            let request = Request {
                method: text(field(given, "method")).unwrap_or_else(|| "GET".to_owned()),
                url: Zeroizing::new(url),
                url_secrets,
                headers,
                redirect: match text(field(given, "redirect")).as_deref() {
                    Some("manual") => Redirect::Manual,
                    Some("error") => Redirect::Error,
                    _ => Redirect::Follow,
                },
                timeout: number(field(given, "timeoutMs"))
                    .map(|millis| Duration::from_millis(millis.max(1.0) as u64)),
                seal,
            };
            let (body, sender) = if matches!(field(given, "stream"), Some(HostValue::Bool(true))) {
                let (sender, pieces) = sync_channel(BODY_QUEUE);
                let stream = RequestStream {
                    pieces,
                    current: Vec::new(),
                    at: 0,
                    ended: false,
                };
                (Body::Stream(stream), Some(sender))
            } else {
                match bytes(field(given, "body")) {
                    Some(data) => (Body::Bytes(reveal(&data, &syntax)?), None),
                    None => (Body::None, None),
                }
            };
            let (resolver, promise) = promise();
            let queue = Arc::new(Queue::default());
            let cancelled = Arc::new(AtomicBool::new(false));
            let guard = SuspendGuard::new("open fetch request");
            // The body is done from the start unless the program streams it: then close(), abort() or a failed
            // write ends it.
            let body_done = sender.is_none();
            let state = Arc::new(Mutex::new(ExchangeHandle {
                body: sender,
                head: Some(promise),
                abort: resolver.clone(),
                queue: queue.clone(),
                cancelled: cancelled.clone(),
                head_done: false,
                body_done,
                guard: guard.clone(),
            }));
            {
                let (agent, secrets, resolver, queue, cancelled, scope) = (
                    agent.clone(),
                    secrets.clone(),
                    resolver.clone(),
                    queue.clone(),
                    cancelled.clone(),
                    scope.clone(),
                );
                std::thread::spawn(move || {
                    exchange(
                        &agent,
                        request,
                        body,
                        secrets.as_ref(),
                        resolver,
                        queue,
                        &cancelled,
                        &scope,
                    );
                });
            }
            let write = {
                let state = state.clone();
                let reveal = reveal.clone();
                HostFunction::new(move |args, _| -> HostResult {
                    let Some(chunk) = bytes(args.first()) else {
                        return Err(type_error("a request body's chunks are bytes or strings"));
                    };
                    let chunk = reveal(&chunk, &Syntax::Raw)?;
                    let sender = lock(&state).body.clone();
                    // The send waits while the socket is behind. False says the server stopped listening.
                    let sent = sender
                        .is_some_and(|sender| sender.send(Piece::Chunk(chunk.to_vec())).is_ok());
                    if !sent {
                        let mut exchange = lock(&state);
                        exchange.body = None;
                        exchange.body_done = true;
                        exchange.maybe_release();
                    }
                    Ok(HostValue::Bool(sent))
                })
                .blocks_suspend(&guard)
            };
            let close = {
                let state = state.clone();
                HostFunction::new(move |_, _| -> HostResult {
                    let sender = lock(&state).body.take();
                    if let Some(sender) = sender {
                        // The socket's end may be gone already: the response says what happened.
                        drop(sender.send(Piece::End));
                    }
                    let mut exchange = lock(&state);
                    exchange.body_done = true;
                    exchange.maybe_release();
                    Ok(HostValue::Undefined)
                })
                .blocks_suspend(&guard)
            };
            let head = {
                let state = state.clone();
                HostFunction::new(move |_, _| -> Returned {
                    let Some(head) = lock(&state).head.take() else {
                        return Returned::Now(Err(type_error(
                            "the exchange has no response to wait for",
                        )));
                    };
                    let state = state.clone();
                    Returned::Pending(Box::pin(async move {
                        let answered = head.await;
                        let mut exchange = lock(&state);
                        exchange.head_done = true;
                        if answered.is_err() {
                            // Nothing is listening for the upload any more: let it go.
                            exchange.body = None;
                            exchange.body_done = true;
                        }
                        exchange.maybe_release();
                        drop(exchange);
                        match answered {
                            Ok(response) => Ok(HostValue::Response(response)),
                            Err(Failed::Network(message)) => {
                                Err(type_error(format!("fetch failed: {message}")))
                            }
                            Err(Failed::Timeout) => {
                                Err(thrown("TimeoutError", "the request timed out"))
                            }
                            Err(Failed::Aborted) => {
                                Err(thrown("AbortError", "the request was aborted"))
                            }
                        }
                    }))
                })
                .blocks_suspend(&guard)
            };
            let abort = {
                let state = state.clone();
                HostFunction::new(move |_, _| -> HostResult {
                    let (resolver, queue) = {
                        let mut exchange = lock(&state);
                        exchange.cancelled.store(true, Ordering::SeqCst);
                        exchange.body = None;
                        exchange.body_done = true;
                        exchange.head_done = true;
                        exchange.guard.release();
                        (exchange.abort.clone(), exchange.queue.clone())
                    };
                    queue.abort();
                    resolver.resolve(Err(Failed::Aborted));
                    Ok(HostValue::Undefined)
                })
                .blocks_suspend(&guard)
            };
            Ok(object([
                ("write", HostValue::from(write)),
                ("close", HostValue::from(close)),
                ("head", HostValue::from(head)),
                ("abort", HostValue::from(abort)),
            ]))
        })
    };
    object([("open", HostValue::from(open))])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecrets;

    #[test]
    fn a_path_names_keys_indexes_and_wildcards() {
        assert_eq!(
            parse_path("$.a.b[0].*"),
            Some(vec![
                Step::Key("a".to_owned()),
                Step::Key("b".to_owned()),
                Step::Index(0),
                Step::Any
            ])
        );
        assert_eq!(parse_path("$"), Some(Vec::new()));
        assert_eq!(
            parse_path("$.items[*].secret").map(|steps| steps.len()),
            Some(3)
        );
        assert_eq!(parse_path("a.b"), None);
        assert_eq!(parse_path("$.a[x]"), None);
    }

    #[test]
    fn sealing_replaces_every_string_under_a_path_and_nothing_else() {
        let secrets = MemorySecrets::new();
        let mut document: Value = serde_json::from_str(
            r#"{"id":"we_1","secret":"whsec_abc","keys":[{"value":"k1","n":1},{"value":"k2","n":2}],"fields":{"a":"x","b":{"c":"y"}}}"#,
        )
        .unwrap();
        for path in ["$.secret", "$.keys[*].value", "$.fields"] {
            seal_at(&mut document, &parse_path(path).unwrap(), &secrets);
        }
        let text = document.to_string();
        for plain in ["whsec_abc", "k1", "k2", "\"x\"", "\"y\""] {
            assert!(!text.contains(plain), "{plain} is still in {text}");
        }
        assert_eq!(document["id"], "we_1");
        assert_eq!(document["keys"][1]["n"], 2);
        let revealed = secrets
            .reveal(document["secret"].as_str().unwrap().as_bytes())
            .unwrap();
        assert_eq!(revealed.bytes.as_slice(), b"whsec_abc");
    }

    #[test]
    fn cancel_wakes_a_pending_poll_chunk_and_ends_the_body() {
        use std::sync::atomic::AtomicUsize;
        use std::task::Wake;

        struct CountWaker(AtomicUsize);
        impl Wake for CountWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let wakes = Arc::new(CountWaker(AtomicUsize::new(0)));
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);

        let queue = Arc::new(Queue::default());
        let mut body = ResponseBody(queue);
        assert!(matches!(body.poll_chunk(&mut cx), Poll::Pending));
        body.cancel(HostValue::Undefined);
        assert_eq!(
            wakes.0.load(Ordering::SeqCst),
            1,
            "cancel must wake pending reader"
        );
        assert!(matches!(body.poll_chunk(&mut cx), Poll::Ready(None)));

        // Cancelling after a queued producer error also ends cleanly as None.
        let queue = Arc::new(Queue::default());
        queue.end(Err("connection reset".to_owned()));
        let mut body = ResponseBody(queue);
        body.cancel(HostValue::Undefined);
        assert!(matches!(body.poll_chunk(&mut cx), Poll::Ready(None)));
    }

    #[test]
    fn dropping_exchange_handle_cancels_only_before_headers_arrive() {
        let make = |head_done: bool| {
            let (resolver, promise) = promise();
            let cancelled = Arc::new(AtomicBool::new(false));
            let queue = Arc::new(Queue::default());
            let handle = ExchangeHandle {
                body: None,
                head: Some(promise),
                abort: resolver,
                queue: queue.clone(),
                cancelled: cancelled.clone(),
                head_done,
                body_done: true,
                guard: SuspendGuard::new("test fetch"),
            };
            (handle, cancelled, queue)
        };

        let (pre_head, cancelled, _) = make(false);
        drop(pre_head);
        assert!(cancelled.load(Ordering::SeqCst));

        let (post_head, cancelled, queue) = make(true);
        drop(post_head);
        assert!(!cancelled.load(Ordering::SeqCst));
        assert!(queue.push(b"still active".to_vec(), &cancelled));
    }

    #[test]
    fn abort_wakes_pending_reader_discards_buffered_chunks_and_reports_abort_error() {
        use std::sync::atomic::AtomicUsize;
        use std::task::Wake;

        struct CountWaker(AtomicUsize);
        impl Wake for CountWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let wakes = Arc::new(CountWaker(AtomicUsize::new(0)));
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);

        // Stalled reader wakes with AbortError and subsequent polls finish cleanly.
        let queue = Arc::new(Queue::default());
        let mut body = ResponseBody(queue.clone());
        assert!(matches!(body.poll_chunk(&mut cx), Poll::Pending));
        queue.abort();
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        match body.poll_chunk(&mut cx) {
            Poll::Ready(Some(Err(HostValue::Error(error)))) => {
                assert_eq!(error.message, "the request was aborted");
                assert!(error.fields.iter().any(|(key, value)| {
                    key.as_str() == Some("kind")
                        && text(Some(value)).as_deref() == Some("AbortError")
                }));
            }
            other => panic!("expected AbortError, got {other:?}"),
        }
        assert!(matches!(body.poll_chunk(&mut cx), Poll::Ready(None)));

        // Buffered chunks and EOF already queued before abort are discarded.
        let queue = Arc::new(Queue::default());
        let cancelled = AtomicBool::new(false);
        assert!(queue.push(b"buffered".to_vec(), &cancelled));
        queue.end(Ok(()));
        queue.abort();
        // A late producer end() after abort must not overwrite the Aborted state.
        queue.end(Ok(()));
        let mut body = ResponseBody(queue);
        match body.poll_chunk(&mut cx) {
            Poll::Ready(Some(Err(HostValue::Error(error)))) => {
                assert_eq!(error.message, "the request was aborted");
                assert!(error.fields.iter().any(|(key, value)| {
                    key.as_str() == Some("kind")
                        && text(Some(value)).as_deref() == Some("AbortError")
                }));
            }
            other => panic!("expected AbortError, got {other:?}"),
        }
        assert!(matches!(body.poll_chunk(&mut cx), Poll::Ready(None)));
    }

    #[test]
    fn download_enforces_limits_and_handles_u64_max_without_overflow() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for body in [
                b"hello".as_slice(),
                b"hello".as_slice(),
                b"hello".as_slice(),
                b"hello".as_slice(),
                b"".as_slice(),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    line.clear();
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });

        let url = format!("http://{addr}/");
        let env = BTreeMap::new();

        assert_eq!(
            download(&url, &[], &env, "test", u64::MAX).unwrap(),
            b"hello"
        );
        assert_eq!(download(&url, &[], &env, "test", 5).unwrap(), b"hello");
        assert!(matches!(
            download(&url, &[], &env, "test", 4),
            Err(DownloadError::TooLarge(4))
        ));
        assert!(matches!(
            download(&url, &[], &env, "test", 0),
            Err(DownloadError::TooLarge(0))
        ));
        assert_eq!(download(&url, &[], &env, "test", 0).unwrap(), b"");

        server.join().unwrap();
    }
}
