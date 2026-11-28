//! Shared reverse-proxy routing used by Pingora (HTTP/1, HTTP/2) and HTTP/3.

use std::net::IpAddr;

use pingora_core::Result;
use pingora_error::ErrorType::HTTPStatus;

use crate::router::{Middleware, RouteTable};

#[derive(Debug, Clone)]
pub struct MiddlewareAction {
    pub strip_prefix: Option<String>,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub forward_client_ip: bool,
    pub geoip: crate::geoip::GeoIpPolicy,
    pub security: crate::security::SecurityPolicy,
    pub edge: crate::edge::EdgePolicy,
    /// Set when the backend is `file://...`.
    pub file_root: Option<String>,
}

impl Default for MiddlewareAction {
    fn default() -> Self {
        Self {
            strip_prefix: None,
            request_headers: Vec::new(),
            response_headers: Vec::new(),
            forward_client_ip: true,
            geoip: Default::default(),
            security: Default::default(),
            edge: Default::default(),
            file_root: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForwardPlan {
    pub peer_host: String,
    pub peer_port: u16,
    pub upstream_url: String,
    pub use_tls: bool,
    pub middleware: MiddlewareAction,
}

/// Header pairs for upstream apps that need the client address.
pub fn forwarded_client_ip_header_pairs(
    client_ip: &str,
    existing_xff: Option<&str>,
) -> Vec<(&'static str, String)> {
    let xff = existing_xff
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|existing| format!("{existing}, {client_ip}"))
        .unwrap_or_else(|| client_ip.to_string());
    vec![
        ("X-Real-IP", client_ip.to_string()),
        ("X-Forwarded-For", xff),
    ]
}

fn first_hop_from_xff(xff: Option<&str>) -> Option<String> {
    let ip = xff?.split(',').next()?.trim().trim_matches('"');
    if ip.is_empty() {
        None
    } else {
        Some(ip.to_string())
    }
}

/// Resolve the best-known client IP from the downstream socket and proxy headers.
pub fn resolve_client_ip(
    socket_ip: Option<&str>,
    xff: Option<&str>,
    x_real_ip: Option<&str>,
) -> Option<String> {
    // Prefer the TCP peer when it looks like a real client. Behind kube-proxy with
    // externalTrafficPolicy=Cluster the peer is often a private SNAT address — skip it
    // so GeoIP / forwarding can use X-Real-IP / X-Forwarded-For instead.
    if let Some(ip) = socket_ip.and_then(normalize_ip_str) {
        if is_public_routable_ip(&ip) {
            return Some(ip);
        }
    }
    if let Some(ip) = x_real_ip.and_then(normalize_ip_str) {
        if is_public_routable_ip(&ip) {
            return Some(ip);
        }
    }
    if let Some(ip) = first_hop_from_xff(xff).and_then(|s| normalize_ip_str(&s)) {
        return Some(ip);
    }
    if let Some(ip) = x_real_ip.and_then(normalize_ip_str) {
        return Some(ip);
    }
    // Last resort: private socket (Cluster ET policy, no forwarded headers).
    socket_ip.and_then(normalize_ip_str)
}

/// Strip zone id / brackets and unwrap IPv4-mapped IPv6 (`::ffff:a.b.c.d` → `a.b.c.d`).
pub fn normalize_ip_str(ip: &str) -> Option<String> {
    let ip = ip.trim().trim_matches(|c| c == '[' || c == ']');
    let ip = ip.split('%').next()?.trim();
    if ip.is_empty() {
        return None;
    }
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                Some(v4.to_string())
            } else {
                Some(v6.to_string())
            }
        }
        Ok(IpAddr::V4(v4)) => Some(v4.to_string()),
        Err(_) => None,
    }
}

/// True for addresses that are not private/loopback/link-local (usable as client IP).
pub fn is_public_routable_ip(ip: &str) -> bool {
    let Some(normalized) = normalize_ip_str(ip) else {
        return false;
    };
// `normalize_ip_str` only returns parseable addresses.
    match normalized
        .parse::<IpAddr>()
        .expect("normalize_ip_str returns parseable IPs")
    {
        IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast())
        }
        IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_unspecified())
        }
    }
}

