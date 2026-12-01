use std::io::Read;
use std::time::{Duration, Instant};

use url::Url;

#[derive(Debug, Clone)]
pub struct HttpObservation {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub truncated: bool,
}

impl HttpObservation {
    pub(crate) fn error_payload(&self) -> Option<serde_json::Value> {
        if self.status < 400 || self.truncated {
            return None;
        }
        self.payload()
    }

    pub(crate) fn payload(&self) -> Option<serde_json::Value> {
        let media_type = self
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str());
        crate::formats::PayloadFormat::of_media_type(media_type).decode(&self.body)
    }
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
    #[serde(alias = "non_loopback")]
    DestinationRejected,
    TlsFailed,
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
            Self::DestinationRejected => "destination_rejected",
            Self::TlsFailed => "tls_failed",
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
    #[error("destination rejected: {0}")]
    DestinationRejected(String),
    #[error("TLS failed: {0}")]
    Tls(String),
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
            Self::DestinationRejected(_) => TransportReason::DestinationRejected,
            Self::Tls(_) => TransportReason::TlsFailed,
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
    pub fn new(base_url: Url, timeout: Duration, remote: bool, skip_verify: bool) -> Result<Self, TransportError> {
        check_destination(&base_url, remote)?;
        let agent = agent(timeout, skip_verify);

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
            return Err(TransportError::DestinationRejected(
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
        ureq::Error::Io(error) if error.kind() == std::io::ErrorKind::InvalidData && error.get_ref().is_some() => {
            Err(TransportError::Tls(error.get_ref().map(ToString::to_string).unwrap_or_default()))
        }
        ureq::Error::Io(error) => Err(classify_io_error(error, phase)),
        ureq::Error::Tls(message) => Err(TransportError::Tls(message.to_owned())),
        ureq::Error::Rustls(error) => Err(TransportError::Tls(error.to_string())),
        ureq::Error::Http(error) => Err(TransportError::Unsendable(error.to_string())),
        ureq::Error::BadUri(_) => Err(TransportError::Unsendable("invalid request URI".into())),
        ureq::Error::Protocol(_) => Err(TransportError::ConnectionFailed("invalid HTTP exchange".into(), phase)),
        _ => Err(TransportError::ConnectionFailed("HTTP transport could not complete the exchange".into(), phase)),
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

fn agent(timeout: Duration, skip_verify: bool) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().disable_verification(skip_verify).build();
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .tls_config(tls)
        .build()
        .into()
}

const READY_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadinessFailure {
    HttpStatus { status: u16 },
    Transport { reason: TransportReason },
}

impl std::fmt::Display for ReadinessFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HttpStatus { status } => write!(formatter, "HTTP {status}"),
            Self::Transport { reason } => write!(formatter, "{reason}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReadyProbe {
    url: Url,
    agent: ureq::Agent,
}

impl ReadyProbe {
    pub fn new(url: Url, skip_verify: bool) -> Self {
        Self { url, agent: agent(READY_PROBE_TIMEOUT, skip_verify) }
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Returns no result when the deadline has already elapsed.
    pub fn check(&self, deadline: Instant) -> Option<Result<(), ReadinessFailure>> {
        let timeout = deadline.saturating_duration_since(Instant::now()).min(READY_PROBE_TIMEOUT);
        if timeout.is_zero() {
            return None;
        }
        if let Err(error) = check_destination(&self.url, false) {
            return Some(Err(ReadinessFailure::Transport { reason: error.reason() }));
        }
        let status = self.agent
            .get(self.url.as_str())
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call()
            .map(|response| response.status().as_u16())
            .or_else(|error| convert_ureq_error(error).map(|observation| observation.status));
        Some(match status {
            Ok(200..=299) => Ok(()),
            Ok(status) => Err(ReadinessFailure::HttpStatus { status }),
            Err(error) => Err(ReadinessFailure::Transport { reason: error.reason() }),
        })
    }

    pub fn ready(&self, deadline: Instant) -> bool {
        matches!(self.check(deadline), Some(Ok(())))
    }
}

pub(crate) fn origin_label(url: &Url) -> String {
    url.origin().ascii_serialization()
}

pub(crate) fn check_destination(url: &Url, remote: bool) -> Result<(), TransportError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TransportError::DestinationRejected("the scheme must be http or https".into()));
    }
    let host = url
        .host()
        .ok_or_else(|| TransportError::DestinationRejected("missing host".into()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(TransportError::DestinationRejected("credentials in URLs are not allowed".into()));
    }
    if remote {
        return Ok(());
    }
    let loopback = match host {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(_) => false,
    };
    if loopback {
        return Ok(());
    }
    Err(TransportError::DestinationRejected(format!(
        "{host} is not a loopback address (127.0.0.0/8 or [::1]); set protocols.http.remote: true to reach other hosts"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_passes_unless_remote_is_declared() {
        let check = |url: &str, remote: bool| check_destination(&Url::parse(url).unwrap(), remote);
        for url in ["http://127.0.0.1:8080", "http://127.5.0.9:1", "http://[::1]:8080", "https://127.0.0.1:8443"] {
            assert!(check(url, false).is_ok(), "{url}");
        }
        for url in ["http://10.0.0.5:8080", "http://localhost:8080", "https://api.example.com"] {
            let error = check(url, false).unwrap_err().to_string();
            assert!(error.contains("set protocols.http.remote: true"), "{url}: {error}");
            assert!(check(url, true).is_ok(), "{url}");
        }
        assert!(check("http://[2001:db8::1]:8080", true).is_ok());
        assert!(check("ftp://127.0.0.1/", true).unwrap_err().to_string().contains("scheme must be http or https"));
        assert!(check("unix:/tmp/socket", true).is_err());
    }

    #[test]
    fn test_rejects_non_loopback() {
        let url = Url::parse("http://192.168.1.1:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5), false, false);
        assert!(matches!(result, Err(TransportError::DestinationRejected(_))));
    }

    #[test]
    fn test_rejects_localhost() {
        let url = Url::parse("http://localhost:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5), false, false);
        assert!(matches!(result, Err(TransportError::DestinationRejected(_))));
    }

    #[test]
    fn test_accepts_loopback_v4() {
        let url = Url::parse("http://127.0.0.1:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5), false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_accepts_loopback_v6() {
        let url = Url::parse("http://[::1]:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5), false, false);
        assert!(result.is_ok(), "failed: {:?}", result.err());
    }

    #[test]
    fn rejects_a_prepared_request_for_a_different_origin_before_dispatch() {
        let base = Url::parse("http://127.0.0.1:8080").unwrap();
        let client = HttpClient::new(base, Duration::from_millis(500), false, false).unwrap();
        let request = ResolvedStepInput {
            url: Url::parse("http://127.0.0.1:8081/reports?view=summary").unwrap(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            content_type: None,
            sent: Default::default(),
        };
        assert!(matches!(
            client.execute(&request),
            Err(TransportError::DestinationRejected(_))
        ));
        assert_eq!(client.requests_sent(), 0);
    }

    #[test]
    fn a_request_the_client_cannot_build_is_unsendable_not_a_connection_failure() {
        let base = Url::parse("http://127.0.0.1:19998").unwrap();
        let client = HttpClient::new(base, Duration::from_millis(500), false, false).unwrap();
        let mut url = client.base_url().clone();
        url.set_path(&"a".repeat(70_000));
        let result = client.execute(&ResolvedStepInput {
            url,
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            content_type: None,
            sent: Default::default(),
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
        let client = HttpClient::new(url, Duration::from_millis(500), false, false).unwrap();
        let result = client.execute(&ResolvedStepInput {
            url: client.base_url().clone(),
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
            content_type: None,
            sent: Default::default(),
        });
        assert!(matches!(result, Err(TransportError::ConnectionFailed(..))));
        assert_eq!(client.requests_sent(), 1);
    }

    #[test]
    fn test_accepts_127_0_0_2() {
        let url = Url::parse("http://127.0.0.2:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5), false, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_rejects_non_loopback_v6() {
        let url = Url::parse("http://[::2]:8080").unwrap();
        let result = HttpClient::new(url, Duration::from_secs(5), false, false);
        assert!(matches!(result, Err(TransportError::DestinationRejected(_))));
    }
}
