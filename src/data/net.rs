//! A TCP connection, encrypted or not, for the drivers that speak their protocol by hand.

use anyhow::{Context, Result, bail};
use rustls::pki_types::ServerName;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

pub enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

fn tcp(host: &str, port: u16) -> Result<TcpStream> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .with_context(|| format!("could not find {host}"))?
        .collect();
    let mut last = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
            Ok(s) => {
                s.set_nodelay(true)?;
                s.set_read_timeout(Some(Duration::from_secs(300)))?;
                s.set_write_timeout(Some(Duration::from_secs(300)))?;
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    match last {
        Some(e) => Err(e).with_context(|| format!("could not reach {host}:{port}")),
        None => bail!("could not find {host}"),
    }
}

fn tls(host: &str, port: u16, verify: bool) -> Result<Stream> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let config = if verify {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(super::pg::tls::Encrypt(provider)))
            .with_no_client_auth()
    };
    let name = ServerName::try_from(host.trim_matches(['[', ']']).to_string())
        .with_context(|| format!("{host} is not a valid host name"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name)?;
    let mut s = rustls::StreamOwned::new(conn, tcp(host, port)?);
    while s.conn.is_handshaking() {
        s.conn
            .complete_io(&mut s.sock)
            .with_context(|| format!("TLS with {host} failed"))?;
    }
    Ok(Stream::Tls(Box::new(s)))
}

/// Opens a connection. With TLS the certificate is checked first. Servers with their own
/// certificate authority (Heroku, DocumentDB) still get an encrypted connection, like
/// `sslmode=require` does for Postgres. `insecure` skips the check from the start.
pub fn open(host: &str, port: u16, use_tls: bool, insecure: bool) -> Result<Stream> {
    if !use_tls {
        return Ok(Stream::Plain(tcp(host, port)?));
    }
    if insecure {
        return tls(host, port, false);
    }
    tls(host, port, true).or_else(|_| tls(host, port, false))
}

/// `%40` and friends in user names and passwords.
pub fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && b[i + 1].is_ascii_hexdigit()
            && b[i + 2].is_ascii_hexdigit()
        {
            let hex = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
            out.push(hex(b[i + 1]) * 16 + hex(b[i + 2]));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `host`, `host:port`, `[::1]:port`.
pub fn host_port(s: &str, default: u16) -> Result<(String, u16)> {
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, after) = rest
            .split_once(']')
            .context("an IPv6 address is not closed")?;
        (h.to_string(), after.strip_prefix(':'))
    } else {
        match s.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (s.to_string(), None),
        }
    };
    if host.is_empty() {
        bail!("the URL has no host");
    }
    let port = match port {
        Some(p) => p.parse().with_context(|| format!("{p} is not a port"))?,
        None => default,
    };
    Ok((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_and_splits_hosts() {
        assert_eq!(unescape("p%40ss%2Fw%zz"), "p@ss/w%zz");
        assert_eq!(unescape("50%"), "50%");
        assert_eq!(host_port("h", 1).unwrap(), ("h".into(), 1));
        assert_eq!(host_port("h:2", 1).unwrap(), ("h".into(), 2));
        assert_eq!(host_port("[::1]:3", 1).unwrap(), ("::1".into(), 3));
        assert!(host_port(":3", 1).is_err());
    }
}
