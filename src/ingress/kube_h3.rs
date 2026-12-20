//! Kubernetes API client transport over HTTP/3 (QUIC) for pertisk-k8s-rusts.
//!
//! The `kubernetes` Service only publishes TCP, so the control-plane endpoints
//! are read once over TCP and then dialed directly on UDP. Every kube request,
//! watch and lease renewal is then one stream on a single shared QUIC connection.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use bytes::{Buf, Bytes};
use http::header::{HeaderValue, AUTHORIZATION};
use http::request::Parts;
use http::{Request, Response, Uri};
use http_body::Frame;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, StreamBody};
use k8s_openapi::api::core::v1::Endpoints;
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::api::{Api, ListParams};
use kube::client::Body;
use quinn::crypto::rustls::QuicClientConfig;
use tracing::{info, warn};

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type SendRequest = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type ResponseBody = UnsyncBoxBody<Bytes, BoxError>;

const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
/// Must be a SAN on the apiserver certificate; node IPs are dialed directly.
const SERVER_NAME: &str = "kubernetes.default.svc";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Pooled {
    connection: quinn::Connection,
    send: SendRequest,
}

struct Transport {
    tcp: kube::Client,
    tls: Arc<QuicClientConfig>,
    endpoints: StdMutex<Vec<SocketAddr>>,
    pooled: tokio::sync::Mutex<Option<Pooled>>,
}

/// Build a kube client that speaks HTTP/3 to the apiserver, probing it first so
/// callers can fall back to `tcp` when UDP to the control plane is blocked.
pub async fn connect(tcp: kube::Client) -> Result<kube::Client> {
    let ca = std::fs::read(format!("{SA_DIR}/ca.crt")).context("read service account CA")?;
    let namespace = std::fs::read_to_string(format!("{SA_DIR}/namespace"))
        .map(|ns| ns.trim().to_string())
        .unwrap_or_else(|_| "default".to_string());
    let endpoints = discover(&tcp).await?;
    let transport = Arc::new(Transport {
        tcp,
        tls: client_tls(&ca)?,
        endpoints: StdMutex::new(endpoints.clone()),
        pooled: tokio::sync::Mutex::new(None),
    });

    let probe = Request::get("/version")
        .body(Body::empty())
        .context("build probe request")?;
    let response = transport
        .clone()
        .send(probe)
        .await
        .map_err(|err| anyhow!("HTTP/3 probe failed: {err}"))?;
    if !response.status().is_success() {
        return Err(anyhow!("HTTP/3 probe returned {}", response.status()));
    }
    info!(?endpoints, "Kubernetes API over HTTP/3");

    let service = tower::service_fn(move |request: Request<Body>| {
        let transport = transport.clone();
        async move { transport.send(request).await }
    });
    Ok(kube::Client::new(service, namespace))
}

/// `PERTISK_KUBE_HTTP3_ENDPOINTS=ip:port,...` overrides discovery.
async fn discover(tcp: &kube::Client) -> Result<Vec<SocketAddr>> {
    if let Ok(list) = std::env::var("PERTISK_KUBE_HTTP3_ENDPOINTS") {
        let endpoints = list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<SocketAddr>().with_context(|| format!("bad endpoint {s}")))
            .collect::<Result<Vec<_>>>()?;
        if !endpoints.is_empty() {
            return Ok(endpoints);
        }
    }

    let api: Api<EndpointSlice> = Api::namespaced(tcp.clone(), "default");
    let slices = api
        .list(&ListParams::default())
        .await
        .context("list default/kubernetes EndpointSlices")?;
    let mut endpoints = Vec::new();
    for slice in slices.items.into_iter().filter(is_kubernetes_slice) {
        let port = slice
            .ports
            .iter()
            .flatten()
            .find_map(|p| p.port)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(6443);
        for endpoint in slice.endpoints {
            if endpoint.conditions.as_ref().and_then(|c| c.ready) == Some(false) {
                continue;
            }
            for address in endpoint.addresses {
                if let Ok(ip) = address.parse::<IpAddr>() {
                    endpoints.push(SocketAddr::new(ip, port));
                }
            }
        }
    }
    // Not every apiserver mirrors default/kubernetes into EndpointSlices.
    if endpoints.is_empty() {
        let api: Api<Endpoints> = Api::namespaced(tcp.clone(), "default");
        let legacy = api
            .get("kubernetes")
            .await
            .context("get default/kubernetes Endpoints")?;
        for subset in legacy.subsets.into_iter().flatten() {
            let port = subset
                .ports
                .iter()
                .flatten()
                .map(|p| p.port)
                .find_map(|p| u16::try_from(p).ok())
                .unwrap_or(6443);
            for address in subset.addresses.into_iter().flatten() {
                if let Ok(ip) = address.ip.parse::<IpAddr>() {
                    endpoints.push(SocketAddr::new(ip, port));
                }
            }
        }
    }
    endpoints.sort();
    endpoints.dedup();
    if endpoints.is_empty() {
        return Err(anyhow!("no ready endpoints for default/kubernetes"));
    }
    Ok(prefer_service_host(endpoints, service_host()))
}

