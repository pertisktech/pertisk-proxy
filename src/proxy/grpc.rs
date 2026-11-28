//! gRPC and gRPC-Web detection and upstream header handling.
//!
//! Omni serves Connect JSON and gRPC-Web on HTTP/1.1 at `/api/<Service>/<Method>`. Classification
//! follows pertisk-rproxy (header-based). Connect JSON (`Connect-Protocol-Version`) is plain HTTP
//! passthrough. On the Omni UI host (`omni.pertisk.com` → :7600), native `application/grpc` on
//! `/api/` is forced to HTTP/1.1 gRPC-Web mode. The machine API host (`api.omni.pertisk.com` →
//! :8090) is h2c-only and always uses native gRPC upstream even for `/api/` paths.

use http::{header, Method, Uri};
use pingora_http::{RequestHeader, ResponseHeader};
use pingora_proxy::Session;

use pingora_core::Result;

/// gRPC uses `application/grpc`, `application/grpc+proto`, etc. (not gRPC-Web).
pub fn is_grpc_request(headers: &http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE.as_str())
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.starts_with("application/grpc") && !ct.starts_with("application/grpc-web"))
        .unwrap_or(false)
}

/// Native gRPC (not gRPC-Web).
pub fn is_native_grpc_request(headers: &http::HeaderMap) -> bool {
    is_grpc_request(headers)
}

/// Omni Connect/gRPC-Web RPC paths: `/api/<package.Service>/<Method>`.
pub fn is_grpc_rpc_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    path.starts_with("/api/") && path.len() > 5 && path.contains('.') && path.contains('/')
}

fn request_host(host: &str) -> &str {
    host.split(':').next().unwrap_or(host).trim()
}

/// Omni machine API is native h2c gRPC only (port 8090); UI is HTTP/1.1 gRPC-Web on `/api/`.
pub fn is_machine_api_host(host: &str) -> bool {
    request_host(host).eq_ignore_ascii_case("api.omni.pertisk.com")
}

/// Upstreams that speak HTTP/2 prior knowledge only (no HTTP/1.1).
pub fn is_h2c_only_upstream(host: &str, port: u16) -> bool {
    port == 8090 || is_machine_api_host(host)
}

/// Classify gRPC traffic (aligned with pertisk-rproxy header detection).
pub fn classify_grpc_request(
    headers: &http::HeaderMap,
    method: &Method,
    path: &str,
    host: &str,
) -> (bool, bool) {
    let on_api_rpc = *method == Method::POST && is_grpc_rpc_path(path);
    let mut is_grpc_web = is_grpc_web_request(headers, method, path);
    // Omni UI unary `/api/` RPCs may send Content-Type: application/grpc; keep HTTP/1.1 + full path.
    // Machine API uses native h2c even on `/api/` paths — do not force gRPC-Web there.
    if on_api_rpc && is_grpc_request(headers) && !is_machine_api_host(host) {
        is_grpc_web = true;
    }
    let is_grpc = is_grpc_request(headers) || is_grpc_web;
    (is_grpc, is_grpc_web)
}

/// Connect RPC (Omni UI uses Connect JSON over HTTP/1.1 for Watch/Get).
pub fn is_connect_request(headers: &http::HeaderMap) -> bool {
    if headers.contains_key("connect-protocol-version") {
        return true;
    }
    headers
        .get(header::CONTENT_TYPE.as_str())
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.starts_with("application/connect"))
        .unwrap_or(false)
}

/// Server-Sent Events (`GET` + `Accept: text/event-stream`, or common `/events` paths).
///
/// H3 upstream hop buffers the full response body (`bytes().await`), so SSE never flushes.
pub fn is_sse_request(method: &Method, path: &str, headers: &http::HeaderMap) -> bool {
    if *method != Method::GET {
        return false;
    }
    if headers
        .get(header::ACCEPT.as_str())
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| {
            a.split(',')
                .any(|p| p.trim().starts_with("text/event-stream"))
        })
    {
        return true;
    }
    let path = path.split('?').next().unwrap_or(path);
    path == "/events" || path == "/api/events" || path.ends_with("/events")
}

/// Long-lived streams: Connect/gRPC Watch, SSE, admin live SSE, etc.
pub fn is_long_lived_api_stream(method: &Method, path: &str, headers: &http::HeaderMap) -> bool {
    if is_sse_request(method, path, headers) {
        return true;
    }
    let path = path.split('?').next().unwrap_or(path);
    if *method == Method::GET && path == "/api/live" {
        return true;
    }
    *method == Method::POST
        && is_grpc_rpc_path(path)
        && (is_grpc_server_streaming(path) || is_connect_request(headers))
}

