use std::io::Read;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use url::Url;

#[derive(Debug, Clone)]
pub struct HttpObservation {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePhase {
    #[serde(alias = "beforeheaders")]
    BeforeHeaders,
    #[serde(alias = "duringbodyread")]
    DuringBodyRead,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportReason {
    ConnectionFailed,
    Timeout,
    Reset,
    ConnectionClosed,
    BodyReadFailed,
    NonLoopback,
    InvalidUrl,
    Unsendable,
}

impl std::fmt::Display for TransportReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ConnectionFailed => "connection_failed",
            Self::Timeout => "timeout",
            Self::Reset => "reset",
            Self::ConnectionClosed => "connection_closed",
            Self::BodyReadFailed => "body_read_failed",
            Self::NonLoopback => "non_loopback",
            Self::InvalidUrl => "invalid_url",
            Self::Unsendable => "unsendable",
        })
    }
}

impl std::fmt::Display for FailurePhase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::BeforeHeaders => "before_headers",
            Self::DuringBodyRead => "during_body_read",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("connection failed: {0}")]
    ConnectionFailed(String, FailurePhase),
    #[error("request timed out")]
    Timeout(FailurePhase),
    #[error("connection reset")]
    Reset(FailurePhase),
    #[error("connection closed")]
    Closed(FailurePhase),
    #[error("reading response body failed")]
    BodyRead,
    #[error("non-loopback destination rejected: {0}")]
    NonLoopback(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("the HTTP client cannot send this request: {0}")]
    Unsendable(String),
}

impl TransportError {
    pub fn phase(&self) -> Option<FailurePhase> {
        match self {
            Self::ConnectionFailed(_, phase)
            | Self::Timeout(phase)
            | Self::Reset(phase)
            | Self::Closed(phase) => Some(*phase),
            Self::BodyRead => Some(FailurePhase::DuringBodyRead),
            _ => None,
        }
    }

    pub fn reason(&self) -> TransportReason {
        match self {
            Self::ConnectionFailed(..) => TransportReason::ConnectionFailed,
            Self::Timeout(_) => TransportReason::Timeout,
            Self::Reset(_) => TransportReason::Reset,
            Self::Closed(_) => TransportReason::ConnectionClosed,
            Self::BodyRead => TransportReason::BodyReadFailed,
            Self::NonLoopback(_) => TransportReason::NonLoopback,
            Self::InvalidUrl(_) => TransportReason::InvalidUrl,
            Self::Unsendable(_) => TransportReason::Unsendable,
        }
    }
}

pub const MAX_RESPONSE_BODY: usize = 256 * 1024;

use super::request::ResolvedStepInput;

pub struct HttpClient {
    agent: ureq::Agent,
    base_url: Url,
    timeout: Duration,
    requests_sent: std::sync::atomic::AtomicU32,
}

impl HttpClient {
    pub fn new(base_url: Url, timeout: Duration) -> Result<Self, TransportError> {
        validate_loopback(&base_url)?;

        let config = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build();

        let agent: ureq::Agent = config.into();

        Ok(Self {
            agent,
            base_url,
            timeout,
            requests_sent: std::sync::atomic::AtomicU32::new(0),
        })
    }