/// The apiserver the TCP client is configured for. Other endpoints are only
/// failover: control-plane replicas are not guaranteed to share one store.
fn service_host() -> Option<SocketAddr> {
    let host = std::env::var("KUBERNETES_SERVICE_HOST").ok()?;
    let port = std::env::var("KUBERNETES_SERVICE_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(443);
    Some(SocketAddr::new(host.trim().parse().ok()?, port))
}

fn prefer_service_host(mut endpoints: Vec<SocketAddr>, preferred: Option<SocketAddr>) -> Vec<SocketAddr> {
    if let Some(preferred) = preferred.filter(|p| endpoints.contains(p)) {
        endpoints.retain(|e| *e != preferred);
        endpoints.insert(0, preferred);
    }
    endpoints
}

fn is_kubernetes_slice(slice: &EndpointSlice) -> bool {
    let labelled = slice
        .metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get("kubernetes.io/service-name"))
        .is_some_and(|name| name == "kubernetes");
    labelled || slice.metadata.name.as_deref() == Some("kubernetes")
}

fn client_tls(ca_pem: &[u8]) -> Result<Arc<QuicClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut &ca_pem[..]) {
        roots.add(cert.context("parse CA certificate")?)?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    Ok(Arc::new(QuicClientConfig::try_from(tls)?))
}

fn transport_config() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    // Server idle timeout is 45s; keep-alives keep idle watches open.
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.max_idle_timeout(Some(
        Duration::from_secs(30).try_into().expect("30s fits IdleTimeout"),
    ));
    transport.stream_receive_window(quinn::VarInt::from_u32(8 * 1024 * 1024));
    transport.receive_window(quinn::VarInt::from_u32(32 * 1024 * 1024));
    transport.datagram_receive_buffer_size(None);
    transport
}

impl Transport {
    async fn send(self: Arc<Self>, request: Request<Body>) -> Result<Response<ResponseBody>, BoxError> {
        let (mut parts, body) = request.into_parts();
        let body = body.collect().await?.to_bytes();
        let path = parts
            .uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        parts.uri = Uri::builder()
            .scheme("https")
            .authority(SERVER_NAME)
            .path_and_query(path)
            .build()?;
        if !parts.headers.contains_key(AUTHORIZATION) {
            if let Ok(token) = std::fs::read_to_string(format!("{SA_DIR}/token")) {
                let value = HeaderValue::from_str(&format!("Bearer {}", token.trim()))?;
                parts.headers.insert(AUTHORIZATION, value);
            }
        }

        // Only retry when the stream could not be opened, i.e. nothing was sent.
        let mut retried = false;
        let mut stream = loop {
            let pooled = self.checkout().await?;
            let mut send = pooled.send.clone();
            match send.send_request(head(&parts)?).await {
                Ok(stream) => break stream,
                Err(err) if !retried => {
                    warn!(error = %err, "HTTP/3 connection to apiserver lost; reconnecting");
                    self.evict(&pooled.connection).await;
                    retried = true;
                }
                Err(err) => return Err(err.into()),
            }
        };
        if !body.is_empty() {
            stream.send_data(body).await?;
        }
        stream.finish().await?;
        let (head, ()) = stream.recv_response().await?.into_parts();

        let frames = futures::stream::unfold(Some(stream), |state| async move {
            let mut stream = state?;
            match stream.recv_data().await {
                Ok(Some(mut chunk)) => {
                    let data = chunk.copy_to_bytes(chunk.remaining());
                    Some((Ok(Frame::data(data)), Some(stream)))
                }
                Ok(None) => None,
                Err(err) => Some((Err(BoxError::from(err)), None)),
            }
        });
        Ok(Response::from_parts(head, StreamBody::new(frames).boxed_unsync()))
    }

