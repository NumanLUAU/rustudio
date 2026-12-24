//! HTTP transport helpers with Happy Eyeballs (RFC 8305) TCP connect.
//!
//! `ureq`'s default `TcpConnector` tries resolved addresses sequentially,
//! giving the first address 2/3 of `timeout_connect` (~6.7 s on a 10 s
//! timeout). On networks where IPv6 routes to dual-stack hosts blackhole
//! packets (no ICMP unreachable), every new Roblox subdomain stalls for
//! ~6.7 s before falling back to IPv4.
//!
//! [`HappyEyeballsTcpConnector`] interleaves address families (RFC 8305 §4)
//! and starts the next address after [`CONNECTION_ATTEMPT_DELAY`] (250 ms) —
//! or immediately if the previous attempt fails fast — returning the first
//! socket that connects.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use ureq::config::Config;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::time::Duration as UreqDuration;
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
    RustlsConnector, ShutdownHandle, Transport,
};
use ureq::{Agent, Error, Timeout};

/// Delay before racing the next resolved address (RFC 8305 §5).
const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Fallback per-attempt connect cap when no connect timeout is configured, so
/// losing background attempts never linger indefinitely.
const DEFAULT_ATTEMPT_CAP: Duration = Duration::from_secs(30);

/// Builds a [`ureq::Agent`] using Happy Eyeballs TCP connection racing while
/// keeping `ureq`'s CONNECT proxy support, rustls TLS, pooling, and timeouts.
pub fn agent_with_config(config: Config) -> Agent {
    let connector = ()
        .chain(OfflineGate)
        .chain(ConnectProxyConnector::default())
        .chain(HappyEyeballsTcpConnector)
        .chain(RustlsConnector::default());
    Agent::with_parts(config, connector, DefaultResolver::default())
}

/// Refuses every connection but loopback under `RUSTUDIO_OFFLINE=1`, so an
/// offline game reaches nothing, whichever service asked.
#[derive(Debug)]
struct OfflineGate;

impl<In: Transport> Connector<In> for OfflineGate {
    type Out = In;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<In>, Error> {
        let offline = std::env::var_os("RUSTUDIO_OFFLINE").is_some_and(|v| v == "1");
        if offline && !details.addrs.iter().all(|a| a.ip().is_loopback()) {
            return Err(Error::Io(io::Error::new(io::ErrorKind::NotConnected, "offline (RUSTUDIO_OFFLINE=1)")));
        }
        Ok(chained)
    }
}

/// TCP connector using Happy Eyeballs (RFC 8305) address interleaving and
/// staggered parallel connection attempts.
#[derive(Debug, Default)]
pub struct HappyEyeballsTcpConnector;

impl<In: Transport> Connector<In> for HappyEyeballsTcpConnector {
    type Out = Either<In, HappyTcpTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, Error> {
        if chained.is_some() {
            return Ok(chained.map(Either::A));
        }
        if details.timeout.after.is_zero() {
            return Err(Error::Timeout(details.timeout.reason));
        }

        let config = details.config;
        let total_timeout = details.timeout.not_zero().map(|d| *d);
        let stream = happy_eyeballs_connect(
            &details.addrs,
            total_timeout,
            details.timeout.reason,
            CONNECTION_ATTEMPT_DELAY,
            config.no_delay(),
        )?;

        let buffers = LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size());
        let transport = HappyTcpTransport::new(stream, buffers);
        (details.register_shutdown)(transport.shutdown_handle())?;

        Ok(Some(Either::B(transport)))
    }
}

/// Interleaves IPv6 and IPv4 addresses while preserving relative order within
/// each family, starting with the family of the first resolved address
/// (RFC 8305 §4).
fn interleave_addrs(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let Some(first) = addrs.first() else {
        return Vec::new();
    };
    let first_is_v6 = first.is_ipv6();
    let mut primary = Vec::with_capacity(addrs.len());
    let mut secondary = Vec::with_capacity(addrs.len());
    for &addr in addrs {
        if addr.is_ipv6() == first_is_v6 {
            primary.push(addr);
        } else {
            secondary.push(addr);
        }
    }
    let mut out = Vec::with_capacity(addrs.len());
    let mut p = primary.into_iter();
    let mut s = secondary.into_iter();
    loop {
        match (p.next(), s.next()) {
            (Some(a), Some(b)) => {
                out.push(a);
                out.push(b);
            }
            (Some(a), None) => {
                out.push(a);
                out.extend(p);
                break;
            }
            (None, Some(b)) => {
                out.push(b);
                out.extend(s);
                break;
            }
            (None, None) => break,
        }
    }
    out
}

fn happy_eyeballs_connect(
    addrs: &[SocketAddr],
    total_timeout: Option<Duration>,
    timeout_reason: Timeout,
    attempt_delay: Duration,
    no_delay: bool,
) -> Result<TcpStream, Error> {
    let stream = happy_eyeballs_connect_with(
        addrs,
        total_timeout,
        timeout_reason,
        attempt_delay,
        |addr, timeout| TcpStream::connect_timeout(&addr, timeout),
    )?;
    if no_delay {
        stream.set_nodelay(true)?;
    }
    Ok(stream)
}

