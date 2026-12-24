//! Native QUIC link layer for private Rustudio playtesting.
//!
//! Security model:
//! - Each [`Listener`] generates an ephemeral self-signed TLS 1.3 certificate and a
//!   separate cryptographically random 128-bit bearer admission key.
//! - [`Listener::invite`] encodes the SHA-256 fingerprint of the exact server leaf
//!   certificate followed by the 128-bit bearer key as 96 lowercase hex characters.
//! - [`Link::connect`] pins the exact server certificate during the TLS 1.3 handshake
//!   (rejecting any other certificate) and sends the bearer admission key only inside
//!   the encrypted QUIC connection before the peer is admitted to [`Listener::accept`].
//! - No invite strings, keys, or certificate material are written to logs or errors.
//!
//! Concurrency & framing:
//! - Each listener and each outbound client runs QUIC I/O on a dedicated single-threaded
//!   Tokio runtime thread so the game tick never blocks.
//! - Accepted [`Link`]s share ownership of the listener's runtime host, so dropping a
//!   [`Listener`] stops accepting new peers while keeping already-connected links alive.
//! - Reliable messages travel as 4-byte big-endian length-prefixed frames (max 64 MiB)
//!   over a single ordered bidirectional QUIC stream.
//! - Unreliable messages up to 1200 bytes travel as QUIC unreliable datagrams when the
//!   path MTU permits, falling back to the reliable stream otherwise.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rand::RngCore;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use tokio::sync::{mpsc, watch, Notify, OwnedSemaphorePermit, Semaphore};

/// Maximum payload size for reliable framed messages (64 MiB).
const MAX_RELIABLE_MSG_BYTES: usize = 64 * 1024 * 1024;
/// Maximum payload size sent as an unreliable QUIC datagram.
const MAX_UNRELIABLE_MSG_BYTES: usize = 1200;

/// Byte budget for bounded outbound/inbound reliable queues (must exceed `MAX_RELIABLE_MSG_BYTES`
/// so a single maximum-size message can always be enqueued without deadlocking).
const RELIABLE_QUEUE_BYTE_BUDGET: usize = MAX_RELIABLE_MSG_BYTES + 4 * 1024 * 1024;
/// Maximum number of queued outbound reliable messages per link.
const RELIABLE_TX_CAPACITY: usize = 512;
/// Maximum number of queued outbound unreliable datagrams per link.
const UNRELIABLE_TX_CAPACITY: usize = 256;
/// Maximum number of queued inbound reliable messages per link.
const RELIABLE_RX_CAPACITY: usize = 512;
/// Maximum number of queued inbound unreliable datagrams per link.
const UNRELIABLE_RX_CAPACITY: usize = 256;
/// Maximum number of authenticated peers waiting in `Listener::accept()`.
const ACCEPT_QUEUE_CAPACITY: usize = 64;
/// Maximum number of simultaneous unauthenticated peers in handshake/admission.
const MAX_CONCURRENT_PREAUTH: usize = 32;
/// Hard ceiling on total concurrent QUIC connections on a listener endpoint.
const MAX_CONCURRENT_CONNECTIONS: usize = 128;

/// Default deadline for an incoming peer to finish QUIC/TLS handshake + bearer admission.
const DEFAULT_PREAUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Default deadline for `Link::connect` to complete QUIC/TLS handshake + bearer admission.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Keep-alive interval to keep idle playtest links and NAT bindings alive.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// Idle timeout after which a silently vanished peer is declared disconnected.
const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum time a link writer waits for the peer to acknowledge a stream FIN on drop.
const SEND_FINISH_TIMEOUT: Duration = Duration::from_millis(150);
/// Maximum time the runtime waits for active link writers to flush before forced close.
const RUNTIME_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);
/// Brief window after `endpoint.close()` so `CONNECTION_CLOSE` frames leave the UDP socket.
const ENDPOINT_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(30);

/// ALPN identifier isolating Rustudio playtest QUIC connections.
const ALPN_PROTO: &[u8] = b"rustudio-play-v1";
/// Fixed synthetic SNI used for the ephemeral self-signed certificate (RFC 2606 `.invalid`).
const SERVER_SNI: &str = "rustudio-play.invalid";

/// Wire magic + protocol version sent by the client before its 128-bit bearer key.
const AUTH_MAGIC: [u8; 4] = *b"RPL4";
/// Wire acknowledgement sent by the server after bearer admission succeeds.
const AUTH_OK: [u8; 4] = *b"OKAY";
/// Length of the 128-bit bearer admission key in bytes.
const BEARER_KEY_LEN: usize = 16;
/// Length of the SHA-256 certificate pin in bytes.
const CERT_PIN_LEN: usize = 32;
/// Total decoded invite byte length: 32-byte cert pin + 16-byte bearer key.
const INVITE_RAW_LEN: usize = CERT_PIN_LEN + BEARER_KEY_LEN;
/// Total hex-encoded invite string length.
const INVITE_HEX_LEN: usize = INVITE_RAW_LEN * 2;

/// QUIC application error codes.
const CLOSE_NORMAL: u32 = 0;
const CLOSE_AUTH_FAILED: u32 = 1;
const CLOSE_AUTH_TIMEOUT: u32 = 2;
const CLOSE_SERVER_BUSY: u32 = 3;
const CLOSE_PROTOCOL_ERROR: u32 = 4;
const CLOSE_SHUTDOWN: u32 = 5;
const CLOSE_WRONG_VERSION: u32 = 6;

/// Limits for a listener that faces the internet (an exported game server).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PublicLimits {
    /// Open and pre-auth connections from one address (IPv6: one /64).
    pub per_source: usize,
    /// Connections open at once.
    pub total: usize,
    /// Largest reliable frame a peer may send.
    pub max_frame: usize,
}

#[derive(Clone)]
struct Admission {
    bearer_key: [u8; BEARER_KEY_LEN],
    preauth_timeout: Duration,
    max_preauth: usize,
    max_connections: usize,
    max_inbound_frame: usize,
    /// Set for public listeners, which also validate source addresses.
    sources: Option<(Arc<Sources>, usize)>,
}

#[derive(Default)]
struct Sources(Mutex<HashMap<IpAddr, usize>>);

/// One source's claim on a connection, released when the link is dropped.
struct SourceSlot {
    sources: Arc<Sources>,
    key: IpAddr,
}

/// An IPv6 host usually holds a whole /64.
fn source_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let mut octets = v6.octets();
            octets[8..].fill(0);
            IpAddr::V6(octets.into())
        }
        v4 => v4,
    }
}

impl Sources {
    fn claim(self: &Arc<Self>, ip: IpAddr, limit: usize) -> Option<SourceSlot> {
        let key = source_key(ip);
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let count = map.entry(key).or_insert(0);
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(SourceSlot { sources: Arc::clone(self), key })
    }
}

impl Drop for SourceSlot {
    fn drop(&mut self) {
        let mut map = self.sources.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.key);
            }
        }
    }
}

/// Private playtest QUIC listener.
///
/// Dropping a `Listener` immediately stops accepting new peers while keeping any
/// already-accepted [`Link`]s alive until those links are also dropped.
pub struct Listener {
    runtime: Arc<RuntimeHost>,
    local_addr: SocketAddr,
    invite: InviteSecret,
    accept_stop: watch::Sender<bool>,
    accepted_rx: Mutex<mpsc::Receiver<LinkChannels>>,
    /// A guest with this listener's key was turned away for its version.
    wrong_version: Arc<AtomicBool>,
}

impl fmt::Debug for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("addr", &self.local_addr)
            .field("invite", &"<redacted>")
            .finish()
    }
}

impl Listener {
    /// Bind a new QUIC playtest listener on `addr` with a fresh ephemeral self-signed
    /// certificate and a fresh random 128-bit bearer admission key.
    pub fn bind(addr: SocketAddr) -> Result<Self, String> {
        Self::bind_with_limits(addr, DEFAULT_PREAUTH_TIMEOUT, MAX_CONCURRENT_PREAUTH)
    }

    fn bind_with_limits(
        addr: SocketAddr,
        preauth_timeout: Duration,
        max_concurrent_preauth: usize,
    ) -> Result<Self, String> {
        let (cert_der, key_der, cert_pin) = generate_ephemeral_cert()?;
        let mut bearer_key = [0u8; BEARER_KEY_LEN];
        rand::rngs::OsRng.fill_bytes(&mut bearer_key);
        let admission = Admission {
            bearer_key,
            preauth_timeout,
            max_preauth: max_concurrent_preauth.max(1),
            max_connections: MAX_CONCURRENT_CONNECTIONS,
            max_inbound_frame: MAX_RELIABLE_MSG_BYTES,
            sources: None,
        };
        Self::start(addr, cert_der, key_der, cert_pin, admission)
    }

