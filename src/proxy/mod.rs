pub mod apply;
pub mod forward;
pub mod grpc;
pub mod registry;
pub mod routes;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use pingora_core::listeners::ALPN;
use pingora_core::upstreams::peer::HttpPeer;
use pingora_core::Result;
use pingora_error::{Error, ErrorSource, ErrorType};
use pingora_http::{RequestHeader, ResponseHeader};
use pingora_proxy::{FailToProxy, ProxyHttp, Session};

use crate::deny;
use crate::health;
use crate::log::{ProxyLog, ProxyLogEntry};
use crate::metrics::ProxyMetrics;
use crate::proxy::forward::resolve_forward;
use crate::router::Router;
use crate::tls::CertStore;

#[derive(Default)]
pub struct RequestCtx {
    pub strip_prefix: Option<String>,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub forward_client_ip: bool,
    pub geoip: crate::geoip::GeoIpPolicy,
    pub security: crate::security::SecurityPolicy,
    pub edge: crate::edge::EdgePolicy,
    pub file_root: Option<String>,
    pub is_grpc: bool,
    pub is_grpc_web: bool,
    pub is_long_lived_stream: bool,
    pub is_websocket: bool,
    pub is_registry: bool,
    pub cache_body: Vec<u8>,
    pub cache_status: u16,
    pub cache_collect: bool,
    pub cache_key: Option<String>,
    pub cache_type: String,
    pub rate_client: Option<String>,
    pub rate_host: Option<String>,
    pub log_started: Option<Instant>,
    pub log_upstream: Option<String>,
    pub metrics_counted: bool,
    /// Local health/readiness probe — skip access-log warehouse (matches H3 probe path).
    pub is_health_probe: bool,
}

impl From<crate::proxy::forward::MiddlewareAction> for RequestCtx {
    fn from(mw: crate::proxy::forward::MiddlewareAction) -> Self {
        Self {
            strip_prefix: mw.strip_prefix,
            request_headers: mw.request_headers,
            response_headers: mw.response_headers,
            forward_client_ip: mw.forward_client_ip,
            geoip: mw.geoip,
            security: mw.security,
            edge: mw.edge,
            file_root: mw.file_root,
            is_grpc: false,
            is_grpc_web: false,
            is_long_lived_stream: false,
            is_websocket: false,
            is_registry: false,
            cache_body: Vec::new(),
            cache_status: 0,
            cache_collect: false,
            cache_key: None,
            cache_type: String::new(),
            rate_client: None,
            rate_host: None,
            log_started: None,
            log_upstream: None,
            metrics_counted: false,
            is_health_probe: false,
        }
    }
}

pub struct Gateway {
    router: Arc<Router>,
    cert_store: Arc<CertStore>,
    auto_https: bool,
    https_port: u16,
    enable_h3: bool,
    h3_port: u16,
    http01_store: Option<Arc<crate::tls::Http01ChallengeStore>>,
    log: Arc<ProxyLog>,
    proxy_log_enabled: Arc<AtomicBool>,
    access_log: crate::access_log::AccessLogSink,
    metrics: ProxyMetrics,
}

impl Gateway {
    pub fn new(
        router: Arc<Router>,
        cert_store: Arc<CertStore>,
        auto_https: bool,
        https_port: u16,
        enable_h3: bool,
        h3_port: u16,
        http01_store: Option<Arc<crate::tls::Http01ChallengeStore>>,
        log: Arc<ProxyLog>,
        proxy_log_enabled: Arc<AtomicBool>,
        access_log: crate::access_log::AccessLogSink,
        metrics: ProxyMetrics,
    ) -> Self {
        Self {
            router,
            cert_store,
            auto_https,
            https_port,
            enable_h3,
            h3_port,
            http01_store,
            log,
            proxy_log_enabled,
            access_log,
            metrics,
        }
    }

    fn record_request_metrics(
        &self,
        session: &Session,
        ctx: &RequestCtx,
        host: &str,
        upstream_error: bool,
    ) {
        // Count probe paths (/api/health, /healthz, …) too — k6 benchmarks hit them.
        if host.is_empty() {
            return;
        }

        let tls = is_downstream_tls(session);
        let h2 = session.as_downstream().is_http2();
        if tls {
            self.metrics.inc_https_requests();
            if h2 {
                self.metrics.inc_h2_requests();
                self.metrics
                    .inc_site_protocol_requests(host, http::Version::HTTP_2);
            }
        } else {
            self.metrics.inc_http_requests();
        }

        // Health probes use fixed response sizes; skip header scans.
        if ctx.is_health_probe {
            if h2 {
                // GET /api/health → 15-byte JSON body (HEAD sends 0).
                let req = session.req_header();
                if req.method == http::Method::GET {
                    self.metrics.add_bytes_sent(15);
                }
            }
            return;
        }

        if ctx.is_grpc {
            self.metrics.inc_grpc_requests();
        }

        if upstream_error {
            self.metrics.inc_upstream_errors();
        }

        if let Some(len) = session
            .req_header()
            .headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.metrics.add_bytes_received(len);
        }