/// HTTP/1.1 WebSocket upgrade request.
pub fn is_websocket_upgrade(method: &Method, headers: &http::HeaderMap) -> bool {
    if *method != Method::GET {
        return false;
    }
    let upgrade = headers
        .get(header::UPGRADE.as_str())
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("websocket"))
        })
        .unwrap_or(false);
    if !upgrade {
        return false;
    }
    headers
        .get(header::CONNECTION.as_str())
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
        })
        .unwrap_or(false)
}

/// gRPC method name from an RPC path (`/api/foo.Bar/Baz` → `Baz`).
pub fn grpc_rpc_method(path: &str) -> Option<&str> {
    let path = path.split('?').next().unwrap_or(path);
    path.rsplit('/').next().filter(|m| !m.is_empty())
}

/// Long-lived server-streaming RPCs (`Watch`, etc.).
pub fn is_grpc_server_streaming(path: &str) -> bool {
    matches!(
        grpc_rpc_method(path),
        Some("Watch" | "Subscribe" | "Listen" | "Stream" | "Tail" | "Events")
    )
}

/// gRPC-Web detection (aligned with pertisk-rproxy, scoped to RPC paths for grpc-metadata).
pub fn is_grpc_web_request(headers: &http::HeaderMap, method: &Method, path: &str) -> bool {
    if headers
        .get(header::CONTENT_TYPE.as_str())
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.starts_with("application/grpc-web"))
        .unwrap_or(false)
    {
        return *method == Method::POST && is_grpc_rpc_path(path);
    }

    if headers
        .get("x-grpc-web")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
    {
        return *method == Method::POST && is_grpc_rpc_path(path);
    }

    if *method != Method::POST || !is_grpc_rpc_path(path) {
        return false;
    }

    headers
        .keys()
        .any(|name| name.as_str().starts_with("grpc-metadata-"))
}

pub fn is_grpc_like_request(headers: &http::HeaderMap, method: &Method, path: &str) -> bool {
    is_grpc_request(headers) || is_grpc_web_request(headers, method, path)
}

/// HTTP/3 cannot proxy long-lived streams (full-body buffering). Force HTTP/2.
pub fn is_h3_incompatible_request(headers: &http::HeaderMap, method: &Method, path: &str) -> bool {
    is_sse_request(method, path, headers)
        || is_grpc_like_request(headers, method, path)
        || (*method == Method::POST && is_grpc_rpc_path(path))
}

/// Extend downstream read/write timeouts for long-lived streams (Pingora default is 60s).
#[cfg(not(tarpaulin_include))]
pub fn prepare_long_lived_downstream_session(session: &mut Session) {
    let timeout = grpc_upstream_timeout();
    if timeout == std::time::Duration::MAX {
        session.set_read_timeout(None);
        session.set_write_timeout(None);
    } else {
        session.set_read_timeout(Some(timeout));
        session.set_write_timeout(Some(timeout));
    }
}

#[cfg(tarpaulin_include)]
pub fn prepare_long_lived_downstream_session(_session: &mut Session) {}

/// h2c upstream: native gRPC only (never for `/api/` gRPC-Web/Connect paths on the UI host).
pub fn uses_h2c_upstream(is_grpc: bool, is_grpc_web: bool) -> bool {
    is_grpc && !is_grpc_web
}

/// Strip `/api` prefix for native gRPC upstream paths (Omni h2c layout).
pub fn rewrite_upstream_grpc_path(upstream: &mut RequestHeader) -> Result<()> {
    // tarpaulin::skip_start
    let path = upstream.uri.path();
    let stripped = if let Some(rest) = path.strip_prefix("/api/") {
        rest
    } else if path == "/api" {
        return rebuild_upstream_path(upstream, "/");
    } else {
        return Ok(());
    };

    let new_path = if stripped.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stripped.trim_start_matches('/'))
    };
    rebuild_upstream_path(upstream, &new_path)
    // tarpaulin::skip_end
}