    /// Bind with a long-lived certificate (DER, PKCS#8 key) and admission key,
    /// for a server whose clients pinned both when they were exported.
    pub(crate) fn bind_identity(
        addr: SocketAddr,
        cert_der: Vec<u8>,
        key_der: Vec<u8>,
        key: [u8; BEARER_KEY_LEN],
        limits: PublicLimits,
    ) -> Result<Self, String> {
        let cert_pin = sha256(&cert_der);
        let admission = Admission {
            bearer_key: key,
            preauth_timeout: DEFAULT_PREAUTH_TIMEOUT,
            max_preauth: MAX_CONCURRENT_PREAUTH,
            max_connections: limits.total.max(1),
            max_inbound_frame: limits.max_frame.min(MAX_RELIABLE_MSG_BYTES),
            sources: Some((Arc::default(), limits.per_source.max(1))),
        };
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der));
        Self::start(addr, CertificateDer::from(cert_der), key_der, cert_pin, admission)
    }

    fn start(
        addr: SocketAddr,
        cert_der: CertificateDer<'static>,
        key_der: PrivateKeyDer<'static>,
        cert_pin: [u8; CERT_PIN_LEN],
        admission: Admission,
    ) -> Result<Self, String> {
        let udp = UdpSocket::bind(addr).map_err(|e| format!("failed to bind UDP socket: {e}"))?;
        let invite = InviteSecret::encode(&cert_pin, &admission.bearer_key);
        let server_config = build_server_config(cert_der, key_der, admission.max_preauth)?;
        let runtime = RuntimeHost::spawn("rustudio-play-srv", udp, Some(server_config))?;
        let local_addr = runtime
            .endpoint
            .local_addr()
            .map_err(|e| format!("failed to read bound address: {e}"))?;

        let (accept_stop, accept_stop_rx) = watch::channel(false);
        let (accepted_tx, accepted_rx) = mpsc::channel(ACCEPT_QUEUE_CAPACITY);

        let endpoint = runtime.endpoint.clone();
        let active_writers = Arc::clone(&runtime.active_writers);
        let writers_done = Arc::clone(&runtime.writers_done);
        let wrong_version = Arc::new(AtomicBool::new(false));
        runtime.handle.spawn(run_accept_loop(
            endpoint,
            admission,
            accept_stop_rx,
            accepted_tx,
            active_writers,
            writers_done,
            Arc::clone(&wrong_version),
        ));

        Ok(Self {
            runtime,
            local_addr,
            invite,
            accept_stop,
            accepted_rx: Mutex::new(accepted_rx),
            wrong_version,
        })
    }

    /// Whether an invited guest was turned away since the last call because
    /// it speaks another version of the protocol.
    pub(crate) fn take_wrong_version(&self) -> bool {
        self.wrong_version.swap(false, Ordering::Relaxed)
    }

    /// Return the hex-encoded invite string pinning this listener's certificate and
    /// carrying its 128-bit bearer admission key.
    pub fn invite(&self) -> String {
        self.invite.0.clone()
    }

    /// Return the local UDP socket address this listener is bound to.
    pub fn addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Non-blocking poll for the next authenticated incoming [`Link`].
    pub fn accept(&self) -> Option<Link> {
        let mut rx = self.accepted_rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.try_recv() {
            Ok(channels) => Some(Link {
                channels,
                _runtime: Arc::clone(&self.runtime),
            }),
            Err(_) => None,
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // Stop accepting any new incoming connections without disturbing already
        // established accepted links that still hold an Arc<RuntimeHost>.
        self.runtime.endpoint.set_server_config(None);
        let _ = self.accept_stop.send(true);
        // Drop any queued-but-unaccepted links so their connections close immediately.
        let mut rx = self.accepted_rx.lock().unwrap_or_else(|e| e.into_inner());
        rx.close();
        while let Ok(link) = rx.try_recv() {
            drop(link);
        }
    }
}

/// An authenticated, encrypted QUIC playtest connection.
///
/// Both [`Link::send`] and [`Link::recv`] are strictly non-blocking and safe to call
/// from the game tick. Dropping a `Link` triggers a clean, bounded disconnect shutdown.
pub struct Link {
    channels: LinkChannels,
    _runtime: Arc<RuntimeHost>,
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Link")
            .field("closed", &self.channels.closed.load(Ordering::Acquire))
            .finish()
    }
}

impl Link {
    /// Smoothed QUIC round trip, excluding Luau and replication work.
    pub(crate) fn rtt(&self) -> Duration {
        self.channels.connection.rtt()
    }

    pub(crate) fn peer_ip(&self) -> IpAddr {
        self.channels.connection.remote_address().ip()
    }

    /// Connect to a [`Listener::bind_identity`] server.
    pub(crate) fn connect_pinned(
        addr: SocketAddr,
        cert_pin: [u8; CERT_PIN_LEN],
        key: [u8; BEARER_KEY_LEN],
    ) -> Result<Self, String> {
        Self::connect(addr, &InviteSecret::encode(&cert_pin, &key).0)
    }

    /// Connect before the server's certificate is known, and return its
    /// SHA-256. The server has proved it holds that certificate's key; the
    /// caller decides whether it is the right one before sending anything.
    pub(crate) fn connect_any(
        addr: SocketAddr,
        key: [u8; BEARER_KEY_LEN],
        max_frame: usize,
    ) -> Result<(Self, [u8; CERT_PIN_LEN]), String> {
        let seen: Arc<Mutex<Option<[u8; CERT_PIN_LEN]>>> = Arc::default();
        let config = build_client_config(None, Arc::clone(&seen))?;
        let link = Self::connect_config(AUTH_MAGIC, addr, config, key, max_frame, DEFAULT_CONNECT_TIMEOUT)?;
        let pin = seen.lock().unwrap_or_else(|e| e.into_inner()).take();
        Ok((link, pin.ok_or("the server sent no certificate")?))
    }

    /// Connect to a playtest [`Listener`] at `addr`, pinning its certificate and presenting
    /// the bearer admission key from `invite`.
    pub fn connect(addr: SocketAddr, invite: &str) -> Result<Self, String> {
        Self::connect_with_timeout(addr, invite, DEFAULT_CONNECT_TIMEOUT)
    }

    fn connect_with_timeout(addr: SocketAddr, invite: &str, timeout: Duration) -> Result<Self, String> {
        Self::connect_speaking(AUTH_MAGIC, addr, invite, timeout)
    }

    fn connect_speaking(
        magic: [u8; 4],
        addr: SocketAddr,
        invite: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let (expected_pin, bearer_key) = parse_invite(invite)?;
        let client_config = build_client_config(Some(expected_pin), Arc::default())?;
        Self::connect_config(magic, addr, client_config, bearer_key, MAX_RELIABLE_MSG_BYTES, timeout)
    }

    fn connect_config(
        magic: [u8; 4],
        addr: SocketAddr,
        client_config: quinn::ClientConfig,
        bearer_key: [u8; BEARER_KEY_LEN],
        max_frame: usize,
        timeout: Duration,
    ) -> Result<Self, String> {
        let bind_addr = match addr {
            SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        let udp = UdpSocket::bind(bind_addr).map_err(|e| format!("failed to bind client socket: {e}"))?;
        let runtime = RuntimeHost::spawn("rustudio-play-cli", udp, None)?;

        let (done_tx, done_rx) = std_mpsc::sync_channel::<Result<LinkChannels, String>>(1);
        let endpoint = runtime.endpoint.clone();
        let active_writers = Arc::clone(&runtime.active_writers);
        let writers_done = Arc::clone(&runtime.writers_done);

        runtime.handle.spawn(async move {
            let res = client_handshake(
                endpoint,
                client_config,
                addr,
                magic,
                bearer_key,
                timeout,
                max_frame,
                active_writers,
                writers_done,
            )
            .await;
            let _ = done_tx.send(res);
        });

        match done_rx.recv() {
            Ok(Ok(channels)) => Ok(Self {
                channels,
                _runtime: runtime,
            }),
            Ok(Err(err)) => {
                drop(runtime);
                Err(err)
            }
            Err(_) => {
                drop(runtime);
                Err("connection task terminated unexpectedly".into())
            }
        }
    }

    /// Queue a message for transmission without blocking the caller.
    ///
    /// - When `unreliable` is `false`, the message is sent in order on the reliable
    ///   length-prefixed stream (maximum 64 MiB).
    /// - When `unreliable` is `true`, messages up to 1200 bytes are sent as QUIC
    ///   unreliable datagrams when the path MTU permits; larger messages (up to 64 MiB)
    ///   or datagrams exceeding the current path MTU fall back to the reliable stream.
    ///   If the bounded unreliable queue is full while the link is still alive, the
    ///   datagram is dropped instead of blocking.
    pub fn send(&self, bytes: Vec<u8>, unreliable: bool) -> Result<(), String> {
        if bytes.len() > MAX_RELIABLE_MSG_BYTES {
            return Err(format!(
                "message size {} exceeds maximum {} bytes",
                bytes.len(),
                MAX_RELIABLE_MSG_BYTES
            ));
        }
        if self.channels.closed.load(Ordering::Acquire) {
            return Err(self.channels.disconnect_reason());
        }

        if unreliable && bytes.len() <= MAX_UNRELIABLE_MSG_BYTES {
            let Some(tx) = self.channels.unreliable_tx.as_ref() else {
                return Err(self.channels.disconnect_reason());
            };
            match tx.try_send(bytes) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Unreliable congestion shedding: never block the game tick and never
                    // kill a healthy link over transient datagram bursts.
                    return Ok(());
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(self.channels.disconnect_reason());
                }
            }
        }

