use std::io::{ErrorKind, Read};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use url::Url;

use crate::adapters::http::transport::{
    check_destination, origin_label, FailurePhase, HttpObservation, TransportError, MAX_RESPONSE_BODY,
};

const MAX_HEAD: usize = 64 * 1024;

pub struct RawClient {
    addresses: Vec<SocketAddr>,
    host: String,
    timeout: Duration,
    requests_sent: AtomicU32,
}

impl RawClient {
    pub fn new(base_url: &Url, timeout: Duration, remote: bool) -> Result<Self, TransportError> {
        check_destination(base_url, remote)?;
        let origin = origin_label(base_url);
        if base_url.scheme() != "http" {
            return Err(TransportError::DestinationRejected(format!(
                "{origin}: http_raw speaks plain HTTP; https comes with TLS support"
            )));
        }
        let host = base_url.host_str().unwrap_or_default();
        let port = base_url
            .port_or_known_default()
            .ok_or_else(|| TransportError::InvalidUrl(format!("{origin}: missing port")))?;
        let addresses: Vec<SocketAddr> = (host.trim_start_matches('[').trim_end_matches(']'), port)
            .to_socket_addrs()
            .map_err(|error| TransportError::InvalidUrl(format!("{origin}: {error}")))?
            .collect();
        if addresses.is_empty() {
            return Err(TransportError::InvalidUrl(format!("{origin}: the host has no address")));
        }
        let host = match base_url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        Ok(Self { addresses, host, timeout, requests_sent: AtomicU32::new(0) })
    }

