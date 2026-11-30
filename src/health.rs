//! Probe fast paths for k6 and Kubernetes health checks (no upstream round-trip).
//!
//! These requests are still counted in proxy metrics so Dashboard / Metrics RPS
//! match load tests that hit `/api/health`.

use std::sync::LazyLock;

use bytes::Bytes;
use http::{Method, StatusCode};
use pingora_http::ResponseHeader;
use pingora_proxy::Session;

/// JSON body for GET /api/health (matches pertisk-rproxy and k6 benchmark).
pub const API_HEALTH_BODY: &[u8] = br#"{"status":"ok"}"#;

pub fn is_health_path(path: &str) -> bool {
    matches!(
        path,
        "/api/health" | "/health" | "/healthz" | "/readyz" | "/live" | "/ready"
    )
}

pub fn is_json_health_path(path: &str) -> bool {
    matches!(path, "/api/health" | "/health" | "/live" | "/ready")
}

pub fn is_health_path_bytes(path: &[u8]) -> bool {
    matches!(
        path,
        b"/api/health" | b"/health" | b"/healthz" | b"/readyz" | b"/live" | b"/ready"
    )
}

pub fn is_json_health_path_bytes(path: &[u8]) -> bool {
    matches!(path, b"/api/health" | b"/health" | b"/live" | b"/ready")
}

/// True for GET/HEAD probes that should take the Pingora short-circuit path.
#[inline]
pub fn is_health_probe(method: &Method, path: &str) -> bool {
    matches!(*method, Method::GET | Method::HEAD) && is_health_path(path)
}

fn build_probe_header(
    content_type: &'static str,
    content_length: &'static str,
    server: &'static str,
) -> ResponseHeader {
    let mut resp = ResponseHeader::build(StatusCode::OK, Some(4)).expect("health header");
    resp.insert_header("Content-Type", content_type)
        .expect("content-type");
    resp.insert_header("Content-Length", content_length)
        .expect("content-length");
    resp.insert_header("Server", server).expect("server");
    resp.insert_header("X-App-Name", crate::app_name())
        .expect("x-app-name");
    resp
}

// Prebuilt responses avoid per-request header map allocation on the probe hot path.
static API_HEALTH_GET_H2: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("application/json", "15", "pertisk-proxy/h2"));
static API_HEALTH_HEAD_H2: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("application/json", "15", "pertisk-proxy/h2"));
static PLAIN_OK_GET_H2: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("text/plain", "2", "pertisk-proxy/h2"));
static PLAIN_OK_HEAD_H2: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("text/plain", "2", "pertisk-proxy/h2"));

static API_HEALTH_GET_H1: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("application/json", "15", "pertisk-proxy/http/1.1"));
static API_HEALTH_HEAD_H1: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("application/json", "15", "pertisk-proxy/http/1.1"));
static PLAIN_OK_GET_H1: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("text/plain", "2", "pertisk-proxy/http/1.1"));
static PLAIN_OK_HEAD_H1: LazyLock<ResponseHeader> =
    LazyLock::new(|| build_probe_header("text/plain", "2", "pertisk-proxy/http/1.1"));

fn probe_header(method: &Method, path: &str, http2: bool) -> &'static ResponseHeader {
    let json = is_json_health_path(path);
    match (method, json, http2) {
        (&Method::GET, true, true) => &API_HEALTH_GET_H2,
        (&Method::HEAD, true, true) => &API_HEALTH_HEAD_H2,
        (&Method::GET, false, true) => &PLAIN_OK_GET_H2,
        (&Method::HEAD, false, true) => &PLAIN_OK_HEAD_H2,
        (&Method::GET, true, false) => &API_HEALTH_GET_H1,
        (&Method::HEAD, true, false) => &API_HEALTH_HEAD_H1,
        (&Method::GET, false, false) => &PLAIN_OK_GET_H1,
        _ => &PLAIN_OK_HEAD_H1,
    }
}

/// Respond on the Pingora HTTP/1 + HTTP/2 path without proxying upstream.
///
/// Writes directly to the downstream session (skips module filters) and clones
/// prebuilt headers so the k6 `/api/health` path stays allocation-light.
pub async fn try_respond_health(session: &mut Session) -> pingora_core::Result<bool> {
    // tarpaulin::skip_start
    let (is_get, body, header) = {
        let req = session.req_header();
        if !is_health_probe(&req.method, req.uri.path()) {
            return Ok(false);
        }
        let path = req.uri.path();
        let http2 = session.as_downstream().is_http2();
        let header = probe_header(&req.method, path, http2).clone();
        let body: &'static [u8] = if is_json_health_path(path) {
            API_HEALTH_BODY
        } else {
            b"ok"
        };
        (req.method == Method::GET, body, header)
    };

    let downstream = session.as_downstream_mut();
    downstream.write_response_header(Box::new(header)).await?;
    if is_get {
        downstream
            .write_response_body(Bytes::from_static(body), true)
            .await?;
    } else {
        // HEAD: headers already advertise Content-Length; finish the stream.
        downstream.write_response_body(Bytes::new(), true).await?;
    }
    Ok(true)
    // tarpaulin::skip_end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_paths_match_probes() {
        assert!(is_health_path("/api/health"));
        assert!(is_health_path("/healthz"));
        assert!(!is_health_path("/api/config"));
    }

    #[test]
    fn json_health_paths() {
        assert!(is_json_health_path("/api/health"));
        assert!(!is_json_health_path("/healthz"));
    }

    #[test]
    fn health_path_bytes() {
        assert!(is_health_path_bytes(b"/api/health"));
        assert!(!is_health_path_bytes(b"/api/config"));
    }

    #[test]
    fn json_health_path_bytes() {
        assert!(is_json_health_path_bytes(b"/api/health"));
        assert!(is_json_health_path_bytes(b"/live"));
        assert!(!is_json_health_path_bytes(b"/healthz"));
    }

    #[test]
    fn health_probe_detects_get_head_only() {
        assert!(is_health_probe(&Method::GET, "/api/health"));
        assert!(is_health_probe(&Method::HEAD, "/healthz"));
        assert!(!is_health_probe(&Method::POST, "/api/health"));
        assert!(!is_health_probe(&Method::GET, "/api/config"));
    }

    #[test]
    fn probe_headers_are_prebuilt_for_h1_and_h2() {
        let h2 = probe_header(&Method::GET, "/api/health", true);
        assert_eq!(
            h2.headers.get("server").unwrap().to_str().unwrap(),
            "pertisk-proxy/h2"
        );
        assert_eq!(
            h2.headers.get("content-length").unwrap().to_str().unwrap(),
            "15"
        );
        let h1 = probe_header(&Method::HEAD, "/healthz", false);
        assert_eq!(
            h1.headers.get("server").unwrap().to_str().unwrap(),
            "pertisk-proxy/http/1.1"
        );
        assert_eq!(
            h1.headers.get("content-type").unwrap().to_str().unwrap(),
            "text/plain"
        );
    }
}