        let Some(tx) = self.channels.reliable_tx.as_ref() else {
            return Err(self.channels.disconnect_reason());
        };
        let cost = byte_permit_cost(bytes.len());
        let permit = self
            .channels
            .outbound_bytes
            .clone()
            .try_acquire_many_owned(cost)
            .map_err(|_| "outbound reliable queue byte budget full".to_string())?;
        match tx.try_send(OutboundReliable {
            data: bytes,
            _permit: permit,
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err("outbound reliable queue full".into()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(self.channels.disconnect_reason()),
        }
    }

    /// Room left on the outbound reliable queue: free message slots and
    /// free bytes. A sender pacing a long transfer waits while either is low.
    pub(crate) fn reliable_headroom(&self) -> (usize, usize) {
        let slots = self.channels.reliable_tx.as_ref().map_or(0, |tx| tx.capacity());
        (slots, self.channels.outbound_bytes.available_permits())
    }

    /// Bytes on the outbound reliable queue that have not been written yet.
    pub(crate) fn queued_bytes(&self) -> usize {
        RELIABLE_QUEUE_BYTE_BUDGET - self.channels.outbound_bytes.available_permits()
    }

    /// The connection has ended, whether or not anything is left to read.
    pub(crate) fn closed(&self) -> bool {
        self.channels.closed.load(Ordering::Acquire) || self.channels.connection.close_reason().is_some()
    }

    /// Non-blocking poll for the next inbound message (reliable or unreliable).
    ///
    /// Returns:
    /// - `Ok(Some(bytes))` when a message is ready,
    /// - `Ok(None)` when the link is alive and no message is queued,
    /// - `Err(reason)` once the link has disconnected and all buffered messages have been
    ///   drained.
    pub fn recv(&self) -> Result<Option<Vec<u8>>, String> {
        // Alternate polling priority between reliable and unreliable inbound queues so
        // heavy traffic on one cannot starve the other, while preserving FIFO order
        // within each queue.
        let reliable_first = self.channels.poll_toggle.fetch_xor(true, Ordering::Relaxed);

        let (first, second) = if reliable_first {
            (self.try_recv_reliable(), self.try_recv_unreliable())
        } else {
            (self.try_recv_unreliable(), self.try_recv_reliable())
        };

        match first {
            QueuePoll::Message(data) => Ok(Some(data)),
            QueuePoll::Empty => match second {
                QueuePoll::Message(data) => Ok(Some(data)),
                QueuePoll::Empty | QueuePoll::Disconnected => Ok(None),
            },
            QueuePoll::Disconnected => match second {
                QueuePoll::Message(data) => Ok(Some(data)),
                QueuePoll::Empty => Ok(None),
                QueuePoll::Disconnected => Err(self.channels.disconnect_reason()),
            },
        }
    }

    fn try_recv_reliable(&self) -> QueuePoll {
        let mut rx = self.channels.reliable_rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.try_recv() {
            Ok(msg) => QueuePoll::Message(msg.data),
            Err(mpsc::error::TryRecvError::Empty) => QueuePoll::Empty,
            Err(mpsc::error::TryRecvError::Disconnected) => QueuePoll::Disconnected,
        }
    }

    fn try_recv_unreliable(&self) -> QueuePoll {
        let mut rx = self.channels.unreliable_rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.try_recv() {
            Ok(data) => QueuePoll::Message(data),
            Err(mpsc::error::TryRecvError::Empty) => QueuePoll::Empty,
            Err(mpsc::error::TryRecvError::Disconnected) => QueuePoll::Disconnected,
        }
    }
}

enum QueuePoll {
    Message(Vec<u8>),
    Empty,
    Disconnected,
}

/// Wrapper preventing invite strings from leaking via `Debug`.
struct InviteSecret(String);

impl InviteSecret {
    fn encode(cert_pin: &[u8; CERT_PIN_LEN], bearer_key: &[u8; BEARER_KEY_LEN]) -> Self {
        let mut raw = [0u8; INVITE_RAW_LEN];
        raw[..CERT_PIN_LEN].copy_from_slice(cert_pin);
        raw[CERT_PIN_LEN..].copy_from_slice(bearer_key);
        Self(encode_hex(&raw))
    }
}

impl fmt::Debug for InviteSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

struct OutboundReliable {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

struct InboundReliable {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

/// Per-link channel endpoints owned by [`Link`] (or buffered inside `Listener`'s accept queue).
///
/// Kept free of `Arc<RuntimeHost>` so the runtime thread itself never holds a strong
/// reference to `RuntimeHost` and can never attempt to join itself in `Drop`.
struct LinkChannels {
    connection: quinn::Connection,
    reliable_tx: Option<mpsc::Sender<OutboundReliable>>,
    unreliable_tx: Option<mpsc::Sender<Vec<u8>>>,
    outbound_bytes: Arc<Semaphore>,
    reliable_rx: Mutex<mpsc::Receiver<InboundReliable>>,
    unreliable_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    poll_toggle: AtomicBool,
    closed: Arc<AtomicBool>,
    reason: Arc<Mutex<Option<String>>>,
    stop_readers: Arc<Notify>,
    source: Option<SourceSlot>,
}

impl LinkChannels {
    fn disconnect_reason(&self) -> String {
        self.reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "link disconnected".into())
    }
}

impl Drop for LinkChannels {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        // Dropping outbound senders tells the writer tasks to flush already-queued
        // reliable messages, send stream FIN, and cleanly close the QUIC connection.
        self.unreliable_tx.take();
        self.reliable_tx.take();
        // Wake and stop inbound reader tasks immediately; nobody can call `recv()` now.
        self.stop_readers.notify_waiters();
        let mut r_rx = self.reliable_rx.lock().unwrap_or_else(|e| e.into_inner());
        r_rx.close();
        while r_rx.try_recv().is_ok() {}
        let mut u_rx = self.unreliable_rx.lock().unwrap_or_else(|e| e.into_inner());
        u_rx.close();
        while u_rx.try_recv().is_ok() {}
    }
}

/// Ref-counted owner of the dedicated Tokio runtime thread and its `quinn::Endpoint`.
///
/// Only user-facing [`Listener`] and [`Link`] handles hold strong `Arc<RuntimeHost>`
/// references, guaranteeing `RuntimeHost::drop` always runs off the runtime thread.
struct RuntimeHost {
    handle: tokio::runtime::Handle,
    endpoint: quinn::Endpoint,
    active_writers: Arc<AtomicUsize>,
    writers_done: Arc<Notify>,
    shutdown_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    thread_exited: Arc<AtomicBool>,
}

impl RuntimeHost {
    fn spawn(
        thread_name: &str,
        udp: UdpSocket,
        server_config: Option<quinn::ServerConfig>,
    ) -> Result<Arc<Self>, String> {
        let (init_tx, init_rx) =
            std_mpsc::sync_channel::<Result<(tokio::runtime::Handle, quinn::Endpoint), String>>(1);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let active_writers = Arc::new(AtomicUsize::new(0));
        let writers_done = Arc::new(Notify::new());
        #[cfg(test)]
        let thread_exited = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let thread_exited_bg = Arc::clone(&thread_exited);

        let active_writers_bg = Arc::clone(&active_writers);
        let writers_done_bg = Arc::clone(&writers_done);

        let thread = thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                #[cfg(test)]
                struct ThreadExitGuard(Arc<AtomicBool>);
                #[cfg(test)]
                impl Drop for ThreadExitGuard {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                #[cfg(test)]
                let _exit_guard = ThreadExitGuard(thread_exited_bg);

                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("failed to create async runtime: {e}")));
                        return;
                    }
                };

                rt.block_on(async move {
                    let endpoint = match quinn::Endpoint::new(
                        quinn::EndpointConfig::default(),
                        server_config,
                        udp,
                        Arc::new(quinn::TokioRuntime),
                    ) {
                        Ok(ep) => ep,
                        Err(e) => {
                            let _ = init_tx.send(Err(format!("failed to create QUIC endpoint: {e}")));
                            return;
                        }
                    };

                    if init_tx
                        .send(Ok((tokio::runtime::Handle::current(), endpoint.clone())))
                        .is_err()
                    {
                        endpoint.close(quinn::VarInt::from_u32(CLOSE_SHUTDOWN), b"init aborted");
                        return;
                    }

                    // Keep the runtime alive until the final Listener/Link is dropped.
                    let _ = shutdown_rx.await;

                    // Allow active link writers a brief, bounded window to finish flushing
                    // queued reliable messages and sending stream FIN + CONNECTION_CLOSE.
                    let _ = tokio::time::timeout(RUNTIME_FLUSH_TIMEOUT, async {
                        loop {
                            let notified = writers_done_bg.notified();
                            if active_writers_bg.load(Ordering::Acquire) == 0 {
                                break;
                            }
                            notified.await;
                        }
                    })
                    .await;

                    // Close any remaining connections (e.g., stalled peers) and give Quinn
                    // a brief window to flush CONNECTION_CLOSE frames out the UDP socket.
                    endpoint.close(quinn::VarInt::from_u32(CLOSE_NORMAL), b"shutdown");
                    let _ = tokio::time::timeout(ENDPOINT_CLOSE_DRAIN_TIMEOUT, endpoint.wait_idle()).await;
                });
            })
            .map_err(|e| format!("failed to spawn runtime thread: {e}"))?;

        match init_rx.recv() {
            Ok(Ok((handle, endpoint))) => Ok(Arc::new(Self {
                handle,
                endpoint,
                active_writers,
                writers_done,
                shutdown_tx: Mutex::new(Some(shutdown_tx)),
                thread: Mutex::new(Some(thread)),
                #[cfg(test)]
                thread_exited,
            })),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err("runtime thread exited during initialization".into())
            }
        }
    }
}

impl Drop for RuntimeHost {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

struct ActiveWriterGuard {
    counter: Arc<AtomicUsize>,
    done: Arc<Notify>,
}

impl ActiveWriterGuard {
    fn enter(counter: Arc<AtomicUsize>, done: Arc<Notify>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter, done }
    }
}

impl Drop for ActiveWriterGuard {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.done.notify_waiters();
        }
    }
}

