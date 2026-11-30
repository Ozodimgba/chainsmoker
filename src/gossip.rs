use std::{
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use log::{debug, info, warn};
use solana_gossip::{
    cluster_info::ClusterInfo,
    contact_info::{self, ContactInfo, Protocol},
    gossip_service::GossipService,
};
use solana_keypair::Keypair;
use solana_net_utils::SocketAddrSpace;
use solana_signer::Signer;

#[derive(Debug, Clone, Copy)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    pub fn entrypoints(self) -> &'static [&'static str] {
        match self {
            Network::Mainnet => &[
                "entrypoint.mainnet-beta.solana.com:8001",
                "entrypoint2.mainnet-beta.solana.com:8001",
                "entrypoint3.mainnet-beta.solana.com:8001",
            ],
            Network::Testnet => &[
                "entrypoint.testnet.solana.com:8001",
                "entrypoint2.testnet.solana.com:8001",
                "entrypoint3.testnet.solana.com:8001",
            ],
        }
    }
}

pub struct GossipNode {
    pub cluster_info: Arc<ClusterInfo>,
    gossip_service: GossipService,
    exit: Arc<AtomicBool>,
}

impl GossipNode {
    /// Start a gossip node that advertises `tvu_addr` as where it receives shreds.
    pub fn new(
        identity_keypair: Arc<Keypair>,
        gossip_socket: UdpSocket,
        tvu_addr: SocketAddr,
        entrypoints: &[SocketAddr],
        shred_version: u16,
    ) -> Result<Self, GossipNodeError> {
        let pubkey = identity_keypair.pubkey();
        let gossip_addr = gossip_socket
            .local_addr()
            .map_err(GossipNodeError::GossipSocket)?;
        debug!("Node identity: {pubkey}, gossip: {gossip_addr}, TVU: {tvu_addr}");

        let mut contact_info = ClusterInfo::gossip_contact_info(pubkey, gossip_addr, shred_version);
        contact_info.set_tvu(Protocol::UDP, tvu_addr)?;

        let cluster_info =
            ClusterInfo::new(contact_info, identity_keypair, SocketAddrSpace::Unspecified);
        cluster_info.set_entrypoints(
            entrypoints
                .iter()
                .map(ContactInfo::new_gossip_entry_point)
                .collect(),
        );
        let cluster_info = Arc::new(cluster_info);

        let exit = Arc::new(AtomicBool::new(false));
        let gossip_service = GossipService::new(
            &cluster_info,
            None, // No epoch specs
            Arc::from(vec![gossip_socket]),
            None, // No XDP sender
            None, // No gossip validators filter
            true, // Check duplicate instance
            None, // No stats reporter
            exit.clone(),
        );

        Ok(Self {
            cluster_info,
            gossip_service,
            exit,
        })
    }

    /// Block until gossip knows more than `min_peers` peers, or `timeout` passes.
    /// Returns the peer count reached.
    pub fn wait_for_peers(
        &self,
        min_peers: usize,
        timeout: Duration,
    ) -> Result<usize, DiscoveryTimeout> {
        info!("Starting gossip discovery...");
        let start = Instant::now();
        loop {
            thread::sleep(Duration::from_secs(1));
            let peers = self.cluster_info.all_peers().len();
            info!(
                "Discovery [{:02}s]: {peers} peers",
                start.elapsed().as_secs()
            );
            if peers > min_peers {
                info!("Joined gossip with {peers} peers");
                return Ok(peers);
            }
            if start.elapsed() >= timeout {
                return Err(DiscoveryTimeout { peers });
            }
        }
    }

    /// Stop the gossip service and wait for its threads to exit.
    pub fn shutdown(self) -> thread::Result<()> {
        self.exit.store(true, Ordering::Relaxed);
        self.gossip_service.join()
    }
}

/// Resolve a network's entrypoint hostnames with DNS.
pub fn resolve_entrypoints(network: Network) -> Result<Vec<SocketAddr>, EntrypointError> {
    network
        .entrypoints()
        .iter()
        .map(|&host| {
            host.to_socket_addrs()
                .map_err(|source| EntrypointError::Resolve { host, source })?
                .next()
                .ok_or(EntrypointError::NoAddress(host))
        })
        .collect()
}

/// Ask each entrypoint for the cluster's shred version until one answers.
pub fn fetch_shred_version(
    entrypoints: &[SocketAddr],
    bind_ip: IpAddr,
) -> Result<u16, ShredVersionError> {
    for entrypoint in entrypoints {
        match solana_net_utils::get_cluster_shred_version_with_binding(entrypoint, bind_ip) {
            Ok(0) => warn!("Entrypoint {entrypoint} returned shred version 0"),
            Ok(shred_version) => {
                info!("Got shred version {shred_version} from {entrypoint}");
                return Ok(shred_version);
            }
            Err(e) => warn!("Failed to get shred version from {entrypoint}: {e}"),
        }
    }
    Err(ShredVersionError)
}

/// A gossip peer that serves snapshots over RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotPeer {
    pub rpc: SocketAddr,
    pub full_slot: u64,
    /// Newest incremental snapshot slot, if the peer advertises any.
    pub incremental_slot: Option<u64>,
}

/// Peers that advertise snapshots in gossip and have an RPC address.
pub fn snapshot_peers(cluster_info: &ClusterInfo) -> Vec<SnapshotPeer> {
    cluster_info
        .rpc_peers()
        .into_iter()
        .filter_map(|peer| {
            let rpc = peer.rpc()?;
            let hashes = cluster_info.get_snapshot_hashes_for_node(peer.pubkey())?;
            Some(SnapshotPeer {
                rpc,
                full_slot: hashes.full.0,
                incremental_slot: hashes.incremental.iter().map(|(slot, _)| *slot).max(),
            })
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum EntrypointError {
    #[error("failed to resolve entrypoint {host}: {source}")]
    Resolve {
        host: &'static str,
        source: io::Error,
    },
    #[error("entrypoint {0} resolved to no addresses")]
    NoAddress(&'static str),
}

#[derive(Debug, thiserror::Error)]
#[error("no entrypoint returned a valid shred version")]
pub struct ShredVersionError;

#[derive(Debug, thiserror::Error)]
pub enum GossipNodeError {
    #[error("gossip socket has no local address: {0}")]
    GossipSocket(io::Error),
    #[error("invalid TVU address: {0}")]
    Tvu(#[from] contact_info::Error),
}

#[derive(Debug, thiserror::Error)]
#[error("discovery timed out with {peers} peers")]
pub struct DiscoveryTimeout {
    pub peers: usize,
}