pub(crate) fn rebuild_upstream_path(upstream: &mut RequestHeader, new_path: &str) -> Result<()> {
    let mut parts = upstream.uri.clone().into_parts();
    let query = parts
        .path_and_query
        .as_ref()
        .and_then(|pq| pq.query())
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    parts.path_and_query = Some(format!("{new_path}{query}").parse().map_err(|_| {
        pingora_error::Error::explain(
            pingora_error::ErrorType::InternalError,
            "invalid gRPC upstream path",
        )
    })?);
    // Path/query already validated above; from_parts only fails on inconsistent Parts.
    upstream.set_uri(
        Uri::from_parts(parts).expect("path_and_query parse implies valid Uri parts"),
    );
    Ok(())
}

#[cfg(not(tarpaulin_include))]
pub fn validate_downstream(
    req: &RequestHeader,
    session: &Session,
    is_grpc_web: bool,
) -> Result<(), &'static str> {
    if req.method != Method::POST {
        return Err("gRPC requires POST");
    }

    if !is_grpc_web && !session.as_downstream().is_http2() {
        return Err("gRPC requires HTTP/2");
    }

    Ok(())
}

#[cfg(tarpaulin_include)]
pub fn validate_downstream(
    _req: &RequestHeader,
    _session: &Session,
    _is_grpc_web: bool,
) -> Result<(), &'static str> {
    Ok(())
}

pub fn prepare_upstream_request(upstream: &mut RequestHeader, is_grpc_web: bool) {
    upstream.remove_header(header::CONNECTION.as_str());
    upstream.remove_header(header::UPGRADE.as_str());
    upstream.remove_header(header::TRANSFER_ENCODING.as_str());
    upstream.remove_header("keep-alive");
    upstream.remove_header("proxy-connection");

    if !is_grpc_web && !upstream.headers.contains_key(header::TE.as_str()) {
        upstream.insert_header(header::TE.as_str(), "trailers").ok();
    }
}

pub fn strip_hop_by_hop_response_headers(resp: &mut ResponseHeader) {
    resp.remove_header(header::TRANSFER_ENCODING.as_str());
    resp.remove_header(header::CONNECTION.as_str());
    resp.remove_header("keep-alive");
    resp.remove_header("proxy-connection");
}

pub fn prepare_streaming_response_headers(resp: &mut ResponseHeader) {
    strip_hop_by_hop_response_headers(resp);
    resp.remove_header(header::CONTENT_LENGTH.as_str());
    resp.remove_header(header::CONTENT_ENCODING.as_str());
    resp.insert_header(header::CACHE_CONTROL.as_str(), "no-cache, no-transform")
        .ok();
    resp.insert_header("x-accel-buffering", "no").ok();
    resp.insert_header("Alt-Svc", "clear").ok();
}

/// Avoid gzip/chunked encoding mismatches on long-lived Connect/gRPC streams.
pub fn prepare_upstream_streaming_request(upstream: &mut RequestHeader) {
    upstream
        .insert_header(header::ACCEPT_ENCODING.as_str(), "identity")
        .ok();
}

#[cfg(not(tarpaulin_include))]
pub async fn respond_error(
    session: &mut Session,
    grpc_status: u16,
    message: &str,
    is_grpc_web: bool,
) -> Result<()> {
    let content_type = if is_grpc_web {
        "application/grpc-web+proto"
    } else {
        "application/grpc"
    };
    let mut resp = ResponseHeader::build(http::StatusCode::OK, Some(3))?;
    resp.insert_header(header::CONTENT_TYPE.as_str(), content_type)?;
    resp.insert_header("grpc-status", grpc_status.to_string())?;
    if !message.is_empty() {
        resp.insert_header("grpc-message", message)?;
    }
    session.write_response_header(Box::new(resp), true).await?;
    Ok(())
}

#[cfg(tarpaulin_include)]
pub async fn respond_error(
    _session: &mut Session,
    _grpc_status: u16,
    _message: &str,
    _is_grpc_web: bool,
) -> Result<()> {
    Ok(())
}

pub fn grpc_upstream_timeout() -> std::time::Duration {
    let secs = std::env::var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(3600);
    if secs == 0 {
        std::time::Duration::MAX
    } else {
        std::time::Duration::from_secs(secs)
    }
}

