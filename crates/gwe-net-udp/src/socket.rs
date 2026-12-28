//! Datagram socket: non-blocking UDP I/O plus optional deterministic fault simulation.
//!
//! The socket is always bound non-blocking ([`std::net::UdpSocket::set_nonblocking`]);
//! [`DatagramSocket::recv`] never blocks. It retries on `Interrupted` internally and reports
//! `WouldBlock`/`TimedOut` as [`RecvOutcome::Pending`] and every other socket error as
//! [`RecvOutcome::Error`], so the caller can keep draining the socket instead of aborting the
//! receive loop on a transient error (on Windows an ICMP port-unreachable from an earlier send
//! surfaces as `ConnectionReset` on the next receive). [`DatagramSocket::send`] may
//! delay/duplicate/drop a datagram when [`crate::LinkFaults`] is configured (tests and demos
//! only; the default link is clean).

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};

use gwe_net::{SplitMix64, TransportError};

use crate::config::LinkFaults;

struct DelayedDatagram {
    deliver_at_ms: u64,
    addr: SocketAddr,
    bytes: Vec<u8>,
}

/// Outcome of one non-blocking [`DatagramSocket::recv`] attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvOutcome {
    /// A datagram was read into the caller's buffer.
    Datagram {
        /// Number of bytes copied into the buffer.
        len: usize,
        /// Source address.
        from: SocketAddr,
    },
    /// Nothing is available right now (`WouldBlock` / `TimedOut`): the receive loop should stop.
    Pending,
    /// A transient socket error (for example `ConnectionReset` caused by an ICMP error of an
    /// earlier send). The error is reported so the caller can count it; the receive loop may
    /// continue with the next datagram.
    Error {
        /// Error kind reported by the operating system.
        kind: ErrorKind,
    },
}

/// Non-blocking UDP socket wrapper with optional simulated faults.
pub struct DatagramSocket {
    socket: Option<UdpSocket>,
    local_addr: SocketAddr,
    faults: LinkFaults,
    rng: SplitMix64,
    delayed: VecDeque<DelayedDatagram>,
}

impl DatagramSocket {
    /// A staged server owns no OS socket until application restoration succeeds.
    pub(crate) fn unbound(faults: LinkFaults) -> Self {
        Self {
            socket: None,
            local_addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            faults,
            rng: SplitMix64::new(faults.seed),
            delayed: VecDeque::new(),
        }
    }

    pub(crate) fn is_bound(&self) -> bool {
        self.socket.is_some()
    }

    /// Resolves `addr` (`"127.0.0.1:27015"`, `"example.org:27015"`) and binds a non-blocking
    /// UDP socket to it. `":0"` picks a free ephemeral port.
    pub fn bind(addr: &str, faults: LinkFaults) -> Result<Self, TransportError> {
        let resolved = resolve_addr(addr)?;
        Self::bind_addr(resolved, faults)
    }

    /// Binds a non-blocking UDP socket to an already resolved address.
    pub fn bind_addr(addr: SocketAddr, faults: LinkFaults) -> Result<Self, TransportError> {
        let socket = UdpSocket::bind(addr)
            .map_err(|err| TransportError::Other(format!("udp bind {addr}: {err}")))?;
        socket
            .set_nonblocking(true)
            .map_err(|err| TransportError::Other(format!("udp nonblocking {addr}: {err}")))?;
        let local_addr = socket
            .local_addr()
            .map_err(|err| TransportError::Other(format!("udp local_addr {addr}: {err}")))?;
        Ok(Self {
            socket: Some(socket),
            local_addr,
            faults,
            rng: SplitMix64::new(faults.seed),
            delayed: VecDeque::new(),
        })
    }