pub fn client_ip_from_http_headers(headers: &http::HeaderMap) -> Option<String> {
    for name in [
        "cf-connecting-ip",
        "true-client-ip",
        "x-client-ip",
        "x-real-ip",
        "x-forwarded-for",
    ] {
        if let Some(value) = headers.get(name).and_then(|v| v.to_str().ok()) {
            if name == "x-forwarded-for" {
                if let Some(ip) = first_hop_from_xff(Some(value)) {
                    return Some(ip);
                }
            } else if !value.trim().is_empty() {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

/// Append `X-Real-IP` / `X-Forwarded-For` to a header map (HTTP/3 upstream hops).
pub fn apply_forwarded_client_ip_headers(headers: &mut http::HeaderMap, client_ip: &str) {
    let existing = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok());
    for (name, value) in forwarded_client_ip_header_pairs(client_ip, existing) {
        if let Ok(header_value) = http::HeaderValue::from_str(&value) {
            headers.insert(name, header_value);
        }
    }
}

pub fn apply_middlewares(middlewares: &[Middleware]) -> MiddlewareAction {
    let mut action = MiddlewareAction::default();
    for mw in middlewares {
        match mw {
            Middleware::StripPrefix { prefix } => action.strip_prefix = Some(prefix.clone()),
            Middleware::RequestHeaders { headers } => {
                for (k, v) in headers {
                    action.request_headers.push((k.clone(), v.clone()));
                }
            }
            Middleware::ResponseHeaders { headers } => {
                for (k, v) in headers {
                    action.response_headers.push((k.clone(), v.clone()));
                }
            }
        }
    }
    action
}

pub fn resolve_forward(
    table: &RouteTable,
    host: &str,
    path_and_query: &str,
) -> Result<ForwardPlan> {
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    let route = table.match_route_entry(host, path).ok_or_else(|| {
        pingora_error::Error::explain(
            HTTPStatus(404),
            format!("no route for host={host} path={path}"),
        )
    })?;

    let mut middleware = apply_middlewares(&route.middlewares);
    middleware.forward_client_ip = route.forward_client_ip;
    middleware.geoip = route.geoip.clone();
    middleware.security = route.security.clone();
    middleware.edge = table.edge_for(host, &route.path);
    let upstream_path = if let Some(ref prefix) = middleware.strip_prefix {
        strip_path_prefix(path_and_query, prefix)
    } else {
        path_and_query.to_string()
    };

    if let Some(root) = route.backend.address.strip_prefix("file:") {
        middleware.file_root = Some(root.to_string());
        return Ok(ForwardPlan {
            peer_host: "127.0.0.1".into(),
            peer_port: 9,
            upstream_url: format!("file:{root}{upstream_path}"),
            use_tls: false,
            middleware,
        });
    }

    if let Some(service) = route.backend.address.strip_prefix("consul:") {
        let (peer_host, peer_port) = crate::edge::consul_pick(service).ok_or_else(|| {
            pingora_error::Error::explain(
                HTTPStatus(503),
                format!("no healthy consul endpoints for {service}"),
            )
        })?;
        let mut backend = route.backend.clone();
        backend.address = format!("{peer_host}:{peer_port}");
        backend.port = peer_port;
        let upstream_url = build_upstream_url(&backend, &upstream_path);
        return Ok(ForwardPlan {
            peer_host,
            peer_port,
            upstream_url,
            use_tls: backend.use_tls,
            middleware,
        });
    }

    if let Some(rest) = route.backend.address.strip_prefix("auto:") {
        let (peer_host, peer_port) = parse_backend_peer(rest, route.backend.port)?;
        let use_tls = crate::edge::probe_upstream_tls(&peer_host, peer_port);
        let mut backend = route.backend.clone();
        backend.address = format!("{peer_host}:{peer_port}");
        backend.port = peer_port;
        backend.use_tls = use_tls;
        let upstream_url = build_upstream_url(&backend, &upstream_path);
        return Ok(ForwardPlan {
            peer_host,
            peer_port,
            upstream_url,
            use_tls,
            middleware,
        });
    }

    let (peer_host, peer_port) = parse_backend_peer(&route.backend.address, route.backend.port)?;
    let upstream_url = build_upstream_url(&route.backend, &upstream_path);

    Ok(ForwardPlan {
        peer_host,
        peer_port,
        upstream_url,
        use_tls: route.backend.use_tls,
        middleware,
    })
}

fn strip_path_prefix(path_and_query: &str, prefix: &str) -> String {
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };

    let stripped = path.strip_prefix(prefix).unwrap_or(path);
    let new_path = if stripped.is_empty() { "/" } else { stripped };

    match query {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path.to_string(),
    }
}

pub fn build_upstream_url(backend: &crate::router::Backend, path_and_query: &str) -> String {
    let scheme = if backend.use_tls { "https" } else { "http" };
    format!("{scheme}://{}{path_and_query}", backend.address)
}

pub fn parse_backend_peer(address: &str, fallback_port: u16) -> Result<(String, u16)> {
    if let Some((host, port)) = address.rsplit_once(':') {
        let port = port.parse::<u16>().map_err(|_| {
            pingora_error::Error::explain(
                pingora_error::ErrorType::InternalError,
                format!("invalid port in backend address: {address}"),
            )
        })?;
        return Ok((host.to_string(), port));
    }

    Ok((address.to_string(), fallback_port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::{Backend, PathMatchType, Route};
    use std::collections::HashMap;

    #[test]
    fn strip_prefix_keeps_query() {
        assert_eq!(
            strip_path_prefix("/api/v1/health?x=1", "/api"),
            "/v1/health?x=1"
        );
    }

    #[test]
    fn resolve_forward_applies_strip_prefix() {
        let table = RouteTable::from_routes(HashMap::from([(
            "app.example.com".into(),
            vec![Route {
                path: "/api".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: "127.0.0.1:8080".into(),
                    port: 8080,
                    use_tls: false,
                },
                middlewares: vec![Middleware::StripPrefix {
                    prefix: "/api".into(),
                }],
                forward_client_ip: false,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));

        let plan = resolve_forward(&table, "app.example.com", "/api/health?x=1").unwrap();
        assert_eq!(plan.upstream_url, "http://127.0.0.1:8080/health?x=1");
    }

    #[test]
    fn resolve_forward_without_middleware_keeps_path() {
        let table = RouteTable::from_routes(HashMap::from([(
            "app.example.com".into(),
            vec![Route {
                path: "/api".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: "127.0.0.1:8080".into(),
                    port: 8080,
                    use_tls: false,
                },
                middlewares: vec![],
                forward_client_ip: false,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));
        let plan = resolve_forward(&table, "app.example.com", "/api/status").unwrap();
        assert_eq!(plan.upstream_url, "http://127.0.0.1:8080/api/status");
    }

    #[test]
    fn apply_middlewares_collects_headers() {
        let mut headers = HashMap::new();
        headers.insert("X-Test".into(), "1".into());
        let action = apply_middlewares(&[
            Middleware::StripPrefix {
                prefix: "/api".into(),
            },
            Middleware::RequestHeaders {
                headers: headers.clone(),
            },
            Middleware::ResponseHeaders { headers },
        ]);
        assert_eq!(action.strip_prefix.as_deref(), Some("/api"));
        assert_eq!(action.request_headers.len(), 1);
        assert_eq!(action.response_headers.len(), 1);
    }

    #[test]
    fn build_upstream_url_adds_scheme() {
        assert_eq!(
            build_upstream_url(
                &Backend {
                    address: "127.0.0.1:8080".into(),
                    port: 8080,
                    use_tls: false,
                },
                "/health",
            ),
            "http://127.0.0.1:8080/health"
        );
        assert_eq!(
            build_upstream_url(
                &Backend {
                    address: "upstream:443".into(),
                    port: 443,
                    use_tls: true,
                },
                "/v1",
            ),
            "https://upstream:443/v1"
        );
    }

    #[test]
    fn parse_backend_peer_splits_host_port() {
        assert_eq!(
            parse_backend_peer("10.0.0.1:9090", 8080).unwrap(),
            ("10.0.0.1".into(), 9090)
        );
        assert_eq!(
            parse_backend_peer("upstream.local", 8080).unwrap(),
            ("upstream.local".into(), 8080)
        );
        assert!(parse_backend_peer("bad:port", 80).is_err());
    }

    #[test]
    fn strip_prefix_empty_becomes_root() {
        assert_eq!(strip_path_prefix("/api", "/api"), "/");
        assert_eq!(strip_path_prefix("/api?x=1", "/api"), "/?x=1");
    }

    #[test]
    fn resolve_client_ip_prefers_public_socket() {
        let ip = resolve_client_ip(Some("203.0.113.9"), Some("198.51.100.1"), None);
        assert_eq!(ip.as_deref(), Some("203.0.113.9"));
    }

    #[test]
    fn resolve_client_ip_skips_private_socket_for_xff() {
        let ip = resolve_client_ip(Some("10.244.1.5"), Some("203.0.113.9, 10.0.0.1"), None);
        assert_eq!(ip.as_deref(), Some("203.0.113.9"));
    }

    #[test]
    fn resolve_client_ip_unwraps_ipv4_mapped() {
        let ip = resolve_client_ip(Some("::ffff:203.0.113.9"), None, None);
        assert_eq!(ip.as_deref(), Some("203.0.113.9"));
    }

    #[test]
    fn normalize_ip_strips_zone_id() {
        assert_eq!(
            normalize_ip_str("2405:9800::1%eth0").as_deref(),
            Some("2405:9800::1")
        );
    }

    #[test]
    fn resolve_client_ip_falls_back_to_xff() {
        let ip = resolve_client_ip(None, Some("203.0.113.9, 10.0.0.1"), None);
        assert_eq!(ip.as_deref(), Some("203.0.113.9"));
    }

    #[test]
    fn ipv4_mapped_private_is_not_public() {
        assert!(!is_public_routable_ip("::ffff:10.1.1.5"));
        assert!(is_public_routable_ip("::ffff:203.0.113.9"));
        assert!(is_public_routable_ip(
            "2405:9800:b901:194c:be24:11ff:feed:f72"
        ));
    }

    #[test]
    fn forwarded_client_ip_header_pairs_appends_existing_xff() {
        let pairs = forwarded_client_ip_header_pairs("203.0.113.5", Some("198.51.100.1"));
        assert_eq!(pairs[0], ("X-Real-IP", "203.0.113.5".to_string()));
        assert_eq!(
            pairs[1],
            ("X-Forwarded-For", "198.51.100.1, 203.0.113.5".to_string())
        );
        let fresh = forwarded_client_ip_header_pairs("203.0.113.5", None);
        assert_eq!(fresh[1].1, "203.0.113.5");
        let blank = forwarded_client_ip_header_pairs("203.0.113.5", Some("   "));
        assert_eq!(blank[1].1, "203.0.113.5");
    }

    #[test]
    fn resolve_forward_https_upstream() {
        let table = RouteTable::from_routes(HashMap::from([(
            "proxmox.example.com".into(),
            vec![Route {
                path: "/".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: "10.1.1.65:8006".into(),
                    port: 8006,
                    use_tls: true,
                },
                middlewares: vec![],
                forward_client_ip: false,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));
        let plan = resolve_forward(&table, "proxmox.example.com", "/").unwrap();
        assert_eq!(plan.upstream_url, "https://10.1.1.65:8006/");
        assert!(plan.use_tls);
    }

    #[test]
    fn resolve_forward_forwards_client_ip_flag() {
        let table = RouteTable::from_routes(HashMap::from([(
            "git.example.com".into(),
            vec![Route {
                path: "/".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: "127.0.0.1:8080".into(),
                    port: 8080,
                    use_tls: false,
                },
                middlewares: vec![],
                forward_client_ip: true,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));
        let plan = resolve_forward(&table, "git.example.com", "/").unwrap();
        assert!(plan.middleware.forward_client_ip);
    }

    #[test]
    fn resolve_forward_missing_route_errors() {
        let table = RouteTable::default();
        assert!(resolve_forward(&table, "missing.example", "/").is_err());
    }

    #[test]
    fn first_hop_from_xff_ignores_empty_values() {
        assert_eq!(first_hop_from_xff(Some("   ")), None);
        assert_eq!(
            first_hop_from_xff(Some("\"203.0.113.7\", 10.0.0.1")).as_deref(),
            Some("203.0.113.7")
        );
        assert_eq!(first_hop_from_xff(None), None);
    }

    #[test]
    fn resolve_client_ip_uses_real_ip_paths_and_private_socket_fallback() {
        assert_eq!(
            resolve_client_ip(Some("10.0.0.2"), None, Some("198.51.100.9")).as_deref(),
            Some("198.51.100.9")
        );
        assert_eq!(
            resolve_client_ip(Some("10.0.0.2"), None, Some("172.16.0.9")).as_deref(),
            Some("172.16.0.9")
        );
        assert_eq!(
            resolve_client_ip(Some("10.0.0.2"), Some("   "), None).as_deref(),
            Some("10.0.0.2")
        );
    }

    #[test]
    fn normalize_ip_rejects_empty_invalid_and_keeps_ipv6() {
        assert_eq!(normalize_ip_str(" \t "), None);
        assert_eq!(normalize_ip_str("not an ip"), None);
        assert_eq!(
            normalize_ip_str("[2001:db8::1]").as_deref(),
            Some("2001:db8::1")
        );
    }

    #[test]
    fn public_routable_rejects_invalid_and_loopbacks() {
        assert!(!is_public_routable_ip("not an ip"));
        assert!(!is_public_routable_ip("127.0.0.1"));
        assert!(!is_public_routable_ip("::1"));
        assert!(!is_public_routable_ip("fe80::1"));
        assert!(!is_public_routable_ip("0.0.0.0"));
    }

    #[test]
    fn client_ip_from_http_headers_checks_precedence_and_xff() {
        for name in [
            "cf-connecting-ip",
            "true-client-ip",
            "x-client-ip",
            "x-real-ip",
        ] {
            let mut headers = http::HeaderMap::new();
            headers.insert(name, " 198.51.100.10 ".parse().unwrap());
            assert_eq!(
                client_ip_from_http_headers(&headers).as_deref(),
                Some("198.51.100.10")
            );
        }

        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "198.51.100.20, 10.0.0.1".parse().unwrap(),
        );
        assert_eq!(
            client_ip_from_http_headers(&headers).as_deref(),
            Some("198.51.100.20")
        );

        headers.insert("cf-connecting-ip", "   ".parse().unwrap());
        assert_eq!(
            client_ip_from_http_headers(&headers).as_deref(),
            Some("198.51.100.20")
        );

        assert_eq!(client_ip_from_http_headers(&http::HeaderMap::new()), None);

        let mut empty_xff = http::HeaderMap::new();
        empty_xff.insert("x-forwarded-for", "   ".parse().unwrap());
        assert_eq!(client_ip_from_http_headers(&empty_xff), None);
    }

    #[test]
    fn apply_forwarded_client_ip_headers_mutates_header_map() {
        let mut headers = http::HeaderMap::new();
        headers.insert("x-forwarded-for", "198.51.100.1".parse().unwrap());
        apply_forwarded_client_ip_headers(&mut headers, "203.0.113.5");
        assert_eq!(headers.get("x-real-ip").unwrap(), "203.0.113.5");
        assert_eq!(
            headers.get("x-forwarded-for").unwrap(),
            "198.51.100.1, 203.0.113.5"
        );
    }

    #[test]
    fn resolve_forward_file_backend_sets_file_root() {
        let table = RouteTable::from_routes(HashMap::from([(
            "static.example.com".into(),
            vec![Route {
                path: "/assets".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: "file:/srv/www".into(),
                    port: 0,
                    use_tls: false,
                },
                middlewares: vec![Middleware::StripPrefix {
                    prefix: "/assets".into(),
                }],
                forward_client_ip: false,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));

        let plan = resolve_forward(&table, "static.example.com", "/assets/app.css?v=1").unwrap();
        assert_eq!(plan.peer_host, "127.0.0.1");
        assert_eq!(plan.peer_port, 9);
        assert_eq!(plan.upstream_url, "file:/srv/www/app.css?v=1");
        assert_eq!(plan.middleware.file_root.as_deref(), Some("/srv/www"));
    }

    #[test]
    fn resolve_forward_consul_missing_endpoint_is_503() {
        let service = "forward-missing-test";
        crate::edge::consul_set(service, vec![]);
        let table = RouteTable::from_routes(HashMap::from([(
            "svc.example.com".into(),
            vec![Route {
                path: "/".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: format!("consul:{service}"),
                    port: 0,
                    use_tls: false,
                },
                middlewares: vec![],
                forward_client_ip: false,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));

        assert!(resolve_forward(&table, "svc.example.com", "/").is_err());
    }

    #[test]
    fn resolve_forward_consul_success_uses_seeded_endpoint() {
        let service = "forward-success-test";
        crate::edge::consul_set(service, vec![("10.0.0.9".into(), 8088)]);
        let table = RouteTable::from_routes(HashMap::from([(
            "svc.example.com".into(),
            vec![Route {
                path: "/".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: format!("consul:{service}"),
                    port: 0,
                    use_tls: false,
                },
                middlewares: vec![],
                forward_client_ip: false,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));

        let plan = resolve_forward(&table, "svc.example.com", "/health").unwrap();
        assert_eq!(plan.peer_host, "10.0.0.9");
        assert_eq!(plan.peer_port, 8088);
        assert_eq!(plan.upstream_url, "http://10.0.0.9:8088/health");
    }

    #[test]
    fn resolve_forward_auto_backend_probes_tls_branch() {
        let table = RouteTable::from_routes(HashMap::from([(
            "auto.example.com".into(),
            vec![Route {
                path: "/".into(),
                path_type: PathMatchType::Prefix,
                backend: Backend {
                    address: "auto:127.0.0.1:1".into(),
                    port: 1,
                    use_tls: false,
                },
                middlewares: vec![],
                forward_client_ip: false,
                geoip: Default::default(),
                security: Default::default(),
            }],
        )]));

        let plan = resolve_forward(&table, "auto.example.com", "/probe").unwrap();
        assert_eq!(plan.peer_host, "127.0.0.1");
        assert_eq!(plan.peer_port, 1);
        assert!(!plan.use_tls);
        assert_eq!(plan.upstream_url, "http://127.0.0.1:1/probe");
    }
}
