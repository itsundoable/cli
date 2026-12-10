//! SRV and TXT lookups for `mongodb+srv://` URLs, asked straight of the system's DNS server.

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::time::Duration;

pub const SRV: u16 = 33;
pub const TXT: u16 = 16;

fn servers() -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = std::fs::read_to_string("/etc/resolv.conf")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|ip| ip.trim().split('%').next()?.parse().ok())
        .collect();
    // No resolv.conf (Windows), or nothing usable in it.
    out.extend(
        ["1.1.1.1", "8.8.8.8"].map(|ip| ip.parse::<IpAddr>().expect("a valid literal address")),
    );
    out
}

pub fn query_packet(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut q = id.to_be_bytes().to_vec();
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.trim_end_matches('.').split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
    q
}

fn u16_at(m: &[u8], at: usize) -> Result<u16> {
    m.get(at..at + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .context("a DNS answer is damaged")
}

/// Reads a possibly compressed name at `at`. Returns it and where it ends.
fn name_at(m: &[u8], mut at: usize) -> Result<(String, usize)> {
    let mut labels = vec![];
    let mut end = None;
    for _ in 0..64 {
        let len = *m.get(at).context("a DNS answer is damaged")? as usize;
        if len == 0 {
            return Ok((labels.join("."), end.unwrap_or(at + 1)));
        }
        if len & 0xC0 == 0xC0 {
            let ptr = (u16_at(m, at)? & 0x3FFF) as usize;
            end.get_or_insert(at + 2);
            at = ptr;
            continue;
        }
        let label = m
            .get(at + 1..at + 1 + len)
            .context("a DNS answer is damaged")?;
        labels.push(String::from_utf8_lossy(label).into_owned());
        at += 1 + len;
    }
    bail!("a DNS answer is damaged")
}

#[derive(Debug, PartialEq)]
pub enum Answer {
    Srv(String, u16),
    Txt(String),
}

/// Answers of type `qtype` in a reply to query `id`.
pub fn parse(m: &[u8], id: u16, qtype: u16) -> Result<Vec<Answer>> {
    if u16_at(m, 0)? != id {
        bail!("a DNS answer is for another question");
    }
    let rcode = m[3] & 0x0F;
    if rcode == 3 {
        bail!("no such name");
    }
    if rcode != 0 {
        bail!("the DNS server failed ({rcode})");
    }
    let qd = u16_at(m, 4)?;
    let an = u16_at(m, 6)?;
    let mut at = 12;
    for _ in 0..qd {
        at = name_at(m, at)?.1 + 4;
    }
    let mut out = vec![];
    for _ in 0..an {
        at = name_at(m, at)?.1;
        let ty = u16_at(m, at)?;
        let len = u16_at(m, at + 8)? as usize;
        let data = at + 10;
        if data + len > m.len() {
            bail!("a DNS answer is damaged");
        }
        if ty == qtype && ty == SRV {
            let port = u16_at(m, data + 4)?;
            out.push(Answer::Srv(name_at(m, data + 6)?.0, port));
        } else if ty == qtype && ty == TXT {
            let mut s = vec![];
            let mut i = data;
            while i < data + len {
                let n = m[i] as usize;
                s.extend_from_slice(m.get(i + 1..i + 1 + n).context("a DNS answer is damaged")?);
                i += 1 + n;
            }
            out.push(Answer::Txt(String::from_utf8_lossy(&s).into_owned()));
        }
        at = data + len;
    }
    Ok(out)
}

fn ask(server: IpAddr, packet: &[u8]) -> Result<Vec<u8>> {
    let addr = SocketAddr::new(server, 53);
    let bind = if server.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = UdpSocket::bind(bind)?;
    sock.set_read_timeout(Some(Duration::from_secs(3)))?;
    sock.send_to(packet, addr)?;
    let mut buf = vec![0u8; 4096];
    let n = sock.recv(&mut buf)?;
    buf.truncate(n);
    if buf.len() > 2 && buf[2] & 0x02 != 0 {
        // Too long for UDP: ask again over TCP.
        let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut msg = (packet.len() as u16).to_be_bytes().to_vec();
        msg.extend_from_slice(packet);
        tcp.write_all(&msg)?;
        let mut len = [0u8; 2];
        tcp.read_exact(&mut len)?;
        buf = vec![0u8; u16::from_be_bytes(len) as usize];
        tcp.read_exact(&mut buf)?;
    }
    Ok(buf)
}

pub fn lookup(name: &str, qtype: u16) -> Result<Vec<Answer>> {
    let mut id = [0u8; 2];
    getrandom::getrandom(&mut id).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let id = u16::from_be_bytes(id);
    let packet = query_packet(id, name, qtype);
    let mut last = None;
    for server in servers() {
        match ask(server, &packet).and_then(|m| parse(&m, id, qtype)) {
            Ok(a) => return Ok(a),
            Err(e) if e.to_string() == "no such name" => return Ok(vec![]),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no DNS server answered")))
        .with_context(|| format!("could not look up {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_srv_and_txt_answers() {
        let q = query_packet(7, "_mongodb._tcp.c.x.net", SRV);
        let mut m = q.clone();
        m[2] = 0x81;
        m[3] = 0x80;
        m[7] = 2;
        // Answer 1: name points at the question, SRV 0 0 27017 a.x.net
        m.extend_from_slice(&[0xC0, 12, 0, 33, 0, 1, 0, 0, 0, 60]);
        let target = [1, b'a', 1, b'x', 3, b'n', b'e', b't', 0];
        m.extend_from_slice(&((6 + target.len()) as u16).to_be_bytes());
        m.extend_from_slice(&[0, 0, 0, 0, 0x69, 0x89]);
        let at = m.len();
        m.extend_from_slice(&target);
        // Answer 2: SRV pointing into answer 1's target, port 27018
        m.extend_from_slice(&[0xC0, 12, 0, 33, 0, 1, 0, 0, 0, 60, 0, 10]);
        m.extend_from_slice(&[0, 0, 0, 0, 0x69, 0x8A, 1, b'b', 0xC0, (at + 2) as u8]);
        assert_eq!(
            parse(&m, 7, SRV).unwrap(),
            [
                Answer::Srv("a.x.net".into(), 27017),
                Answer::Srv("b.x.net".into(), 27018)
            ]
        );
        assert!(parse(&m, 8, SRV).is_err());

        let mut t = query_packet(9, "c.x.net", TXT);
        t[7] = 1;
        t.extend_from_slice(&[
            0xC0, 12, 0, 16, 0, 1, 0, 0, 0, 60, 0, 9, 3, b'a', b'=', b'b', 4,
        ]);
        t.extend_from_slice(b"&c=d");
        assert_eq!(parse(&t, 9, TXT).unwrap(), [Answer::Txt("a=b&c=d".into())]);
    }
}
