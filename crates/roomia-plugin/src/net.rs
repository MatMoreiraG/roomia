//! The broker's HTTPS client and per-plugin network quota.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    fs::{self, File, TryLockError},
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use chrono::Utc;
use roomia_plugin_host::frames::{
    BrokerWait, HostError, MAX_NET_HEAD_BYTES, MAX_NET_REQUEST_BODY_BYTES, NetRequest, NetResponse,
};
use roomia_plugin_log::{Decision, Entry, Kind};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned, pki_types::ServerName};
use url::{Host, Position, Url};

use crate::manifest;

const MIB: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * MIB;
const MAX_REDIRECTS: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a request waits on the network before it asks again whether it is still permitted.
const LIVE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
const CALL: &str = "net.fetch";

type Result<T> = std::result::Result<T, HostError>;
/// Whether the plugin still has the net permission. The request ends once this is false.
type Live<'a> = &'a dyn Fn() -> bool;

pub(crate) struct Audit {
    method: String,
    host: String,
    redirect_host: Option<String>,
    request_bytes: u64,
    response_bytes: u64,
}

impl Audit {
    pub(crate) fn new(method: &str, url: &str, request_bytes: u64) -> Self {
        let url = (url.len() <= MAX_NET_HEAD_BYTES)
            .then(|| Url::parse(url).ok())
            .flatten();
        Self {
            method: if method.len() <= 64 && token(method.as_bytes()) {
                method
            } else {
                "<invalid>"
            }
            .into(),
            host: url
                .as_ref()
                .and_then(Url::host_str)
                .filter(|host| host.len() <= 253)
                .unwrap_or("<invalid>")
                .into(),
            redirect_host: None,
            request_bytes,
            response_bytes: 0,
        }
    }

    pub(crate) fn approval_summary(&self) -> String {
        format!(
            "method={} host={} request_bytes={}",
            self.method, self.host, self.request_bytes
        )
    }

    pub(crate) fn entry(
        &self,
        result: &Result<NetResponse>,
        approval: Option<(Decision, String)>,
    ) -> Entry {
        let (kind, decision, result) = match result {
            Ok(response) => (Kind::Call, Decision::Allowed, response.status.to_string()),
            Err(HostError::CapabilityLimit(reason)) => {
                (Kind::Limit, Decision::Denied, reason.clone())
            }
            Err(HostError::Unavailable(_)) => {
                (Kind::Refuse, Decision::Unavailable, "unavailable".into())
            }
            Err(error) => (Kind::Refuse, Decision::Denied, error.to_string()),
        };
        let (decision, mut summary) = approval.unwrap_or_else(|| {
            (
                decision,
                format!("method={} host={}", self.method, self.host),
            )
        });
        if let Some(host) = &self.redirect_host {
            summary.push_str(" redirect_host=");
            summary.push_str(host);
        }
        Entry::new(kind, CALL)
            .decision(decision)
            .args(summary.as_str(), summary.as_bytes())
            .result(result)
            .bytes(self.request_bytes, self.response_bytes)
    }
}

pub(crate) struct Client {
    tls: Arc<ClientConfig>,
    #[cfg(test)]
    resolve_override: Option<fn(&str, u16) -> Vec<SocketAddr>>,
    #[cfg(test)]
    dial_override: Option<fn(SocketAddr, Duration) -> io::Result<TcpStream>>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new(RootCertStore::from_iter(
            webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
        ))
    }
}