    pub fn execute(&self, request: &ResolvedStepInput) -> Result<HttpObservation, TransportError> {
        self.execute_until(request, Instant::now() + self.timeout)
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn execute_until(
        &self,
        request: &ResolvedStepInput,
        deadline: Instant,
    ) -> Result<HttpObservation, TransportError> {
        let url = &request.url;
        if url.origin() != self.base_url.origin() {
            return Err(TransportError::NonLoopback(
                "request left the configured origin".into(),
            ));
        }
        let mut attempted = false;
        let result = dispatch_request(&self.agent, request, deadline, &mut attempted);
        if attempted && !matches!(&result, Err(ureq::Error::Http(_) | ureq::Error::BadUri(_))) {
            self.requests_sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        match result {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let headers = normalize_headers(resp.headers());
                let (body_bytes, truncated) = read_body_truncated(resp.into_body())
                    .map_err(|error| classify_io_error(error, FailurePhase::DuringBodyRead))?;
                Ok(HttpObservation {
                    status,
                    headers,
                    body: body_bytes,
                    truncated,
                })
            }
            Err(e) => convert_ureq_error(e),
        }
    }

    pub(crate) fn requests_sent(&self) -> u32 {
        self.requests_sent
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }
}

fn dispatch_request(
    agent: &ureq::Agent,
    request: &ResolvedStepInput,
    deadline: Instant,
    attempted: &mut bool,
) -> Result<http::Response<ureq::Body>, ureq::Error> {
    let url = request.url.as_str();
    match request.method.to_uppercase().as_str() {
        "GET" => {
            let req = prepare_request(agent.get(url), request, deadline, attempted)?;
            req.call()
        }
        "POST" => {
            let req = prepare_request(agent.post(url), request, deadline, attempted)?;
            match request.body.as_deref() {
                Some(b) => req.send(b),
                None => req.send_empty(),
            }
        }
        "PUT" => {
            let req = prepare_request(agent.put(url), request, deadline, attempted)?;
            match request.body.as_deref() {
                Some(b) => req.send(b),
                None => req.send_empty(),
            }
        }
        "DELETE" => {
            let req = prepare_request(agent.delete(url), request, deadline, attempted)?;
            req.call()
        }
        "PATCH" => {
            let req = prepare_request(agent.patch(url), request, deadline, attempted)?;
            match request.body.as_deref() {
                Some(b) => req.send(b),
                None => req.send_empty(),
            }
        }
        "HEAD" => {
            let req = prepare_request(agent.head(url), request, deadline, attempted)?;
            req.call()
        }
        "OPTIONS" => {
            let req = prepare_request(agent.options(url), request, deadline, attempted)?;
            req.call()
        }
        other => Err(ureq::Error::BadUri(format!(
            "unsupported HTTP method: {}",
            other
        ))),
    }
}

fn prepare_request<B>(
    mut builder: ureq::RequestBuilder<B>,
    request: &ResolvedStepInput,
    deadline: Instant,
    attempted: &mut bool,
) -> Result<ureq::RequestBuilder<B>, ureq::Error> {
    for (key, value) in &request.headers {
        builder = builder.header(key, value);
    }
    if let Some(ct) = request.content_type.as_deref().filter(|_| !has_content_type(&request.headers)) {
        builder = builder.header("Content-Type", ct);
    }
    let timeout = crate::execution::deadline::time_left(deadline)?;
    *attempted = true;
    Ok(builder.config().timeout_global(Some(timeout)).build())
}

pub(crate) fn has_content_type(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
}

fn convert_ureq_error(error: ureq::Error) -> Result<HttpObservation, TransportError> {
    let phase = FailurePhase::BeforeHeaders;
    match error {
        ureq::Error::StatusCode(status) => Ok(HttpObservation {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            truncated: false,
        }),
        ureq::Error::Timeout(_) => Err(TransportError::Timeout(phase)),
        ureq::Error::Io(error) => Err(classify_io_error(error, phase)),
        ureq::Error::Http(error) => Err(TransportError::Unsendable(error.to_string())),
        ureq::Error::BadUri(error) => Err(TransportError::Unsendable(error)),
        error => Err(TransportError::ConnectionFailed(error.to_string(), phase)),
    }
}

fn classify_io_error(error: std::io::Error, phase: FailurePhase) -> TransportError {
    use std::io::ErrorKind;
    if matches!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<ureq::Error>()),
        Some(ureq::Error::Timeout(_))
    ) {
        return TransportError::Timeout(phase);
    }
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => TransportError::Timeout(phase),
        ErrorKind::ConnectionReset => TransportError::Reset(phase),
        ErrorKind::UnexpectedEof | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe => {
            TransportError::Closed(phase)
        }
        _ if phase == FailurePhase::DuringBodyRead => TransportError::BodyRead,
        _ => TransportError::ConnectionFailed(error.to_string(), phase),
    }
}

fn normalize_headers(headers: &http::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_lowercase(),
                value.to_str().unwrap_or("<binary>").to_string(),
            )
        })
        .collect()
}

