//! Services of the cluster that `kubectl` is set up for.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

use super::{Candidate, Listing, Source, address, note_failure, run_listing};
use crate::adapters::adapter;
use crate::core::app::App;
use crate::core::error::Result;
use crate::core::runtime::Runtime;

const NAME_LABEL: &str = "app.kubernetes.io/name";

#[derive(Deserialize)]
struct List<T> {
    items: Vec<T>,
}

#[derive(Deserialize)]
struct Service {
    metadata: Metadata,
    spec: Spec,
    #[serde(default)]
    status: Status,
}

#[derive(Deserialize)]
struct Metadata {
    name: String,
    namespace: String,
    #[serde(default)]
    labels: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Spec {
    #[serde(rename = "clusterIP")]
    cluster_ip: Option<String>,
    #[serde(default)]
    ports: Vec<ServicePort>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServicePort {
    port: u16,
    protocol: Option<String>,
    /// A number, or the name of a container port.
    target_port: Option<Value>,
    node_port: Option<u16>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Status {
    load_balancer: LoadBalancer,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LoadBalancer {
    ingress: Vec<Ingress>,
}

#[derive(Deserialize)]
struct Ingress {
    ip: Option<String>,
    hostname: Option<String>,
}

#[derive(Deserialize)]
struct Node {
    #[serde(default)]
    status: NodeStatus,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct NodeStatus {
    addresses: Vec<NodeAddress>,
}

#[derive(Deserialize)]
struct NodeAddress {
    r#type: String,
    address: String,
}

pub fn candidates(runtime: &Runtime) -> Result<Vec<Candidate>> {
    let get = |kubeconfig: Option<&str>, kind: &[&str]| {
        let mut argv = vec!["kubectl"];
        argv.extend(kubeconfig.iter().flat_map(|path| ["--kubeconfig", *path]));
        argv.push("get");
        argv.extend(kind);
        argv.extend(["--output=json", "--request-timeout=5s"]);
        run_listing(runtime, &argv)
    };
    let services = ["services", "--all-namespaces"];
    let mut kubeconfig = None;
    let mut answer = get(None, &services)?;
    if matches!(answer, Listing::Failed) {
        kubeconfig = own_kubeconfig(runtime);
        if kubeconfig.is_some() {
            answer = get(kubeconfig.as_deref(), &services)?;
        }
    }
    if matches!(answer, Listing::Failed) {
        note_failure(runtime, &["kubectl", "get", "services", "--all-namespaces"]);
    }
    let Some(json) = answer.into_bytes() else {
        return Ok(Vec::new());
    };
    let services = parse_services(&json);
    let needs_node = services.iter().any(|(_, _, port)| port.node_port.is_some());
    let node = if needs_node {
        get(kubeconfig.as_deref(), &["nodes"])?
            .into_bytes()
            .and_then(|json| node_address(&json))
    } else {
        None
    };
    let kubeconfig = kubeconfig.map(PathBuf::from);
    Ok(services
        .iter()
        .map(|(app, service, port)| {
            candidate(*app, service, port, node.as_deref(), kubeconfig.as_ref())
        })
        .collect())
}

/// The usual file of the user. The `kubectl` of k3s does not look at it, and takes one that belongs to root.
fn own_kubeconfig(runtime: &Runtime) -> Option<String> {
    if runtime.env.get_os("KUBECONFIG").is_some() {
        return None;
    }
    let path = runtime.env.home().ok()?.join(".kube/config");
    path.is_file().then(|| path.to_str().map(str::to_owned))?
}

/// Each service that may be a media app, with the port to try.
fn parse_services(json: &[u8]) -> Vec<(App, std::rc::Rc<Service>, ServicePort)> {
    let list: List<Service> = serde_json::from_slice(json).unwrap_or(List { items: Vec::new() });
    let mut found = Vec::new();
    for mut service in list.items {
        let ports: Vec<ServicePort> = std::mem::take(&mut service.spec.ports)
            .into_iter()
            .filter(|port| port.protocol.as_deref().unwrap_or("TCP") == "TCP")
            .collect();
        let service = std::rc::Rc::new(service);
        let named = App::ALL.into_iter().find(|app| service.is_named(*app));
        let mut has_match = false;
        let mut first = None;
        for port in ports {
            let app = App::ALL
                .into_iter()
                .find(|app| port.leads_to(adapter(*app).port()));
            // A name is a stronger sign than a port: other programs use port 9091 too.
            if let Some(app) = app.filter(|app| named.is_none_or(|named| named == *app)) {
                has_match = true;
                found.push((app, std::rc::Rc::clone(&service), port));
            } else {
                first = first.or(Some(port));
            }
        }
        // Behind port 80, for example.
        if let (false, Some(app), Some(port)) = (has_match, named, first) {
            found.push((app, service, port));
        }
    }
    found
}

impl Service {
    fn is_named(&self, app: App) -> bool {
        let label = self.metadata.labels.get(NAME_LABEL).map(String::as_str);
        self.metadata.name == app.as_str() || label == Some(app.as_str())
    }
}

impl ServicePort {
    fn leads_to(&self, port: u16) -> bool {
        let target = self.target_port.as_ref().and_then(Value::as_u64);
        self.port == port || target == Some(port.into())
    }
}

fn candidate(
    app: App,
    service: &Service,
    port: &ServicePort,
    node: Option<&str>,
    kubeconfig: Option<&PathBuf>,
) -> Candidate {
    let balancer = service
        .status
        .load_balancer
        .ingress
        .first()
        .and_then(|ingress| ingress.ip.as_deref().or(ingress.hostname.as_deref()));
    let cluster = service
        .spec
        .cluster_ip
        .as_deref()
        .filter(|ip| !matches!(*ip, "None" | ""));
    let addresses = [
        balancer.map(|host| address(app, host, port.port)),
        node.zip(port.node_port)
            .map(|(host, port)| address(app, host, port)),
        cluster.map(|host| address(app, host, port.port)),
    ];
    Candidate {
        app,
        addresses: addresses.into_iter().flatten().collect(),
        source: Source::Kubernetes {
            namespace: service.metadata.namespace.clone(),
            name: service.metadata.name.clone(),
            kubeconfig: kubeconfig.cloned(),
        },
        config_dir: None,
        is_named: service.is_named(app),
    }
}

fn node_address(json: &[u8]) -> Option<String> {
    let list: List<Node> = serde_json::from_slice(json).ok()?;
    let addresses: Vec<NodeAddress> = list
        .items
        .into_iter()
        .flat_map(|node| node.status.addresses)
        .collect();
    ["ExternalIP", "InternalIP"].iter().find_map(|kind| {
        addresses
            .iter()
            .find(|item| item.r#type == *kind)
            .map(|item| item.address.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn all(services: &Value, node: Option<&str>) -> Vec<Candidate> {
        parse_services(json!({ "items": services }).to_string().as_bytes())
            .iter()
            .map(|(app, service, port)| candidate(*app, service, port, node, None))
            .collect()
    }

    fn service(name: &str, port: &Value) -> Value {
        json!({
            "metadata": {"name": name, "namespace": "media"},
            "spec": {"clusterIP": "198.51.100.5", "ports": [port]}
        })
    }

    #[test]
    fn tries_the_load_balancer_then_a_node_then_the_cluster_address() {
        let mut full = service(
            "radarr",
            &json!({"port": 7878, "protocol": "TCP", "nodePort": 30078}),
        );
        full["status"] = json!({"loadBalancer": {"ingress": [{"ip": "192.0.2.5"}]}});
        let found = all(&json!([full]), Some("192.0.2.9"));
        assert_eq!(
            found[0].addresses,
            [
                "http://192.0.2.5:7878",
                "http://192.0.2.9:30078",
                "http://198.51.100.5:7878"
            ]
        );
        assert_eq!(found[0].source.to_string(), "kubernetes media/radarr");
    }

    #[test]
    fn a_service_is_known_by_port_or_by_name() {
        let mut labeled = service("media-web", &json!({"port": 80, "targetPort": "http"}));
        labeled["metadata"]["labels"] = json!({NAME_LABEL: "plex"});
        let found = all(
            &json!([
                service("films", &json!({"port": 80, "targetPort": 7878})),
                service("auth", &json!({"port": 9091})),
                service("sonarr", &json!({"port": 80, "targetPort": "http"})),
                service("dns", &json!({"port": 8989, "protocol": "UDP"})),
                service("db", &json!({"port": 5432})),
                labeled
            ]),
            None,
        );
        let summary: Vec<_> = found.iter().map(|item| (item.app, item.is_named)).collect();
        assert_eq!(
            summary,
            [
                (App::Radarr, false),
                (App::Transmission, false),
                (App::Sonarr, true),
                (App::Plex, true)
            ]
        );
    }

    #[test]
    fn a_headless_service_has_no_address() {
        let mut headless = service("plex", &json!({"port": 32400}));
        headless["spec"]["clusterIP"] = json!("None");
        assert_eq!(all(&json!([headless]), None)[0].addresses.first(), None);
    }

    #[test]
    fn an_external_node_address_wins() {
        let nodes = json!({"items": [{"status": {"addresses": [
            {"type": "InternalIP", "address": "192.0.2.1"},
            {"type": "ExternalIP", "address": "203.0.113.1"}
        ]}}]});
        assert_eq!(
            node_address(nodes.to_string().as_bytes()).as_deref(),
            Some("203.0.113.1")
        );
    }

    proptest! {
        #[test]
        fn never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..100)) {
            parse_services(&bytes);
            node_address(&bytes);
        }
    }
}