    fn connect(&self, timeout: Duration) -> Result<TcpStream, TransportError> {
        let mut last = None;
        for address in &self.addresses {
            match TcpStream::connect_timeout(address, timeout) {
                Ok(stream) => return Ok(stream),
                Err(error) => last = Some(error),
            }
        }
        Err(match last {
            Some(error) if error.kind() == ErrorKind::TimedOut => TransportError::Timeout(FailurePhase::BeforeHeaders),
            Some(error) => TransportError::ConnectionFailed(error.to_string(), FailurePhase::BeforeHeaders),
            None => TransportError::ConnectionFailed("the host has no address".into(), FailurePhase::BeforeHeaders),
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn requests_sent(&self) -> u32 {
        self.requests_sent.load(Ordering::Relaxed)
    }

    pub fn send(&self, bytes: &[u8]) -> Result<HttpObservation, TransportError> {
        self.send_until(bytes, Instant::now() + self.timeout)
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn send_until(&self, bytes: &[u8], deadline: Instant)
        -> Result<HttpObservation, TransportError>
    {
        use crate::execution::deadline::{time_left, write_until};
        let timeout = time_left(deadline).map_err(|_| TransportError::Timeout(FailurePhase::BeforeHeaders))?;
        self.requests_sent.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.connect(timeout)?;
        let _ = stream.set_nodelay(true);
        let _ = write_until(&mut stream, bytes, deadline);
        let patience = Instant::now() + self.timeout / 2;
        read_response(&mut stream, patience.min(deadline), deadline, bytes.starts_with(b"HEAD "))
    }
}

enum ReadEnd {
    Complete,
    Limit,
    Closed,
    Reset,
    Timeout,
    Failed,
}

fn read_until(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    deadline: Instant,
    limit: usize,
    mut done: impl FnMut(&[u8]) -> bool,
) -> ReadEnd {
    let mut chunk = [0u8; 8192];
    loop {
        if done(buffer) {
            return ReadEnd::Complete;
        }
        let room = (limit + 1).saturating_sub(buffer.len());
        if room == 0 {
            return ReadEnd::Limit;
        }
        let Ok(left) = crate::execution::deadline::time_left(deadline) else {
            return ReadEnd::Timeout;
        };
        if stream.set_read_timeout(Some(left)).is_err() {
            return ReadEnd::Failed;
        }
        let size = room.min(chunk.len());
        match stream.read(&mut chunk[..size]) {
            Ok(0) => return ReadEnd::Closed,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return ReadEnd::Timeout;
            }
            Err(error) if error.kind() == ErrorKind::ConnectionReset => return ReadEnd::Reset,
            Err(_) => return ReadEnd::Failed,
        }
    }
}

fn head_end(bytes: &[u8]) -> Option<(usize, usize)> {
    let crlf = bytes.windows(4).position(|window| window == b"\r\n\r\n").map(|at| (at, at + 4));
    let lf = bytes.windows(2).position(|window| window == b"\n\n").map(|at| (at, at + 2));
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (found, None) | (None, found) => found,
    }
}

fn read_response(
    stream: &mut TcpStream,
    patience: Instant,
    deadline: Instant,
    head_request: bool,
) -> Result<HttpObservation, TransportError> {
    let mut buffer = Vec::new();
    let first_read = read_until(stream, &mut buffer, patience, MAX_HEAD, |bytes| head_end(bytes).is_some());
    if matches!(first_read, ReadEnd::Timeout) {
        let _ = stream.shutdown(Shutdown::Write);
    }
    let mut ended = if matches!(first_read, ReadEnd::Timeout) {
        read_until(stream, &mut buffer, deadline, MAX_HEAD, |bytes| head_end(bytes).is_some())
    } else {
        first_read
    };
    let mut received_interim = false;
    loop {
        let phase = FailurePhase::BeforeHeaders;
        let Some((head_len, body_start)) = head_end(&buffer) else {
            return Err(match ended {
                ReadEnd::Limit => TransportError::ConnectionFailed("response headers too long".into(), phase),
                ReadEnd::Timeout => TransportError::Timeout(phase),
                ReadEnd::Reset if buffer.is_empty() && !received_interim => TransportError::Reset(phase),
                ReadEnd::Closed if buffer.is_empty() && !received_interim => TransportError::Closed(phase),
                _ => TransportError::ConnectionFailed("incomplete HTTP response headers".into(), phase),
            });
        };
        if body_start > MAX_HEAD {
            return Err(TransportError::ConnectionFailed("response headers too long".into(), phase));
        }
        let head = String::from_utf8_lossy(&buffer[..head_len]);
        let mut lines = head.lines();
        let status = lines.next().and_then(|line| {
            let mut parts = line.split_whitespace();
            parts.next().filter(|version| version.starts_with("HTTP/"))?;
            parts.next()?.parse::<u16>().ok().filter(|status| (100..=599).contains(status))
        }).ok_or_else(|| TransportError::ConnectionFailed("invalid HTTP status line".into(), phase))?;
        let headers: Vec<(String, String)> = lines.map(|line| {
            let (name, value) = line.split_once(':')?;
            let name = http::HeaderName::from_bytes(name.as_bytes()).ok()?;
            Some((name.to_string(), value.trim().to_owned()))
        }).collect::<Option<_>>().ok_or_else(|| {
            TransportError::ConnectionFailed("invalid HTTP response header".into(), phase)
        })?;
        buffer.drain(..body_start);
        if status == 101 {
            return Err(TransportError::ConnectionFailed("HTTP upgrade is not supported".into(), phase));
        }
        if (100..200).contains(&status) {
            received_interim = true;
            ended = read_until(stream, &mut buffer, deadline, MAX_HEAD, |bytes| head_end(bytes).is_some());
            continue;
        }
        let (body, truncated) = if head_request || matches!(status, 204 | 304) {
            (Vec::new(), false)
        } else {
            read_body(stream, buffer, &headers, deadline)?
        };
        return Ok(HttpObservation { status, headers, body, truncated });
    }
}

fn read_body(
    stream: &mut TcpStream,
    mut buffer: Vec<u8>,
    headers: &[(String, String)],
    deadline: Instant,
) -> Result<(Vec<u8>, bool), TransportError> {
    let header = |name: &'static str| headers.iter().filter_map(move |(key, value)| {
        (key == name).then_some(value.as_str())
    });
    let mut encodings = header("transfer-encoding").flat_map(|value| value.split(',')).map(str::trim);
    if let Some(encoding) = encodings.next() {
        if !encoding.eq_ignore_ascii_case("chunked") || encodings.next().is_some()
            || header("content-length").next().is_some()
        {
            return Err(TransportError::BodyRead);
        }
        let mut decoder = ChunkDecoder::default();
        let mut state = None;
        let ended = read_until(stream, &mut buffer, deadline, MAX_RESPONSE_BODY * 2, |bytes| {
            state = decoder.consume(bytes);
            state.is_some()
        });
        let truncated = match state {
            Some(ChunkEnd::Complete) => false,
            Some(ChunkEnd::Limit) => true,
            Some(ChunkEnd::Invalid) => return Err(TransportError::BodyRead),
            None => body_end(ended, false)?,
        };
        return Ok((decoder.body, truncated));
    }