    async fn checkout(&self) -> Result<Pooled, BoxError> {
        let mut slot = self.pooled.lock().await;
        if let Some(pooled) = slot.as_ref() {
            if pooled.connection.close_reason().is_none() {
                return Ok(pooled.clone());
            }
        }
        *slot = None;

        let endpoints = self.endpoints.lock().expect("endpoints lock").clone();
        let pooled = match self.dial_any(&endpoints).await {
            Ok(pooled) => pooled,
            Err(err) => {
                // Control-plane nodes can be replaced; refresh before giving up.
                let fresh = discover(&self.tcp).await.map_err(|e| e.to_string())?;
                if fresh == endpoints {
                    return Err(err.to_string().into());
                }
                *self.endpoints.lock().expect("endpoints lock") = fresh.clone();
                self.dial_any(&fresh).await.map_err(|e| e.to_string())?
            }
        };
        *slot = Some(pooled.clone());
        Ok(pooled)
    }

    async fn evict(&self, dead: &quinn::Connection) {
        let mut slot = self.pooled.lock().await;
        if slot
            .as_ref()
            .is_some_and(|p| p.connection.stable_id() == dead.stable_id())
        {
            *slot = None;
        }
    }

    async fn dial_any(&self, endpoints: &[SocketAddr]) -> Result<Pooled> {
        let mut last = anyhow!("no apiserver endpoints");
        for &addr in endpoints {
            match self.dial(addr).await {
                Ok(pooled) => return Ok(pooled),
                Err(err) => {
                    warn!(%addr, error = %err, "HTTP/3 dial to apiserver failed");
                    last = err;
                }
            }
        }
        Err(last)
    }

    async fn dial(&self, addr: SocketAddr) -> Result<Pooled> {
        let bind: SocketAddr = if addr.is_ipv6() {
            "[::]:0".parse()?
        } else {
            "0.0.0.0:0".parse()?
        };
        let mut endpoint = quinn::Endpoint::client(bind)?;
        let mut config = quinn::ClientConfig::new(self.tls.clone());
        config.transport_config(Arc::new(transport_config()));
        endpoint.set_default_client_config(config);
        let connection = tokio::time::timeout(HANDSHAKE_TIMEOUT, endpoint.connect(addr, SERVER_NAME)?)
            .await
            .context("QUIC handshake timed out")??;
        let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(connection.clone())).await?;
        tokio::spawn(async move {
            let _ = futures::future::poll_fn(|cx| driver.poll_close(cx)).await;
            drop(endpoint);
        });
        Ok(Pooled { connection, send })
    }
}

fn head(parts: &Parts) -> Result<Request<()>, BoxError> {
    let mut builder = Request::builder()
        .method(parts.method.clone())
        .uri(parts.uri.clone());
    if let Some(headers) = builder.headers_mut() {
        *headers = parts.headers.clone();
    }
    Ok(builder.body(())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use std::collections::BTreeMap;

    fn slice(name: &str, service: Option<&str>) -> EndpointSlice {
        EndpointSlice {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                labels: service.map(|s| {
                    BTreeMap::from([("kubernetes.io/service-name".to_string(), s.to_string())])
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn only_the_kubernetes_service_slices_are_used() {
        assert!(is_kubernetes_slice(&slice("kubernetes", None)));
        assert!(is_kubernetes_slice(&slice("kubernetes-abcde", Some("kubernetes"))));
        assert!(!is_kubernetes_slice(&slice("kubernetes-dashboard", Some("kubernetes-dashboard"))));
    }

    #[test]
    fn service_host_is_dialed_first_only_when_it_is_an_endpoint() {
        let a: SocketAddr = "10.1.1.14:6443".parse().unwrap();
        let b: SocketAddr = "10.1.1.39:6443".parse().unwrap();
        let cluster_ip: SocketAddr = "10.96.0.1:443".parse().unwrap();
        assert_eq!(prefer_service_host(vec![a, b], Some(b)), vec![b, a]);
        assert_eq!(prefer_service_host(vec![a, b], Some(cluster_ip)), vec![a, b]);
        assert_eq!(prefer_service_host(vec![a, b], None), vec![a, b]);
    }

    #[test]
    fn request_head_keeps_method_uri_and_headers() {
        let (parts, ()) = Request::put("https://kubernetes.default.svc/api/v1/x?y=1")
            .header("content-type", "application/json")
            .body(())
            .unwrap()
            .into_parts();
        let rebuilt = head(&parts).unwrap();
        assert_eq!(rebuilt.method(), http::Method::PUT);
        assert_eq!(rebuilt.uri().path_and_query().unwrap().as_str(), "/api/v1/x?y=1");
        assert_eq!(rebuilt.headers()["content-type"], "application/json");
    }
}