        if let Some(len) = session
            .response_written()
            .and_then(|r| r.headers.get("content-length"))
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.metrics.add_bytes_sent(len);
        }
    }
}

fn request_host(req: &RequestHeader) -> String {
    if let Some(host) = req.headers.get("host").and_then(|v| v.to_str().ok()) {
        let host = host.trim();
        if !host.is_empty() {
            return host.split(':').next().unwrap_or(host).to_string();
        }
    }

    if let Some(authority) = req.uri.authority() {
        return authority.host().to_string();
    }

    String::new()
}

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = RequestCtx;

    fn new_ctx(&self) -> Self::CTX {
        RequestCtx::default()
    }

    async fn early_request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<()> {
        // Health probes never need gRPC/WebSocket/registry classification or active-
        // connection accounting — keep this path as light as the H3 inline probe.
        let req = session.req_header();
        if health::is_health_probe(&req.method, req.uri.path()) {
            ctx.is_health_probe = true;
            ctx.metrics_counted = true;
            return Ok(());
        }

        ctx.metrics_counted = true;
        self.metrics.inc_active_connections();
        ctx.log_started = Some(Instant::now());
        let host = request_host(req);
        let (is_grpc, is_grpc_web) =
            grpc::classify_grpc_request(&req.headers, &req.method, req.uri.path(), &host);
        ctx.is_long_lived_stream =
            grpc::is_long_lived_api_stream(&req.method, req.uri.path(), &req.headers);
        ctx.is_websocket = grpc::is_websocket_upgrade(&req.method, &req.headers);
        if ctx.is_websocket {
            ctx.is_long_lived_stream = true;
        }
        ctx.is_registry = registry::is_oci_registry_path(req.uri.path());
        if ctx.is_long_lived_stream {
            grpc::prepare_long_lived_downstream_session(session);
        }
        if ctx.is_registry {
            registry::prepare_registry_downstream_session(session);
        }
        if is_grpc {
            ctx.is_grpc = true;
            ctx.is_grpc_web = is_grpc_web;
        }
        Ok(())
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        if ctx.is_health_probe {
            match health::try_respond_health(session).await {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(e) if grpc::is_benign_downstream_disconnect(&e) => return Ok(true),
                Err(e) => return Err(e),
            }
        }

        let path = session.req_header().uri.path().to_string();
        let protocol = downstream_protocol_label(session);

        if let Some(store) = &self.http01_store {
            if let Some(token) = path.strip_prefix("/.well-known/acme-challenge/") {
                let token = token.trim_end_matches('/');
                if !token.is_empty() {
                    if let Some(body) = store.get(token) {
                        let mut resp = ResponseHeader::build(http::StatusCode::OK, Some(2))?;
                        resp.insert_header("Content-Type", "text/plain")?;
                        resp.insert_header("X-App-Name", crate::app_name())?;
                        session.write_response_header(Box::new(resp), false).await?;
                        session
                            .write_response_body(Some(bytes::Bytes::from(body)), true)
                            .await?;
                        return Ok(true);
                    }
                }
            }
        }

        {
            let installer_host = request_host(session.req_header());
            if crate::deny::is_installer_host(&installer_host) {
                crate::deny::respond_installer(session, &format!("pertisk-proxy/{protocol}"))
                    .await?;
                return Ok(true);
            }
        }

        if self.auto_https && is_plain_http(session) {
            let req = session.req_header();
            let host = request_host(req);
            let host = if host.is_empty() {
                "localhost"
            } else {
                host.as_str()
            };

            if deny::enabled()
                && !host.is_empty()
                && host != "localhost"
                && !self.router.snapshot().has_host(host)
            {
                deny::respond_pingora(session, false, &format!("pertisk-proxy/{protocol}")).await?;
                return Ok(true);
            }

            if !self.cert_store.has_cert_for_host(host) {
                return Ok(false);
            }

            let port_suffix = if self.https_port == 443 {
                String::new()
            } else {
                format!(":{}", self.https_port)
            };
            let path_q = req
                .uri
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or(&path);
            let target = format!("https://{host}{port_suffix}{path_q}");

            let mut resp = ResponseHeader::build(http::StatusCode::PERMANENT_REDIRECT, Some(3))?;
            resp.insert_header("Location", target)?;
            resp.insert_header("Content-Length", "0")?;
            resp.insert_header("X-App-Name", crate::app_name())?;
            session.write_response_header(Box::new(resp), true).await?;
            return Ok(true);
        }

        let host = request_host(session.req_header());

        if deny::enabled() && !host.is_empty() && !self.router.snapshot().has_host(&host) {
            deny::respond_pingora(
                session,
                is_downstream_tls(session),
                &format!("pertisk-proxy/{protocol}"),
            )
            .await?;
            return Ok(true);
        }

        let path_q = session
            .req_header()
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or(&path)
            .to_string();

        if let Ok(plan) = resolve_forward(self.router.snapshot().as_ref(), &host, &path_q) {
            let is_grpc = ctx.is_grpc;
            let is_grpc_web = ctx.is_grpc_web;
            let is_long_lived_stream = ctx.is_long_lived_stream;
            let is_websocket = ctx.is_websocket;
            let is_registry = ctx.is_registry;
            *ctx = plan.middleware.into();
            ctx.is_grpc = is_grpc;
            ctx.is_grpc_web = is_grpc_web;
            ctx.is_long_lived_stream = is_long_lived_stream;
            ctx.is_websocket = is_websocket;
            ctx.is_registry = is_registry;
        }

        let client_ip = session_client_ip(session);
        let host_for_edge = request_host(session.req_header());
        if ctx.edge.x4xx_limit_rps > 0
            && crate::edge::x4xx_blocked(
                client_ip.as_deref().unwrap_or("-"),
                &host_for_edge,
                ctx.edge.x4xx_limit_rps,
            )
        {
            deny::respond_html(
                session,
                &format!("pertisk-proxy/{protocol}"),
                http::StatusCode::TOO_MANY_REQUESTS,
                "text/plain",
                "too many errors",
                &[("Retry-After", "1".into())],
            )
            .await?;
            return Ok(true);
        }
        if ctx.edge.rate_limit_rps > 0
            && crate::edge::rate_limited(
                &format!(
                    "rps|{}|{host_for_edge}",
                    client_ip.as_deref().unwrap_or("-")
                ),
                ctx.edge.rate_limit_rps,
            )
        {
            deny::respond_html(
                session,
                &format!("pertisk-proxy/{protocol}"),
                http::StatusCode::TOO_MANY_REQUESTS,
                "text/plain",
                "too many requests",
                &[("Retry-After", "1".into())],
            )
            .await?;
            return Ok(true);
        }
        ctx.rate_client = client_ip.clone();
        ctx.rate_host = Some(host_for_edge.clone());

        if let Some(auth) = ctx.edge.auth.clone() {
            let query = session.req_header().uri.query().unwrap_or("");
            let ok = match &auth {
                crate::edge::RouteAuth::Forward { url } => {
                    crate::edge::forward_auth_ok(
                        url,
                        &host_for_edge,
                        &path,
                        &session.req_header().headers,
                    )
                    .await
                }
                other => crate::edge::auth_header_ok(other, &session.req_header().headers, query),
            };
            if !ok {
                let mut extra = vec![("X-Pertisk-Block", "auth".into())];
                if matches!(auth, crate::edge::RouteAuth::Basic { .. }) {
                    extra.push(("WWW-Authenticate", "Basic realm=\"pertisk\"".into()));
                }
                deny::respond_html(
                    session,
                    &format!("pertisk-proxy/{protocol}"),
                    http::StatusCode::UNAUTHORIZED,
                    "text/plain",
                    "unauthorized",
                    &extra,
                )
                .await?;
                return Ok(true);
            }
        }

        if let Some(root) = ctx.file_root.clone() {
            let req_path = session.req_header().uri.path();
            let server = format!("pertisk-proxy/{protocol}");
            match crate::edge::safe_file(&root, req_path)
                .and_then(|p| std::fs::read(&p).ok().map(|body| (p, body)))
            {
                Some((file_path, body)) => {
                    let mime = crate::edge::guess_mime(&file_path);
                    let mut resp = ResponseHeader::build(http::StatusCode::OK, Some(4))?;
                    resp.insert_header("Content-Type", mime)?;
                    resp.insert_header("Content-Length", body.len().to_string())?;
                    resp.insert_header("Server", &server)?;
                    resp.insert_header("X-App-Name", crate::app_name())?;
                    session.write_response_header(Box::new(resp), false).await?;
                    session
                        .write_response_body(Some(bytes::Bytes::from(body)), true)
                        .await?;
                }
                None => {
                    deny::respond_html(
                        session,
                        &server,
                        http::StatusCode::NOT_FOUND,
                        "text/plain",
                        "not found",
                        &[],
                    )
                    .await?;
                }
            }
            return Ok(true);
        }

        let globals = self.router.snapshot().globals().clone();
        if !ctx.is_grpc
            && !ctx.is_websocket
            && !ctx.is_long_lived_stream
            && session.req_header().method.as_str() == "GET"
            && ctx.edge.auth.is_none()
            && crate::edge::cache_enabled(&globals, &ctx.edge)
        {
            let key = format!(
                "GET {host_for_edge}{}",
                session
                    .req_header()
                    .uri
                    .path_and_query()
                    .map(|pq| pq.as_str())
                    .unwrap_or(session.req_header().uri.path())
            );
            if let Some(hit) = crate::edge::cache_get(&key) {
                let mut resp = ResponseHeader::build(
                    http::StatusCode::from_u16(hit.status).unwrap_or(http::StatusCode::OK),
                    Some(hit.headers.len() + 2),
                )?;
                for (name, value) in &hit.headers {
                    resp.insert_header(name.clone(), value.as_str()).ok();
                }
                resp.insert_header("X-Cache", "HIT")?;
                resp.insert_header("X-App-Name", crate::app_name())?;
                session.write_response_header(Box::new(resp), false).await?;
                session.write_response_body(Some(hit.body), true).await?;
                return Ok(true);
            }
            ctx.cache_collect = true;
            ctx.cache_key = Some(key);
        }

        if ctx.geoip.is_active() {
            let client_ip = session_client_ip(session);
            match crate::geoip::evaluate_ip(&ctx.geoip, client_ip.as_deref()) {
                crate::geoip::Decision::Allow => {}
                decision => {
                    let reason = match decision {
                        crate::geoip::Decision::BlockCountry => "geoip-country",
                        crate::geoip::Decision::BlockAsn => "geoip-asn",
                        crate::geoip::Decision::Allow => unreachable!(),
                    };
                    self.metrics.inc_geoip_blocked();
                    tracing::warn!(
                        host = %host,
                        client_ip = client_ip.as_deref().unwrap_or("-"),
                        reason,
                        "GeoIP blocked request"
                    );
                    self.log.push_sync(ProxyLogEntry::error_with_context(
                        &host,
                        session.req_header().uri.path(),
                        client_ip.as_deref().unwrap_or("-"),
                        format!("GeoIP blocked ({reason})"),
                    ));
                    deny::respond_forbidden(session, &format!("pertisk-proxy/{protocol}"), reason)
                        .await?;
                    return Ok(true);
                }
            }
        }

        let server = format!("pertisk-proxy/{protocol}");
        let req_header = session.req_header();
        let method_str = req_header.method.as_str();
        let path_only = req_header.uri.path();
        let query = req_header.uri.query().unwrap_or("");
        let client_ip = session_client_ip(session);
        let ua = header_str(req_header, "user-agent");
        let accept = header_str(req_header, "accept");
        let accept_lang = header_str(req_header, "accept-language");
        let cookie = header_str(req_header, "cookie");

        // Captcha endpoints (host-agnostic once a site policy enables captcha).
        if crate::security::is_captcha_path(path_only) {
            let ttl = if ctx.security.captcha.enabled {
                ctx.security.captcha.cookie_ttl_secs
            } else {
                86_400
            };
            if path_only == crate::security::CAPTCHA_VERIFY_PATH {
                let token = query_param(query, "token");
                let answer = query_param(query, "answer");
                let next = query_param(query, "next");
                match crate::security::verify_and_pass_cookie(
                    token.as_deref(),
                    answer.as_deref(),
                    next.as_deref(),
                    client_ip.as_deref(),
                    ttl,
                ) {
                    Ok((set_cookie, location)) => {
                        self.metrics.inc_captcha_passed();
                        deny::respond_redirect(session, &server, &location, Some(&set_cookie))
                            .await?;
                    }
                    Err(_) => {
                        self.metrics.inc_captcha_failed();
                        let (body, ctype) = crate::security::challenge_page(
                            next.as_deref().unwrap_or("/"),
                            "retry",
                        );
                        deny::respond_html(
                            session,
                            &server,
                            http::StatusCode::FORBIDDEN,
                            ctype,
                            &body,
                            &[("X-Pertisk-Block", "captcha-failed".into())],
                        )
                        .await?;
                    }
                }
                return Ok(true);
            }
            let next = query_param(query, "next").unwrap_or_else(|| "/".into());
            let (body, ctype) = crate::security::challenge_page(&next, "check");
            deny::respond_html(session, &server, http::StatusCode::OK, ctype, &body, &[]).await?;
            return Ok(true);
        }

        if ctx.security.is_active() {
            let view = crate::security::RequestView {
                method: method_str,
                path: path_only,
                query,
                user_agent: ua.as_deref(),
                accept: accept.as_deref(),
                accept_language: accept_lang.as_deref(),
                cookie: cookie.as_deref(),
                client_ip: client_ip.as_deref(),
            };
            let decision = crate::security::evaluate(&ctx.security, &view);
            match decision.action {
                crate::security::SecurityAction::Allow => {}
                crate::security::SecurityAction::Log => {
                    self.metrics.inc_waf_logged();
                    tracing::info!(
                        host = %host,
                        reason = decision.reason,
                        detail = %decision.detail,
                        "WAF log match"
                    );
                }
                crate::security::SecurityAction::Challenge => {
                    if decision.reason.starts_with("bot") {
                        self.metrics.inc_bot_challenged();
                    }
                    let next = if query.is_empty() {
                        path_only.to_string()
                    } else {
                        format!("{path_only}?{query}")
                    };
                    let (body, ctype) = crate::security::challenge_page(&next, decision.reason);
                    deny::respond_html(
                        session,
                        &server,
                        http::StatusCode::FORBIDDEN,
                        ctype,
                        &body,
                        &[("X-Pertisk-Block", decision.reason.to_string())],
                    )
                    .await?;
                    return Ok(true);
                }
                crate::security::SecurityAction::Block => {
                    if decision.reason.starts_with("waf") {
                        self.metrics.inc_waf_blocked();
                    } else if decision.reason.starts_with("bot") {
                        self.metrics.inc_bot_blocked();
                    }
                    deny::respond_forbidden(session, &server, decision.reason).await?;
                    return Ok(true);
                }
            }
        }

        if ctx.is_grpc {
            let req = session.req_header();
            if let Err(msg) = grpc::validate_downstream(req, session, ctx.is_grpc_web) {
                tracing::warn!(host = %host, path = %path_q, error = msg, "invalid gRPC request");
                grpc::respond_error(session, 2, msg, ctx.is_grpc_web).await?;
                return Ok(true);
            }
            tracing::debug!(host = %host, path = %path_q, grpc_web = ctx.is_grpc_web, "gRPC request");
        }

        Ok(false)
    }

    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        let req = session.req_header();
        let host = request_host(req);
        let path_q = req
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or(req.uri.path());

        let plan = resolve_forward(self.router.snapshot().as_ref(), &host, path_q)?;

        if ctx.strip_prefix.is_none()
            && ctx.request_headers.is_empty()
            && ctx.response_headers.is_empty()
        {
            let is_grpc = ctx.is_grpc;
            let is_grpc_web = ctx.is_grpc_web;
            let is_long_lived_stream = ctx.is_long_lived_stream;
            let is_websocket = ctx.is_websocket;
            let is_registry = ctx.is_registry;
            *ctx = plan.middleware.into();
            ctx.is_grpc = is_grpc;
            ctx.is_grpc_web = is_grpc_web;
            ctx.is_long_lived_stream = is_long_lived_stream;
            ctx.is_websocket = is_websocket;
            ctx.is_registry = is_registry;
        }

        let addr = resolve_upstream(&plan.peer_host, plan.peer_port).await?;
        let peer = Box::new(configure_upstream_peer(addr, plan.peer_port, &host, plan.use_tls, ctx));
        ctx.log_upstream = Some(format!("{}:{}", plan.peer_host, plan.peer_port));
        Ok(peer)
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        let host = request_host(session.req_header());
        if !host.is_empty() {
            upstream_request.insert_header("Host", host.as_str()).ok();
        }

        if !ctx.is_registry && is_downstream_tls(session) {
            upstream_request
                .insert_header("X-Forwarded-Proto", "https")
                .ok();
            upstream_request
                .insert_header("X-Forwarded-Host", host.as_str())
                .ok();
        }

        if !ctx.is_registry {
            if let Some(ip) = session_client_ip(session) {
                inject_forwarded_client_ip(upstream_request, &ip);
            } else {
                tracing::debug!(
                    host = %host,
                    path = %upstream_request.uri.path(),
                    "no client IP for upstream forwarding"
                );
            }
        }

        if let Some(prefix) = &ctx.strip_prefix {
            let skip_strip = ctx.is_grpc_web;
            if !skip_strip {
                let path = upstream_request.uri.path();
                if let Some(stripped) = path.strip_prefix(prefix) {
                    let new_path = if stripped.is_empty() { "/" } else { stripped };
                    let mut parts = upstream_request.uri.clone().into_parts();
                    parts.path_and_query = Some(new_path.parse().map_err(|_| {
                        pingora_error::Error::explain(
                            pingora_error::ErrorType::InternalError,
                            "invalid stripped path",
                        )
                    })?);
                    upstream_request.set_uri(http::Uri::from_parts(parts).map_err(|_| {
                        pingora_error::Error::explain(
                            pingora_error::ErrorType::InternalError,
                            "failed to rebuild uri",
                        )
                    })?);
                }
            }
        }

        for (name, value) in ctx.request_headers.clone() {
            upstream_request.insert_header(name, value).ok();
        }

        grpc::merge_cookie_headers(upstream_request);

        if registry::is_oci_registry_path(upstream_request.uri.path()) {
            registry::normalize_registry_token_request(upstream_request);
            let method = upstream_request.method.clone();
            let path = upstream_request.uri.path().to_string();
            let client_ip = session
                .client_addr()
                .and_then(|a| a.as_inet().map(|addr| addr.ip().to_string()));
            let tls = is_downstream_tls(session);
            registry::prepare_registry_upstream_request(
                upstream_request,
                &method,
                &path,
                &host,
                client_ip.as_deref(),
                tls,
            );
        }

        if ctx.is_grpc || ctx.is_long_lived_stream {
            grpc::prepare_upstream_streaming_request(upstream_request);
        }

        if ctx.is_grpc {
            if !ctx.is_grpc_web {
                grpc::rewrite_upstream_grpc_path(upstream_request)?;
            }
            grpc::prepare_upstream_request(upstream_request, ctx.is_grpc_web);
        }

        Ok(())
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        let path = session.req_header().uri.path();
        let sse_response = upstream_response
            .headers
            .get(http::header::CONTENT_TYPE.as_str())
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/event-stream"));
        if sse_response {
            ctx.is_long_lived_stream = true;
        }
        let streaming =
            ctx.is_long_lived_stream || (ctx.is_grpc && grpc::is_grpc_server_streaming(path));
        if ctx.is_websocket || upstream_response.status.as_u16() == 101 {
            // Preserve Connection/Upgrade for WebSocket handshakes.
        } else if streaming && upstream_response.status.is_success() {
            grpc::prepare_streaming_response_headers(upstream_response);
        } else if ctx.is_grpc || ctx.is_long_lived_stream || session.as_downstream().is_http2() {
            grpc::strip_hop_by_hop_response_headers(upstream_response);
        }
        ctx.cache_status = upstream_response.status.as_u16();
        if ctx.cache_collect {
            let cacheable = (200..300).contains(&ctx.cache_status)
                && upstream_response
                    .headers
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| {
                        let v = v.to_ascii_lowercase();
                        !v.contains("no-store") && !v.contains("private")
                    })
                    .unwrap_or(true);
            ctx.cache_collect = cacheable;
            if cacheable {
                ctx.cache_type = upstream_response
                    .headers
                    .get(http::header::CONTENT_TYPE.as_str())
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("application/octet-stream")
                    .to_string();
            }
        }
        if (400..500).contains(&ctx.cache_status) {
            if let (Some(ip), Some(host)) = (ctx.rate_client.as_deref(), ctx.rate_host.as_deref()) {
                crate::edge::note_4xx(ip, host);
            }
        }
        Ok(())
    }

    async fn upstream_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        let host = request_host(session.req_header());
        let protocol = downstream_protocol_label(session);
        upstream_response
            .insert_header("Server", format!("pertisk-proxy/{protocol}"))
            .ok();
        upstream_response
            .insert_header("X-App-Name", crate::app_name())
            .ok();

        let path = session.req_header().uri.path();
        let sse_response = upstream_response
            .headers
            .get(http::header::CONTENT_TYPE.as_str())
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/event-stream"));
        if sse_response {
            ctx.is_long_lived_stream = true;
        }
        if registry::is_oci_registry_path(path) {
            registry::prepare_registry_response_headers(
                upstream_response,
                is_downstream_tls(session),
            );
        } else if let Some(alt_svc) = alt_svc_header_value(self.enable_h3, self.h3_port, &host, ctx)
        {
            upstream_response
                .insert_header("Alt-Svc", alt_svc.as_str())
                .ok();
        } else if is_downstream_tls(session) {
            upstream_response.insert_header("Alt-Svc", "clear").ok();
        }

        for (name, value) in ctx.response_headers.clone() {
            upstream_response.insert_header(name, value).ok();
        }

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> Result<Option<std::time::Duration>> {
        if ctx.cache_collect {
            if let Some(chunk) = body {
                if ctx.cache_body.len() + chunk.len() <= 1024 * 1024 {
                    ctx.cache_body.extend_from_slice(chunk);
                } else {
                    ctx.cache_collect = false;
                    ctx.cache_body.clear();
                }
            }
            if end_of_stream && ctx.cache_collect {
                if let Some(key) = ctx.cache_key.clone() {
                    let globals = self.router.snapshot().globals().clone();
                    let ttl = std::time::Duration::from_secs(globals.cache_ttl_secs.max(1));
                    let max_bytes = (globals.cache_size_mb as usize).saturating_mul(1024 * 1024);
                    crate::edge::cache_put(
                        key,
                        crate::edge::CachedResponse {
                            status: ctx.cache_status,
                            headers: vec![
                                ("content-type".into(), ctx.cache_type.clone()),
                                ("content-length".into(), ctx.cache_body.len().to_string()),
                            ],
                            body: bytes::Bytes::from(std::mem::take(&mut ctx.cache_body)),
                        },
                        ttl,
                        max_bytes,
                    );
                }
            }
        }
        Ok(None)
    }

    fn suppress_error_log(&self, session: &Session, ctx: &Self::CTX, error: &Error) -> bool {
        // Browser/admin SPA cancels are normal after restart or tab navigation.
        if !grpc::is_benign_downstream_disconnect(error) {
            return false;
        }
        tracing::debug!(
            path = session.req_header().uri.path(),
            grpc = ctx.is_grpc,
            "client closed downstream stream"
        );
        true
    }

    async fn logging(&self, session: &mut Session, e: Option<&Error>, ctx: &mut Self::CTX) {
        let host = request_host(session.req_header());
        let upstream_error = e.is_some_and(|err| *err.esource() == ErrorSource::Upstream);
        self.record_request_metrics(session, ctx, &host, upstream_error);
        if ctx.metrics_counted {
            // Health probes skip active-connection accounting in early_request_filter.
            if !ctx.is_health_probe {
                self.metrics.dec_active_connections();
            }
            ctx.metrics_counted = false;
        }

        // Match H3: probes count in metrics but do not flood the access-log warehouse.
        if ctx.is_health_probe && e.is_none() {
            return;
        }

        let sink_on = self.access_log.enabled();
        let ui_on = self.proxy_log_enabled.load(Ordering::Relaxed);
        if !sink_on && !ui_on {
            return;
        }

        let req = session.req_header();
        if host.is_empty() {
            return;
        }
        let path = req
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or(req.uri.path())
            .to_string();
        let method = req.method.as_str().to_string();
        let protocol = protocol_short(downstream_protocol_label(session));
        let upstream = ctx.log_upstream.clone().unwrap_or_else(|| "-".to_string());
        let duration_ms = ctx
            .log_started
            .map(|s| s.elapsed().as_millis() as u64)
            .unwrap_or(0);

        if let Some(err) = e {
            if self.suppress_error_log(session, ctx, err) {
                return;
            }
            let entry = ProxyLogEntry::error_with_context(
                &host,
                &path,
                &upstream,
                err.to_string(),
            );
            if sink_on {
                self.access_log.emit(entry);
            } else {
                // Legacy proxy_log: memory ring only (do not enable H3 warehouse path).
                self.access_log.emit_system(entry);
            }
            return;
        }

        let status = session
            .response_written()
            .map(|r| r.status.as_u16())
            .unwrap_or(0);
        let encoding = session
            .response_written()
            .and_then(|r| r.headers.get("content-encoding"))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let entry = ProxyLogEntry::response(
            &host,
            &path,
            &upstream,
            status,
            duration_ms,
            Some(protocol),
            encoding.as_deref(),
            Some(&method),
        );
        if sink_on {
            self.access_log.emit(entry);
        } else {
            self.access_log.emit_system(entry);
        }
    }

    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        e: &Error,
        _ctx: &mut Self::CTX,
    ) -> FailToProxy {
        if grpc::is_benign_downstream_disconnect(e) {
            return FailToProxy {
                error_code: 0,
                can_reuse_downstream: false,
            };
        }

        let code = match e.etype() {
            ErrorType::HTTPStatus(code) => *code,
            _ => match e.esource() {
                ErrorSource::Upstream => 502,
                ErrorSource::Downstream => match e.etype() {
                    ErrorType::WriteError | ErrorType::ReadError | ErrorType::ConnectionClosed => 0,
                    _ => 400,
                },
                ErrorSource::Internal | ErrorSource::Unset => 500,
            },
        };
        if code > 0 {
            if let Err(err) = session.respond_error(code).await {
                tracing::debug!(error = %err, code, "failed to send error response to downstream");
            }
        }

        FailToProxy {
            error_code: code,
            can_reuse_downstream: false,
        }
    }
}