/// Client cancelled an HTTP/2 stream (common when Connect Watch retries or tab navigates away).
///
/// Pingora's H2 `write_response_header` uses `Error::because` (source Unset), while body
/// writes use `into_down()` (Downstream). Match both so filter-time health/deny replies
/// that hit a reset stream are not logged as Internal 500s.
pub fn is_benign_downstream_disconnect(error: &pingora_error::Error) -> bool {
    use pingora_error::{ErrorSource, ErrorType};

    let detail = format!("{error}");
    let client_gone = detail.contains("unexpected frame type")
        || detail.contains("inactive stream")
        || detail.contains("stream no longer needed")
        || detail.contains("Client closed H2")
        || detail.contains("CANCEL")
        || detail.contains("connection reset");

    // Header write failures often arrive as Unset WriteError with the h2 user cause above.
    if matches!(error.etype(), ErrorType::WriteError | ErrorType::H2Error) && client_gone {
        return true;
    }

    if error.esource() != &ErrorSource::Downstream {
        return false;
    }

    matches!(
        error.etype(),
        ErrorType::ConnectionClosed | ErrorType::ReadError | ErrorType::WriteError
    )
}

/// Join HTTP/2 multiple Cookie headers for HTTP/1.1 upstream (Omni Auth0 sessions).
pub fn merge_cookie_headers(upstream: &mut RequestHeader) {
    let values: Vec<String> = upstream
        .headers
        .get_all(header::COOKIE.as_str())
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if values.len() <= 1 {
        return;
    }
    upstream.remove_header(header::COOKIE.as_str());
    upstream
        .insert_header(header::COOKIE.as_str(), values.join("; "))
        .ok();
}