fn read_body_truncated(body: ureq::Body) -> std::io::Result<(Vec<u8>, bool)> {
    let mut limited = body.into_reader().take(MAX_RESPONSE_BODY as u64 + 1);
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes)?;
    let truncated = bytes.len() > MAX_RESPONSE_BODY;
    bytes.truncate(MAX_RESPONSE_BODY);
    Ok((bytes, truncated))
}

pub(crate) fn validate_loopback(url: &Url) -> Result<(), TransportError> {
    let host = url
        .host_str()
        .ok_or_else(|| TransportError::NonLoopback("missing host".into()))?;

    let clean_host = host.trim_start_matches('[').trim_end_matches(']');

    let ip: IpAddr = match clean_host.parse() {
        Ok(ip) => ip,
        Err(_) => {
            return Err(TransportError::NonLoopback(format!(
                "hostname '{}' rejected — only IP literals allowed",
                host
            )));
        }
    };

    match ip {
        IpAddr::V4(v4) if v4.octets()[0] == 127 => Ok(()),
        IpAddr::V6(v6) if v6.is_loopback() => Ok(()),
        _ => Err(TransportError::NonLoopback(format!(
            "{} is not a loopback address (only 127.0.0.0/8 and ::1 allowed)",
            ip
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rejects_non_loopback() {
        let url = Url::parse("http://192.168.1.1:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5));
        assert!(matches!(result, Err(TransportError::NonLoopback(_))));
    }

    #[test]
    fn test_rejects_localhost() {
        let url = Url::parse("http://localhost:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5));
        assert!(matches!(result, Err(TransportError::NonLoopback(_))));
    }

    #[test]
    fn test_accepts_loopback_v4() {
        let url = Url::parse("http://127.0.0.1:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5));
        assert!(result.is_ok());
    }

    #[test]
    fn test_accepts_loopback_v6() {
        let url = Url::parse("http://[::1]:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5));
        assert!(result.is_ok(), "failed: {:?}", result.err());
    }

    #[test]
    fn rejects_a_prepared_request_for_a_different_origin_before_dispatch() {
        let base = Url::parse("http://127.0.0.1:8080").unwrap();
        let client = HttpClient::new(base, Duration::from_millis(500)).unwrap();
        let request = ResolvedStepInput {
            url: Url::parse("http://127.0.0.1:8081/reports?view=summary").unwrap(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            content_type: None,
        };
        assert!(matches!(
            client.execute(&request),
            Err(TransportError::NonLoopback(_))
        ));
        assert_eq!(client.requests_sent(), 0);
    }

    #[test]
    fn a_request_the_client_cannot_build_is_unsendable_not_a_connection_failure() {
        let base = Url::parse("http://127.0.0.1:19998").unwrap();
        let client = HttpClient::new(base, Duration::from_millis(500)).unwrap();
        let mut url = client.base_url().clone();
        url.set_path(&"a".repeat(70_000));
        let result = client.execute(&ResolvedStepInput {
            url,
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            content_type: None,
        });
        let error = result.unwrap_err();
        assert!(matches!(error, TransportError::Unsendable(_)), "{error:?}");
        assert_eq!(error.reason().to_string(), "unsendable");
        assert!(error.to_string().contains("cannot send this request"), "{error}");
        assert_eq!(client.requests_sent(), 0);
    }

    #[test]
    fn test_connection_refused() {
        let url = Url::parse("http://127.0.0.1:19999").unwrap();
        let client = HttpClient::new(url, Duration::from_millis(500)).unwrap();
        let result = client.execute(&ResolvedStepInput {
            url: client.base_url().clone(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            content_type: None,
        });
        assert!(matches!(result, Err(TransportError::ConnectionFailed(..))));
        assert_eq!(client.requests_sent(), 1);
    }

    #[test]
    fn test_accepts_127_0_0_2() {
        let url = Url::parse("http://127.0.0.2:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5));
        assert!(result.is_ok());
    }

    #[test]
    fn test_rejects_non_loopback_v6() {
        let url = Url::parse("http://[::2]:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5));
        assert!(matches!(result, Err(TransportError::NonLoopback(_))));
    }
}