/// Resolves the upstream before pingora sees it: `HttpPeer::new` resolves
/// synchronously and panics when the name does not resolve (e.g. cluster DNS
/// down). A failed lookup is a 502 for this request only.
async fn resolve_upstream(peer_host: &str, peer_port: u16) -> Result<std::net::SocketAddr> {
    let lookup = tokio::net::lookup_host((peer_host, peer_port)).await;
    match lookup.map(|mut addrs| addrs.next()) {
        Ok(Some(addr)) => Ok(addr),
        Ok(None) => Err(upstream_lookup_error(peer_host, peer_port, "no addresses")),
        Err(err) => Err(upstream_lookup_error(peer_host, peer_port, &err.to_string())),
    }
}

fn upstream_lookup_error(peer_host: &str, peer_port: u16, reason: &str) -> Box<Error> {
    tracing::warn!(upstream = %format!("{peer_host}:{peer_port}"), reason, "upstream name did not resolve");
    Error::explain(
        ErrorType::HTTPStatus(502),
        format!("upstream {peer_host}:{peer_port} did not resolve: {reason}"),
    )
}

fn configure_upstream_peer(
    addr: std::net::SocketAddr,
    peer_port: u16,
    sni: &str,
    use_tls: bool,
    ctx: &RequestCtx,
) -> HttpPeer {
    let mut peer = HttpPeer::new(addr, use_tls, sni.to_string());
    // Internal upstreams (Proxmox, etc.) often use self-signed certs.
    if use_tls {
        peer.options.verify_cert = false;
    }
    if grpc::is_h2c_only_upstream(sni, peer_port)
        || grpc::uses_h2c_upstream(ctx.is_grpc, ctx.is_grpc_web)
    {
        peer.options.alpn = ALPN::H2;
        peer.options.max_h2_streams = 128;
        peer.options.h2_ping_interval = Some(grpc::grpc_h2_ping_interval());
    } else if ctx.is_websocket {
        // WebSocket upgrades require HTTP/1.1 end-to-end.
        peer.options.alpn = ALPN::H1;
    }
    if ctx.is_grpc || ctx.is_long_lived_stream {
        let timeout = grpc::grpc_upstream_timeout();
        if timeout != std::time::Duration::MAX {
            peer.options.read_timeout = Some(timeout);
            peer.options.write_timeout = Some(timeout);
            peer.options.idle_timeout = Some(timeout);
        }
    } else if ctx.is_registry {
        let timeout = registry::registry_upstream_timeout();
        if timeout != std::time::Duration::MAX {
            peer.options.read_timeout = Some(timeout);
            peer.options.write_timeout = Some(timeout);
            peer.options.idle_timeout = Some(timeout);
        }
    }
    peer
}

