use std::{
    cmp::Reverse,
    net::{IpAddr, UdpSocket},
    sync::{Arc, mpsc::RecvTimeoutError},
    time::Duration,
};

use chainsmoker::{
    Keypair, Network, Shred,
    gossip::{GossipNode, fetch_shred_version, resolve_entrypoints, snapshot_peers},
    output::{OutputPlugin, PluginError, PluginRunner},
    shred::spawn_shred_receiver,
};
use solana_gossip::cluster_info::ClusterInfo;
use tokio::sync::mpsc::Receiver;

const GOSSIP_PORT: u16 = 8000;
const TVU_PORT: u16 = 8001;
const MIN_PEERS: usize = 100;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(120);
/// Shreds buffered between the receive thread and the plugins before new ones are dropped.
const SHRED_CHANNEL_CAPACITY: usize = 16_384;
const SNAPSHOT_LOG_INTERVAL: Duration = Duration::from_secs(10);

type MainError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> Result<(), MainError> {
    agave_logger::setup_with_default("chainsmoker=info,solana_gossip=warn,solana_metrics=error");

    let mut args = std::env::args().skip(1);
    let bind_ip: IpAddr = args
        .next()
        .ok_or("usage: chainsmoker <bind-ip> [mainnet|testnet]")?
        .parse()?;
    let network = match args.next().as_deref() {
        None | Some("mainnet") => Network::Mainnet,
        Some("testnet") => Network::Testnet,
        Some(other) => return Err(format!("unknown network: {other}").into()),
    };

    let gossip_socket = UdpSocket::bind((bind_ip, GOSSIP_PORT))?;
    let tvu_socket = UdpSocket::bind((bind_ip, TVU_PORT))?;

    // Gossip setup blocks and starts its own runtime internally, so it runs before ours.
    let entrypoints = resolve_entrypoints(network)?;
    let shred_version = fetch_shred_version(&entrypoints, bind_ip)?;
    let gossip_node = GossipNode::new(
        Arc::new(Keypair::new()),
        gossip_socket,
        tvu_socket.local_addr()?,
        &entrypoints,
        shred_version,
    )?;
    gossip_node.wait_for_peers(MIN_PEERS, DISCOVERY_TIMEOUT)?;

    let (stop_snapshot_log, snapshot_log_stopped) = std::sync::mpsc::channel::<()>();
    let cluster_info = Arc::clone(&gossip_node.cluster_info);
    let snapshot_thread = std::thread::spawn(move || {
        loop {
            log_snapshot_peers(&cluster_info);
            // Wakes every interval; ends as soon as the sender is dropped.
            if snapshot_log_stopped.recv_timeout(SNAPSHOT_LOG_INTERVAL)
                != Err(RecvTimeoutError::Timeout)
            {
                return;
            }
        }
    });

    let (shred_tx, shred_rx) = tokio::sync::mpsc::channel(SHRED_CHANNEL_CAPACITY);
    let _receiver_thread = spawn_shred_receiver(tvu_socket, shred_tx)?;

    tokio::runtime::Runtime::new()?.block_on(run_plugins(shred_rx))?;

    drop(stop_snapshot_log);
    snapshot_thread
        .join()
        .map_err(|_| "snapshot log thread panicked")?;
    gossip_node
        .shutdown()
        .map_err(|_| "gossip service thread panicked")?;
    Ok(())
}

fn log_snapshot_peers(cluster_info: &ClusterInfo) {
    let mut peers = snapshot_peers(cluster_info);
    println!("[Snapshot] {} peers offer snapshots", peers.len());
    // Newest incremental first; peers without one sort last.
    peers.sort_unstable_by_key(|peer| Reverse(peer.incremental_slot));
    for peer in peers.iter().take(5) {
        let incremental = peer
            .incremental_slot
            .map_or("-".to_string(), |slot| slot.to_string());
        println!(
            "[Snapshot]   {} full {} incr {incremental}",
            peer.rpc, peer.full_slot
        );
    }
}

async fn run_plugins(mut shred_rx: Receiver<Arc<Shred>>) -> Result<(), MainError> {
    let mut plugin_runner = PluginRunner::default();
    plugin_runner.add_plugin(Box::new(ConsolePlugin));
    plugin_runner.start_all().await?;

    while let Some(shred) = shred_rx.recv().await {
        plugin_runner.handle_shred(shred);
    }

    println!("Shred receiver stopped");
    plugin_runner.stop_all().await?;
    Ok(())
}

/// Example plugin that prints each shred. A real one would forward over gRPC, QUIC, etc.
struct ConsolePlugin;

#[async_trait::async_trait]
impl OutputPlugin for ConsolePlugin {
    async fn start(&mut self) -> Result<(), PluginError> {
        println!("Console plugin started");
        Ok(())
    }

    fn handle_shred(&mut self, shred: Arc<Shred>) -> Result<(), PluginError> {
        println!(
            "[Plugin] Shred: Slot:{} Index:{} Type:{:?}",
            shred.slot(),
            shred.index(),
            shred.shred_type()
        );
        Ok(())
    }

    async fn stop(&mut self) -> Result<(), PluginError> {
        println!("Console plugin stopped");
        Ok(())
    }

    fn name(&self) -> &str {
        "Console"
    }
}
