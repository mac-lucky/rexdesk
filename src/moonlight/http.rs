//! The GameStream HTTP(S) API: plain HTTP on 47989 and HTTPS (client
//! certificate, host certificate pinned at pairing) on the host's HttpsPort.
//! Hosts speak HTTP/1.1, close after every answer and put errors in the XML,
//! so a GET is a fresh connection read to EOF.

use super::identity::Identity;
use super::xml;
use crate::Result;
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use openssl::x509::X509;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const HTTP_PORT: u16 = 47989;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Host {
    pub address: String,
    pub https_port: u16,
    pub unique_id: String,
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    openssl::rand::rand_bytes(&mut b).expect("random bytes");
    hex(&b)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return Err("odd-length hex".into());
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.into())).collect()
}

impl Host {
    fn url(&self, cmd: &str, args: &str) -> String {
        format!("/{cmd}?uniqueid={}&uuid={}{args}", self.unique_id, random_hex(16))
    }

    fn connect(&self, port: u16, timeout: Option<Duration>) -> Result<TcpStream> {
        let addr = (self.address.as_str(), port).to_socket_addrs()?.next().ok_or_else(|| format!("can't resolve {}", self.address))?;
        let s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| format!("{}:{port}: {e}", self.address))?;
        s.set_read_timeout(timeout)?;
        s.set_write_timeout(Some(CONNECT_TIMEOUT))?;
        Ok(s)
    }

    /// GET over plain HTTP; the answer's XML with status checked.
    pub fn get(&self, cmd: &str, args: &str, timeout: Option<Duration>) -> Result<String> {
        let mut s = self.connect(HTTP_PORT, timeout)?;
        let body = request(&mut s, &self.address, HTTP_PORT, &self.url(cmd, args))?;
        xml::check_status(&body)?;
        Ok(body)
    }

    /// GET over HTTPS with the client identity, accepting only the pinned
    /// host certificate (hostname, chain and expiry are not checked: the host
    /// cert is self-signed and pinned instead).
    pub fn get_tls(&self, id: &Identity, pinned: &X509, cmd: &str, args: &str, timeout: Option<Duration>) -> Result<String> {
        let pinned_der = pinned.to_der()?;
        let mut b = SslConnector::builder(SslMethod::tls_client())?;
        b.set_certificate(&id.cert)?;
        b.set_private_key(&id.key)?;
        b.set_verify_callback(SslVerifyMode::PEER, move |_, ctx| {
            if ctx.error_depth() > 0 {
                return true;
            }
            ctx.current_cert().and_then(|c| c.to_der().ok()).is_some_and(|d| d == pinned_der)
        });
        let connector = b.build();
        let tcp = self.connect(self.https_port, timeout)?;
        let mut conf = connector.configure()?;
        conf.set_verify_hostname(false);
        conf.set_use_server_name_indication(false);
        let mut tls =
            conf.connect(&self.address, tcp).map_err(|e| format!("TLS to {}:{}: {e} (pairing lost?)", self.address, self.https_port))?;
        let body = request(&mut tls, &self.address, self.https_port, &self.url(cmd, args))?;
        xml::check_status(&body)?;
        Ok(body)
    }
}

fn request<S: Read + Write>(s: &mut S, host: &str, port: u16, path: &str) -> Result<String> {
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUser-Agent: rexdesk\r\nConnection: close\r\n\r\n")?;
    s.flush()?;
    let mut raw = Vec::new();
    // TLS hosts may end without close_notify; what arrived before that counts.
    if let Err(e) = s.read_to_end(&mut raw)
        && raw.is_empty()
    {
        return Err(e.into());
    }
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<String> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("malformed HTTP answer")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let mut body = raw[split + 4..].to_vec();
    if head.lines().any(|l| l.starts_with("transfer-encoding:") && l.contains("chunked")) {
        body = dechunk(&body)?;
    } else if let Some(len) = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()) {
        body.truncate(len);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = b.windows(2).position(|w| w == b"\r\n").ok_or("bad chunk")?;
        let size_txt = String::from_utf8_lossy(&b[..line_end]);
        let size = usize::from_str_radix(size_txt.split(';').next().unwrap_or("").trim(), 16)?;
        b = &b[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len() < size {
            return Err("truncated chunk".into());
        }
        out.extend_from_slice(&b[..size]);
        b = b.get(size + 2..).unwrap_or(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_chunked_answers() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloXX";
        assert_eq!(parse_response(plain).unwrap(), "hello");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), "abcde");
    }

    #[test]
    fn hex_round_trip() {
        assert_eq!(hex(&[0, 0xab, 0x10]), "00ab10");
        assert_eq!(unhex("00AB10").unwrap(), vec![0, 0xab, 0x10]);
        assert!(unhex("abc").is_err());
    }
}