fn happy_eyeballs_connect_with<T, F>(
    addrs: &[SocketAddr],
    total_timeout: Option<Duration>,
    timeout_reason: Timeout,
    attempt_delay: Duration,
    connect: F,
) -> Result<T, Error>
where
    T: Send + 'static,
    F: Fn(SocketAddr, Duration) -> io::Result<T> + Send + Sync + 'static,
{
    let ordered = interleave_addrs(addrs);
    if ordered.is_empty() {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "connection refused",
        )));
    }

    // Single address: connect directly on the caller's thread with no spawn.
    if ordered.len() == 1 {
        let cap = total_timeout.unwrap_or(DEFAULT_ATTEMPT_CAP);
        return match connect(ordered[0], cap) {
            Ok(v) => Ok(v),
            Err(e) if is_timeout_io(&e) => Err(Error::Timeout(timeout_reason)),
            Err(e) => Err(Error::Io(e)),
        };
    }

    let start = Instant::now();
    let deadline = total_timeout.map(|d| start + d);
    let connect = Arc::new(connect);
    let (tx, rx) = mpsc::channel::<io::Result<T>>();

    let mut last_err: Option<io::Error> = None;

    let launch = |addr: SocketAddr,
                  deadline: Option<Instant>,
                  connect: &Arc<F>,
                  tx: &mpsc::Sender<io::Result<T>>|
     -> Result<(), Error> {
        let per_attempt = match deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(Error::Timeout(timeout_reason));
                }
                rem
            }
            None => DEFAULT_ATTEMPT_CAP,
        };
        let connect = Arc::clone(connect);
        let tx = tx.clone();
        std::thread::spawn(move || {
            let res = connect(addr, per_attempt);
            let _ = tx.send(res);
        });
        Ok(())
    };

    // Start the first address immediately.
    launch(ordered[0], deadline, &connect, &tx)?;
    let mut next_idx = 1usize;
    let mut in_flight = 1usize;
    let mut next_launch_at = Instant::now() + attempt_delay;

    while in_flight > 0 || next_idx < ordered.len() {
        let now = Instant::now();
        if let Some(dl) = deadline {
            if now >= dl {
                return Err(Error::Timeout(timeout_reason));
            }
        }

        if next_idx < ordered.len() && (in_flight == 0 || now >= next_launch_at) {
            launch(ordered[next_idx], deadline, &connect, &tx)?;
            next_idx += 1;
            in_flight += 1;
            next_launch_at = Instant::now() + attempt_delay;
            continue;
        }

        let wait_for_launch = if next_idx < ordered.len() {
            Some(next_launch_at.saturating_duration_since(now))
        } else {
            None
        };
        let wait_for_deadline = deadline.map(|dl| dl.saturating_duration_since(now));
        let wait = match (wait_for_launch, wait_for_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let recv = match wait {
            Some(d) => rx.recv_timeout(d),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };

        match recv {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => {
                in_flight = in_flight.saturating_sub(1);
                last_err = Some(e);
                // Fast failure: start the next address immediately instead of
                // waiting out the rest of the stagger delay.
                if next_idx < ordered.len() {
                    next_launch_at = Instant::now();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // Loop top checks overall deadline and launches the next address.
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    match last_err {
        Some(e) if is_timeout_io(&e) => Err(Error::Timeout(timeout_reason)),
        Some(e) => Err(Error::Io(e)),
        None => Err(Error::Io(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "connection refused",
        ))),
    }
}

fn is_timeout_io(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
}

/// TCP [`Transport`] wrapping a [`TcpStream`] opened by [`HappyEyeballsTcpConnector`].
pub struct HappyTcpTransport {
    stream: Arc<TcpStream>,
    buffers: LazyBuffers,
    timeout_write: Option<UreqDuration>,
    timeout_read: Option<UreqDuration>,
}

impl HappyTcpTransport {
    fn new(stream: TcpStream, buffers: LazyBuffers) -> Self {
        Self {
            stream: Arc::new(stream),
            buffers,
            timeout_write: None,
            timeout_read: None,
        }
    }

    fn shutdown_handle(&self) -> Weak<dyn ShutdownHandle> {
        Arc::downgrade(&self.stream) as Weak<dyn ShutdownHandle>
    }
}

impl fmt::Debug for HappyTcpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HappyTcpTransport")
            .field("peer", &self.stream.peer_addr().ok())
            .finish()
    }
}

fn maybe_update_timeout(
    timeout: NextTimeout,
    previous: &mut Option<UreqDuration>,
    stream: &TcpStream,
    f: impl Fn(&TcpStream, Option<Duration>) -> io::Result<()>,
) -> io::Result<()> {
    let maybe_timeout = timeout.not_zero();
    if maybe_timeout != *previous {
        f(stream, maybe_timeout.map(|t| *t))?;
        *previous = maybe_timeout;
    }
    Ok(())
}

impl Transport for HappyTcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let timeout = timeout.for_write();
        if timeout.after.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        maybe_update_timeout(
            timeout,
            &mut self.timeout_write,
            &self.stream,
            TcpStream::set_write_timeout,
        )?;
        let output = &self.buffers.output()[..amount];
        match (&*self.stream).write_all(output) {
            Ok(()) => Ok(()),
            Err(e) if is_timeout_io(&e) => Err(Error::Timeout(timeout.reason)),
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let timeout = timeout.for_read();
        if timeout.after.is_zero() {
            return Err(Error::Timeout(timeout.reason));
        }
        maybe_update_timeout(
            timeout,
            &mut self.timeout_read,
            &self.stream,
            TcpStream::set_read_timeout,
        )?;
        let total = timeout.not_zero().map(|t| *t);
        let started = Instant::now();
        let input = self.buffers.input_append_buf();
        let mut stream = &*self.stream;
        let amount = loop {
            match stream.read(input) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if let Some(limit) = total {
                        let left = limit.saturating_sub(started.elapsed());
                        if left.is_zero() {
                            return Err(Error::Timeout(timeout.reason));
                        }
                        self.stream.set_read_timeout(Some(left))?;
                        self.timeout_read = Some(left.into());
                    }
                    continue;
                }
                Err(e) if is_timeout_io(&e) => return Err(Error::Timeout(timeout.reason)),
                Err(e) => return Err(Error::Io(e)),
            }
        };
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        probe_tcp_stream(&self.stream).unwrap_or(false)
    }
}

