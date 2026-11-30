/*
 More details: https://github.com/solana-foundation/specs/blob/main/p2p/shred.md

*  ** Common Header **
: The common header has size 0x53 (83 bytes).
! +--------+-----+-------------------+------------------+--------------------------------+
! | Offset | Size| Type              | Name             | Purpose                        |
! +--------+-----+-------------------+------------------+--------------------------------+
! | 0x00   | 64B | Ed25519 signature | signature        | Block producer signature       |
! | 0x40   |  1B | u8                | variant          | Shred variant                  |
! | 0x41   |  8B | u64               | slot             | Slot number                    |
! | 0x49   |  4B | u32               | shred_index      | Shred index                    |
! | 0x4d   |  2B | u16               | shred_version    | Shred version                  |
! | 0x4f   |  4B | u32               | fec_set_index    | FEC Set Index                  |
! +--------+-----+-------------------+------------------+--------------------------------+

*  ** Shred Variant Field **
: The shred variant identifies the shred type (data, code) and how it is authenticated.
: The high 4 bits pick the type; the low 4 bits are the Merkle proof size.
: Agave 4.x only accepts chained Merkle shreds. Legacy (0x5a, 0xa5) and unchained
: Merkle (0x4_, 0x8_) shreds fail to parse and are counted as invalid.

! +------------+------------+--------------+------------------------------+
! | High 4-bit | Low 4-bit  | Shred Type   | Authentication               |
! +------------+------------+--------------+------------------------------+
! | 0x6        | proof size | Code         | Merkle, chained              |
! | 0x7        | proof size | Code         | Merkle, chained, resigned    |
! | 0x9        | proof size | Data         | Merkle, chained              |
! | 0xb        | proof size | Data         | Merkle, chained, resigned    |
! +------------+------------+--------------+------------------------------+

*  ** Data Shred Header **
! +--------+-----+-------+----------------+--------------------------------+
! | Offset | Size| Type  | Name           | Purpose                        |
! +--------+-----+-------+----------------+--------------------------------+
! | 0x53   | 2B  | u16   | parent_offset  | Slot distance to parent block  |
! | 0x55   | 1B  | u8    | data_flags     | Data Flags                     |
! | 0x56   | 2B  | u16   | size           | Total Size                     |
! +--------+-----+-------+----------------+--------------------------------+


*  ** Code Shred Header **
! +--------+-----+-------+--------------------+-----------------------------------------+
! | Offset | Size| Type  | Name               | Purpose                                 |
! +--------+-----+-------+--------------------+-----------------------------------------+
! | 0x53   | 2B  | u16   | num_data_shreds    | Number of data shreds                   |
! | 0x55   | 2B  | u16   | num_coding_shreds  | Number of coding shreds                 |
! | 0x57   | 2B  | u16   | position           | Position of this shred in FEC set       |
! +--------+-----+-------+--------------------+-----------------------------------------+

*  ** Shred Packet Size **
: The maximum shred packet size is determined based on the IPv6 minimum link MTU.

! Max UDP packet is 1232 bytes. A code shred is 1228 bytes and a data shred 1203 bytes;
! repair responses append a 4-byte nonce after the shred.
*/

use std::{
    io,
    net::UdpSocket,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use log::{error, info, trace};
use solana_ledger::shred::Shred;
use tokio::sync::mpsc::{Sender, error::TrySendError};

/// Largest UDP payload a shred can arrive in.
const MAX_PACKET_SIZE: usize = 1232;
/// How often the receive loop logs its stats.
const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Spawn a thread that reads shreds from `socket` and pushes them into `sender`.
///
/// `socket` must be in blocking mode (the default for `UdpSocket::bind`).
/// A full channel drops the shred and counts it in the periodic stats log
/// instead of blocking, so a slow consumer never stalls the socket.
/// The thread exits when every receiver for `sender` is dropped.
pub fn spawn_shred_receiver(
    socket: UdpSocket,
    sender: Sender<Arc<Shred>>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("chainsmokerShredRx".into())
        .spawn(move || receive_loop(&socket, &sender))
}

/// Parse one packet into a shred. `None` when the packet is not a valid shred.
pub fn parse_shred(packet: &[u8]) -> Option<Shred> {
    Shred::new_from_serialized_shred(packet.to_vec()).ok()
}

fn receive_loop(socket: &UdpSocket, sender: &Sender<Arc<Shred>>) {
    info!("Starting shred receiver on {:?}", socket.local_addr());

    let mut buffer = [0u8; MAX_PACKET_SIZE];
    let mut stats = ReceiveStats::default();

    loop {
        let (len, from) = match socket.recv_from(&mut buffer) {
            Ok(received) => received,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                error!("Receive error: {e}");
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        stats.received += 1;
        stats.maybe_log();

        let Some(shred) = parse_shred(&buffer[..len]) else {
            stats.invalid += 1;
            trace!("Non-shred packet: {len} bytes from {from}");
            continue;
        };
        trace!(
            "Shred slot:{} index:{} type:{:?} from {from}",
            shred.slot(),
            shred.index(),
            shred.shred_type()
        );

        match sender.try_send(Arc::new(shred)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => stats.dropped += 1,
            Err(TrySendError::Closed(_)) => {
                info!("Shred channel closed, stopping receiver");
                return;
            }
        }
    }
}

/// Counters for the shred receive loop. Owned by that one thread, so plain integers.
struct ReceiveStats {
    /// Packets read from the socket.
    received: u64,
    /// Packets that did not parse as a shred.
    invalid: u64,
    /// Shreds dropped because the consumer channel was full.
    dropped: u64,
    last_log: Instant,
    last_received: u64,
}

impl Default for ReceiveStats {
    fn default() -> Self {
        Self {
            received: 0,
            invalid: 0,
            dropped: 0,
            last_log: Instant::now(),
            last_received: 0,
        }
    }
}

impl ReceiveStats {
    fn maybe_log(&mut self) {
        if self.last_log.elapsed() >= LOG_INTERVAL {
            info!(
                "Shred stats: {} received ({} in last {}s), {} invalid, {} dropped",
                self.received,
                self.received - self.last_received,
                LOG_INTERVAL.as_secs(),
                self.invalid,
                self.dropped,
            );
            self.last_received = self.received;
            self.last_log = Instant::now();
        }
    }
}
