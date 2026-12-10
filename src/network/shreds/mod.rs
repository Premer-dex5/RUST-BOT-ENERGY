use std::{
    io::{self, IsTerminal},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use serde::Deserialize;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::UdpSocket,
    time::{Instant, timeout_at},
};

pub mod deshredder;
pub(crate) mod observer;
pub mod prefix;
pub mod speculative_state;

pub(crate) const MAX_SHRED_DATAGRAM_BYTES: usize = 1_228;
const RECEIVE_BUFFER_BYTES: usize = 32 * 1024 * 1024;
const VERIFICATION_PREFIX: &[u8] = b"SHREDCAST-VERIFY";

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShredsConfig {
    pub bind_addr: SocketAddr,
    pub source_ip: IpAddr,
}

pub(crate) fn bind(address: SocketAddr) -> io::Result<(UdpSocket, usize)> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    socket.set_recv_buffer_size(RECEIVE_BUFFER_BYTES)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    let effective_buffer = socket.recv_buffer_size()?;
    Ok((UdpSocket::from_std(socket.into())?, effective_buffer))
}

/// A bounded receive-only check. The challenge is printed only to an explicit
/// operator terminal, and is never placed in the normal traffic logs.
pub async fn verify_udp_port(
    config: ShredsConfig,
    duration: Duration,
    show_challenge: bool,
) -> io::Result<()> {
    if duration.is_zero() || duration > Duration::from_secs(600) {
        return Err(io::Error::other(
            "UDP verification duration must be 1 to 600 seconds",
        ));
    }
    if show_challenge && !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "--show-challenge requires an interactive terminal",
        ));
    }
    let (socket, effective_buffer) = bind(config.bind_addr)?;
    println!(
        "{}",
        serde_json::json!({"stage":"UDP_VERIFY_READY","bind_addr":socket.local_addr()?,
        "source_ip":config.source_ip,"requested_recv_buffer_bytes":RECEIVE_BUFFER_BYTES,
        "effective_recv_buffer_bytes":effective_buffer})
    );
    let deadline = Instant::now() + duration;
    let mut buffer = vec![0; 65_536];
    let (mut accepted, mut wrong_source, mut oversized, mut challenges) = (0u64, 0u64, 0u64, 0u64);
    while Instant::now() < deadline {
        let Ok(packet) = timeout_at(deadline, socket.recv_from(&mut buffer)).await else {
            break;
        };
        let (size, peer) = packet?;
        if peer.ip() != config.source_ip {
            wrong_source += 1;
            continue;
        }
        if !(1..=MAX_SHRED_DATAGRAM_BYTES).contains(&size) {
            oversized += 1;
            continue;
        }
        accepted += 1;
        let payload = &buffer[..size];
        let is_challenge = payload.starts_with(VERIFICATION_PREFIX);
        challenges += u64::from(is_challenge);
        if accepted <= 8 || is_challenge {
            println!(
                "{}",
                serde_json::json!({"stage":"UDP_VERIFY_DATAGRAM","source":peer,
                "bytes":size,"verification_challenge":is_challenge})
            );
        }
        if is_challenge && show_challenge {
            // JSON string escaping keeps control bytes out of the terminal.
            println!(
                "{}",
                serde_json::json!({"challenge":String::from_utf8_lossy(payload)})
            );
        }
    }
    println!(
        "{}",
        serde_json::json!({"stage":"UDP_VERIFY_FINISHED","packets_received":accepted,
        "wrong_source":wrong_source,"oversized":oversized,"challenges":challenges})
    );
    if accepted == 0 {
        return Err(io::Error::other(
            "no UDP datagram received from the configured source",
        ));
    }
    Ok(())
}