async fn run_accept_loop(
    endpoint: quinn::Endpoint,
    admission: Admission,
    mut stop_rx: watch::Receiver<bool>,
    accepted_tx: mpsc::Sender<LinkChannels>,
    active_writers: Arc<AtomicUsize>,
    writers_done: Arc<Notify>,
    wrong_version: Arc<AtomicBool>,
) {
    let preauth_sem = Arc::new(Semaphore::new(admission.max_preauth));

    loop {
        if *stop_rx.borrow() {
            break;
        }
        let incoming = tokio::select! {
            biased;
            _ = stop_rx.changed() => break,
            inc = endpoint.accept() => match inc {
                Some(inc) => inc,
                None => break,
            },
        };

        // A public listener makes the peer prove its address (a QUIC retry)
        // first, so spoofed packets can't take another source's slots.
        if admission.sources.is_some() && !incoming.remote_address_validated() {
            let _ = incoming.retry();
            continue;
        }
        // Immediately refuse if total open connections or in-flight pre-auth handshakes
        // are saturated so slow pre-auth peers cannot exhaust memory or block players.
        if endpoint.open_connections() >= admission.max_connections {
            incoming.refuse();
            continue;
        }
        let source = match &admission.sources {
            Some((sources, limit)) => match sources.claim(incoming.remote_address().ip(), *limit) {
                Some(slot) => Some(slot),
                None => {
                    incoming.refuse();
                    continue;
                }
            },
            None => None,
        };
        let Ok(preauth_permit) = preauth_sem.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };

        let admission = admission.clone();
        let accepted_tx = accepted_tx.clone();
        let stop_child = stop_rx.clone();
        let active_writers = Arc::clone(&active_writers);
        let writers_done = Arc::clone(&writers_done);
        let wrong_version = Arc::clone(&wrong_version);

        tokio::spawn(async move {
            let _preauth_permit = preauth_permit;
            handle_incoming_peer(
                incoming,
                admission,
                source,
                stop_child,
                accepted_tx,
                active_writers,
                writers_done,
                wrong_version,
            )
            .await;
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_peer(
    incoming: quinn::Incoming,
    admission: Admission,
    source: Option<SourceSlot>,
    mut stop_rx: watch::Receiver<bool>,
    accepted_tx: mpsc::Sender<LinkChannels>,
    active_writers: Arc<AtomicUsize>,
    writers_done: Arc<Notify>,
    wrong_version: Arc<AtomicBool>,
) {
    let deadline = tokio::time::Instant::now() + admission.preauth_timeout;

    let connecting = match incoming.accept() {
        Ok(c) => c,
        Err(_) => return,
    };

    let conn = tokio::select! {
        biased;
        _ = stop_rx.changed() => return,
        res = tokio::time::timeout_at(deadline, connecting) => match res {
            Ok(Ok(conn)) => conn,
            _ => return,
        },
    };

    // Perform admission strictly within the single overall pre-auth deadline so a peer
    // cannot stall indefinitely at handshake, stream-open, or partial-read stages.
    let admitted = tokio::select! {
        biased;
        _ = stop_rx.changed() => {
            conn.close(quinn::VarInt::from_u32(CLOSE_SHUTDOWN), b"listener closed");
            return;
        }
        res = tokio::time::timeout_at(deadline, server_admit_stream(&conn, &admission.bearer_key, &accepted_tx)) => res,
    };

    match admitted {
        Ok(Ok((send_stream, recv_stream, accept_permit))) => {
            let mut channels = spawn_link_io(
                conn,
                send_stream,
                recv_stream,
                admission.max_inbound_frame,
                active_writers,
                writers_done,
            );
            channels.source = source;
            accept_permit.send(channels);
        }
        Ok(Err(code)) => {
            if code == CLOSE_WRONG_VERSION {
                wrong_version.store(true, Ordering::Relaxed);
            }
            conn.close(quinn::VarInt::from_u32(code), b"admission rejected");
        }
        Err(_) => {
            conn.close(quinn::VarInt::from_u32(CLOSE_AUTH_TIMEOUT), b"preauth timeout");
        }
    }
}

async fn server_admit_stream<'a>(
    conn: &quinn::Connection,
    expected_key: &[u8; BEARER_KEY_LEN],
    accepted_tx: &'a mpsc::Sender<LinkChannels>,
) -> Result<(quinn::SendStream, quinn::RecvStream, mpsc::Permit<'a, LinkChannels>), u32> {
    let (mut send_stream, mut recv_stream) = conn.accept_bi().await.map_err(|_| CLOSE_AUTH_FAILED)?;

    let mut auth_buf = [0u8; AUTH_MAGIC.len() + BEARER_KEY_LEN];
    read_exact_stream(&mut recv_stream, &mut auth_buf)
        .await
        .map_err(|_| CLOSE_AUTH_FAILED)?;

    let (magic, key) = auth_buf.split_at(AUTH_MAGIC.len());
    if !ct_eq(key, expected_key) {
        return Err(CLOSE_AUTH_FAILED);
    }
    if magic != AUTH_MAGIC {
        return Err(CLOSE_WRONG_VERSION);
    }

    // Reserve an accept-queue slot BEFORE sending AUTH_OK so we never confirm admission
    // for a peer we cannot enqueue.
    let permit = match accepted_tx.try_reserve() {
        Ok(permit) => permit,
        Err(mpsc::error::TrySendError::Full(_)) => return Err(CLOSE_SERVER_BUSY),
        Err(mpsc::error::TrySendError::Closed(_)) => return Err(CLOSE_SHUTDOWN),
    };

    send_stream.write_all(&AUTH_OK).await.map_err(|_| CLOSE_AUTH_FAILED)?;

    Ok((send_stream, recv_stream, permit))
}

/// What a guest is told when the host turned it away. The host has the pinned
/// certificate, and the key came in the same invite, so a host that rejects
/// the guest without a reason (older ones never give one) is most likely of
/// another version.
async fn rejection(conn: &quinn::Connection) -> String {
    let code = match conn.closed().await {
        quinn::ConnectionError::ApplicationClosed(close) => close.error_code.into_inner(),
        e => return format!("connection lost while joining: {e}"),
    };
    const SAME_VERSION: &str = "use the same version of Rustudio on both computers";
    match u32::try_from(code) {
        Ok(CLOSE_WRONG_VERSION) => format!("the host runs a different version of Rustudio: {SAME_VERSION}"),
        Ok(CLOSE_AUTH_FAILED) => {
            format!("the host turned this player away, probably because it runs a different version: {SAME_VERSION}")
        }
        Ok(CLOSE_SERVER_BUSY) => "the host has too many players joining: try again".into(),
        Ok(CLOSE_SHUTDOWN) => "the host stopped".into(),
        _ => "server rejected admission".into(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn client_handshake(
    endpoint: quinn::Endpoint,
    client_config: quinn::ClientConfig,
    addr: SocketAddr,
    magic: [u8; 4],
    bearer_key: [u8; BEARER_KEY_LEN],
    timeout: Duration,
    max_frame: usize,
    active_writers: Arc<AtomicUsize>,
    writers_done: Arc<Notify>,
) -> Result<LinkChannels, String> {
    let connecting = endpoint
        .connect_with(client_config, addr, SERVER_SNI)
        .map_err(|e| format!("failed to initiate QUIC connection: {e}"))?;

    let deadline = tokio::time::Instant::now() + timeout;

    let conn = tokio::time::timeout_at(deadline, connecting)
        .await
        .map_err(|_| "connection timed out".to_string())?
        .map_err(|e| format!("QUIC handshake failed: {e}"))?;

    let auth_res = tokio::time::timeout_at(deadline, async {
        let (mut send_stream, mut recv_stream) = conn
            .open_bi()
            .await
            .map_err(|e| format!("failed to open control stream: {e}"))?;

        let mut auth_msg = [0u8; AUTH_MAGIC.len() + BEARER_KEY_LEN];
        auth_msg[..AUTH_MAGIC.len()].copy_from_slice(&magic);
        auth_msg[AUTH_MAGIC.len()..].copy_from_slice(&bearer_key);
        send_stream
            .write_all(&auth_msg)
            .await
            .map_err(|_| "failed to send admission credentials".to_string())?;

        let mut ack = [0u8; AUTH_OK.len()];
        if read_exact_stream(&mut recv_stream, &mut ack).await.is_err() {
            return Err(rejection(&conn).await);
        }

        if !ct_eq(&ack, &AUTH_OK) {
            return Err("invalid admission response from server".to_string());
        }

        Ok::<_, String>((send_stream, recv_stream))
    })
    .await;

    match auth_res {
        Ok(Ok((send_stream, recv_stream))) => Ok(spawn_link_io(
            conn,
            send_stream,
            recv_stream,
            max_frame.min(MAX_RELIABLE_MSG_BYTES),
            active_writers,
            writers_done,
        )),
        Ok(Err(err)) => {
            conn.close(quinn::VarInt::from_u32(CLOSE_AUTH_FAILED), b"auth failed");
            Err(err)
        }
        Err(_) => {
            conn.close(quinn::VarInt::from_u32(CLOSE_AUTH_TIMEOUT), b"connect timeout");
            Err("connection admission timed out".into())
        }
    }
}

fn spawn_link_io(
    conn: quinn::Connection,
    mut send_stream: quinn::SendStream,
    mut recv_stream: quinn::RecvStream,
    max_inbound_frame: usize,
    active_writers: Arc<AtomicUsize>,
    writers_done: Arc<Notify>,
) -> LinkChannels {
    let (outbound_rel_tx, mut outbound_rel_rx) = mpsc::channel::<OutboundReliable>(RELIABLE_TX_CAPACITY);
    let (outbound_unrel_tx, mut outbound_unrel_rx) = mpsc::channel::<Vec<u8>>(UNRELIABLE_TX_CAPACITY);
    let outbound_bytes = Arc::new(Semaphore::new(RELIABLE_QUEUE_BYTE_BUDGET));

    let (inbound_rel_tx, inbound_rel_rx) = mpsc::channel::<InboundReliable>(RELIABLE_RX_CAPACITY);
    let (inbound_unrel_tx, inbound_unrel_rx) = mpsc::channel::<Vec<u8>>(UNRELIABLE_RX_CAPACITY);
    let inbound_bytes = Arc::new(Semaphore::new(RELIABLE_QUEUE_BYTE_BUDGET));

    let closed = Arc::new(AtomicBool::new(false));
    let reason = Arc::new(Mutex::new(None::<String>));
    let stop_readers = Arc::new(Notify::new());

    // 1. Dedicated unreliable datagram writer task so large reliable writes never
    //    head-of-line block small unreliable datagrams.
    {
        let conn_u = conn.clone();
        let fallback_tx = outbound_rel_tx.clone();
        let fallback_bytes = Arc::clone(&outbound_bytes);
        let closed_u = Arc::clone(&closed);
        let reason_u = Arc::clone(&reason);
        tokio::spawn(async move {
            loop {
                let data = tokio::select! {
                    biased;
                    _ = conn_u.closed() => {
                        record_disconnect(&closed_u, &reason_u, format_conn_close(&conn_u));
                        break;
                    }
                    msg = outbound_unrel_rx.recv() => match msg {
                        Some(msg) => msg,
                        None => break,
                    },
                };

                let fits_datagram = conn_u.max_datagram_size().is_some_and(|max| data.len() <= max);
                if fits_datagram {
                    match conn_u.send_datagram(data.into()) {
                        Ok(()) => {}
                        Err(
                            quinn::SendDatagramError::TooLarge
                            | quinn::SendDatagramError::Disabled
                            | quinn::SendDatagramError::UnsupportedByPeer,
                        ) => {
                            // Transient path MTU drop during send; unreliable datagram may be dropped.
                        }
                        Err(quinn::SendDatagramError::ConnectionLost(e)) => {
                            record_disconnect(&closed_u, &reason_u, format!("connection lost: {e}"));
                            break;
                        }
                    }
                } else {
                    // Path MTU is currently smaller than this <=1200-byte payload;
                    // fall back to the reliable stream if budget permits.
                    let cost = byte_permit_cost(data.len());
                    if let Ok(permit) = fallback_bytes.clone().try_acquire_many_owned(cost) {
                        let _ = fallback_tx.try_send(OutboundReliable { data, _permit: permit });
                    }
                }
            }
            // Dropping `fallback_tx` here allows the reliable writer task to observe
            // channel closure once `Link::drop` has also dropped its sender.
        });
    }

    // 2. Reliable ordered writer task. Holds an `ActiveWriterGuard` so `RuntimeHost::drop`
    //    lets final queued reliable messages flush and send FIN before shutting down.
    {
        let conn_w = conn.clone();
        let closed_w = Arc::clone(&closed);
        let reason_w = Arc::clone(&reason);
        let guard = ActiveWriterGuard::enter(active_writers, writers_done);
        tokio::spawn(async move {
            let _guard = guard;
            let mut wrote_any = false;
            let mut local_shutdown = false;

            loop {
                let msg = tokio::select! {
                    biased;
                    msg = outbound_rel_rx.recv() => match msg {
                        Some(msg) => msg,
                        None => {
                            local_shutdown = true;
                            break;
                        }
                    },
                    _ = conn_w.closed() => {
                        record_disconnect(&closed_w, &reason_w, format_conn_close(&conn_w));
                        break;
                    }
                };

                let len_prefix = (msg.data.len() as u32).to_be_bytes();
                if let Err(e) = send_stream.write_all(&len_prefix).await {
                    record_disconnect(&closed_w, &reason_w, format!("reliable write failed: {e}"));
                    conn_w.close(quinn::VarInt::from_u32(CLOSE_PROTOCOL_ERROR), b"write error");
                    break;
                }
                if !msg.data.is_empty() {
                    if let Err(e) = send_stream.write_all(&msg.data).await {
                        record_disconnect(&closed_w, &reason_w, format!("reliable write failed: {e}"));
                        conn_w.close(quinn::VarInt::from_u32(CLOSE_PROTOCOL_ERROR), b"write error");
                        break;
                    }
                }
                wrote_any = true;
            }

            if local_shutdown && conn_w.close_reason().is_none() {
                let _ = send_stream.finish();
                if wrote_any {
                    // Wait briefly for the peer to acknowledge all buffered stream frames
                    // and the FIN so final messages are not lost to an immediate
                    // CONNECTION_CLOSE.
                    let _ = tokio::time::timeout(SEND_FINISH_TIMEOUT, send_stream.stopped()).await;
                } else {
                    let _ = tokio::time::timeout(Duration::from_millis(30), send_stream.stopped()).await;
                }
                conn_w.close(quinn::VarInt::from_u32(CLOSE_NORMAL), b"closed");
            }
        });
    }

    // 3. Reliable ordered reader task.
    {
        let conn_r = conn.clone();
        let closed_r = Arc::clone(&closed);
        let reason_r = Arc::clone(&reason);
        let stop_r = Arc::clone(&stop_readers);
        let inbound_bytes_r = Arc::clone(&inbound_bytes);
        tokio::spawn(async move {
            loop {
                let frame_len = tokio::select! {
                    biased;
                    _ = stop_r.notified() => break,
                    res = read_frame_length(&mut recv_stream) => res,
                };

                let len = match frame_len.and_then(|len| {
                    (len <= max_inbound_frame).then_some(len).ok_or(ReadFrameError::TooLarge)
                }) {
                    Ok(len) => len,
                    Err(ReadFrameError::CleanEof) => {
                        record_disconnect(&closed_r, &reason_r, "peer disconnected".into());
                        conn_r.close(quinn::VarInt::from_u32(CLOSE_NORMAL), b"peer finished");
                        break;
                    }
                    Err(ReadFrameError::TooLarge) => {
                        record_disconnect(
                            &closed_r,
                            &reason_r,
                            format!("protocol error: frame exceeds the {max_inbound_frame} byte limit"),
                        );
                        conn_r.close(quinn::VarInt::from_u32(CLOSE_PROTOCOL_ERROR), b"frame too large");
                        break;
                    }
                    Err(ReadFrameError::Io(msg)) => {
                        record_disconnect(&closed_r, &reason_r, msg);
                        conn_r.close(quinn::VarInt::from_u32(CLOSE_PROTOCOL_ERROR), b"read error");
                        break;
                    }
                };

                // Acquire byte budget BEFORE allocating the frame payload so a stalled
                // game tick backpressures QUIC stream flow control without OOM.
                let cost = byte_permit_cost(len);
                let permit = tokio::select! {
                    biased;
                    _ = stop_r.notified() => break,
                    _ = conn_r.closed() => {
                        record_disconnect(&closed_r, &reason_r, format_conn_close(&conn_r));
                        break;
                    }
                    res = inbound_bytes_r.clone().acquire_many_owned(cost) => match res {
                        Ok(p) => p,
                        Err(_) => break,
                    },
                };

                let payload = tokio::select! {
                    biased;
                    _ = stop_r.notified() => break,
                    res = read_frame_payload(&mut recv_stream, len) => match res {
                        Ok(data) => data,
                        Err(msg) => {
                            record_disconnect(&closed_r, &reason_r, msg);
                            conn_r.close(
                                quinn::VarInt::from_u32(CLOSE_PROTOCOL_ERROR),
                                b"payload read error",
                            );
                            break;
                        }
                    },
                };

                let send_res = tokio::select! {
                    biased;
                    _ = stop_r.notified() => break,
                    res = inbound_rel_tx.send(InboundReliable {
                        data: payload,
                        _permit: permit,
                    }) => res,
                };
                if send_res.is_err() {
                    break;
                }
            }
        });
    }

    // 4. Unreliable datagram reader task.
    {
        let conn_d = conn.clone();
        let closed_d = Arc::clone(&closed);
        let reason_d = Arc::clone(&reason);
        let stop_d = Arc::clone(&stop_readers);
        tokio::spawn(async move {
            loop {
                let dgram = tokio::select! {
                    biased;
                    _ = stop_d.notified() => break,
                    res = conn_d.read_datagram() => match res {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            record_disconnect(
                                &closed_d,
                                &reason_d,
                                format!("connection closed: {e}"),
                            );
                            break;
                        }
                    },
                };

                if dgram.len() > MAX_UNRELIABLE_MSG_BYTES {
                    continue;
                }
                match inbound_unrel_tx.try_send(dgram.to_vec()) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        // Drop excess unreliable datagrams instead of stalling reliable traffic.
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });
    }

    LinkChannels {
        connection: conn,
        reliable_tx: Some(outbound_rel_tx),
        unreliable_tx: Some(outbound_unrel_tx),
        outbound_bytes,
        reliable_rx: Mutex::new(inbound_rel_rx),
        unreliable_rx: Mutex::new(inbound_unrel_rx),
        poll_toggle: AtomicBool::new(false),
        closed,
        reason,
        stop_readers,
        source: None,
    }
}

fn record_disconnect(closed: &AtomicBool, reason_slot: &Mutex<Option<String>>, reason: String) {
    let mut guard = reason_slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(reason);
    }
    closed.store(true, Ordering::Release);
}

fn format_conn_close(conn: &quinn::Connection) -> String {
    match conn.close_reason() {
        Some(err) => format!("connection closed: {err}"),
        None => "link disconnected".into(),
    }
}

fn byte_permit_cost(len: usize) -> u32 {
    len.clamp(1, RELIABLE_QUEUE_BYTE_BUDGET) as u32
}

enum ReadFrameError {
    CleanEof,
    TooLarge,
    Io(String),
}

async fn read_frame_length(recv: &mut quinn::RecvStream) -> Result<usize, ReadFrameError> {
    let mut len_buf = [0u8; 4];
    let mut read = 0usize;
    while read < len_buf.len() {
        match recv.read(&mut len_buf[read..]).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => read += n,
            Ok(None) => {
                return if read == 0 {
                    Err(ReadFrameError::CleanEof)
                } else {
                    Err(ReadFrameError::Io("truncated frame header".into()))
                };
            }
            Err(e) => return Err(ReadFrameError::Io(format!("stream read error: {e}"))),
        }
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_RELIABLE_MSG_BYTES {
        return Err(ReadFrameError::TooLarge);
    }
    Ok(len)
}

async fn read_frame_payload(recv: &mut quinn::RecvStream, len: usize) -> Result<Vec<u8>, String> {
    if len == 0 {
        return Ok(Vec::new());
    }
    // Grow lazily from at most 64 KiB so a truncated oversized length prefix does not
    // force an upfront 64 MiB allocation.
    let mut out = Vec::with_capacity(len.min(64 * 1024));
    let mut buf = [0u8; 16 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let chunk = remaining.min(buf.len());
        match recv.read(&mut buf[..chunk]).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => {
                out.extend_from_slice(&buf[..n]);
                remaining -= n;
            }
            Ok(None) => return Err("truncated frame payload".into()),
            Err(e) => return Err(format!("stream read error: {e}")),
        }
    }
    Ok(out)
}

async fn read_exact_stream(recv: &mut quinn::RecvStream, buf: &mut [u8]) -> Result<(), ()> {
    let mut read = 0usize;
    while read < buf.len() {
        match recv.read(&mut buf[read..]).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => read += n,
            Ok(None) | Err(_) => return Err(()),
        }
    }
    Ok(())
}

fn generate_ephemeral_cert() -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>, [u8; CERT_PIN_LEN]), String>
{
    let mut params = rcgen::CertificateParams::new(vec![SERVER_SNI.to_string()])
        .map_err(|e| format!("failed to build certificate parameters: {e}"))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| format!("failed to generate server keypair: {e}"))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| format!("failed to sign ephemeral certificate: {e}"))?;

    let cert_der = cert.der().clone();
    let pin = sha256(cert_der.as_ref());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
    Ok((cert_der, key_der, pin))
}

