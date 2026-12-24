use anyhow::{Context, Result};
use simple_dns::rdata::{A, RData, SOA, TXT};
use simple_dns::{CLASS, Name, Packet, QTYPE, RCODE, ResourceRecord, TYPE};
use tokio::net::UdpSocket;
use tracing::{debug, error, info};

const TTL: u32 = 60;
const LOCALHOST_IP: [u8; 4] = [127, 0, 0, 1];

/// Its TXT record carries the version and PID of the running daemon.
pub const IDENTITY_NAME: &str = "dd-ferryman.test";

pub async fn serve(socket: UdpSocket) -> Result<()> {
    info!(addr = %socket.local_addr()?, "DNS server listening");

    let mut buf = vec![0u8; 512];

    loop {
        let (len, src) = match socket.recv_from(&mut buf).await {
            Ok(result) => result,
            Err(e) => {
                error!(error = %e, "failed to receive DNS packet");
                continue;
            }
        };

        let response = match handle_query(&buf[..len]) {
            Ok(resp) => resp,
            Err(e) => {
                debug!(error = %e, "failed to handle DNS query");
                continue;
            }
        };

        if let Err(e) = socket.send_to(&response, src).await {
            error!(error = %e, %src, "failed to send DNS response");
        }
    }
}

pub(crate) fn handle_query(data: &[u8]) -> Result<Vec<u8>> {
    let mut question = only_the_question(data).context("not a DNS query")?;
    let Ok(query) = Packet::parse(&question) else {
        // A record type that `simple_dns` does not know, so there is none here.
        // Saying so keeps macOS from waiting for five seconds.
        question[2] |= 0x80; // This is a reply,
        question[3] = 0; // and all is well.
        return Ok(question);
    };

    let mut response = Packet::new_reply(query.id());

    // macOS ignores a reply that does not repeat the question it asked, then
    // waits five seconds before giving up. It asks for AAAA next to every A, so
    // the question goes back even when there is nothing to answer it with.
    response.questions.clone_from(&query.questions);

    for question in &query.questions {
        let name = question.qname.to_string();
        if !is_test_domain(&name) {
            *response.rcode_mut() = RCODE::Refused;
            continue;
        }
        let rdata = match question.qtype {
            QTYPE::TYPE(TYPE::A) => RData::A(A {
                address: u32::from_be_bytes(LOCALHOST_IP),
            }),
            QTYPE::TYPE(TYPE::TXT) if name.eq_ignore_ascii_case(IDENTITY_NAME) => {
                RData::TXT(identity()?)
            }
            _ => continue,
        };
        debug!(%name, "answering");
        let owner = question.qname.clone();
        let record = ResourceRecord::new(owner, CLASS::IN, TTL, rdata);
        response.answers.push(record);
    }

    if response.answers.is_empty() && response.rcode() == RCODE::NoError {
        response.name_servers.push(no_data_record());
    }

    response
        .build_bytes_vec()
        .context("failed to build DNS response")
}

/// Cuts a query down to its header and first question, which is all there is to
/// answer. `None` if it is something else.
fn only_the_question(data: &[u8]) -> Option<Vec<u8>> {
    if data.get(2)? & 0x80 != 0 {
        return None; // A reply.
    }
    // A name is a list of labels with their lengths, up to an empty one.
    let mut end = 12;
    while let length @ 1.. = *data.get(end)? {
        end += 1 + usize::from(length);
    }
    end += 1 + 4; // The empty label, then type and class.
    let mut question = data.get(..end)?.to_vec();
    question[4..12].copy_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    Some(question)
}

fn identity() -> Result<TXT<'static>> {
    let version = concat!("version=", env!("CARGO_PKG_VERSION"));
    let pid = format!("pid={}", std::process::id());
    let txt = TXT::new().with_string(version)?.with_string(&pid)?;
    Ok(txt.into_owned())
}

/// The SOA record that turns an empty reply into "this name exists, but has no
/// record of that type", which resolvers cache instead of asking again.
fn no_data_record() -> ResourceRecord<'static> {
    let rdata = RData::SOA(SOA {
        mname: Name::new_unchecked("dd-ferryman.test"),
        rname: Name::new_unchecked("hostmaster.dd-ferryman.test"),
        serial: 1,
        refresh: 3600,
        retry: 600,
        expire: 86400,
        minimum: TTL,
    });
    ResourceRecord::new(Name::new_unchecked("test"), CLASS::IN, TTL, rdata)
}

