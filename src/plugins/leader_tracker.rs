// Leader Tracking Plugin for ChainSmoker
// Streams (slot, leader_identity, tpu_address) in real-time
//
// Data sources:
// - Current slot: extracted from incoming shreds
// - Leader schedule: RPC call once per epoch
// - TPU addresses: RPC getClusterNodes 

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::output::OutputPlugin;
use log::{debug, info, warn, error};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_ledger::shred::Shred;
use solana_sdk::{
    clock::{Epoch, Slot},
    pubkey::Pubkey,
};

/// Leader info for a slot
#[derive(Debug, Clone)]
pub struct LeaderInfo {
    pub slot: Slot,
    pub leader_identity: Pubkey,
    pub tpu_address: Option<SocketAddr>,
}

/// Cached leader schedule for an epoch
struct EpochSchedule {
    epoch: Epoch,
    /// slot -> leader identity
    schedule: HashMap<Slot, Pubkey>,
}

/// Shared state for TPU cache
struct TpuCacheState {
    cache: HashMap<Pubkey, SocketAddr>,
    last_count: usize,
}

pub struct LeaderTracker {
    /// RPC client for fetching leader schedule and cluster nodes
    rpc_client: Arc<RpcClient>,

    /// Cached leader schedule for current epoch
    current_schedule: RwLock<Option<EpochSchedule>>,

    /// Cache of identity -> TPU address from RPC getClusterNodes
    tpu_cache: Arc<RwLock<TpuCacheState>>,

    /// Epoch schedule parameters
    slots_per_epoch: u64,

    /// Last seen slot (to detect epoch boundaries)
    last_slot: RwLock<Slot>,

    /// Signal to stop background refresh task
    exit: Arc<AtomicBool>,

    /// Handle to background refresh thread
    refresh_handle: Option<tokio::task::JoinHandle<()>>,
    
    /// Tokio runtime handle for background task
    runtime_handle: Option<tokio::runtime::Handle>,
}

impl LeaderTracker {
    pub fn new(rpc_url: &str, slots_per_epoch: u64) -> Self {
        let tpu_cache = Arc::new(RwLock::new(TpuCacheState {
            cache: HashMap::new(),
            last_count: 0,
        }));

        Self {
            rpc_client: Arc::new(RpcClient::new(rpc_url.to_string())),
            current_schedule: RwLock::new(None),
            tpu_cache,
            slots_per_epoch,
            last_slot: RwLock::new(0),
            exit: Arc::new(AtomicBool::new(false)),
            refresh_handle: None,
            runtime_handle: None,
        }
    }

    /// Fetch cluster nodes from RPC and update TPU cache
    async fn refresh_tpu_cache_from_rpc(
        rpc_client: &RpcClient,
        tpu_cache: &RwLock<TpuCacheState>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let cluster_nodes = rpc_client.get_cluster_nodes().await?;
        
        let mut state = tpu_cache.write().unwrap();
        
        for node in cluster_nodes {
            // Try to get TPU address
            if let Some(tpu_addr) = node.tpu {
                if let Ok(pubkey) = node.pubkey.parse::<Pubkey>() {
                    state.cache.insert(pubkey, tpu_addr);
                }
            }
        }
        
        // Log only when cache changes
        if state.cache.len() != state.last_count {
            info!(
                "TPU cache updated from RPC: {} validators with TPU addresses",
                state.cache.len()
            );
            state.last_count = state.cache.len();
        }
        
        Ok(())
    }