fn build_transport_config() -> quinn::TransportConfig {
    let mut tc = quinn::TransportConfig::default();
    tc.keep_alive_interval(Some(KEEP_ALIVE_INTERVAL));
    if let Ok(idle) = MAX_IDLE_TIMEOUT.try_into() {
        tc.max_idle_timeout(Some(idle));
    }
    // Only the single ordered bidirectional control/data stream is permitted.
    tc.max_concurrent_bidi_streams(1u32.into());
    tc.max_concurrent_uni_streams(0u32.into());
    tc.datagram_receive_buffer_size(Some(1024 * 1024));
    tc.datagram_send_buffer_size(1024 * 1024);
    tc.stream_receive_window((4u32 * 1024 * 1024).into());
    tc.receive_window((8u32 * 1024 * 1024).into());
    tc
}

fn build_server_config(
    cert_der: CertificateDer<'static>,
    key_der: PrivateKeyDer<'static>,
    max_incoming: usize,
) -> Result<quinn::ServerConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("failed to configure server TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|e| format!("failed to install server certificate: {e}"))?;
    tls.alpn_protocols = vec![ALPN_PROTO.to_vec()];
    // Disable 0-RTT early data to avoid replay surface on private playtest admission.
    tls.max_early_data_size = 0;

    let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|e| format!("failed to build QUIC server crypto config: {e}"))?;
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_tls));
    server_cfg.transport_config(Arc::new(build_transport_config()));
    server_cfg.max_incoming(max_incoming);
    server_cfg.incoming_buffer_size(64 * 1024);
    server_cfg.incoming_buffer_size_total(2 * 1024 * 1024);
    Ok(server_cfg)
}

