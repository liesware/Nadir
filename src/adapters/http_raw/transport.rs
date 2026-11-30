use std::io::{ErrorKind, Read};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use url::Url;

use crate::adapters::http::transport::{
    check_destination, FailurePhase, HttpObservation, TransportError, MAX_RESPONSE_BODY,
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
        if base_url.scheme() != "http" {
            return Err(TransportError::DestinationRejected(format!(
                "{base_url}: http_raw speaks plain HTTP; https comes with TLS support"
            )));
        }
        let host = base_url.host_str().unwrap_or_default();
        let port = base_url
            .port_or_known_default()
            .ok_or_else(|| TransportError::InvalidUrl(base_url.to_string()))?;
        let addresses: Vec<SocketAddr> = (host.trim_start_matches('[').trim_end_matches(']'), port)
            .to_socket_addrs()
            .map_err(|error| TransportError::InvalidUrl(format!("{base_url}: {error}")))?
            .collect();
        if addresses.is_empty() {
            return Err(TransportError::InvalidUrl(format!("{base_url}: the host has no address")));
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
        self.send_until(bytes, Instant::now() + self.timeout, false)
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn send_until(&self, bytes: &[u8], deadline: Instant, run_limited: bool)
        -> Result<HttpObservation, TransportError>
    {
        use crate::execution::deadline::{time_left, write_until};
        let timeout = time_left(deadline).map_err(|_| TransportError::Timeout(FailurePhase::BeforeHeaders))?;
        self.requests_sent.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.connect(timeout)?;
        let _ = stream.set_nodelay(true);
        let _ = write_until(&mut stream, bytes, deadline);
        let patience = Instant::now() + self.timeout / 2;
        read_response(&mut stream, patience.min(deadline), deadline, run_limited)
    }
}

enum Ended {
    Closed,
    Reset,
    Timeout,
}

fn read_until(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    deadline: Instant,
    limit: usize,
    done: impl Fn(&[u8]) -> bool,
) -> Option<Ended> {
    let mut chunk = [0u8; 8192];
    while !done(buffer) {
        if buffer.len() > limit {
            return None;
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) else {
            return Some(Ended::Timeout);
        };
        let _ = stream.set_read_timeout(Some(left));
        match stream.read(&mut chunk) {
            Ok(0) => return Some(Ended::Closed),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return Some(Ended::Timeout)
            }
            Err(error) if error.kind() == ErrorKind::ConnectionReset => return Some(Ended::Reset),
            Err(_) => return Some(Ended::Closed),
        }
    }
    None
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
    run_limited: bool,
) -> Result<HttpObservation, TransportError> {
    let mut buffer = Vec::new();
    let mut ended = read_until(stream, &mut buffer, patience, MAX_HEAD, |bytes| head_end(bytes).is_some());
    if matches!(ended, Some(Ended::Timeout)) && head_end(&buffer).is_none() {
        let _ = stream.shutdown(Shutdown::Write);
        ended = read_until(stream, &mut buffer, deadline, MAX_HEAD, |bytes| head_end(bytes).is_some());
    }
    loop {
        let Some((head_len, body_start)) = head_end(&buffer) else {
            let phase = FailurePhase::BeforeHeaders;
            return Err(match ended {
                _ if buffer.len() > MAX_HEAD => TransportError::ConnectionFailed("response headers too long".into(), phase),
                Some(Ended::Timeout) => TransportError::Timeout(phase),
                Some(Ended::Reset) if buffer.is_empty() => TransportError::Reset(phase),
                _ if buffer.is_empty() => TransportError::Closed(phase),
                _ => TransportError::ConnectionFailed(
                    format!("incomplete HTTP response: {}", excerpt(&buffer)),
                    phase,
                ),
            });
        };
        let head = String::from_utf8_lossy(&buffer[..head_len]).into_owned();
        let mut lines = head.lines();
        let status = lines
            .next()
            .and_then(|line| {
                let mut parts = line.split_whitespace();
                parts.next().filter(|version| version.starts_with("HTTP/"))?;
                parts.next()?.parse::<u16>().ok()
            })
            .ok_or_else(|| {
                TransportError::ConnectionFailed(
                    format!("invalid HTTP response: {}", excerpt(&buffer)),
                    FailurePhase::BeforeHeaders,
                )
            })?;
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            })
            .collect();
        buffer.drain(..body_start);
        if (100..200).contains(&status) {
            ended = read_until(stream, &mut buffer, deadline, MAX_HEAD, |bytes| head_end(bytes).is_some());
            continue;
        }
        let header = |name: &str| headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
        let chunked = header("transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
        let length = header("content-length").and_then(|value| value.parse::<usize>().ok());
        let ended = if chunked {
            read_until(stream, &mut buffer, deadline, MAX_RESPONSE_BODY * 2, |bytes| decode_chunked(bytes).1)
        } else if let Some(length) = length {
            read_until(stream, &mut buffer, deadline, MAX_RESPONSE_BODY, |bytes| bytes.len() >= length)
        } else {
            read_until(stream, &mut buffer, deadline, MAX_RESPONSE_BODY, |_| false)
        };
        if run_limited && matches!(ended, Some(Ended::Timeout)) {
            return Err(TransportError::Timeout(FailurePhase::DuringBodyRead));
        }
        if matches!(ended, Some(Ended::Timeout)) && !chunked && length.is_some_and(|length| buffer.len() < length) {
            return Err(TransportError::Timeout(FailurePhase::DuringBodyRead));
        }
        let mut body = if chunked { decode_chunked(&buffer).0 } else { buffer };
        if let Some(length) = length {
            body.truncate(length);
        }
        let truncated = body.len() > MAX_RESPONSE_BODY;
        body.truncate(MAX_RESPONSE_BODY);
        return Ok(HttpObservation { status, headers, body, truncated });
    }
}

fn decode_chunked(bytes: &[u8]) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut at = 0;
    loop {
        let Some(line_end) = bytes[at..].windows(2).position(|window| window == b"\r\n") else {
            return (data, false);
        };
        let size_text = String::from_utf8_lossy(&bytes[at..at + line_end]);
        let Ok(size) = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16) else {
            return (data, true);
        };
        at += line_end + 2;
        if size == 0 {
            return (data, true);
        }
        let end = (at + size).min(bytes.len());
        data.extend_from_slice(&bytes[at..end]);
        if at + size + 2 > bytes.len() {
            return (data, false);
        }
        at += size + 2;
    }
}

fn excerpt(bytes: &[u8]) -> String {
    crate::inspect::escape(&String::from_utf8_lossy(&bytes[..bytes.len().min(80)]))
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
            client.send_until(bytes, Instant::now(), true),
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
    fn chunked_decoding_tolerates_partial_and_bad_input() {
        assert_eq!(decode_chunked(b"3\r\nabc\r\n0\r\n\r\n"), (b"abc".to_vec(), true));
        assert_eq!(decode_chunked(b"3\r\nab"), (b"ab".to_vec(), false));
        assert_eq!(decode_chunked(b"zz\r\nabc"), (Vec::new(), true));
    }
}