    /// The real address the socket is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Sends one datagram now, or queues it when the simulated link delay is non-zero.
    ///
    /// Returns `false` when the simulated link dropped the datagram (loss fault); real socket
    /// errors are ignored (UDP is best-effort).
    pub fn send(&mut self, addr: SocketAddr, bytes: Vec<u8>, now_ms: u64) -> bool {
        let Some(socket) = &self.socket else { return false };
        if self.faults.loss > 0.0 && self.rng.chance(self.faults.loss) {
            return false;
        }
        let delay = if self.faults.delay_max_ms > 0 {
            self.rng
                .range_u32(self.faults.delay_min_ms, self.faults.delay_max_ms)
        } else {
            0
        };
        let duplicate = self.faults.duplicate > 0.0 && self.rng.chance(self.faults.duplicate);
        if delay == 0 {
            let _ = socket.send_to(&bytes, addr);
            if duplicate {
                self.delayed.push_back(DelayedDatagram {
                    deliver_at_ms: now_ms
                        .saturating_add(self.faults.duplicate_delay_ms.max(1) as u64),
                    addr,
                    bytes,
                });
            }
        } else {
            let deliver_at_ms = now_ms.saturating_add(delay as u64);
            if duplicate {
                let copy = bytes.clone();
                self.delayed.push_back(DelayedDatagram {
                    deliver_at_ms: deliver_at_ms
                        .saturating_add(self.faults.duplicate_delay_ms.max(1) as u64),
                    addr,
                    bytes: copy,
                });
            }
            self.delayed.push_back(DelayedDatagram {
                deliver_at_ms,
                addr,
                bytes,
            });
        }
        true
    }

    /// Releases every delayed datagram that is due at `now_ms`.
    pub fn flush_delayed(&mut self, now_ms: u64) {
        let Some(socket) = &self.socket else { return };
        if self.delayed.is_empty() {
            return;
        }
        let mut due = Vec::new();
        let mut pending = VecDeque::with_capacity(self.delayed.len());
        while let Some(datagram) = self.delayed.pop_front() {
            if datagram.deliver_at_ms <= now_ms {
                due.push(datagram);
            } else {
                pending.push_back(datagram);
            }
        }
        due.sort_by_key(|datagram| datagram.deliver_at_ms);
        for datagram in due {
            let _ = socket.send_to(&datagram.bytes, datagram.addr);
        }
        self.delayed = pending;
    }

    /// Non-blocking receive.
    ///
    /// `Interrupted` is retried internally; `WouldBlock` / `TimedOut` produce
    /// [`RecvOutcome::Pending`]; every other error is returned as [`RecvOutcome::Error`] (the
    /// caller counts it and may keep receiving).
    pub fn recv(&self, buf: &mut [u8]) -> RecvOutcome {
        let Some(socket) = &self.socket else { return RecvOutcome::Pending };
        loop {
            match socket.recv_from(buf) {
                Ok((len, from)) => return RecvOutcome::Datagram { len, from },
                Err(err) => match err.kind() {
                    ErrorKind::Interrupted => continue,
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => return RecvOutcome::Pending,
                    kind => return RecvOutcome::Error { kind },
                },
            }
        }
    }
}