#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_test_domain(name: &str) -> bool {
    let name = name.trim_end_matches('.');
    name.eq_ignore_ascii_case("test") || name.to_ascii_lowercase().ends_with(".test")
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u16 = 1;
    const SOA: u16 = 6;
    const MX: u16 = 15;
    const TXT: u16 = 16;
    const AAAA: u16 = 28;
    const HTTPS: u16 = 65;

    /// Builds the packet by hand so tests compare real wire bytes, which is
    /// what macOS looks at, and can use types `simple_dns` may not know.
    fn wire_query(name: &str, qtype: u16) -> Vec<u8> {
        let mut packet = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            packet.push(u8::try_from(label.len()).unwrap());
            packet.extend_from_slice(label.as_bytes());
        }
        packet.push(0);
        packet.extend_from_slice(&qtype.to_be_bytes());
        packet.extend_from_slice(&1u16.to_be_bytes());
        packet
    }

    #[test]
    fn resolves_test_domain() {
        let response_bytes = handle_query(&wire_query("hello.test", A)).unwrap();
        let response = Packet::parse(&response_bytes).unwrap();

        assert_eq!(response.answers.len(), 1);
        match &response.answers[0].rdata {
            RData::A(a) => {
                assert_eq!(a.address, u32::from_be_bytes(LOCALHOST_IP));
            }
            other => panic!("expected A record, got {other:?}"),
        }
    }

    /// macOS ignores a reply that does not repeat its question and waits five
    /// seconds for a better one, so this must hold for types we have no data for.
    #[test]
    fn every_reply_repeats_the_question() {
        for (label, qtype) in [
            ("A", A),
            ("SOA", SOA),
            ("MX", MX),
            ("TXT", TXT),
            ("AAAA", AAAA),
            ("HTTPS", HTTPS),
        ] {
            let query = wire_query("MyApp.test", qtype);
            let response = handle_query(&query).unwrap();

            assert_eq!(response[4..6], [0, 1], "{label}: question count");
            assert_eq!(
                response[12..query.len()],
                query[12..],
                "{label}: question section"
            );
        }
    }

    #[test]
    fn lookups_without_data_say_so_explicitly() {
        for (label, qtype) in [("AAAA", AAAA), ("HTTPS", HTTPS), ("MX", MX)] {
            let response_bytes = handle_query(&wire_query("myapp.test", qtype)).unwrap();
            let response = Packet::parse(&response_bytes).unwrap();

            assert_eq!(response.rcode(), RCODE::NoError, "{label}");
            assert_eq!(response.answers.len(), 0, "{label}");
            assert_eq!(response.name_servers.len(), 1, "{label}");
            let soa = &response.name_servers[0];
            assert_eq!(soa.name.to_string(), "test", "{label}");
            assert!(matches!(soa.rdata, RData::SOA(_)), "{label}: {soa:?}");
        }
    }

    /// One of these made every lookup slow before: macOS starts asking for a
    /// new type, gets no usable answer and waits.
    #[test]
    fn types_nobody_has_heard_of_get_an_answer_too() {
        const SSHFP: u16 = 44;
        for qtype in [SSHFP, 4711, u16::MAX] {
            let query = wire_query("MyApp.test", qtype);
            let response = handle_query(&query).unwrap();

            assert_eq!(response[..2], query[..2], "{qtype}: ID");
            assert_eq!(response[2..4], [0x81, 0x00], "{qtype}: flags");
            assert_eq!(response[4..12], [0, 1, 0, 0, 0, 0, 0, 0], "{qtype}: counts");
            assert_eq!(response[12..], query[12..], "{qtype}: question");
        }
    }

    /// Or two servers could keep each other busy forever.
    #[test]
    fn replies_get_no_reply() {
        for qtype in [A, 4711] {
            let mut reply = wire_query("myapp.test", qtype);
            reply[2] |= 0x80;

            assert!(handle_query(&reply).is_err(), "{qtype}");
        }
    }

    #[test]
    fn garbage_is_ignored() {
        for garbage in [&[][..], &[0; 11], &[0; 12], &[1; 40], &[0xC0; 40]] {
            assert!(handle_query(garbage).is_err(), "{garbage:?}");
        }
    }

    #[test]
    fn refuses_other_domains() {
        let query = wire_query("hello.com", A);
        let response_bytes = handle_query(&query).unwrap();
        let response = Packet::parse(&response_bytes).unwrap();

        assert_eq!(response.rcode(), RCODE::Refused);
        assert_eq!(response.answers.len(), 0);
        assert_eq!(response_bytes[12..query.len()], query[12..]);
    }

    #[test]
    fn identifies_the_running_daemon() {
        let response_bytes = handle_query(&wire_query(IDENTITY_NAME, TXT)).unwrap();
        let response = Packet::parse(&response_bytes).unwrap();

        let RData::TXT(txt) = &response.answers[0].rdata else {
            panic!("expected TXT, got {:?}", response.answers[0]);
        };
        let attributes = txt.attributes();
        assert_eq!(
            attributes["version"].as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            attributes["pid"].as_deref(),
            Some(std::process::id().to_string().as_str())
        );
    }

    #[test]
    fn only_identifies_itself_under_its_own_name() {
        let response_bytes = handle_query(&wire_query("myapp.test", TXT)).unwrap();
        let response = Packet::parse(&response_bytes).unwrap();

        assert_eq!(response.answers.len(), 0);
    }
}