impl Client {
    #[allow(deprecated)] // ring is kept on purpose: no aws-lc build dependency.
    fn new(roots: RootCertStore) -> Self {
        let tls =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .expect("the ring provider supports the default TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
        Self {
            tls: Arc::new(tls),
            #[cfg(test)]
            resolve_override: None,
            #[cfg(test)]
            dial_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_resolver(resolve: fn(&str, u16) -> Vec<SocketAddr>) -> Self {
        Self {
            resolve_override: Some(resolve),
            ..Self::default()
        }
    }

    /// Run one request. `started` is called once every check that needs no network has passed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fetch(
        &self,
        scope: &manifest::Net,
        id: &str,
        config: &Path,
        request: NetRequest,
        audit: &mut Audit,
        live: Live<'_>,
        started: &mut dyn FnMut() -> Result<()>,
    ) -> Result<NetResponse> {
        let _wait = BrokerWait::start();
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        if request.body.len() > MAX_NET_REQUEST_BODY_BYTES {
            return Err(limit("request body exceeds 1 MiB"));
        }
        if request.has_oversized_head() {
            return Err(limit("request metadata exceeds 64 KiB"));
        }
        if request.method.len() > 64
            || !token(request.method.as_bytes())
            || request.method == "CONNECT"
        {
            return Err(invalid("invalid HTTP method"));
        }
        if request
            .url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
            || request.url.contains('\\')
        {
            return Err(invalid("invalid request URL"));
        }
        let mut url = Url::parse(&request.url).map_err(|_| invalid("invalid request URL"))?;
        checked_host(&url, scope)?;
        let mut quota = Quota::open(config, id, scope, deadline)?;
        let mut method = request.method.as_str();
        let mut body = request.body.as_slice();
        let mut headers = request.headers;

        for redirects in 0..=MAX_REDIRECTS {
            let host = checked_host(&url, scope)?;
            let head = request_head(&url, host, id, method, &headers, body.len())?;
            quota.start_request(body.len())?;
            if redirects == 0 {
                started()?;
            }
            let port = url
                .port_or_known_default()
                .expect("HTTPS has a default port");
            let addresses = self.resolve(host, port, deadline, live)?;
            let mut stream = self.connect(host, &addresses, deadline, live)?;
            quota.spend(body.len())?;
            stream
                .write_all(&head)
                .and_then(|()| stream.write_all(body))
                .and_then(|()| stream.flush())
                .map_err(network_error)?;

            let mut reader = BufReader::new(stream);
            let mut response = read_response_head(&mut reader)?;
            if matches!(response.status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = response
                    .headers
                    .iter()
                    .find_map(|(name, value)| (name == "location").then_some(value))
            {
                if redirects == MAX_REDIRECTS {
                    return Err(limit("more than 3 redirects"));
                }
                let next = url
                    .join(location)
                    .map_err(|_| invalid("invalid redirect URL"))?;
                audit.redirect_host = next
                    .host_str()
                    .filter(|host| host.len() <= 253)
                    .map(str::to_owned);
                checked_host(&next, scope)?;
                if url.origin() != next.origin() {
                    headers.retain(|(name, _)| {
                        !name.eq_ignore_ascii_case("authorization")
                            && !name.eq_ignore_ascii_case("cookie")
                    });
                }
                if (response.status == 303 && method != "HEAD")
                    || (matches!(response.status, 301 | 302) && method == "POST")
                {
                    method = "GET";
                    body = &[];
                    headers.retain(|(name, _)| {
                        !name.eq_ignore_ascii_case("content-type")
                            && !name.eq_ignore_ascii_case("content-encoding")
                    });
                }
                url = next;
                continue;
            }

            let framing = Framing::new(method, &response)?;
            let available = quota.remaining().min(MAX_RESPONSE_BYTES);
            let reserved = match framing {
                Framing::Length(length) => {
                    if length > available as u64 {
                        return Err(response_limit(available));
                    }
                    length as usize
                }
                Framing::Chunked | Framing::Close => available,
            };
            // Persist the allowance before reading. A crash leaves it charged, and
            // completed or failed reads release the unused portion.
            quota.spend(reserved)?;
            let result = read_body(&mut reader, framing, reserved, &mut response.body);
            audit.response_bytes += response.body.len() as u64;
            quota.refund(reserved - response.body.len())?;
            result?;
            remaining(deadline)?;
            return Ok(response);
        }
        unreachable!("the fourth redirect returns a limit error")
    }

    fn resolve(
        &self,
        host: &str,
        port: u16,
        deadline: Instant,
        live: Live<'_>,
    ) -> Result<Vec<SocketAddr>> {
        #[cfg(test)]
        let addresses = if let Some(resolve) = self.resolve_override {
            resolve(host, port)
        } else {
            resolve_dns(host, port, deadline, live)?
        };
        #[cfg(not(test))]
        let addresses = resolve_dns(host, port, deadline, live)?;

        if addresses.is_empty() {
            return Err(failed("host has no addresses"));
        }
        if addresses
            .iter()
            .any(|address| !public_address(address.ip()))
        {
            return Err(denied("DNS returned a non-public address"));
        }
        Ok(addresses)
    }

    fn connect<'a>(
        &self,
        host: &str,
        addresses: &[SocketAddr],
        deadline: Instant,
        live: Live<'a>,
    ) -> Result<StreamOwned<ClientConnection, DeadlineSocket<'a>>> {
        let connect_deadline = deadline.min(Instant::now() + CONNECT_TIMEOUT);
        let name =
            ServerName::try_from(host.to_owned()).map_err(|_| invalid("invalid TLS hostname"))?;
        let mut last_error = failed("could not connect to host");
        for &address in addresses {
            if !live() {
                return Err(failed(NOT_LIVE));
            }
            let timeout = remaining(connect_deadline)?;
            #[cfg(test)]
            let connected = self
                .dial_override
                .unwrap_or(|address, timeout| TcpStream::connect_timeout(&address, timeout))(
                address, timeout,
            );
            #[cfg(not(test))]
            let connected = TcpStream::connect_timeout(&address, timeout);
            match connected {
                Ok(socket) => {
                    let connection = ClientConnection::new(Arc::clone(&self.tls), name)
                        .map_err(|_| failed("could not configure TLS"))?;
                    let mut stream = StreamOwned::new(
                        connection,
                        DeadlineSocket {
                            socket,
                            deadline: connect_deadline,
                            live,
                            checked: None,
                        },
                    );
                    stream
                        .conn
                        .complete_io(&mut stream.sock)
                        .map_err(network_error)?;
                    stream.sock.deadline = deadline;
                    return Ok(stream);
                }
                Err(error) => last_error = network_error(error),
            }
        }
        Err(last_error)
    }
}

fn checked_host<'a>(url: &'a Url, scope: &manifest::Net) -> Result<&'a str> {
    if url.scheme() != "https" {
        return Err(denied("only https is permitted"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("URL credentials are not permitted"));
    }
    let Some(Host::Domain(host)) = url.host() else {
        return Err(denied("IP literals are not permitted"));
    };
    if host.len() > 253 {
        return Err(denied("host is not listed in the manifest"));
    }
    let port = url
        .port_or_known_default()
        .expect("HTTPS has a default port");
    let mut host_listed = false;
    for entry in &scope.hosts {
        let Some((listed_host, listed_port)) = manifest::parse_host_entry(entry) else {
            continue;
        };
        if listed_host == host {
            if listed_port == port {
                return Ok(host);
            }
            host_listed = true;
        }
    }
    if host_listed {
        Err(denied("port is not listed in the manifest"))
    } else {
        Err(denied("host is not listed in the manifest"))
    }
}

fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && matches!(b, 18 | 19)))
        }
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return public_address(ip.into());
            }
            let [a, b, ..] = ip.segments();
            // Require global unicast and exclude documentation, special-purpose
            // protocol assignments and 6to4 (which embeds an IPv4 address).
            (a & 0xe000) == 0x2000
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && a != 0x2002
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

fn resolve_dns(
    host: &str,
    port: u16,
    deadline: Instant,
    live: Live<'_>,
) -> Result<Vec<SocketAddr>> {
    // System DNS can block beyond the deadline. Bound outstanding lookups
    // independently of the caller, including lookups that have timed out.
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    remaining(deadline)?;
    if ACTIVE.fetch_add(1, Ordering::Relaxed) >= 16 {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
        return Err(failed("DNS resolver is busy"));
    }
    let slot = Slot;
    let (send, receive) = mpsc::sync_channel(1);
    let host = host.to_owned();
    thread::Builder::new()
        .name("plugin-dns".into())
        .spawn(move || {
            let _slot = slot;
            let result = (host.as_str(), port)
                .to_socket_addrs()
                .map(|addresses| addresses.collect());
            let _ = send.send(result);
        })
        .map_err(|_| failed("could not start DNS lookup"))?;
    loop {
        match receive.recv_timeout(remaining(deadline)?.min(LIVE_POLL_INTERVAL)) {
            Ok(Ok(addresses)) => return Ok(addresses),
            Err(mpsc::RecvTimeoutError::Timeout) if live() => {}
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(failed(NOT_LIVE)),
            _ => return Err(failed("DNS lookup failed")),
        }
    }
}

const NOT_LIVE: &str = "network permission ended during the request";

struct DeadlineSocket<'a> {
    socket: TcpStream,
    deadline: Instant,
    live: Live<'a>,
    /// When `live` was last true. `None` checks it before the first byte.
    checked: Option<Instant>,
}

impl DeadlineSocket<'_> {
    /// Run one socket operation, waiting in short slices so that a lost permission ends it
    /// even while the peer is silent.
    fn run(
        &mut self,
        set_timeout: fn(&TcpStream, Option<Duration>) -> io::Result<()>,
        mut operation: impl FnMut(&mut TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            let left = remaining_io(self.deadline)?;
            if self
                .checked
                .is_none_or(|at| at.elapsed() >= LIVE_POLL_INTERVAL)
            {
                if !(self.live)() {
                    return Err(io::Error::other(NOT_LIVE));
                }
                self.checked = Some(Instant::now());
            }
            set_timeout(&self.socket, Some(left.min(LIVE_POLL_INTERVAL)))?;
            match operation(&mut self.socket) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) => {}
                result => return result,
            }
        }
    }
}

impl Read for DeadlineSocket<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.run(TcpStream::set_read_timeout, |socket| socket.read(bytes))
    }
}

impl Write for DeadlineSocket<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.run(TcpStream::set_write_timeout, |socket| socket.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        remaining_io(self.deadline)?;
        self.socket.flush()
    }
}

fn remaining_io(deadline: Instant) -> io::Result<Duration> {
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(duration)
}

fn remaining(deadline: Instant) -> Result<Duration> {
    remaining_io(deadline).map_err(network_error)
}

fn request_head(
    url: &Url,
    host: &str,
    id: &str,
    method: &str,
    headers: &[(String, String)],
    body_len: usize,
) -> Result<Vec<u8>> {
    let target = &url[Position::BeforePath..Position::AfterQuery];
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: roomia-plugin/{id}\r\nConnection: close\r\nContent-Length: {body_len}\r\n"
    );
    for (name, value) in headers {
        // Dropping it would answer from a host the plugin did not ask for.
        if name.eq_ignore_ascii_case("host") {
            return Err(invalid(
                "a Host header is not permitted; it is set from the request URL",
            ));
        }
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "user-agent"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "proxy-connection"
                | "keep-alive"
                | "te"
                | "trailer"
                | "upgrade"
                | "expect"
                | "proxy-authorization"
                | "proxy-authenticate"
        ) {
            continue;
        }
        if !token(name.as_bytes()) || !value.bytes().all(|b| b == b'\t' || (b >= b' ' && b != 127))
        {
            return Err(invalid("invalid HTTP request header"));
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    if head.len() > MAX_NET_HEAD_BYTES {
        return Err(limit("request metadata exceeds 64 KiB"));
    }
    Ok(head.into_bytes())
}

fn token(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(byte))
}