fn downstream_protocol_label(session: &Session) -> &'static str {
    if session.as_downstream().is_http2() {
        "h2"
    } else {
        "http/1.1"
    }
}

fn protocol_short(label: &str) -> &str {
    match label {
        "h2" => "2",
        "http/1.1" => "1.1",
        other => other,
    }
}

fn header_str(req: &RequestHeader, name: &str) -> Option<String> {
    req.headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let k = parts.next().unwrap_or("");
        let v = parts.next().unwrap_or("");
        if k == key {
            return Some(urlencoding_decode(v).unwrap_or_else(|| v.replace('+', " ")));
        }
    }
    None
}

fn urlencoding_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = (bytes[i + 1] as char).to_digit(16)?;
                let l = (bytes[i + 2] as char).to_digit(16)?;
                out.push(((h << 4) | l) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn session_client_ip(session: &Session) -> Option<String> {
    let socket_ip = session
        .client_addr()
        .or_else(|| {
            session
                .as_downstream()
                .digest()
                .and_then(|digest| digest.socket_digest.as_ref())
                .and_then(|socket| socket.peer_addr())
        })
        .and_then(|addr| addr.as_inet())
        .map(|addr| addr.ip().to_string());

    let req = session.req_header();
    let xff = req
        .headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok());
    let x_real_ip = req
        .headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok());

    crate::proxy::forward::resolve_client_ip(socket_ip.as_deref(), xff, x_real_ip)
}