/// `expected` None accepts any certificate and records it in `seen`.
fn build_client_config(
    expected: Option<[u8; CERT_PIN_LEN]>,
    seen: Arc<Mutex<Option<[u8; CERT_PIN_LEN]>>>,
) -> Result<quinn::ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let algs = provider.signature_verification_algorithms;
    let verifier = Arc::new(PinnedServerCertVerifier {
        expected_sha256: expected,
        seen,
        algs,
    });

    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("failed to configure client TLS: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN_PROTO.to_vec()];
    tls.enable_early_data = false;

    let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|e| format!("failed to build QUIC client crypto config: {e}"))?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
    client_cfg.transport_config(Arc::new(build_transport_config()));
    Ok(client_cfg)
}

/// Verifies that the server presents the exact pinned leaf certificate and proves
/// possession of its private key in the TLS 1.3 handshake.
struct PinnedServerCertVerifier {
    expected_sha256: Option<[u8; CERT_PIN_LEN]>,
    seen: Arc<Mutex<Option<[u8; CERT_PIN_LEN]>>>,
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl fmt::Debug for PinnedServerCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedServerCertVerifier")
            .field("expected_sha256", &"<redacted>")
            .finish()
    }
}

impl ServerCertVerifier for PinnedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if !intermediates.is_empty() {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ));
        }
        let actual = sha256(end_entity.as_ref());
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(actual);
        if self.expected_sha256.is_none_or(|pin| ct_eq(&actual, &pin)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not supported by QUIC".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let suite = rustls::crypto::ring::cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .expect("TLS 1.3 SHA-256 cipher suite");
    let digest = suite.common.hash_provider.hash(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_invite(invite: &str) -> Result<([u8; CERT_PIN_LEN], [u8; BEARER_KEY_LEN]), String> {
    let trimmed = invite.trim();
    if trimmed.len() != INVITE_HEX_LEN {
        return Err("invalid invite format".into());
    }
    let bytes = trimmed.as_bytes();
    let mut raw = [0u8; INVITE_RAW_LEN];
    for i in 0..INVITE_RAW_LEN {
        let hi = decode_hex_nibble(bytes[i * 2]).ok_or_else(|| "invalid invite format".to_string())?;
        let lo = decode_hex_nibble(bytes[i * 2 + 1]).ok_or_else(|| "invalid invite format".to_string())?;
        raw[i] = (hi << 4) | lo;
    }
    let mut cert_pin = [0u8; CERT_PIN_LEN];
    let mut bearer_key = [0u8; BEARER_KEY_LEN];
    cert_pin.copy_from_slice(&raw[..CERT_PIN_LEN]);
    bearer_key.copy_from_slice(&raw[CERT_PIN_LEN..]);
    Ok((cert_pin, bearer_key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn loopback_v4() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
    }

    fn wait_accept(listener: &Listener, timeout: Duration) -> Link {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(link) = listener.accept() {
                return link;
            }
            assert!(Instant::now() < deadline, "timed out waiting for listener.accept()");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_recv(link: &Link, timeout: Duration) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match link.recv() {
                Ok(Some(msg)) => return Ok(msg),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        panic!("timed out waiting for link.recv()");
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn wait_disconnect(link: &Link, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            match link.recv() {
                Ok(Some(_)) => continue,
                Ok(None) => {
                    assert!(Instant::now() < deadline, "timed out waiting for disconnect error");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return e,
            }
        }
    }

    fn tamper_hex_byte(hex: &str, byte_idx: usize) -> String {
        let mut bytes = hex.as_bytes().to_vec();
        let pos = byte_idx * 2;
        bytes[pos] = if bytes[pos] == b'0' { b'1' } else { b'0' };
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn listener_and_link_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Listener>();
        assert_send::<Link>();
    }

    #[test]
    fn sha256_and_hex_and_ct_eq_vectors() {
        assert_eq!(
            encode_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            encode_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(ct_eq(b"hello", b"hello"));
        assert!(!ct_eq(b"hello", b"hellx"));
        assert!(!ct_eq(b"hello", b"hell"));

        assert!(parse_invite("").is_err());
        assert!(parse_invite("abcd").is_err());
        assert!(parse_invite(&"z".repeat(INVITE_HEX_LEN)).is_err());
    }

    #[test]
    fn invite_is_hex_unique_and_redacted_in_debug() {
        let l1 = Listener::bind(loopback_v4()).unwrap();
        let l2 = Listener::bind(loopback_v4()).unwrap();
        let i1 = l1.invite();
        let i2 = l2.invite();

        assert_eq!(i1.len(), INVITE_HEX_LEN);
        assert!(i1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(i1, i2);
        assert_ne!(l1.addr().port(), 0);
        assert!(l1.accept().is_none());

        let dbg = format!("{l1:?}");
        assert!(!dbg.contains(&i1));
        assert!(!dbg.contains(&i1[..16]));
        assert!(!dbg.contains(&i1[64..]));
    }

    #[test]
    fn reliable_ordered_and_large_messages() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let client = Link::connect(listener.addr(), &listener.invite()).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));

        // Empty message + ordered sequence.
        client.send(Vec::new(), false).unwrap();
        for i in 0u32..50 {
            client.send(i.to_be_bytes().to_vec(), false).unwrap();
        }
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), Vec::<u8>::new());
        for i in 0u32..50 {
            assert_eq!(
                wait_recv(&server, Duration::from_secs(2)).unwrap(),
                i.to_be_bytes().to_vec()
            );
        }

        // Large multi-MiB reliable payload (2 MiB).
        let big: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
        server.send(big.clone(), false).unwrap();
        let got = wait_recv(&client, Duration::from_secs(5)).unwrap();
        assert_eq!(got, big);

        // Over-64-MiB message is rejected without disconnecting a healthy link.
        let oversized = vec![0u8; MAX_RELIABLE_MSG_BYTES + 1];
        assert!(client.send(oversized, false).is_err());

        client.send(b"still-alive".to_vec(), false).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"still-alive");
    }

    #[test]
    fn unreliable_datagrams_and_large_fallback() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let client = Link::connect(listener.addr(), &listener.invite()).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));

        // Small unreliable datagrams both directions (including 0-byte and <=1200-byte).
        client.send(b"ping-dgram".to_vec(), true).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"ping-dgram");

        server.send(vec![0x5a; 800], true).unwrap();
        assert_eq!(wait_recv(&client, Duration::from_secs(2)).unwrap(), vec![0x5a; 800]);

        // Unreliable payload at exactly 1200 bytes (datagram or reliable fallback depending
        // on current path MTU) still arrives intact.
        let boundary = vec![0x33; MAX_UNRELIABLE_MSG_BYTES];
        client.send(boundary.clone(), true).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), boundary);

        // Unreliable payload > 1200 bytes seamlessly falls back to the reliable stream.
        let over_mtu = vec![0x77; 2048];
        server.send(over_mtu.clone(), true).unwrap();
        assert_eq!(wait_recv(&client, Duration::from_secs(2)).unwrap(), over_mtu);

        // Unreliable payload > 64 MiB is rejected.
        assert!(client.send(vec![0u8; MAX_RELIABLE_MSG_BYTES + 1], true).is_err());
    }

    #[test]
    fn rejects_wrong_cert_pin_and_wrong_bearer_key() {
        let listener_a = Listener::bind(loopback_v4()).unwrap();
        let listener_b = Listener::bind(loopback_v4()).unwrap();

        // 1. Wrong server certificate pin (invite from B against A's address).
        let err = Link::connect(listener_a.addr(), &listener_b.invite()).unwrap_err();
        assert!(!err.contains(&listener_b.invite()));
        assert!(listener_a.accept().is_none());

        // 2. Correct cert pin, tampered 128-bit bearer admission key.
        let bad_key_invite = tamper_hex_byte(&listener_a.invite(), CERT_PIN_LEN);
        let err = Link::connect(listener_a.addr(), &bad_key_invite).unwrap_err();
        assert!(!err.contains(&bad_key_invite));
        assert!(!err.contains(&listener_a.invite()));
        // (hosts that do not tell a wrong version from a wrong key say no more)
        assert!(err.contains("different version"), "{err}");
        assert!(!listener_a.take_wrong_version(), "only an invited guest is reported");

        // Give server a moment and verify no link was admitted.
        thread::sleep(Duration::from_millis(50));
        assert!(listener_a.accept().is_none());

        // 3. Valid invite still works immediately afterwards.
        let ok_client = Link::connect(listener_a.addr(), &listener_a.invite()).unwrap();
        let ok_server = wait_accept(&listener_a, Duration::from_secs(2));
        ok_client.send(b"ok".to_vec(), false).unwrap();
        assert_eq!(wait_recv(&ok_server, Duration::from_secs(2)).unwrap(), b"ok");
    }

    /// A guest of another version is told so at once, and so is the host.
    #[test]
    fn another_version_is_turned_away_with_the_reason() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let started = Instant::now();
        for magic in [*b"RPL2", *b"RPL3", *b"RPL9"] {
            let err = Link::connect_speaking(magic, listener.addr(), &listener.invite(), Duration::from_secs(5));
            let err = err.unwrap_err();
            assert!(err.contains("the host runs a different version of Rustudio"), "{err}");
            assert!(listener.take_wrong_version());
            assert!(!listener.take_wrong_version(), "told once");
        }
        assert!(started.elapsed() < Duration::from_secs(2), "no wait for the timeout");
        assert!(listener.accept().is_none());
        Link::connect(listener.addr(), &listener.invite()).unwrap();
        assert!(!listener.take_wrong_version());
    }

    #[test]
    fn connected_link_survives_listener_drop_and_rejects_new_peers() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let addr = listener.addr();
        let invite = listener.invite();

        let client = Link::connect(addr, &invite).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));

        // Drop the Listener while the accepted Link is still active.
        drop(listener);

        // Existing connected link MUST remain alive and usable in both directions.
        server.send(b"after-listener-drop".to_vec(), false).unwrap();
        assert_eq!(
            wait_recv(&client, Duration::from_secs(2)).unwrap(),
            b"after-listener-drop"
        );
        client.send(b"client-reply".to_vec(), true).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"client-reply");

        // New connections to the dropped listener's address must be rejected.
        assert!(Link::connect_with_timeout(addr, &invite, Duration::from_millis(300)).is_err());

        // Existing link is STILL alive even after rejected newcomer.
        server.send(b"still-working".to_vec(), false).unwrap();
        assert_eq!(wait_recv(&client, Duration::from_secs(2)).unwrap(), b"still-working");
    }

    #[test]
    fn clean_disconnect_delivers_final_message_then_reports_error() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let client = Link::connect(listener.addr(), &listener.invite()).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));

        // Client sends a final reliable message and immediately drops.
        client.send(b"final-goodbye".to_vec(), false).unwrap();
        drop(client);

        // Server must receive the buffered final message BEFORE observing disconnect.
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"final-goodbye");
        let _reason = wait_disconnect(&server, Duration::from_secs(2));
        // Subsequent send/recv on the dead link also return Err.
        assert!(server.recv().is_err());
        assert!(server.send(b"nope".to_vec(), false).is_err());
        assert!(server.send(b"nope".to_vec(), true).is_err());
    }

    #[test]
    fn slow_preauth_peers_do_not_block_legitimate_clients_and_time_out() {
        let listener = Listener::bind_with_limits(loopback_v4(), Duration::from_millis(250), 2).unwrap();
        let addr = listener.addr();
        let invite = listener.invite();
        let (cert_pin, _) = parse_invite(&invite).unwrap();

        // Spawn 2 slow pre-auth raw QUIC peers that complete TLS and stall (saturating
        // the 2-slot pre-auth semaphore): one opens no stream, one sends 3 partial bytes.
        let slow_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (stalled_tx, stalled_rx) = std_mpsc::sync_channel::<()>(2);
        let (closed_tx, closed_rx) = std_mpsc::sync_channel::<()>(2);

        let slow_thread = thread::spawn(move || {
            slow_rt.block_on(async move {
                let udp = UdpSocket::bind(loopback_v4()).unwrap();
                let mut ep = quinn::Endpoint::new(
                    quinn::EndpointConfig::default(),
                    None,
                    udp,
                    Arc::new(quinn::TokioRuntime),
                )
                .unwrap();
                ep.set_default_client_config(build_client_config(Some(cert_pin), Default::default()).unwrap());

                // Peer 1: completes QUIC/TLS, never opens a stream.
                let c1 = ep.connect(addr, SERVER_SNI).unwrap().await.unwrap();
                let _ = stalled_tx.send(());

                // Peer 2: completes QUIC/TLS, opens bi-stream, writes only 3 bytes and stalls.
                let c2 = ep.connect(addr, SERVER_SNI).unwrap().await.unwrap();
                let (mut s2, _r2) = c2.open_bi().await.unwrap();
                s2.write_all(b"RPL").await.unwrap();
                let _ = stalled_tx.send(());

                // Wait for the server's pre-auth timeout to forcibly close both slow peers.
                let _ = tokio::time::timeout(Duration::from_secs(2), c1.closed()).await;
                assert!(c1.close_reason().is_some(), "slow peer 1 was not timed out");
                let _ = closed_tx.send(());

                let _ = tokio::time::timeout(Duration::from_secs(2), c2.closed()).await;
                assert!(c2.close_reason().is_some(), "slow peer 2 was not timed out");
                let _ = closed_tx.send(());

                ep.close(quinn::VarInt::from_u32(0), b"done");
                let _ = tokio::time::timeout(Duration::from_millis(50), ep.wait_idle()).await;
            });
        });

        // Wait until both slow peers are actively holding the 2 pre-auth slots.
        stalled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        stalled_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // While both pre-auth slots are full, a third peer is refused rather than hanging.
        assert!(Link::connect_with_timeout(addr, &invite, Duration::from_millis(120)).is_err());

        // Wait until the server times out and evicts the slow pre-auth peers.
        closed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        closed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        slow_thread.join().unwrap();

        // Neither slow peer was ever admitted.
        assert!(listener.accept().is_none());

        // Now that pre-auth permits are freed, a legitimate client connects cleanly!
        let legit = Link::connect(addr, &invite).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));
        legit.send(b"legit".to_vec(), false).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"legit");
    }

    #[test]
    fn slow_preauth_peer_does_not_block_concurrent_legit_client() {
        let listener = Listener::bind_with_limits(loopback_v4(), Duration::from_secs(5), 4).unwrap();
        let addr = listener.addr();
        let invite = listener.invite();
        let (cert_pin, _) = parse_invite(&invite).unwrap();

        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std_mpsc::sync_channel::<()>(1);

        // Hold one slow pre-auth connection open for the duration of the test.
        let slow_thread = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let udp = UdpSocket::bind(loopback_v4()).unwrap();
                let mut ep = quinn::Endpoint::new(
                    quinn::EndpointConfig::default(),
                    None,
                    udp,
                    Arc::new(quinn::TokioRuntime),
                )
                .unwrap();
                ep.set_default_client_config(build_client_config(Some(cert_pin), Default::default()).unwrap());
                let _stalled = ep.connect(addr, SERVER_SNI).unwrap().await.unwrap();
                let _ = ready_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                ep.close(quinn::VarInt::from_u32(0), b"done");
            });
        });

        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Legitimate client connects immediately even while the slow peer is stalled.
        let t0 = Instant::now();
        let client = Link::connect(addr, &invite).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));
        assert!(t0.elapsed() < Duration::from_secs(1));

        client.send(b"fast".to_vec(), false).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"fast");

        let _ = release_tx.send(());
        slow_thread.join().unwrap();
    }

    #[test]
    fn multiple_clients_and_ipv6_loopback_if_available() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let c1 = Link::connect(listener.addr(), &listener.invite()).unwrap();
        let c2 = Link::connect(listener.addr(), &listener.invite()).unwrap();
        let s1 = wait_accept(&listener, Duration::from_secs(2));
        let s2 = wait_accept(&listener, Duration::from_secs(2));

        // Drop c1 and verify c2 remains healthy.
        drop(c1);
        c2.send(b"from-c2".to_vec(), false).unwrap();
        // Either s1 or s2 corresponds to c2 depending on accept order.
        let got_on_s1 = wait_recv_or_err(&s1, Duration::from_millis(500));
        let got_on_s2 = wait_recv_or_err(&s2, Duration::from_millis(500));
        assert!(
            got_on_s1.as_deref() == Ok(b"from-c2".as_slice()) || got_on_s2.as_deref() == Ok(b"from-c2".as_slice())
        );

        // Optional IPv6 loopback check (skips gracefully if host lacks IPv6 loopback).
        let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);
        if let Ok(v6_listener) = Listener::bind(v6_addr) {
            let v6_client = Link::connect(v6_listener.addr(), &v6_listener.invite()).unwrap();
            let v6_server = wait_accept(&v6_listener, Duration::from_secs(2));
            v6_client.send(b"v6-ok".to_vec(), false).unwrap();
            assert_eq!(wait_recv(&v6_server, Duration::from_secs(2)).unwrap(), b"v6-ok");
        }
    }

    fn wait_recv_or_err(link: &Link, timeout: Duration) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match link.recv() {
                Ok(Some(v)) => return Ok(v),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return Err("timeout".into());
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
    }

    #[test]
    fn no_leaked_runtime_threads_after_teardown() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let client = Link::connect(listener.addr(), &listener.invite()).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));

        // Accepted links share the listener's dedicated runtime thread instead of
        // spawning an extra thread per connection.
        assert!(Arc::ptr_eq(&listener.runtime, &server._runtime));

        let server_exited = Arc::clone(&listener.runtime.thread_exited);
        let client_exited = Arc::clone(&client._runtime.thread_exited);
        assert!(!server_exited.load(Ordering::SeqCst));
        assert!(!client_exited.load(Ordering::SeqCst));

        client.send(b"hi".to_vec(), false).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"hi");

        // Dropping Listener while accepted Link is alive keeps server runtime alive.
        drop(listener);
        assert!(!server_exited.load(Ordering::SeqCst));

        // Dropping client Link immediately shuts down and joins the client runtime thread.
        drop(client);
        assert!(
            client_exited.load(Ordering::SeqCst),
            "client runtime thread leaked after drop"
        );

        // Dropping the last accepted Link immediately shuts down and joins the server runtime thread.
        drop(server);
        assert!(
            server_exited.load(Ordering::SeqCst),
            "server runtime thread leaked after last link drop"
        );
    }

    #[test]
    fn rejects_oversized_wire_frame_length_without_oom() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let addr = listener.addr();
        let invite = listener.invite();
        let (cert_pin, bearer_key) = parse_invite(&invite).unwrap();

        let rogue = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let udp = UdpSocket::bind(loopback_v4()).unwrap();
                let ep = quinn::Endpoint::new(
                    quinn::EndpointConfig::default(),
                    None,
                    udp,
                    Arc::new(quinn::TokioRuntime),
                )
                .unwrap();
                let conn = ep
                    .connect_with(build_client_config(Some(cert_pin), Default::default()).unwrap(), addr, SERVER_SNI)
                    .unwrap()
                    .await
                    .unwrap();
                let (mut send, mut recv) = conn.open_bi().await.unwrap();
                let mut auth = [0u8; AUTH_MAGIC.len() + BEARER_KEY_LEN];
                auth[..AUTH_MAGIC.len()].copy_from_slice(&AUTH_MAGIC);
                auth[AUTH_MAGIC.len()..].copy_from_slice(&bearer_key);
                send.write_all(&auth).await.unwrap();
                let mut ack = [0u8; AUTH_OK.len()];
                read_exact_stream(&mut recv, &mut ack).await.unwrap();
                assert_eq!(ack, AUTH_OK);

                // Claim a frame 1 byte larger than the 64 MiB maximum.
                let bad_len = ((MAX_RELIABLE_MSG_BYTES + 1) as u32).to_be_bytes();
                let _ = send.write_all(&bad_len).await;
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                ep.close(quinn::VarInt::from_u32(0), b"done");
            });
        });

        let server = wait_accept(&listener, Duration::from_secs(2));
        let err = wait_disconnect(&server, Duration::from_secs(2));
        assert!(
            err.contains("limit") || err.contains("protocol") || err.contains("closed"),
            "unexpected disconnect reason: {err}"
        );
        rogue.join().unwrap();
    }

    fn public_listener(per_source: usize, max_frame: usize) -> (Listener, [u8; 32], [u8; 16]) {
        let (cert, key, pin) = generate_ephemeral_cert().unwrap();
        let admission_key = [7u8; 16];
        let limits = PublicLimits { per_source, total: 16, max_frame };
        let listener = Listener::bind_identity(
            loopback_v4(),
            cert.to_vec(),
            key.secret_der().to_vec(),
            admission_key,
            limits,
        )
        .unwrap();
        (listener, pin, admission_key)
    }

    #[test]
    fn pinned_identity_admits_only_the_right_pin_and_key() {
        let (listener, pin, key) = public_listener(8, 1024);
        assert!(Link::connect_pinned(listener.addr(), [0; 32], key).is_err());
        assert!(Link::connect_pinned(listener.addr(), pin, [8; 16]).is_err());
        assert!(listener.accept().is_none());
        let client = Link::connect_pinned(listener.addr(), pin, key).unwrap();
        let server = wait_accept(&listener, Duration::from_secs(2));
        client.send(b"hello".to_vec(), false).unwrap();
        assert_eq!(wait_recv(&server, Duration::from_secs(2)).unwrap(), b"hello");
    }

    #[test]
    fn connect_any_reports_the_certificate_and_caps_frames() {
        let (listener, pin, key) = public_listener(8, 1024);
        let (client, seen) = Link::connect_any(listener.addr(), key, 512).unwrap();
        assert_eq!(seen, pin);
        let server = wait_accept(&listener, Duration::from_secs(2));
        server.send(vec![1; 513], false).unwrap();
        assert!(wait_disconnect(&client, Duration::from_secs(2)).contains("limit"));
    }

    #[test]
    fn public_listener_limits_each_source_and_frame_size() {
        let (listener, pin, key) = public_listener(2, 1024);
        let a = Link::connect_pinned(listener.addr(), pin, key).unwrap();
        let sa = wait_accept(&listener, Duration::from_secs(2));
        let _b = Link::connect_pinned(listener.addr(), pin, key).unwrap();
        let _sb = wait_accept(&listener, Duration::from_secs(2));
        assert!(Link::connect_pinned(listener.addr(), pin, key).is_err(), "third from one source");

        a.send(vec![1; 1025], false).unwrap();
        assert!(wait_disconnect(&sa, Duration::from_secs(2)).contains("limit"));
        drop(sa);
        let _c = Link::connect_pinned(listener.addr(), pin, key).expect("the slot is free again");
        assert_eq!(source_key("::ffff:1.2.3.4".parse().unwrap()), "1.2.3.4".parse::<IpAddr>().unwrap());
        assert_eq!(source_key("2001:db8::1".parse().unwrap()), source_key("2001:db8::ffff:2".parse().unwrap()));
    }

    #[test]
    fn non_blocking_bounded_outbound_queues() {
        let listener = Listener::bind(loopback_v4()).unwrap();
        let client = Link::connect(listener.addr(), &listener.invite()).unwrap();
        let _server = wait_accept(&listener, Duration::from_secs(2));

        // Polling with nothing queued returns immediately.
        assert_eq!(client.recv().unwrap(), None);

        // Bursting unreliable datagrams beyond queue capacity never blocks and sheds excess.
        let t0 = Instant::now();
        for _ in 0..(UNRELIABLE_TX_CAPACITY * 4) {
            client.send(vec![0xab; 64], true).unwrap();
        }
        assert!(t0.elapsed() < Duration::from_millis(250));
    }
}
