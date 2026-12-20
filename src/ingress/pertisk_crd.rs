//! Pertisk custom resources (proxy.pertisk.tech/v1alpha1).
//!
//! Schemas: `deploy/helm/pertisk-ingress/crds/pertiskbackends.yaml` and `pertiskingresses.yaml`.
//! PertiskIngress references a PertiskBackend in the same namespace via `spec.backendRef.name`.

use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::proxy_config::{LoadBalancerAlgorithm, PathMatchType};

#[derive(Clone, Debug, CustomResource, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "proxy.pertisk.tech",
    version = "v1alpha1",
    kind = "PertiskBackend",
    plural = "pertiskbackends",
    namespaced
)]
#[serde(rename_all = "camelCase")]
pub struct PertiskBackendSpec {
    #[serde(default)]
    pub upstreams: Vec<PertiskUpstream>,
    #[serde(default)]
    pub algorithm: Option<String>,
    #[serde(default)]
    pub health_path: Option<String>,
    #[serde(default)]
    pub health_interval_seconds: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PertiskUpstream {
    pub address: String,
    #[serde(default)]
    pub weight: Option<i32>,
}

#[derive(Clone, Debug, CustomResource, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "proxy.pertisk.tech",
    version = "v1alpha1",
    kind = "PertiskIngress",
    plural = "pertiskingresses",
    namespaced
)]
#[serde(rename_all = "camelCase")]
pub struct PertiskIngressSpec {
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub routes: Vec<PertiskRoute>,
    pub backend_ref: PertiskBackendRef,
    #[serde(default)]
    pub ingress_class_name: Option<String>,
    #[serde(default)]
    pub tls: Option<PertiskTls>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PertiskRoute {
    pub path: String,
    #[serde(default)]
    pub path_type: Option<String>,
    #[serde(default)]
    pub rewrite: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PertiskBackendRef {
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PertiskTls {
    #[serde(default)]
    pub secret_name: Option<String>,
    #[serde(default)]
    pub hosts: Vec<String>,
}

/// CRD enum is `RoundRobin | LeastConnections | IpHash`; anything else falls back to round robin.
pub fn algorithm_from_crd(value: Option<&str>) -> LoadBalancerAlgorithm {
    match value.map(str::trim) {
        Some("LeastConnections") => LoadBalancerAlgorithm::LeastConnections,
        Some("IpHash") => LoadBalancerAlgorithm::IpHash,
        _ => LoadBalancerAlgorithm::RoundRobin,
    }
}

/// CRD default is `Prefix` (unlike networking/v1 Ingress, which has no default).
pub fn path_type_from_crd(value: Option<&str>) -> PathMatchType {
    match value.map(str::trim) {
        Some("Exact") => PathMatchType::Exact,
        Some("ImplementationSpecific") => PathMatchType::ImplementationSpecific,
        _ => PathMatchType::Prefix,
    }
}

/// Split a CRD upstream `address` into a bare in-namespace Service name and port, when it is one.
///
/// `my-svc:80` / `my-svc` → `Some(("my-svc", 80))`. URLs, IPs, FQDNs (`a.b:80`), `localhost`
/// and IPv6 literals are passed through unchanged by the caller (`None`).
pub fn bare_service_ref(address: &str, default_port: u16) -> Option<(&str, u16)> {
    let address = address.trim();
    if address.is_empty() || address.contains("://") || address.starts_with('[') {
        return None;
    }
    let (host, port) = match address.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (address, default_port),
    };
    if host.is_empty()
        || host.contains(':')
        || host.contains('.')
        || host.eq_ignore_ascii_case("localhost")
    {
        return None;
    }
    Some((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_service_ref_resolves_only_short_service_names() {
        assert_eq!(bare_service_ref("my-svc:8080", 80), Some(("my-svc", 8080)));
        assert_eq!(bare_service_ref("my-svc", 80), Some(("my-svc", 80)));
        assert_eq!(bare_service_ref("10.0.0.1:8080", 80), None);
        assert_eq!(bare_service_ref("svc.other-ns.svc.cluster.local:80", 80), None);
        assert_eq!(bare_service_ref("http://my-svc:80", 80), None);
        assert_eq!(bare_service_ref("localhost:9080", 80), None);
        assert_eq!(bare_service_ref("[::1]:80", 80), None);
        assert_eq!(bare_service_ref("my-svc:notaport", 80), None);
    }

    #[test]
    fn crd_enums_map_with_schema_defaults() {
        assert_eq!(algorithm_from_crd(None), LoadBalancerAlgorithm::RoundRobin);
        assert_eq!(
            algorithm_from_crd(Some("LeastConnections")),
            LoadBalancerAlgorithm::LeastConnections
        );
        assert_eq!(algorithm_from_crd(Some("IpHash")), LoadBalancerAlgorithm::IpHash);
        assert_eq!(path_type_from_crd(None), PathMatchType::Prefix);
        assert_eq!(path_type_from_crd(Some("Exact")), PathMatchType::Exact);
        assert_eq!(
            path_type_from_crd(Some("ImplementationSpecific")),
            PathMatchType::ImplementationSpecific
        );
    }

    #[test]
    fn ingress_spec_deserializes_from_crd_shape() {
        let json = serde_json::json!({
            "host": "app.example.com",
            "routes": [{ "path": "/api", "pathType": "Exact", "rewrite": "/" }],
            "backendRef": { "name": "web" },
            "tls": { "secretName": "app-tls", "hosts": ["app.example.com"] }
        });
        let spec: PertiskIngressSpec = serde_json::from_value(json).unwrap();
        assert_eq!(spec.backend_ref.name, "web");
        assert_eq!(spec.routes[0].path_type.as_deref(), Some("Exact"));
        assert_eq!(spec.tls.unwrap().secret_name.as_deref(), Some("app-tls"));

        let backend: PertiskBackendSpec = serde_json::from_value(serde_json::json!({
            "upstreams": [{ "address": "web:8080", "weight": 3 }],
            "algorithm": "IpHash",
            "healthPath": "/health",
            "healthIntervalSeconds": 5
        }))
        .unwrap();
        assert_eq!(backend.upstreams[0].weight, Some(3));
        assert_eq!(backend.health_interval_seconds, Some(5));
    }
}