/// Set `X-Real-IP` and `X-Forwarded-For` for upstream apps that need the client address.
fn inject_forwarded_client_ip(upstream_request: &mut RequestHeader, client_ip: &str) {
    let existing = upstream_request
        .headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    for (name, value) in
        crate::proxy::forward::forwarded_client_ip_header_pairs(client_ip, existing)
    {
        upstream_request.insert_header(name, value).ok();
    }
}

fn is_downstream_tls(session: &Session) -> bool {
    if session
        .as_downstream()
        .digest()
        .and_then(|d| d.ssl_digest.as_ref())
        .is_some()
    {
        return true;
    }

    if session.as_downstream().is_http2() {
        return true;
    }

    matches!(
        session.req_header().uri.scheme_str(),
        Some("https") | Some("wss")
    ) || session
        .req_header()
        .headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        == Some("https")
}

fn is_plain_http(session: &Session) -> bool {
    if session
        .req_header()
        .headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        == Some("https")
    {
        return false;
    }

    !matches!(
        session.req_header().uri.scheme_str(),
        Some("https") | Some("wss")
    )
}

/// Alt-Svc for HTTP/3 discovery (RFC 7838). Advertised on both HTTP and HTTPS responses.
fn alt_svc_header_value(
    enable_h3: bool,
    h3_port: u16,
    host: &str,
    ctx: &RequestCtx,
) -> Option<String> {
    if ctx.is_grpc || ctx.is_long_lived_stream || grpc::is_machine_api_host(host) {
        return Some("clear".into());
    }
    if enable_h3 {
        return Some(format!(
            "h3=\":{h3_port}\"; ma=86400; persist=1, h3-29=\":{h3_port}\"; ma=86400; persist=1"
        ));
    }
    None
}