fn read_response_head(reader: &mut impl BufRead) -> Result<NetResponse> {
    let mut budget = MAX_NET_HEAD_BYTES;
    let mut head = Vec::new();
    loop {
        loop {
            let start = head.len();
            read_line(reader, &mut head, &mut budget)?;
            if head.len() - start == 2 {
                break;
            }
        }
        let mut slots = [httparse::EMPTY_HEADER; 256];
        let mut parsed = httparse::Response::new(&mut slots);
        if !matches!(parsed.parse(&head), Ok(httparse::Status::Complete(len)) if len == head.len())
        {
            return Err(failed("invalid HTTP response headers"));
        }
        let status = parsed
            .code
            .filter(|status| (100..=599).contains(status))
            .ok_or_else(|| failed("invalid HTTP response status"))?;
        if status == 101 {
            return Err(failed("HTTP upgrades are not supported"));
        }
        if status >= 200 {
            let headers = parsed
                .headers
                .iter()
                .map(|header| {
                    (
                        header.name.to_ascii_lowercase(),
                        String::from_utf8_lossy(header.value).into_owned(),
                    )
                })
                .collect();
            return Ok(NetResponse {
                status,
                headers,
                body: Vec::new(),
            });
        }
        head.clear();
    }
}

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>, budget: &mut usize) -> Result<()> {
    let len = reader
        .take(*budget as u64)
        .read_until(b'\n', line)
        .map_err(network_error)?;
    *budget -= len;
    if len >= 2 && line.ends_with(b"\r\n") {
        Ok(())
    } else if *budget == 0 {
        Err(limit("HTTP response metadata exceeds 64 KiB"))
    } else {
        Err(failed("incomplete HTTP response"))
    }
}

enum Framing {
    Length(u64),
    Chunked,
    Close,
}

impl Framing {
    fn new(method: &str, response: &NetResponse) -> Result<Self> {
        if method == "HEAD" || matches!(response.status, 204 | 304) {
            return Ok(Self::Length(0));
        }
        let mut length = None;
        let mut chunked = false;
        for (name, value) in &response.headers {
            match name.as_str() {
                "content-length" => {
                    for value in value.split(',').map(str::trim) {
                        let size = value
                            .parse::<u64>()
                            .ok()
                            .filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
                            .ok_or_else(|| failed("invalid HTTP content length"))?;
                        if length
                            .replace(size)
                            .is_some_and(|previous| previous != size)
                        {
                            return Err(failed("conflicting HTTP content lengths"));
                        }
                    }
                }
                "transfer-encoding" => {
                    if chunked || !value.trim().eq_ignore_ascii_case("chunked") {
                        return Err(failed("unsupported HTTP transfer encoding"));
                    }
                    chunked = true;
                }
                _ => {}
            }
        }
        match (length, chunked) {
            (Some(_), true) => Err(failed("conflicting HTTP response framing")),
            (Some(length), false) => Ok(Self::Length(length)),
            (None, true) => Ok(Self::Chunked),
            (None, false) => Ok(Self::Close),
        }
    }
}

fn read_body(
    reader: &mut impl BufRead,
    framing: Framing,
    cap: usize,
    body: &mut Vec<u8>,
) -> Result<()> {
    match framing {
        Framing::Length(length) => read_exact_body(reader, length as usize, body),
        Framing::Close => {
            reader
                .by_ref()
                .take(cap as u64)
                .read_to_end(body)
                .map_err(network_error)?;
            if body.len() == cap && !reader.fill_buf().map_err(network_error)?.is_empty() {
                return Err(response_limit(cap));
            }
            Ok(())
        }
        Framing::Chunked => {
            let mut line = Vec::new();
            loop {
                line.clear();
                let mut chunk_head_budget = 4096;
                read_line(reader, &mut line, &mut chunk_head_budget)?;
                let size = line[..line.len() - 2]
                    .split(|&b| b == b';')
                    .next()
                    .unwrap_or_default();
                let length = std::str::from_utf8(size)
                    .ok()
                    .filter(|size| size.bytes().all(|b| b.is_ascii_hexdigit()))
                    .and_then(|size| u64::from_str_radix(size, 16).ok())
                    .ok_or_else(|| failed("invalid HTTP chunk size"))?;
                if length == 0 {
                    let mut budget = MAX_NET_HEAD_BYTES;
                    loop {
                        line.clear();
                        read_line(reader, &mut line, &mut budget)?;
                        if line.len() == 2 {
                            return Ok(());
                        }
                    }
                }
                if length > (cap - body.len()) as u64 {
                    return Err(response_limit(cap));
                }
                read_exact_body(reader, length as usize, body)?;
                let mut end = [0; 2];
                reader.read_exact(&mut end).map_err(network_error)?;
                if end != *b"\r\n" {
                    return Err(failed("invalid HTTP chunk terminator"));
                }
            }
        }
    }
}

fn read_exact_body(reader: &mut impl Read, length: usize, body: &mut Vec<u8>) -> Result<()> {
    let read = reader
        .take(length as u64)
        .read_to_end(body)
        .map_err(network_error)?;
    if read != length {
        return Err(failed("incomplete HTTP response body"));
    }
    Ok(())
}

fn response_limit(cap: usize) -> HostError {
    if cap == MAX_RESPONSE_BYTES {
        limit("response body exceeds 8 MiB")
    } else {
        limit("daily network byte quota exceeded")
    }
}