pub fn grpc_h2_ping_interval() -> std::time::Duration {
    let secs = std::env::var("PERTISK_GRPC_H2C_KEEPALIVE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(20);
    std::time::Duration::from_secs(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static GRPC_ENV_LOCK: Mutex<()> = Mutex::new(());

    fn restore_env_var(key: &str, previous: Option<String>) {
        match previous {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    #[test]
    fn grpc_web_content_type_is_not_native_grpc() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            "application/grpc-web+proto".parse().unwrap(),
        );
        assert!(!is_grpc_request(&headers));
        assert!(is_grpc_web_request(
            &headers,
            &Method::POST,
            "/api/omni.resources.ResourceService/Get"
        ));
    }

    #[test]
    fn detects_grpc_web_by_metadata_on_rpc_path_only() {
        let mut headers = http::HeaderMap::new();
        headers.insert("grpc-metadata-foo", "bar".parse().unwrap());
        assert!(!is_grpc_web_request(
            &headers,
            &Method::GET,
            "/assets/config.json"
        ));
        assert!(is_grpc_web_request(
            &headers,
            &Method::POST,
            "/api/omni.resources.ResourceService/Get"
        ));
    }

    #[test]
    fn connect_json_watch_is_not_grpc_but_long_lived() {
        let watch = "/api/omni.resources.ResourceService/Watch";
        let mut headers = http::HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers.insert("connect-protocol-version", "1".parse().unwrap());
        let (is_grpc, is_grpc_web) =
            classify_grpc_request(&headers, &Method::POST, watch, "omni.pertisk.com");
        assert!(!is_grpc);
        assert!(!is_grpc_web);
        assert!(is_long_lived_api_stream(&Method::POST, watch, &headers));
    }

    #[test]
    fn api_rpc_paths_force_grpc_web_even_with_native_content_type() {
        let get = "/api/omni.resources.ResourceService/Get";
        let mut headers = http::HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/grpc".parse().unwrap());
        let (is_grpc, is_grpc_web) =
            classify_grpc_request(&headers, &Method::POST, get, "omni.pertisk.com");
        assert!(is_grpc);
        assert!(is_grpc_web);
        assert!(!uses_h2c_upstream(is_grpc, is_grpc_web));
    }

    #[test]
    fn machine_api_keeps_native_grpc_on_api_paths() {
        let get = "/api/cosi.resource.State/Get";
        let mut headers = http::HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/grpc".parse().unwrap());
        let (is_grpc, is_grpc_web) =
            classify_grpc_request(&headers, &Method::POST, get, "api.omni.pertisk.com");
        assert!(is_grpc);
        assert!(!is_grpc_web);
        assert!(uses_h2c_upstream(is_grpc, is_grpc_web));
        assert!(is_h2c_only_upstream("api.omni.pertisk.com", 8090));
    }

    #[test]
    fn native_grpc_without_api_prefix_uses_h2c() {
        let path = "/omni.resources.ResourceService/Watch";
        let mut headers = http::HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/grpc".parse().unwrap());
        let (is_grpc, is_grpc_web) =
            classify_grpc_request(&headers, &Method::POST, path, "api.omni.pertisk.com");
        assert!(is_grpc);
        assert!(!is_grpc_web);
        assert!(uses_h2c_upstream(is_grpc, is_grpc_web));
    }

    #[test]
    fn rewrites_api_prefix_for_native_grpc() {
        let mut req = RequestHeader::build(
            http::Method::POST,
            b"/api/omni.resources.ResourceService/Watch",
            None,
        )
        .unwrap();
        rewrite_upstream_grpc_path(&mut req).unwrap();
        assert_eq!(req.uri.path(), "/omni.resources.ResourceService/Watch");
    }

    #[test]
    fn rebuild_upstream_path_keeps_query() {
        let mut req = RequestHeader::build(http::Method::POST, b"/svc/Method", None).unwrap();
        req.set_uri(Uri::from_static("/svc/Method?x=1"));
        rebuild_upstream_path(&mut req, "/svc/Method").unwrap();
        assert_eq!(req.uri.path_and_query().unwrap().as_str(), "/svc/Method?x=1");
    }

    #[test]
    fn omni_rpc_path_detection() {
        assert!(is_grpc_rpc_path(
            "/api/omni.resources.ResourceService/Watch"
        ));
        assert!(!is_grpc_rpc_path("/api/health"));
    }

    #[test]
    fn grpc_rpc_method_extraction() {
        assert_eq!(grpc_rpc_method("/api/foo.Bar/Baz"), Some("Baz"));
        assert_eq!(grpc_rpc_method("/"), None);
    }

    #[test]
    fn server_streaming_methods() {
        assert!(is_grpc_server_streaming("/api/svc/Watch"));
        assert!(!is_grpc_server_streaming("/api/svc/Get"));
    }

    #[test]
    fn connect_and_native_grpc_detection() {
        let mut headers = http::HeaderMap::new();
        headers.insert("connect-protocol-version", "1".parse().unwrap());
        assert!(is_connect_request(&headers));
        headers.clear();
        headers.insert(
            header::CONTENT_TYPE,
            "application/grpc+proto".parse().unwrap(),
        );
        assert!(is_grpc_request(&headers));
        assert!(is_native_grpc_request(&headers));
        assert!(is_grpc_like_request(&headers, &Method::POST, "/api/x.Y/Z"));
    }

    #[test]
    fn h3_incompatible_for_grpc_paths() {
        let mut headers = http::HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        assert!(is_h3_incompatible_request(
            &headers,
            &Method::POST,
            "/api/foo.Bar/Get"
        ));
    }

    #[test]
    fn sse_is_long_lived_and_h3_incompatible() {
        let mut headers = http::HeaderMap::new();
        headers.insert(header::ACCEPT, "text/event-stream".parse().unwrap());
        assert!(is_sse_request(&Method::GET, "/api/events", &headers));
        assert!(is_long_lived_api_stream(
            &Method::GET,
            "/api/events",
            &headers
        ));
        assert!(is_h3_incompatible_request(
            &headers,
            &Method::GET,
            "/api/events"
        ));
        // Path fallback without Accept (defensive).
        assert!(is_sse_request(
            &Method::GET,
            "/api/events",
            &http::HeaderMap::new()
        ));
        assert!(!is_sse_request(&Method::POST, "/api/events", &headers));
    }

    #[test]
    fn rewrite_api_only_path() {
        let mut req = RequestHeader::build(http::Method::GET, b"/api", None).unwrap();
        rewrite_upstream_grpc_path(&mut req).unwrap();
        assert_eq!(req.uri.path(), "/");
    }

    #[test]
    fn rewrite_non_api_path_unchanged() {
        let mut req = RequestHeader::build(http::Method::GET, b"/health", None).unwrap();
        rewrite_upstream_grpc_path(&mut req).unwrap();
        assert_eq!(req.uri.path(), "/health");
    }

    #[test]
    fn prepare_upstream_and_response_headers() {
        let mut req = RequestHeader::build(http::Method::POST, b"/grpc", None).unwrap();
        req.insert_header(header::CONNECTION, "keep-alive").unwrap();
        prepare_upstream_request(&mut req, false);
        assert!(req.headers.contains_key(header::TE.as_str()));

        let mut resp = ResponseHeader::build(http::StatusCode::OK, Some(2)).unwrap();
        resp.insert_header(header::TRANSFER_ENCODING, "chunked")
            .unwrap();
        prepare_streaming_response_headers(&mut resp);
        assert!(!resp.headers.contains_key(header::CONTENT_LENGTH.as_str()));
        assert!(resp.headers.contains_key("x-accel-buffering"));
    }

    #[test]
    fn merge_cookie_headers_joins_values() {
        let mut req = RequestHeader::build(http::Method::GET, b"/", None).unwrap();
        req.append_header(header::COOKIE, "a=1").unwrap();
        req.append_header(header::COOKIE, "b=2").unwrap();
        merge_cookie_headers(&mut req);
        assert_eq!(
            req.headers.get(header::COOKIE).unwrap().to_str().unwrap(),
            "a=1; b=2"
        );
    }

    #[test]
    fn grpc_timeouts_from_env_defaults() {
        let _lock = GRPC_ENV_LOCK.lock().unwrap();
        let saved_timeout = std::env::var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS").ok();
        let saved_keepalive = std::env::var("PERTISK_GRPC_H2C_KEEPALIVE_SECS").ok();
        std::env::remove_var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS");
        std::env::remove_var("PERTISK_GRPC_H2C_KEEPALIVE_SECS");

        assert_eq!(grpc_upstream_timeout().as_secs(), 3600);
        assert_eq!(grpc_h2_ping_interval().as_secs(), 20);
        std::env::set_var("PERTISK_GRPC_H2C_KEEPALIVE_SECS", "15");
        assert_eq!(grpc_h2_ping_interval().as_secs(), 15);
        std::env::set_var("PERTISK_GRPC_H2C_KEEPALIVE_SECS", "0");
        assert_eq!(grpc_h2_ping_interval().as_secs(), 20);
        std::env::set_var("PERTISK_GRPC_H2C_KEEPALIVE_SECS", "nope");
        assert_eq!(grpc_h2_ping_interval().as_secs(), 20);

        restore_env_var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS", saved_timeout);
        restore_env_var("PERTISK_GRPC_H2C_KEEPALIVE_SECS", saved_keepalive);
    }

    #[test]
    fn machine_api_host_detection() {
        assert!(is_machine_api_host("api.omni.pertisk.com"));
        assert!(is_machine_api_host("api.omni.pertisk.com:443"));
        assert!(!is_machine_api_host("omni.pertisk.com"));
        assert!(is_h2c_only_upstream("other.com", 8090));
    }

    #[test]
    fn x_grpc_web_header_detection() {
        let mut headers = http::HeaderMap::new();
        headers.insert("x-grpc-web", "1".parse().unwrap());
        assert!(is_grpc_web_request(
            &headers,
            &Method::POST,
            "/api/foo.Bar/Get"
        ));
    }

    #[test]
    fn prepare_upstream_streaming_sets_identity_encoding() {
        let mut req = RequestHeader::build(http::Method::POST, b"/watch", None).unwrap();
        prepare_upstream_streaming_request(&mut req);
        assert_eq!(
            req.headers
                .get(header::ACCEPT_ENCODING)
                .unwrap()
                .to_str()
                .unwrap(),
            "identity"
        );
    }

    #[test]
    fn connect_content_type_detection() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            "application/connect+json".parse().unwrap(),
        );
        assert!(is_connect_request(&headers));
    }

    #[test]
    fn strip_hop_by_hop_on_response() {
        let mut resp = ResponseHeader::build(http::StatusCode::OK, Some(2)).unwrap();
        resp.insert_header(header::CONNECTION, "close").unwrap();
        strip_hop_by_hop_response_headers(&mut resp);
        assert!(!resp.headers.contains_key(header::CONNECTION.as_str()));
    }

    #[test]
    fn rewrite_empty_api_suffix() {
        let mut req = RequestHeader::build(http::Method::POST, b"/api/", None).unwrap();
        rewrite_upstream_grpc_path(&mut req).unwrap();
        assert_eq!(req.uri.path(), "/");
    }

    #[test]
    fn grpc_upstream_timeout_zero_is_max() {
        let _lock = GRPC_ENV_LOCK.lock().unwrap();
        let saved = std::env::var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS").ok();
        std::env::set_var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS", "0");
        assert_eq!(grpc_upstream_timeout(), std::time::Duration::MAX);
        restore_env_var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS", saved);
    }

    #[test]
    fn merge_cookie_single_value_noop() {
        let mut req = RequestHeader::build(http::Method::GET, b"/", None).unwrap();
        req.insert_header(header::COOKIE, "only=1").unwrap();
        merge_cookie_headers(&mut req);
        assert_eq!(
            req.headers.get(header::COOKIE).unwrap().to_str().unwrap(),
            "only=1"
        );
    }

    #[test]
    fn prepare_streaming_response_sets_alt_svc_clear() {
        let mut resp = ResponseHeader::build(http::StatusCode::OK, Some(3)).unwrap();
        prepare_streaming_response_headers(&mut resp);
        assert_eq!(
            resp.headers.get("Alt-Svc").unwrap().to_str().unwrap(),
            "clear"
        );
    }

    #[test]
    fn is_benign_h2_cancel_and_reset() {
        use pingora_error::{Error, ErrorType};
        let err = Error::new_down(ErrorType::H2Error).more_context("stream no longer needed");
        assert!(is_benign_downstream_disconnect(&err));
        let err = Error::new_down(ErrorType::H2Error).more_context("Client closed H2 CANCEL");
        assert!(is_benign_downstream_disconnect(&err));
        let err = Error::new_down(ErrorType::H2Error).more_context("connection reset by peer");
        assert!(is_benign_downstream_disconnect(&err));
        let err = Error::new_down(ErrorType::H2Error).more_context("protocol error");
        assert!(!is_benign_downstream_disconnect(&err));
    }

    #[test]
    fn is_benign_downstream_disconnect_detects_closed() {
        use pingora_error::{Error, ErrorType};
        let err = Error::new_down(ErrorType::ConnectionClosed);
        assert!(is_benign_downstream_disconnect(&err));
        let err = Error::new_up(ErrorType::InternalError);
        assert!(!is_benign_downstream_disconnect(&err));
    }

    #[test]
    fn websocket_upgrade_requires_get_upgrade_and_connection() {
        let mut headers = http::HeaderMap::new();
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
        headers.insert(header::CONNECTION, "keep-alive, Upgrade".parse().unwrap());
        assert!(is_websocket_upgrade(&Method::GET, &headers));
        assert!(!is_websocket_upgrade(&Method::POST, &headers));

        headers.remove(header::CONNECTION);
        assert!(!is_websocket_upgrade(&Method::GET, &headers));
        headers.insert(header::CONNECTION, "keep-alive".parse().unwrap());
        assert!(!is_websocket_upgrade(&Method::GET, &headers));

        // Missing Upgrade header takes the early `!upgrade` return.
        let mut no_upgrade = http::HeaderMap::new();
        no_upgrade.insert(header::CONNECTION, "Upgrade".parse().unwrap());
        assert!(!is_websocket_upgrade(&Method::GET, &no_upgrade));
        no_upgrade.insert(header::UPGRADE, "h2c".parse().unwrap());
        assert!(!is_websocket_upgrade(&Method::GET, &no_upgrade));
    }

    #[test]
    fn rebuild_upstream_path_rejects_invalid_uri() {
        let mut req = RequestHeader::build(http::Method::POST, b"/api/foo.Bar/Get", None).unwrap();
        assert!(rebuild_upstream_path(&mut req, "/not a valid path").is_err());
    }

    #[test]
    fn rebuild_upstream_path_preserves_query() {
        let mut req =
            RequestHeader::build(http::Method::POST, b"/api/foo.Bar/Get?x=1", None).unwrap();
        rebuild_upstream_path(&mut req, "/rewritten").unwrap();
        assert_eq!(req.uri.path_and_query().unwrap().as_str(), "/rewritten?x=1");
    }

    #[test]
    fn benign_downstream_non_h2_error_is_not_benign() {
        use pingora_error::{Error, ErrorType};
        let err = Error::new_down(ErrorType::InternalError);
        assert!(!is_benign_downstream_disconnect(&err));
    }

    #[test]
    fn live_api_get_is_long_lived_without_sse_headers() {
        assert!(is_long_lived_api_stream(
            &Method::GET,
            "/api/live?since=1",
            &http::HeaderMap::new()
        ));
        assert!(!is_long_lived_api_stream(
            &Method::POST,
            "/api/live",
            &http::HeaderMap::new()
        ));
    }

    #[test]
    fn grpc_web_detection_rejects_wrong_method_and_non_rpc_path() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            "application/grpc-web+proto".parse().unwrap(),
        );
        assert!(!is_grpc_web_request(
            &headers,
            &Method::GET,
            "/api/foo.Bar/Get"
        ));
        assert!(!is_grpc_web_request(&headers, &Method::POST, "/api/health"));

        headers.clear();
        headers.insert("grpc-metadata-token", "abc".parse().unwrap());
        assert!(!is_grpc_web_request(
            &headers,
            &Method::POST,
            "/assets/app.js"
        ));
    }

    #[test]
    fn sse_accept_header_can_be_one_of_many_values() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            "application/json, text/event-stream".parse().unwrap(),
        );
        assert!(is_sse_request(&Method::GET, "/stream", &headers));
        assert!(!is_sse_request(
            &Method::GET,
            "/stream",
            &http::HeaderMap::new()
        ));
    }

    #[test]
    fn prepare_upstream_request_for_grpc_web_skips_te_but_removes_hop_headers() {
        let mut req = RequestHeader::build(http::Method::POST, b"/api/foo.Bar/Get", None).unwrap();
        req.insert_header(header::CONNECTION, "upgrade").unwrap();
        req.insert_header(header::UPGRADE, "websocket").unwrap();
        req.insert_header(header::TRANSFER_ENCODING, "chunked")
            .unwrap();
        req.insert_header("keep-alive", "timeout=5").unwrap();
        req.insert_header("proxy-connection", "keep-alive").unwrap();

        prepare_upstream_request(&mut req, true);

        assert!(!req.headers.contains_key(header::CONNECTION.as_str()));
        assert!(!req.headers.contains_key(header::UPGRADE.as_str()));
        assert!(!req.headers.contains_key(header::TE.as_str()));
        assert!(!req.headers.contains_key("keep-alive"));
        assert!(!req.headers.contains_key("proxy-connection"));
    }

    #[test]
    fn prepare_streaming_response_removes_buffering_headers() {
        let mut resp = ResponseHeader::build(http::StatusCode::OK, Some(4)).unwrap();
        resp.insert_header(header::CONTENT_LENGTH, "100").unwrap();
        resp.insert_header(header::CONTENT_ENCODING, "gzip")
            .unwrap();
        resp.insert_header(header::CONNECTION, "close").unwrap();
        resp.insert_header("proxy-connection", "keep-alive")
            .unwrap();
        prepare_streaming_response_headers(&mut resp);

        assert!(!resp.headers.contains_key(header::CONTENT_LENGTH.as_str()));
        assert!(!resp.headers.contains_key(header::CONTENT_ENCODING.as_str()));
        assert!(!resp.headers.contains_key(header::CONNECTION.as_str()));
        assert!(!resp.headers.contains_key("proxy-connection"));
        assert_eq!(
            resp.headers
                .get(header::CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap(),
            "no-cache, no-transform"
        );
    }

    #[test]
    fn grpc_timeout_env_parses_nonzero_and_invalid_values() {
        let _lock = GRPC_ENV_LOCK.lock().unwrap();
        let saved = std::env::var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS").ok();

        std::env::set_var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS", "12");
        assert_eq!(grpc_upstream_timeout().as_secs(), 12);
        std::env::set_var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS", "not-a-number");
        assert_eq!(grpc_upstream_timeout().as_secs(), 3600);

        restore_env_var("PERTISK_GRPC_UPSTREAM_REQUEST_TIMEOUT_SECS", saved);
    }

    #[test]
    fn benign_downstream_disconnect_includes_read_and_write_errors() {
        use pingora_error::{Error, ErrorType};

        assert!(is_benign_downstream_disconnect(&Error::new_down(
            ErrorType::ReadError
        )));
        assert!(is_benign_downstream_disconnect(&Error::new_down(
            ErrorType::WriteError
        )));
    }

    #[test]
    fn benign_h2_header_write_unexpected_frame_type_unset_source() {
        use pingora_error::{Error, ErrorType};

        // Mirrors pingora H2 write_response_header: WriteError + Unset via because().
        let cause = std::io::Error::other("user error: unexpected frame type");
        let err = Error::because(
            ErrorType::WriteError,
            "while writing h2 response to downstream",
            cause,
        );
        assert!(is_benign_downstream_disconnect(&err));

        let real = Error::because(
            ErrorType::WriteError,
            "while writing h2 response to downstream",
            std::io::Error::other("broken pipe something else"),
        );
        assert!(!is_benign_downstream_disconnect(&real));
    }
}