#[cfg(test)]
mod alt_svc_tests {
    use super::*;

    #[test]
    fn alt_svc_advertises_h3_when_enabled() {
        let ctx = RequestCtx::default();
        let v = alt_svc_header_value(true, 443, "example.com", &ctx).unwrap();
        assert!(v.contains("h3=\":443\""));
        assert!(v.contains("h3-29=\":443\""));
    }

    #[test]
    fn alt_svc_clear_for_grpc() {
        let mut ctx = RequestCtx::default();
        ctx.is_grpc = true;
        assert_eq!(
            alt_svc_header_value(true, 443, "example.com", &ctx).as_deref(),
            Some("clear")
        );
    }

    #[test]
    fn alt_svc_clear_for_long_lived_sse() {
        let mut ctx = RequestCtx::default();
        ctx.is_long_lived_stream = true;
        assert_eq!(
            alt_svc_header_value(true, 443, "ptkos.apps.example.com", &ctx).as_deref(),
            Some("clear")
        );
    }

    #[test]
    fn alt_svc_omitted_when_h3_disabled() {
        let ctx = RequestCtx::default();
        assert!(alt_svc_header_value(false, 443, "example.com", &ctx).is_none());
    }
}

#[cfg(test)]
mod upstream_resolve_tests {
    use super::*;

    #[tokio::test]
    async fn unresolvable_upstream_is_a_502_not_a_panic() {
        let err = resolve_upstream("whoami.lab-verify.svc.invalid", 80).await.unwrap_err();
        assert_eq!(err.etype(), &ErrorType::HTTPStatus(502));
        let addr = resolve_upstream("127.0.0.1", 8080).await.unwrap();
        assert_eq!(addr, "127.0.0.1:8080".parse().unwrap());
    }
}
