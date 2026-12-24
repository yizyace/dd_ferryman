//! Finds out whether dd-ferryman is running by asking it.
//!
//! PID files go stale, and checking on a process that belongs to someone else
//! needs privileges. The DNS port answers everyone, so a reply is proof.

use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use anyhow::Result;
use simple_dns::rdata::RData;
use simple_dns::{CLASS, Name, Packet, QCLASS, QTYPE, Question, RCODE, TYPE};

use crate::dns::IDENTITY_NAME;
use crate::settings::DNS_ADDR;

const QUERY_ID: u16 = 1;

#[derive(Debug, PartialEq, Eq)]
pub enum Health {
    Running {
        version: String,
        pid: u32,
    },
    /// Answers, but cannot say who it is: 0.1.x, which runs as root.
    Outdated,
    Stopped,
    /// Could not ask, with the reason. Says nothing about the daemon.
    Unknown(String),
}

/// What to do about `Outdated`. Agents read this too, and must not end up
/// waiting for a password while the old version is working fine.
pub const FINISH_UPGRADE: &str = "It works, so there is no hurry. \
     Finish the upgrade when convenient: sudo dd-ferryman install";

pub fn check() -> Result<Health> {
    Ok(probe(DNS_ADDR.addr()?, Duration::from_secs(1)))
}

fn probe(addr: SocketAddr, patience: Duration) -> Health {
    match ask_for_identity(addr, patience) {
        Ok(reply) => identify(&reply).unwrap_or_else(|| {
            Health::Unknown(format!(
                "another program, such as puma-dev, answers DNS on {addr}"
            ))
        }),
        Err(e) => match e.kind() {
            ErrorKind::ConnectionRefused => Health::Stopped,
            ErrorKind::WouldBlock | ErrorKind::TimedOut => Health::Unknown(format!(
                "something holds {addr} but did not answer within {patience:?}"
            )),
            ErrorKind::PermissionDenied => Health::Unknown(
                "this shell is not allowed to use the network, probably because of a sandbox"
                    .to_owned(),
            ),
            _ => Health::Unknown(e.to_string()),
        },
    }
}

fn ask_for_identity(addr: SocketAddr, patience: Duration) -> io::Result<Vec<u8>> {
    let mut query = Packet::new_query(QUERY_ID);
    query.questions.push(Question::new(
        Name::new_unchecked(IDENTITY_NAME),
        QTYPE::TYPE(TYPE::TXT),
        QCLASS::CLASS(CLASS::IN),
        false,
    ));
    let query = query.build_bytes_vec().map_err(io::Error::other)?;

    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    socket.set_read_timeout(Some(patience))?;
    // Connecting is what makes a closed port report "refused" instead of silence.
    socket.connect(addr)?;
    socket.send(&query)?;

    let mut reply = vec![0; 512];
    let len = socket.recv(&mut reply)?;
    reply.truncate(len);
    Ok(reply)
}

fn identify(reply: &[u8]) -> Option<Health> {
    let packet = Packet::parse(reply).ok()?;
    if packet.id() != QUERY_ID || packet.rcode() != RCODE::NoError {
        return None;
    }
    // 0.1.x forgets to repeat the question, which is how to tell it apart.
    if packet.questions.is_empty() {
        return Some(Health::Outdated);
    }
    let RData::TXT(txt) = &packet.answers.first()?.rdata else {
        return None;
    };
    let mut attributes = txt.attributes();
    Some(Health::Running {
        version: attributes.remove("version")??,
        pid: attributes.remove("pid")??.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATIENCE: Duration = Duration::from_millis(200);

    /// Answers one query by handing its bytes to `reply`.
    fn server(reply: impl FnOnce(&[u8]) -> Vec<u8> + Send + 'static) -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0; 512];
            let (len, from) = socket.recv_from(&mut buf).unwrap();
            socket.send_to(&reply(&buf[..len]), from).unwrap();
        });
        addr
    }

    #[test]
    fn recognises_a_running_daemon() {
        let addr = server(|query| crate::dns::handle_query(query).unwrap());

        assert_eq!(
            probe(addr, PATIENCE),
            Health::Running {
                version: env!("CARGO_PKG_VERSION").to_owned(),
                pid: std::process::id(),
            }
        );
    }

    /// 0.1.x sends back a bare header for anything but an A query.
    #[test]
    fn recognises_a_daemon_from_before_identification() {
        let addr = server(|query| {
            let mut reply = vec![0; 12];
            reply[..2].copy_from_slice(&query[..2]);
            reply[2] = 0x80;
            reply
        });

        assert_eq!(probe(addr, PATIENCE), Health::Outdated);
    }

    /// They have no question either, but come from who knows where.
    #[test]
    fn errors_and_strays_are_not_mistaken_for_an_old_daemon() {
        let server_failure = |query: &[u8]| {
            let mut reply = vec![0; 12];
            reply[..2].copy_from_slice(&query[..2]);
            reply[2..4].copy_from_slice(&[0x80, 2]);
            reply
        };
        let reply_to_something_else = |query: &[u8]| {
            let mut reply = vec![0; 12];
            reply[0] = !query[0];
            reply[2] = 0x80;
            reply
        };

        for addr in [server(server_failure), server(reply_to_something_else)] {
            let health = probe(addr, PATIENCE);

            assert!(matches!(health, Health::Unknown(_)), "{health:?}");
        }
    }

    /// puma-dev, for one, uses the same port for the same purpose.
    #[test]
    fn another_dns_server_is_not_mistaken_for_an_old_daemon() {
        let addr = server(|query| {
            let mut reply = query.to_vec();
            reply[2] = 0x80;
            reply
        });

        let health = probe(addr, PATIENCE);

        assert!(matches!(health, Health::Unknown(_)), "{health:?}");
    }

    #[test]
    fn a_closed_port_means_stopped() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);

        assert_eq!(probe(addr, PATIENCE), Health::Stopped);
    }

    #[test]
    fn silence_is_not_reported_as_stopped() {
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();

        let health = probe(silent.local_addr().unwrap(), PATIENCE);

        assert!(matches!(health, Health::Unknown(_)), "{health:?}");
    }
}