/// Resolves `addr` to its first socket address.
pub fn resolve_addr(addr: &str) -> Result<SocketAddr, TransportError> {
    addr.to_socket_addrs()
        .map_err(|err| TransportError::Other(format!("cannot resolve {addr}: {err}")))?
        .next()
        .ok_or_else(|| TransportError::Other(format!("cannot resolve {addr}: no address")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pending(outcome: RecvOutcome) -> bool {
        matches!(outcome, RecvOutcome::Pending)
    }

    fn datagram(outcome: RecvOutcome) -> Option<(usize, SocketAddr)> {
        match outcome {
            RecvOutcome::Datagram { len, from } => Some((len, from)),
            _ => None,
        }
    }

    #[test]
    fn bind_to_ephemeral_port_and_send_between_two_sockets() {
        let mut a = DatagramSocket::bind("127.0.0.1:0", LinkFaults::new()).unwrap();
        let b = DatagramSocket::bind("127.0.0.1:0", LinkFaults::new()).unwrap();
        assert_ne!(a.local_addr().port(), 0);
        assert!(a.send(b.local_addr(), b"ping".to_vec(), 0));
        let mut buf = [0u8; 64];
        let mut received = None;
        for _ in 0..100 {
            if let Some(packet) = datagram(b.recv(&mut buf)) {
                received = Some(packet);
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let (len, from) = received.expect("datagram must arrive on loopback");
        assert_eq!(&buf[..len], b"ping");
        assert_eq!(from, a.local_addr());
        assert!(pending(b.recv(&mut buf)), "recv must not block when empty");
    }

    #[test]
    fn loss_fault_drops_deterministically() {
        let mut a = DatagramSocket::bind(
            "127.0.0.1:0",
            LinkFaults::new().with_loss(0.5).with_seed(7),
        )
        .unwrap();
        let b = DatagramSocket::bind("127.0.0.1:0", LinkFaults::new()).unwrap();
        let mut delivered = 0;
        for _ in 0..100 {
            if a.send(b.local_addr(), b"x".to_vec(), 0) {
                delivered += 1;
            }
        }
        assert!(delivered > 20 && delivered < 80, "delivered {delivered}");
    }

    #[test]
    fn delay_fault_holds_datagrams_until_due() {
        let mut a = DatagramSocket::bind(
            "127.0.0.1:0",
            LinkFaults::new().with_delay(40, 40).with_seed(3),
        )
        .unwrap();
        let b = DatagramSocket::bind("127.0.0.1:0", LinkFaults::new()).unwrap();
        assert!(a.send(b.local_addr(), b"late".to_vec(), 10));
        let mut buf = [0u8; 64];
        assert!(pending(b.recv(&mut buf)), "must be held by the simulated link");
        a.flush_delayed(49);
        assert!(pending(b.recv(&mut buf)), "not due yet");
        a.flush_delayed(50);
        let (len, _) = datagram(b.recv(&mut buf)).expect("due datagram must be sent");
        assert_eq!(&buf[..len], b"late");
    }

    #[test]
    fn duplicate_fault_sends_a_second_copy_later() {
        let mut a = DatagramSocket::bind(
            "127.0.0.1:0",
            LinkFaults::new().with_duplicate(1.0).with_seed(5),
        )
        .unwrap();
        let b = DatagramSocket::bind("127.0.0.1:0", LinkFaults::new()).unwrap();
        assert!(a.send(b.local_addr(), b"dup".to_vec(), 0));
        let mut buf = [0u8; 64];
        let mut first = None;
        for _ in 0..100 {
            if let Some(packet) = datagram(b.recv(&mut buf)) {
                first = Some(packet);
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(first.is_some());
        a.flush_delayed(10_000);
        let second = datagram(b.recv(&mut buf)).expect("duplicate copy must be sent");
        assert_eq!(&buf[..second.0], b"dup");
    }

    #[test]
    fn socket_stays_usable_after_icmp_errors() {
        // Sending to a closed loopback port makes Windows deliver an ICMP error as a
        // `ConnectionReset` on the next receive. The socket must report it via `RecvOutcome`
        // and stay usable for normal traffic afterwards.
        let mut a = DatagramSocket::bind("127.0.0.1:0", LinkFaults::new()).unwrap();
        let mut b = DatagramSocket::bind("127.0.0.1:0", LinkFaults::new()).unwrap();
        let dead = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let mut buf = [0u8; 64];
        for _ in 0..5 {
            let _ = a.send(dead_addr, b"icmp".to_vec(), 0);
            for _ in 0..10 {
                let _ = a.recv(&mut buf);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(b.send(a.local_addr(), b"alive".to_vec(), 0));
        let mut got = None;
        for _ in 0..100 {
            if let RecvOutcome::Datagram { len, .. } = a.recv(&mut buf) {
                got = Some(len);
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let len = got.expect("socket must stay usable after transient receive errors");
        assert_eq!(&buf[..len], b"alive");
    }

    #[test]
    fn resolve_rejects_garbage() {
        assert!(resolve_addr("not an address").is_err());
        assert!(resolve_addr("127.0.0.1:27015").is_ok());
    }
}