    let mut length = None;
    for field in header("content-length").flat_map(|value| value.split(',')) {
        let field = field.trim();
        let size = field.parse::<usize>().ok()
            .filter(|_| field.bytes().all(|byte| byte.is_ascii_digit()))
            .ok_or(TransportError::BodyRead)?;
        if length.replace(size).is_some_and(|previous| previous != size) {
            return Err(TransportError::BodyRead);
        }
    }
    let ended = read_until(stream, &mut buffer, deadline, MAX_RESPONSE_BODY, |bytes| {
        length.is_some_and(|length| bytes.len() >= length)
    });
    let truncated = body_end(ended, length.is_none())?
        || buffer.len().min(length.unwrap_or(usize::MAX)) > MAX_RESPONSE_BODY;
    buffer.truncate(length.unwrap_or(usize::MAX).min(MAX_RESPONSE_BODY));
    Ok((buffer, truncated))
}

fn body_end(ended: ReadEnd, close_delimited: bool) -> Result<bool, TransportError> {
    match ended {
        ReadEnd::Complete => Ok(false),
        ReadEnd::Limit => Ok(true),
        ReadEnd::Closed if close_delimited => Ok(false),
        ReadEnd::Timeout => Err(TransportError::Timeout(FailurePhase::DuringBodyRead)),
        _ => Err(TransportError::BodyRead),
    }
}

#[derive(Default)]
struct ChunkDecoder {
    at: usize,
    body: Vec<u8>,
    state: ChunkState,
}

#[derive(Default)]
enum ChunkState {
    #[default]
    Size,
    Data(usize),
    DataEnd,
    Trailers,
}

enum ChunkEnd {
    Complete,
    Limit,
    Invalid,
}

impl ChunkDecoder {
    fn consume(&mut self, bytes: &[u8]) -> Option<ChunkEnd> {
        loop {
            let pending = &bytes[self.at..];
            self.state = match self.state {
                ChunkState::Size => {
                    let end = crlf(pending)?;
                    let size = pending[..end].split(|&byte| byte == b';').next().unwrap_or_default();
                    let size = std::str::from_utf8(size).ok().and_then(|size| {
                        if size.is_empty() || !size.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                            return None;
                        }
                        usize::from_str_radix(size, 16).ok()
                    });
                    let Some(size) = size else { return Some(ChunkEnd::Invalid) };
                    self.at += end + 2;
                    if size == 0 { ChunkState::Trailers } else { ChunkState::Data(size) }
                }
                ChunkState::Data(remaining) => {
                    let available = remaining.min(pending.len());
                    let room = MAX_RESPONSE_BODY - self.body.len();
                    let copied = room.min(available);
                    self.body.extend_from_slice(&pending[..copied]);
                    if copied < available {
                        return Some(ChunkEnd::Limit);
                    }
                    self.at += copied;
                    if copied == remaining {
                        ChunkState::DataEnd
                    } else {
                        self.state = ChunkState::Data(remaining - copied);
                        return None;
                    }
                }
                ChunkState::DataEnd => {
                    let end = pending.get(..2)?;
                    if end != b"\r\n" {
                        return Some(ChunkEnd::Invalid);
                    }
                    self.at += 2;
                    ChunkState::Size
                }
                ChunkState::Trailers => {
                    let end = crlf(pending)?;
                    if end == 0 {
                        return Some(ChunkEnd::Complete);
                    }
                    if !pending[..end].contains(&b':') {
                        return Some(ChunkEnd::Invalid);
                    }
                    self.at += end + 2;
                    ChunkState::Trailers
                }
            };
        }
    }
}