fn denied(reason: &str) -> HostError {
    HostError::DeniedWithReason(reason.into())
}
fn invalid(reason: &str) -> HostError {
    HostError::Invalid(reason.into())
}
fn limit(reason: &str) -> HostError {
    HostError::CapabilityLimit(reason.into())
}
fn failed(reason: &str) -> HostError {
    HostError::Failed(reason.into())
}
fn network_error(error: io::Error) -> HostError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => failed("network request timed out"),
        _ => failed("HTTPS transport failed"),
    }
}

/// The parser of what a server sends, for the fuzz target `response`.
#[cfg(fuzzing)]
pub fn fuzz_response(mut bytes: &[u8]) {
    const CAP: usize = 4096;
    let Ok(mut response) = read_response_head(&mut bytes) else {
        return;
    };
    let framing = match Framing::new("GET", &response) {
        // `fetch` refuses a longer one before it reads.
        Ok(Framing::Length(length)) if length > CAP as u64 => return,
        Ok(framing) => framing,
        Err(_) => return,
    };
    let _ = read_body(&mut bytes, framing, CAP, &mut response.body);
    assert!(response.body.len() <= CAP);
}

struct Quota {
    _lock: File,
    path: PathBuf,
    requests: Vec<i64>,
    day: i64,
    used: usize,
    requests_per_minute: usize,
    daily_bytes: usize,
}