fn probe_tcp_stream(mut stream: &TcpStream) -> io::Result<bool> {
    stream.set_nonblocking(true)?;
    let mut buf = [0u8; 1];
    let open = match stream.read(&mut buf) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
        Ok(_) | Err(_) => false,
    };
    stream.set_nonblocking(false)?;
    Ok(open)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener};

    fn v4(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, last)), 443)
    }

    fn v6(last: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last)), 443)
    }

    #[test]
    fn interleave_alternates_families_preserving_order() {
        let addrs = [v6(1), v6(2), v6(3), v4(1), v4(2)];
        assert_eq!(interleave_addrs(&addrs), vec![v6(1), v4(1), v6(2), v4(2), v6(3)]);

        let v4_first = [v4(1), v4(2), v6(1)];
        assert_eq!(interleave_addrs(&v4_first), vec![v4(1), v6(1), v4(2)]);

        let v4_only = [v4(1), v4(2)];
        assert_eq!(interleave_addrs(&v4_only), vec![v4(1), v4(2)]);
    }

    #[test]
    fn happy_eyeballs_beats_blackholed_first_address() {
        let addrs = [v6(1), v4(1)];
        let started = Instant::now();
        let winner = happy_eyeballs_connect_with(
            &addrs,
            Some(Duration::from_secs(5)),
            Timeout::Connect,
            Duration::from_millis(60),
            |addr, timeout| {
                if addr.is_ipv6() {
                    // Simulate blackholed IPv6 that hangs until timeout.
                    std::thread::sleep(timeout.min(Duration::from_secs(2)));
                    Err(io::Error::new(io::ErrorKind::TimedOut, "blackholed"))
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                    Ok(addr)
                }
            },
        )
        .expect("IPv4 fallback should win");
        assert_eq!(winner, v4(1));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "should fall back well under 500ms, took {elapsed:?}"
        );
    }

    #[test]
    fn happy_eyeballs_fast_failure_skips_stagger_delay() {
        let addrs = [v6(1), v4(1)];
        let started = Instant::now();
        let winner = happy_eyeballs_connect_with(
            &addrs,
            Some(Duration::from_secs(5)),
            Timeout::Connect,
            Duration::from_secs(2),
            |addr, _timeout| {
                if addr.is_ipv6() {
                    Err(io::Error::new(io::ErrorKind::NetworkUnreachable, "no v6"))
                } else {
                    Ok(addr)
                }
            },
        )
        .expect("IPv4 should win immediately after fast v6 failure");
        assert_eq!(winner, v4(1));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "fast failure should not wait for stagger delay"
        );
    }

    #[test]
    fn happy_eyeballs_respects_overall_timeout() {
        let addrs = [v6(1), v4(1)];
        let started = Instant::now();
        let err = happy_eyeballs_connect_with::<SocketAddr, _>(
            &addrs,
            Some(Duration::from_millis(120)),
            Timeout::Connect,
            Duration::from_millis(40),
            |_addr, timeout| {
                std::thread::sleep(timeout);
                Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
            },
        )
        .unwrap_err();
        assert!(matches!(err, Error::Timeout(Timeout::Connect)));
        assert!(started.elapsed() < Duration::from_millis(600));
    }

    #[test]
    fn agent_with_config_connects_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            }
        });
        let config = Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(5)))
            .build();
        let agent = agent_with_config(config);
        let body = agent
            .get(&format!("http://127.0.0.1:{port}/ping"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        assert_eq!(body, "ok");
        let _ = srv.join();
    }
}