fn crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|window| window == b"\r\n")
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn counts_refused_connections_but_skips_expired_dispatch() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        drop(listener);
        let client = RawClient::new(&url, Duration::from_millis(500), false).unwrap();
        let bytes = b"GET / HTTP/1.1\r\n\r\n";
        assert!(matches!(
            client.send_until(bytes, Instant::now()),
            Err(TransportError::Timeout(FailurePhase::BeforeHeaders))
        ));
        assert_eq!(client.requests_sent(), 0);
        assert!(matches!(client.send(bytes), Err(TransportError::ConnectionFailed(..))));
        assert_eq!(client.requests_sent(), 1);
    }

    fn serve(reply: impl FnOnce(&mut TcpStream, Vec<u8>) + Send + 'static) -> (RawClient, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let _ = stream.read_to_end(&mut request);
            reply(&mut stream, request);
        });
        (RawClient::new(&url, Duration::from_millis(500), false).unwrap(), worker)
    }

    #[test]
    fn reads_length_chunked_interim_and_close_delimited_bodies() {
        let cases: Vec<(&[u8], &[u8])> = vec![
            (b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\n\r\nbad-extra", b"bad"),
            (b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n", b"abcde"),
            (b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok", b"ok"),
            (b"HTTP/1.0 200 OK\r\n\r\nuntil-close", b"until-close"),
        ];
        for (response, body) in cases {
            let response = response.to_vec();
            let (client, worker) = serve(move |stream, request| {
                assert_eq!(request, b"GET / HTTP/1.1\r\n\r\n");
                stream.write_all(&response).unwrap();
            });
            let observation = client.send(b"GET / HTTP/1.1\r\n\r\n").unwrap();
            assert_eq!(observation.body, body);
            worker.join().unwrap();
        }
    }

    #[test]
    fn waits_before_half_closing_like_servers_that_drop_responses_on_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 18];
            stream.read_exact(&mut request).unwrap();
            thread::sleep(Duration::from_millis(50));
            stream.set_nonblocking(true).unwrap();
            let half_closed = matches!(stream.read(&mut [0u8; 1]), Ok(0));
            stream.set_nonblocking(false).unwrap();
            if !half_closed {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            }
        });
        let client = RawClient::new(&url, Duration::from_millis(500), false).unwrap();
        assert_eq!(client.send(b"GET / HTTP/1.1\r\n\r\n").unwrap().status, 200);
        worker.join().unwrap();

        let (client, worker) = serve(|stream, request| {
            assert!(request.ends_with(b"\r\n\r\nshort"));
            stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let started = Instant::now();
        let observation = client.send(b"POST / HTTP/1.1\r\nContent-Length: 99\r\n\r\nshort").unwrap();
        assert_eq!(observation.status, 400);
        assert!(started.elapsed() >= Duration::from_millis(240), "{:?}", started.elapsed());
        worker.join().unwrap();
    }

    #[test]
    fn closes_resets_and_silence_are_told_apart() {
        let (client, worker) = serve(|_, _| {});
        let result = client.send(b"GET / HTTP/1.1\r\n\r\n");
        assert!(matches!(result, Err(TransportError::Closed(FailurePhase::BeforeHeaders))), "{result:?}");
        worker.join().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(900));
            drop(stream);
        });
        let client = RawClient::new(&url, Duration::from_millis(300), false).unwrap();
        let started = Instant::now();
        assert!(matches!(client.send(b"GET / HTTP/1.1\r\n\r\n"), Err(TransportError::Timeout(FailurePhase::BeforeHeaders))));
        assert!(started.elapsed() < Duration::from_millis(800));
        worker.join().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(100));
            drop(stream);
        });
        let client = RawClient::new(&url, Duration::from_millis(500), false).unwrap();
        let result = client.send(&vec![b'x'; 1 << 20]);
        assert!(matches!(result, Err(TransportError::Reset(_) | TransportError::Closed(_))), "{result:?}");
        worker.join().unwrap();
    }

    #[test]
    fn a_remote_client_resolves_names_tries_each_address_and_keeps_the_host_header() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let _ = stream.read_to_end(&mut request);
            stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
            request
        });
        let url = Url::parse(&format!("http://localhost:{port}")).unwrap();
        assert!(RawClient::new(&url, Duration::from_secs(1), false).is_err());
        let client = RawClient::new(&url, Duration::from_secs(1), true).unwrap();
        assert_eq!(client.host(), format!("localhost:{port}"));
        let request = format!("GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", client.host());
        assert_eq!(client.send(request.as_bytes()).unwrap().status, 204);
        assert!(String::from_utf8(worker.join().unwrap()).unwrap().contains(&format!("Host: localhost:{port}")));

        let unknown = Url::parse("http://nadir-no-such-host.invalid:80").unwrap();
        assert!(matches!(RawClient::new(&unknown, Duration::from_secs(1), true), Err(TransportError::InvalidUrl(_))));
        let tls = Url::parse("https://127.0.0.1:8443").unwrap();
        assert!(matches!(RawClient::new(&tls, Duration::from_secs(1), true), Err(TransportError::DestinationRejected(_))));
    }

    #[test]
    fn refuses_non_loopback_and_reports_refused_connections() {
        assert!(RawClient::new(&Url::parse("http://10.0.0.1:80").unwrap(), Duration::from_secs(1), false).is_err());
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let client = RawClient::new(&Url::parse(&format!("http://127.0.0.1:{port}")).unwrap(), Duration::from_secs(1), false).unwrap();
        assert_eq!(client.host(), format!("127.0.0.1:{port}"));
        assert!(matches!(client.send(b"GET / HTTP/1.1\r\n\r\n"), Err(TransportError::ConnectionFailed(..))));
    }

    #[test]
    fn chunked_decoding_distinguishes_complete_partial_and_invalid_bodies() {
        let mut decoder = ChunkDecoder::default();
        assert!(decoder.consume(b"3\r\nab").is_none());
        assert!(decoder.consume(b"3\r\nabc\r\n0\r\n").is_none());
        assert!(matches!(decoder.consume(b"3\r\nabc\r\n0\r\n\r\n"), Some(ChunkEnd::Complete)));
        assert_eq!(decoder.body, b"abc");
        assert!(matches!(ChunkDecoder::default().consume(b"zz\r\nabc"), Some(ChunkEnd::Invalid)));
    }

    #[test]
    fn distinguishes_incomplete_bodies_limits_and_responses_without_bodies() {
        let mut oversized = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_RESPONSE_BODY + 1
        ).into_bytes();
        oversized.resize(oversized.len() + MAX_RESPONSE_BODY + 1, b'a');
        for (method, response, expected) in [
            ("GET", b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nab".to_vec(), None),
            ("GET", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n".to_vec(), None),
            ("GET", oversized, Some((MAX_RESPONSE_BODY, true))),
            ("HEAD", b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n".to_vec(), Some((0, false))),
            ("GET", b"HTTP/1.1 204 No Content\r\n\r\n".to_vec(), Some((0, false))),
            ("GET", b"HTTP/1.1 304 Not Modified\r\nContent-Length: 5\r\n\r\n".to_vec(), Some((0, false))),
        ] {
            let (client, worker) = serve(move |stream, _| { let _ = stream.write_all(&response); });
            let result = client.send(format!("{method} / HTTP/1.1\r\n\r\n").as_bytes());
            match expected {
                None => assert!(matches!(result, Err(TransportError::BodyRead)), "{result:?}"),
                Some(expected) => {
                    let result = result.unwrap();
                    assert_eq!((result.body.len(), result.truncated), expected);
                }
            }
            worker.join().unwrap();
        }
    }

    #[test]
    fn close_delimited_body_requires_a_clean_close_before_the_timeout() {
        let (client, worker) = serve(|stream, _| {
            stream.write_all(b"HTTP/1.0 200 OK\r\n\r\nbody").unwrap();
            thread::sleep(Duration::from_millis(500));
        });
        let result = client.send(b"GET / HTTP/1.1\r\n\r\n");
        assert!(matches!(result, Err(TransportError::Timeout(FailurePhase::DuringBodyRead))), "{result:?}");
        worker.join().unwrap();
    }
}