impl Quota {
    fn open(config: &Path, id: &str, scope: &manifest::Net, deadline: Instant) -> Result<Self> {
        let dir = config.join("net-quota");
        fs::create_dir_all(&dir).map_err(quota_error)?;
        let lock = crate::open_lock_file(dir.join(format!("{id}.lock"))).map_err(quota_error)?;
        loop {
            match lock.try_lock_file() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => {
                    thread::sleep(remaining(deadline)?.min(Duration::from_millis(10)))
                }
                Err(TryLockError::Error(error)) => return Err(quota_error(error)),
            }
        }
        let path = dir.join(id);
        let mut quota = Self {
            _lock: lock,
            path,
            requests: Vec::new(),
            day: Utc::now().timestamp_millis().div_euclid(DAY_MS),
            used: 0,
            requests_per_minute: scope.requests_per_minute.min(60) as usize,
            daily_bytes: scope.megabytes_per_day.min(100) as usize * MIB,
        };
        match File::open(&quota.path) {
            Ok(file) => {
                let mut state = String::new();
                file.take(4097)
                    .read_to_string(&mut state)
                    .map_err(quota_error)?;
                if state.len() > 4096 {
                    return Err(failed("invalid network quota state"));
                }
                let mut fields = state.split_whitespace();
                quota.day = fields
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| failed("invalid network quota state"))?;
                quota.used = fields
                    .next()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| failed("invalid network quota state"))?;
                quota.requests = fields
                    .map(str::parse)
                    .collect::<std::result::Result<_, _>>()
                    .map_err(|_| failed("invalid network quota state"))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(quota_error(error)),
        }
        Ok(quota)
    }

    fn start_request(&mut self, body_bytes: usize) -> Result<()> {
        let now = Utc::now().timestamp_millis();
        let day = now.div_euclid(DAY_MS);
        if day > self.day {
            self.day = day;
            self.used = 0;
        }
        self.requests.retain(|&at| at > now - MINUTE_MS);
        if self.requests.len() >= self.requests_per_minute {
            return Err(limit("network requests per minute exceeded"));
        }
        if self.remaining() == 0 || body_bytes > self.remaining() {
            return Err(limit("daily network byte quota exceeded"));
        }
        self.requests.push(now);
        self.save().map_err(quota_error)
    }

    fn remaining(&self) -> usize {
        self.daily_bytes.saturating_sub(self.used)
    }

    fn spend(&mut self, bytes: usize) -> Result<()> {
        if bytes > self.remaining() {
            return Err(limit("daily network byte quota exceeded"));
        }
        if bytes != 0 {
            self.used += bytes;
            self.save().map_err(quota_error)?;
        }
        Ok(())
    }

    fn refund(&mut self, bytes: usize) -> Result<()> {
        if bytes != 0 {
            self.used -= bytes;
            self.save().map_err(quota_error)?;
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        let dir = self.path.parent().expect("the quota path has a parent");
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        write!(temp, "{} {}", self.day, self.used)?;
        for at in &self.requests {
            write!(temp, " {at}")?;
        }
        temp.as_file().sync_all()?;
        temp.persist(&self.path).map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}

fn quota_error(_: io::Error) -> HostError {
    failed("could not update network quota")
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::atomic::AtomicBool;
    use std::thread::JoinHandle;

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use rustls::{
        ServerConfig, ServerConnection,
        pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    };

    use super::*;

    // Self-signed P-256 certificate for fetch.test, valid from 2020 through 2099.
    // The corresponding key is used only by this loopback test server.
    const CERTIFICATE: &str = concat!(
        "MIIBijCCAS+gAwIBAgIUZ+zRytUKcQe5MeTXAsplU2/NEmgwCgYIKoZIzj0EAwIwFTETMBEGA1UEAwwKZmV0Y2gudGVz",
        "dDAgFw0yMDAxMDEwMDAwMDBaGA8yMDk5MTIzMTIzNTk1OVowFTETMBEGA1UEAwwKZmV0Y2gudGVzdDBZMBMGByqGSM49",
        "AgEGCCqGSM49AwEHA0IABCXcZ59GtzK/dK/Xn9DLqpF6LEWfUrwHWeRN/51mdeLzEe8w8CJ4de/emo44iz+xIrco10HQt",
        "5ZlYA12p2yjPmCjWzBZMB0GA1UdDgQWBBTI3Q6Zk4JVVsiut7Dr+BXobIBGMjAVBgNVHREEDjAMggpmZXRjaC50ZXN0",
        "MAwGA1UdEwEB/wQCMAAwEwYDVR0lBAwwCgYIKwYBBQUHAwEwCgYIKoZIzj0EAwIDSQAwRgIhAPI7lRX+SjiA6y3lyzdV",
        "EL0R2HL9OfsjkoCD9Wh9lGl2AiEApvkfwhPaxh6hlB4lXe2vHsGqEkuBzl5UNa8iKoMlaZ4=",
    );
    const TEST_KEY: &str = concat!(
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgpgVqiRoKpXdhJGhmgxhimkJ2D3Imk7oG/8GLKZOTxmih",
        "RANCAAQl3GefRrcyv3Sv15/Qy6qReixFn1K8B1nkTf+dZnXi8xHvMPAieHXv3pqOOIs/sSK3KNdB0LeWZWANdqdsoz5g",
    );
    const PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(93, 184, 216, 34);

    struct Harness {
        client: Client,
        config: tempfile::TempDir,
        scope: manifest::Net,
        port: u16,
        stopping: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    #[allow(deprecated)] // ring is kept on purpose: no aws-lc build dependency.
    impl Harness {
        fn new() -> Self {
            let certificate = CertificateDer::from(STANDARD.decode(CERTIFICATE).unwrap());
            let key = PrivatePkcs8KeyDer::from(STANDARD.decode(TEST_KEY).unwrap());
            let tls = ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key.into())
            .unwrap();
            let mut roots = RootCertStore::empty();
            roots.add(certificate).unwrap();
            let mut client = Client::new(roots);
            client.resolve_override = Some(|host, port| {
                let ip = match host {
                    "fetch.test" => return vec![SocketAddr::new(PUBLIC_IP.into(), port)],
                    "loopback.test" => "::1",
                    "private.test" => "10.1.2.3",
                    "mapped.test" => "::ffff:192.168.1.1",
                    "mixed.test" => {
                        return vec![
                            SocketAddr::new(PUBLIC_IP.into(), port),
                            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
                        ];
                    }
                    _ => panic!("unlisted host reached the resolver"),
                };
                vec![SocketAddr::new(ip.parse().unwrap(), port)]
            });
            client.dial_override = Some(|address, timeout| {
                assert_eq!(address.ip(), IpAddr::V4(PUBLIC_IP));
                TcpStream::connect_timeout(
                    &SocketAddr::new(Ipv4Addr::LOCALHOST.into(), address.port()),
                    timeout,
                )
            });
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let stopping = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&stopping);
            let tls = Arc::new(tls);
            let worker = thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            // macOS and Windows hand out accepted sockets non-blocking like
                            // the listener; Linux does not.
                            socket.set_nonblocking(false).unwrap();
                            serve(socket, Arc::clone(&tls), port)
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(error) => panic!("test HTTPS accept failed: {error}"),
                    }
                }
            });
            Self {
                client,
                config: tempfile::tempdir().unwrap(),
                scope: manifest::Net {
                    hosts: [
                        "fetch.test",
                        "loopback.test",
                        "private.test",
                        "mapped.test",
                        "mixed.test",
                    ]
                    .into_iter()
                    .map(|host| format!("{host}:{port}"))
                    .collect(),
                    requests_per_minute: 99,
                    megabytes_per_day: 100,
                },
                port,
                stopping,
                worker: Some(worker),
            }
        }

        fn request(&self, host: &str, path: &str) -> NetRequest {
            NetRequest {
                method: "GET".into(),
                url: format!("https://{host}:{}{path}", self.port),
                headers: Vec::new(),
                body: Vec::new(),
            }
        }

        fn fetch(&self, request: NetRequest) -> Result<NetResponse> {
            self.fetch_while(request, &|| true)
        }

        fn fetch_while(&self, request: NetRequest, live: Live<'_>) -> Result<NetResponse> {
            let mut audit = Audit::new(&request.method, &request.url, request.body.len() as u64);
            self.client.fetch(
                &self.scope,
                "test-plugin",
                self.config.path(),
                request,
                &mut audit,
                live,
                &mut || Ok(()),
            )
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Relaxed);
            let result = self.worker.take().unwrap().join();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }

    fn serve(socket: TcpStream, config: Arc<ServerConfig>, port: u16) {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(StreamOwned::new(
            ServerConnection::new(config).unwrap(),
            socket,
        ));
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let path = line.split_whitespace().nth(1).unwrap().to_owned();
        let mut headers = Vec::new();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.trim_end().split_once(": ").unwrap();
            headers.push((name.to_ascii_lowercase(), value.to_owned()));
        }
        let values = |name: &str| {
            headers
                .iter()
                .filter_map(|(key, value)| (key == name).then_some(value.as_str()))
                .collect::<Vec<_>>()
        };
        let expected_user_agent = if path == "/different-plugin" {
            "roomia-plugin/different-plugin"
        } else {
            "roomia-plugin/test-plugin"
        };
        assert_eq!(values("user-agent"), [expected_user_agent]);
        assert_eq!(values("host"), [format!("fetch.test:{port}").as_str()]);
        assert_eq!(values("connection"), ["close"]);
        let content_lengths = values("content-length");
        assert_eq!(content_lengths.len(), 1);
        let mut body = vec![0; content_lengths[0].parse::<usize>().unwrap()];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(reader.get_ref().conn.server_name(), Some("fetch.test"));
        let mut stream = reader.into_inner();
        match path.as_str() {
            "/ok" => {
                assert_eq!(body.as_slice(), b"sample");
                assert_eq!(values("x-test"), ["forwarded"]);
                stream.write_all(b"HTTP/1.1 201 Created\r\nX-Test: yes\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n").unwrap();
            }
            "/redirect-off-list" => stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: https://unlisted.test/\r\nContent-Length: 0\r\n\r\n").unwrap(),
            "/redirect-other-port" => {
                let other_port = if port == 8443 { 8444 } else { 8443 };
                write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: https://fetch.test:{other_port}/empty\r\nContent-Length: 0\r\n\r\n"
                )
                .unwrap();
            }
            "/redirect-loop" => stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /redirect-loop\r\nContent-Length: 0\r\n\r\n").unwrap(),
            "/redirect-ok" => stream.write_all(b"HTTP/1.1 303 See Other\r\nLocation: /empty\r\nContent-Length: 0\r\n\r\n").unwrap(),
            "/oversized" => {
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", MAX_RESPONSE_BYTES + 1).unwrap();
            }
            "/oversized-chunk" => {
                write!(stream, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n{:x}\r\n", MAX_RESPONSE_BYTES).unwrap();
            }
            "/daily" => {
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {MIB}\r\n\r\n").unwrap();
                stream.write_all(&vec![0; MIB]).unwrap();
            }
            "/stall" => {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n").unwrap();
                stream.flush().unwrap();
                // Send no body and wait for the client to hang up.
                stream.sock.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
                let _ = stream.sock.read(&mut [0; 64]);
                return;
            }
            "/empty" | "/different-plugin" => {
                assert!(body.is_empty());
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
            }
            _ => panic!("unexpected path {path}"),
        }
        stream.flush().unwrap();
    }

    #[test]
    fn listed_host_returns_status_headers_and_body_over_pinned_https() {
        let harness = Harness::new();
        let mut request = harness.request("fetch.test", "/ok");
        request.method = "POST".into();
        request.body = b"sample".to_vec();
        request.headers = [
            ("uSeR-aGeNt", "guest-agent"),
            ("Connection", "keep-alive"),
            ("Content-Length", "1"),
            ("X-Test", "forwarded"),
        ]
        .into_iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect();
        let response = harness.fetch(request).unwrap();
        assert_eq!(response.status, 201);
        assert!(response.headers.contains(&("x-test".into(), "yes".into())));
        assert_eq!(response.body.as_slice(), b"hello");
        assert_eq!(
            harness
                .fetch(harness.request("fetch.test", "/redirect-ok"))
                .unwrap()
                .status,
            200
        );
    }

    #[test]
    fn a_lost_permission_ends_a_request_whose_server_is_silent() {
        let harness = Harness::new();
        let started = Instant::now();
        let live = || started.elapsed() < Duration::from_secs(1);
        let result = harness.fetch_while(harness.request("fetch.test", "/stall"), &live);
        assert!(matches!(result, Err(HostError::Failed(_))), "{result:?}");
        assert!(!live());
        assert!(started.elapsed() < REQUEST_TIMEOUT / 2);
    }

    #[test]
    fn a_host_header_refuses_the_request_even_when_it_matches_the_url() {
        let harness = Harness::new();
        for (name, value) in [("Host", "unlisted.test"), ("hOsT", "fetch.test")] {
            let mut request = harness.request("fetch.test", "/empty");
            request.headers = vec![(name.into(), value.into())];
            assert_eq!(
                harness.fetch(request),
                Err(invalid(
                    "a Host header is not permitted; it is set from the request URL"
                )),
                "{name}: {value}"
            );
        }
    }

    #[test]
    fn disallowed_schemes_hosts_literals_and_dns_answers_are_refused() {
        let harness = Harness::new();
        for host in [
            "unlisted.test",
            "sub.fetch.test",
            "127.0.0.1",
            "[::1]",
            "loopback.test",
            "private.test",
            "mapped.test",
            "mixed.test",
        ] {
            assert!(
                matches!(
                    harness.fetch(harness.request(host, "/empty")),
                    Err(HostError::DeniedWithReason(_))
                ),
                "{host}"
            );
        }
        let mut request = harness.request("fetch.test", "/empty");
        request.url = request.url.replacen("https:", "http:", 1);
        assert!(matches!(
            harness.fetch(request),
            Err(HostError::DeniedWithReason(_))
        ));
    }

    #[test]
    fn address_policy_excludes_non_public_ipv4_and_ipv6_ranges() {
        for address in [
            "0.0.0.0",
            "127.0.0.2",
            "10.0.0.1",
            "172.31.0.1",
            "192.168.0.1",
            "169.254.169.254",
            "224.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "::",
            "::1",
            "fe80::1",
            "fc00::1",
            "fd00::1",
            "ff02::1",
            "2001:db8::1",
            "3fff::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:192.0.2.1",
        ] {
            assert!(!public_address(address.parse().unwrap()), "{address}");
        }
        for address in ["1.1.1.1", "2606:4700:4700::1111", "::ffff:1.1.1.1"] {
            assert!(public_address(address.parse().unwrap()), "{address}");
        }
    }

    #[test]
    fn off_list_and_fourth_redirects_are_refused() {
        let harness = Harness::new();
        assert!(matches!(
            harness.fetch(harness.request("fetch.test", "/redirect-off-list")),
            Err(HostError::DeniedWithReason(_))
        ));
        assert_eq!(
            harness.fetch(harness.request("fetch.test", "/redirect-loop")),
            Err(limit("more than 3 redirects"))
        );
    }

    #[test]
    fn port_rules_allow_listed_ports_and_refuse_unlisted_ports() {
        let port_only = manifest::Net {
            hosts: vec!["API.Example.COM:8443".into()],
            requests_per_minute: 10,
            megabytes_per_day: 5,
        };
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com:8443/").unwrap(),
                &port_only
            ),
            Ok("api.example.com")
        );
        assert_eq!(
            checked_host(&Url::parse("https://api.example.com/").unwrap(), &port_only),
            Err(denied("port is not listed in the manifest"))
        );
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com:443/").unwrap(),
                &port_only
            ),
            Err(denied("port is not listed in the manifest"))
        );
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com:9443/").unwrap(),
                &port_only
            ),
            Err(denied("port is not listed in the manifest"))
        );

        let bare_host = manifest::Net {
            hosts: vec!["api.example.com".into()],
            requests_per_minute: 10,
            megabytes_per_day: 5,
        };
        assert_eq!(
            checked_host(&Url::parse("https://api.example.com/").unwrap(), &bare_host),
            Ok("api.example.com")
        );
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com:443/").unwrap(),
                &bare_host
            ),
            Ok("api.example.com")
        );
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com:8443/").unwrap(),
                &bare_host
            ),
            Err(denied("port is not listed in the manifest"))
        );

        let both_ports = manifest::Net {
            hosts: vec!["api.example.com".into(), "api.example.com:8443".into()],
            requests_per_minute: 10,
            megabytes_per_day: 5,
        };
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com/").unwrap(),
                &both_ports
            ),
            Ok("api.example.com")
        );
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com:8443/").unwrap(),
                &both_ports
            ),
            Ok("api.example.com")
        );
        assert_eq!(
            checked_host(
                &Url::parse("https://api.example.com:9443/").unwrap(),
                &both_ports
            ),
            Err(denied("port is not listed in the manifest"))
        );
    }

    #[test]
    fn redirect_to_unlisted_port_is_refused() {
        let harness = Harness::new();
        assert_eq!(
            harness.fetch(harness.request("fetch.test", "/redirect-other-port")),
            Err(denied("port is not listed in the manifest"))
        );
    }

    #[test]
    fn oversized_requests_and_responses_return_limit() {
        let harness = Harness::new();
        let mut request = harness.request("fetch.test", "/empty");
        request.body = vec![0; MAX_NET_REQUEST_BODY_BYTES + 1];
        assert_eq!(
            harness.fetch(request),
            Err(limit("request body exceeds 1 MiB"))
        );
        for path in ["/oversized", "/oversized-chunk"] {
            assert_eq!(
                harness.fetch(harness.request("fetch.test", path)),
                Err(limit("response body exceeds 8 MiB"))
            );
        }
    }

    #[test]
    fn the_sixty_first_request_in_a_minute_returns_limit() {
        let harness = Harness::new();
        for _ in 0..60 {
            assert_eq!(
                harness
                    .fetch(harness.request("fetch.test", "/empty"))
                    .unwrap()
                    .status,
                200
            );
        }
        assert_eq!(
            harness.fetch(harness.request("fetch.test", "/empty")),
            Err(limit("network requests per minute exceeded"))
        );
    }

    #[test]
    fn daily_bytes_are_persisted_across_clients_and_scoped_to_plugin_id() {
        let mut harness = Harness::new();
        harness.scope.megabytes_per_day = 1;
        assert_eq!(
            harness
                .fetch(harness.request("fetch.test", "/daily"))
                .unwrap()
                .body
                .len(),
            MIB
        );
        let client = Client::default();
        let request = harness.request("fetch.test", "/empty");
        let mut audit = Audit::new(&request.method, &request.url, 0);
        assert_eq!(
            client.fetch(
                &harness.scope,
                "test-plugin",
                harness.config.path(),
                request,
                &mut audit,
                &|| true,
                &mut || Ok(()),
            ),
            Err(limit("daily network byte quota exceeded"))
        );
        let request = harness.request("fetch.test", "/different-plugin");
        assert_eq!(
            harness
                .client
                .fetch(
                    &harness.scope,
                    "different-plugin",
                    harness.config.path(),
                    request,
                    &mut audit,
                    &|| true,
                    &mut || Ok(()),
                )
                .unwrap()
                .status,
            200
        );
    }
}