    /// Start background TPU cache refresh task
    fn start_background_refresh(&mut self) {
        let rpc_client = self.rpc_client.clone();
        let tpu_cache = self.tpu_cache.clone();
        let exit = self.exit.clone();

        // Get the current runtime handle
        let handle = tokio::runtime::Handle::current();
        self.runtime_handle = Some(handle.clone());

        let task = handle.spawn(async move {
            info!("TPU cache background refresh started (using RPC getClusterNodes)");

            // Initial fetch
            if let Err(e) = Self::refresh_tpu_cache_from_rpc(&rpc_client, &tpu_cache).await {
                error!("Initial TPU cache fetch failed: {}", e);
            }

            // Refresh loop
            while !exit.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_secs(30)).await;
                
                if exit.load(Ordering::Relaxed) {
                    break;
                }

                if let Err(e) = Self::refresh_tpu_cache_from_rpc(&rpc_client, &tpu_cache).await {
                    warn!("TPU cache refresh failed: {}", e);
                }
            }

            info!("TPU cache background refresh stopped");
        });

        self.refresh_handle = Some(task);
    }

    /// Get epoch from slot
    fn slot_to_epoch(&self, slot: Slot) -> Epoch {
        slot / self.slots_per_epoch
    }

    /// Get first slot of an epoch
    fn epoch_first_slot(&self, epoch: Epoch) -> Slot {
        epoch * self.slots_per_epoch
    }

    /// Check if we need to fetch a new schedule (epoch changed)
    fn needs_schedule_refresh(&self, slot: Slot) -> bool {
        let current_epoch = self.slot_to_epoch(slot);
        let schedule = self.current_schedule.read().unwrap();
        match &*schedule {
            None => true,
            Some(s) => s.epoch != current_epoch,
        }
    }

    /// Fetch leader schedule from RPC for the given epoch
    async fn fetch_leader_schedule(
        &self,
        epoch: Epoch,
    ) -> Result<EpochSchedule, Box<dyn std::error::Error + Send + Sync>> {
        info!("Fetching leader schedule for epoch {} from RPC", epoch);

        let first_slot = self.epoch_first_slot(epoch);

        // getLeaderSchedule returns HashMap<String, Vec<usize>>
        // where key is validator identity (base58) and value is slot indices within epoch
        let schedule_map = self
            .rpc_client
            .get_leader_schedule(Some(first_slot))
            .await?
            .ok_or("No leader schedule returned")?;

        // Convert to slot -> leader mapping
        let mut schedule: HashMap<Slot, Pubkey> = HashMap::new();

        for (identity_str, slot_indices) in schedule_map {
            let identity: Pubkey = identity_str.parse()?;
            for slot_index in slot_indices {
                let absolute_slot = first_slot + slot_index as u64;
                schedule.insert(absolute_slot, identity);
            }
        }

        info!(
            "Loaded leader schedule for epoch {}: {} slots, {} unique leaders",
            epoch,
            schedule.len(),
            schedule
                .values()
                .collect::<std::collections::HashSet<_>>()
                .len()
        );

        Ok(EpochSchedule { epoch, schedule })
    }

    fn get_tpu_address(&self, identity: &Pubkey) -> Option<SocketAddr> {
        self.tpu_cache.read().unwrap().cache.get(identity).copied()
    }

    /// Get leader for a specific slot
    fn get_leader_for_slot(&self, slot: Slot) -> Option<Pubkey> {
        let schedule = self.current_schedule.read().unwrap();
        schedule.as_ref()?.schedule.get(&slot).copied()
    }

    /// Process a slot and emit leader info
    async fn process_slot(&self, slot: Slot) -> Option<LeaderInfo> {
        // Check if we need to refresh the schedule
        if self.needs_schedule_refresh(slot) {
            let epoch = self.slot_to_epoch(slot);
            match self.fetch_leader_schedule(epoch).await {
                Ok(schedule) => {
                    *self.current_schedule.write().unwrap() = Some(schedule);
                }
                Err(e) => {
                    warn!("Failed to fetch leader schedule for epoch {}: {}", epoch, e);
                    return None;
                }
            }
        }

        // Look up leader for this slot
        let leader_identity = self.get_leader_for_slot(slot)?;

        // Look up TPU address from cache
        let tpu_address = self.get_tpu_address(&leader_identity);

        if tpu_address.is_none() {
            debug!(
                "No TPU address found for leader {} at slot {}",
                leader_identity, slot
            );
        }

        Some(LeaderInfo {
            slot,
            leader_identity,
            tpu_address,
        })
    }

    /// Get current TPU cache stats
    pub fn cache_stats(&self) -> (usize, usize) {
        let state = self.tpu_cache.read().unwrap();
        let schedule = self.current_schedule.read().unwrap();
        let unique_leaders = schedule
            .as_ref()
            .map(|s| {
                s.schedule
                    .values()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
            })
            .unwrap_or(0);
        (state.cache.len(), unique_leaders)
    }
}

#[async_trait::async_trait]
impl OutputPlugin for LeaderTracker {
    async fn start(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("LeaderTracker plugin starting");

        // Start background TPU cache refresh from RPC
        self.start_background_refresh();

        Ok(())
    }

    async fn handle_shred(&mut self, shred: Shred) -> Result<(), Box<dyn std::error::Error>> {
        let slot = shred.slot();

        // Only process on slot changes to avoid redundant work
        {
            let mut last_slot = self.last_slot.write().unwrap();
            if slot <= *last_slot {
                return Ok(());
            }
            *last_slot = slot;
        }

        // Process the slot and get leader info
        if let Some(leader_info) = self.process_slot(slot).await {
            // Log the output
            info!(
                "Slot {} | Leader: {} | TPU: {}",
                leader_info.slot,
                leader_info.leader_identity,
                leader_info
                    .tpu_address
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            );
        }

        Ok(())
    }

    async fn stop(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("LeaderTracker plugin stopping");

        // Signal background task to stop
        self.exit.store(true, Ordering::Relaxed);

        // Wait for background task to finish
        if let Some(handle) = self.refresh_handle.take() {
            handle.abort();
        }

        Ok(())
    }

    fn name(&self) -> &str {
        "LeaderTracker"
    }
}

// Streaming Output Plugin (for downstream consumers)
use tokio::sync::broadcast;

/// A variant that broadcasts LeaderInfo to multiple subscribers
pub struct LeaderTrackerBroadcast {
    inner: LeaderTracker,
    sender: broadcast::Sender<LeaderInfo>,
}

impl LeaderTrackerBroadcast {
    pub fn new(
        rpc_url: &str,
        slots_per_epoch: u64,
        channel_capacity: usize,
    ) -> (Self, broadcast::Receiver<LeaderInfo>) {
        let (sender, receiver) = broadcast::channel(channel_capacity);

        let inner = LeaderTracker::new(rpc_url, slots_per_epoch);

        (Self { inner, sender }, receiver)
    }

    /// Subscribe to leader info updates
    pub fn subscribe(&self) -> broadcast::Receiver<LeaderInfo> {
        self.sender.subscribe()
    }
}

#[async_trait::async_trait]
impl OutputPlugin for LeaderTrackerBroadcast {
    async fn start(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.inner.start().await
    }

    async fn handle_shred(&mut self, shred: Shred) -> Result<(), Box<dyn std::error::Error>> {
        let slot = shred.slot();

        // Only process on slot changes
        {
            let mut last_slot = self.inner.last_slot.write().unwrap();
            if slot <= *last_slot {
                return Ok(());
            }
            *last_slot = slot;
        }

        if let Some(leader_info) = self.inner.process_slot(slot).await {
            // Broadcast to all subscribers (ignore if no receivers)
            let _ = self.sender.send(leader_info);
        }

        Ok(())
    }

    async fn stop(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.inner.stop().await
    }

    fn name(&self) -> &str {
        "LeaderTrackerBroadcast"
    }
}

/*
Scope of problem, RWLock obtained from writing into cache and std is still problematic, it stops the stream otherwise
everything is fine.
*/