//! A GuardianDB node configured for benchmarking.
//!
//! Nodes are hermetic: no relay, no DNS/Pkarr lookup, no mDNS, no port mapping. They
//! only talk to peers they are introduced to with [`BenchNode::connect`] (or an explicit
//! address), so a benchmark never depends on, or generates load for, outside services,
//! and runs unchanged in a sandbox without network access.

use super::knobs;
use guardian_db::guardian::GuardianDB;
use guardian_db::guardian::core::NewGuardianDBOptions;
use guardian_db::p2p::network::client::IrohClient;
use guardian_db::p2p::network::config::ClientConfig;
use iroh::{EndpointAddr, EndpointId, TransportAddr};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

static NAME_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A process-unique name, for stores and collections that must not collide between
/// benchmark functions sharing one node.
pub fn unique_name(prefix: &str) -> String {
    format!("{prefix}-{}", NAME_COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Where a node keeps its data.
enum DataDir {
    /// Removed when the node is dropped.
    Temp(TempDir),
    /// Caller-owned; left in place.
    Fixed(PathBuf),
}

impl DataDir {
    fn path(&self) -> &Path {
        match self {
            Self::Temp(dir) => dir.path(),
            Self::Fixed(path) => path,
        }
    }
}

/// Options for [`BenchNode::with_options`].
#[derive(Debug, Clone, Default)]
pub struct NodeOptions {
    /// UDP port for the endpoint; `0` picks an ephemeral one.
    pub port: u16,
    /// Use this directory instead of a fresh temporary one. Reusing a directory
    /// reopens the node with the same identity and data.
    pub data_dir: Option<PathBuf>,
}

/// One GuardianDB node on its own iroh endpoint and data directory.
pub struct BenchNode {
    pub db: GuardianDB,
    pub client: IrohClient,
    dir: DataDir,
}

impl BenchNode {
    /// The client configuration used by every benchmark node: library defaults for
    /// limits and buffers (unlike `ClientConfig::testing()`, which caps blobs at
    /// 512 KiB), with every form of discovery switched off.
    pub fn hermetic_config(data_dir: PathBuf, port: u16) -> ClientConfig {
        ClientConfig {
            enable_discovery_n0: false,
            enable_discovery_mdns: false,
            port,
            data_store_path: Some(data_dir),
            ..ClientConfig::default()
        }
    }

    /// A node on an ephemeral port with a temporary data directory under
    /// [`knobs::data_root`].
    pub async fn new() -> Self {
        Self::with_options(NodeOptions::default())
            .await
            .expect("failed to start benchmark node")
    }

    pub async fn with_options(options: NodeOptions) -> Result<Self, BoxError> {
        let dir = match options.data_dir {
            Some(path) => {
                std::fs::create_dir_all(&path)?;
                DataDir::Fixed(path)
            }
            None => {
                let root = knobs::data_root();
                std::fs::create_dir_all(&root)?;
                DataDir::Temp(
                    tempfile::Builder::new()
                        .prefix("gdb-bench-")
                        .tempdir_in(root)?,
                )
            }
        };

        let config = Self::hermetic_config(dir.path().join("iroh"), options.port);
        let client = IrohClient::new(config).await?;
        let db = GuardianDB::new(
            client.clone(),
            Some(NewGuardianDBOptions {
                directory: Some(dir.path().join("guardian")),
                backend: Some(client.backend().clone()),
                ..Default::default()
            }),
        )
        .await?;

        let node = Self { db, client, dir };
        if options.port != 0 {
            // The library falls back to an ephemeral port when the requested one is
            // busy. A benchmark that asked for a port has peers configured for it.
            let bound = node.bound_sockets().await;
            if !bound.iter().any(|s| s.port() == options.port) {
                return Err(format!(
                    "requested UDP port {} is not bound (bound: {bound:?})",
                    options.port
                )
                .into());
            }
        }
        Ok(node)
    }

    /// The node's data directory.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn id(&self) -> EndpointId {
        self.client.node_id()
    }

    /// Sockets the endpoint is bound to (typically `0.0.0.0:P` and `[::]:P`).
    pub async fn bound_sockets(&self) -> Vec<SocketAddr> {
        let endpoint = self
            .client
            .backend()
            .get_endpoint()
            .await
            .expect("endpoint handle");
        let endpoint = endpoint.read().await;
        endpoint
            .as_ref()
            .map(|e| e.bound_sockets())
            .unwrap_or_default()
    }

    /// Address for peers in the same process or on the same host: wildcard binds are
    /// advertised as loopback.
    pub async fn addr(&self) -> EndpointAddr {
        let addrs = self.bound_sockets().await.into_iter().map(|mut socket| {
            if socket.ip().is_unspecified() {
                socket.set_ip(if socket.is_ipv4() {
                    IpAddr::V4(Ipv4Addr::LOCALHOST)
                } else {
                    IpAddr::V6(Ipv6Addr::LOCALHOST)
                });
            }
            TransportAddr::Ip(socket)
        });
        EndpointAddr::from_parts(self.id(), addrs)
    }

    /// Address for peers on other hosts: the bound port of the matching address family
    /// on `ip`.
    pub async fn addr_on(&self, ip: IpAddr) -> EndpointAddr {
        let addrs = self
            .bound_sockets()
            .await
            .into_iter()
            .filter(|socket| socket.is_ipv4() == ip.is_ipv4())
            .map(|socket| TransportAddr::Ip(SocketAddr::new(ip, socket.port())));
        EndpointAddr::from_parts(self.id(), addrs)
    }

    /// Registers `peer`'s address and opens the gossip connection to it.
    pub async fn dial(&self, peer: EndpointAddr) -> Result<(), BoxError> {
        let id = peer.id;
        self.client.add_node_addr(peer).await?;
        self.client.connect_gossip(id).await?;
        Ok(())
    }

    /// Introduces two nodes to each other and connects them both ways.
    pub async fn connect(a: &BenchNode, b: &BenchNode) -> Result<(), BoxError> {
        let (addr_a, addr_b) = (a.addr().await, b.addr().await);
        a.client.add_node_addr(addr_b).await?;
        b.client.add_node_addr(addr_a).await?;
        a.client.connect_gossip(b.id()).await?;
        b.client.connect_gossip(a.id()).await?;
        Ok(())
    }

    /// Connects every pair of `nodes`.
    pub async fn connect_mesh(nodes: &[BenchNode]) -> Result<(), BoxError> {
        for (i, a) in nodes.iter().enumerate() {
            for b in &nodes[i + 1..] {
                Self::connect(a, b).await?;
            }
        }
        Ok(())
    }

    /// Stops the node's networking and releases its storage locks.
    pub async fn shutdown(self) {
        let _ = self.client.shutdown().await;
    }
}

/// Polls `condition` until it holds or `timeout` elapses, returning how long it took.
///
/// Replication benchmarks use this instead of fixed sleeps: the measured time is the
/// time until the condition was first observed, at a resolution of `poll`.
pub async fn wait_until<F, Fut>(
    timeout: Duration,
    poll: Duration,
    mut condition: F,
) -> Option<Duration>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = Instant::now();
    loop {
        if condition().await {
            return Some(start.elapsed());
        }
        if start.elapsed() >= timeout {
            return None;
        }
        tokio::time::sleep(poll).await;
    }
}
