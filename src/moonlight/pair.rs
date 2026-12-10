//! GameStream pairing: the client shows a 4-digit PIN, the user types it into
//! the host's web UI, and five requests prove to each side that the other knows
//! it, ending with the host trusting the client certificate and the client
//! pinning the host's. The crypto is kept apart from the HTTP so the tests can
//! play the host's side.

use super::http::{Host, hex, unhex};
use super::identity::Identity;
use super::xml;
use crate::Result;
use openssl::hash::{MessageDigest, hash};
use openssl::pkey::{PKey, Private, Public};
use openssl::sign::{Signer, Verifier};
use openssl::symm::{Cipher, Crypter, Mode};
use openssl::x509::X509;

/// Key and hash of one pairing attempt. SHA-256 for hosts with appversion
/// major >= 7 (every Sunshine and Apollo), SHA-1 for old GFE.
pub struct PairCrypto {
    key: [u8; 16],
    sha256: bool,
}

impl PairCrypto {
    pub fn new(salt: &[u8], pin: &str, sha256: bool) -> Result<PairCrypto> {
        let c = PairCrypto { key: [0; 16], sha256 };
        let h = c.hash(&[salt, pin.as_bytes()])?;
        let mut key = [0u8; 16];
        key.copy_from_slice(&h[..16]);
        Ok(PairCrypto { key, sha256 })
    }

    pub fn hash_len(&self) -> usize {
        if self.sha256 { 32 } else { 20 }
    }

    pub fn hash(&self, parts: &[&[u8]]) -> Result<Vec<u8>> {
        let md = if self.sha256 { MessageDigest::sha256() } else { MessageDigest::sha1() };
        Ok(hash(md, &parts.concat())?.to_vec())
    }

    fn aes(&self, mode: Mode, data: &[u8]) -> Result<Vec<u8>> {
        if !data.len().is_multiple_of(16) {
            return Err("AES block data must be a multiple of 16 bytes".into());
        }
        let mut c = Crypter::new(Cipher::aes_128_ecb(), mode, &self.key, None)?;
        c.pad(false);
        let mut out = vec![0u8; data.len() + 16];
        let n = c.update(data, &mut out)?;
        let m = c.finalize(&mut out[n..])?;
        out.truncate(n + m);
        Ok(out)
    }

    pub fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        self.aes(Mode::Encrypt, data)
    }

    pub fn decrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        self.aes(Mode::Decrypt, data)
    }
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    openssl::rand::rand_bytes(&mut b).expect("random bytes");
    b
}

pub fn sign(key: &PKey<Private>, data: &[u8]) -> Result<Vec<u8>> {
    let mut s = Signer::new(MessageDigest::sha256(), key)?;
    s.update(data)?;
    Ok(s.sign_to_vec()?)
}

fn verify(key: &PKey<Public>, data: &[u8], sig: &[u8]) -> bool {
    [MessageDigest::sha256(), MessageDigest::sha384(), MessageDigest::sha512()].into_iter().any(|md| {
        let ok = Verifier::new(md, key).and_then(|mut v| {
            v.update(data)?;
            v.verify(sig)
        });
        matches!(ok, Ok(true))
    })
}

/// The client's answer to the host's challenge (step 3): the hash of the
/// challenge, our certificate's signature and our secret, zero-padded to 32.
pub fn challenge_answer(c: &PairCrypto, server_challenge: &[u8], client_cert: &X509, client_secret: &[u8]) -> Result<Vec<u8>> {
    let mut h = c.hash(&[server_challenge, client_cert.signature().as_slice(), client_secret])?;
    h.resize(32, 0);
    c.encrypt(&h)
}

/// Step 4: the host signed its secret with its certificate's key, and its
/// earlier answer hashes our challenge with that secret, which only a host
/// that knew the PIN could compute.
pub fn check_host(
    c: &PairCrypto,
    server_cert: &X509,
    client_challenge: &[u8],
    server_response: &[u8],
    pairing_secret: &[u8],
) -> Result<()> {
    if pairing_secret.len() <= 16 {
        return Err("host sent a short pairing secret".into());
    }
    let (secret, sig) = pairing_secret.split_at(16);
    if !verify(&server_cert.public_key()?, secret, sig) {
        return Err("the host's pairing signature does not match its certificate (someone in the middle?)".into());
    }
    let expect = c.hash(&[client_challenge, server_cert.signature().as_slice(), secret])?;
    if expect[..] != server_response[..c.hash_len()] {
        return Err("wrong PIN".into());
    }
    Ok(())
}

fn paired(xml_text: &str) -> Result<()> {
    if xml::tag(xml_text, "paired").as_deref() == Some("1") { Ok(()) } else { Err("the host refused this pairing step".into()) }
}

/// Runs pairing against `host` with `pin`; returns the host certificate to
/// pin. `getservercert` blocks until the PIN is entered on the host, so it has
/// no timeout.
pub fn pair(host: &Host, id: &Identity, app_version: &str, device_name: &str, pin: &str) -> Result<X509> {
    let major: u32 = app_version.split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
    let salt: [u8; 16] = random();
    let c = PairCrypto::new(&salt, pin, major >= 7)?;
    let base = format!("&devicename={device_name}&updateState=1");

    let r = host.get("pair", &format!("{base}&phrase=getservercert&salt={}&clientcert={}", hex(&salt), hex(&id.cert_pem)), None)?;
    paired(&r)?;
    let plain = xml::tag(&r, "plaincert").filter(|p| !p.is_empty()).ok_or("the host is pairing with another client right now")?;
    let server_cert = X509::from_pem(&unhex(&plain)?)?;

    let client_challenge: [u8; 16] = random();
    let r = host.get(
        "pair",
        &format!("{base}&clientchallenge={}", hex(&c.encrypt(&client_challenge)?)),
        Some(std::time::Duration::from_secs(10)),
    )?;
    paired(&r)?;
    let dec = c.decrypt(&unhex(&xml::tag(&r, "challengeresponse").ok_or("no challengeresponse")?)?)?;
    if dec.len() < c.hash_len() + 16 {
        return Err("short challenge response".into());
    }
    let server_response = dec[..c.hash_len()].to_vec();
    let server_challenge = dec[c.hash_len()..c.hash_len() + 16].to_vec();

    let client_secret: [u8; 16] = random();
    let answer = challenge_answer(&c, &server_challenge, &id.cert, &client_secret)?;
    let r = host.get("pair", &format!("{base}&serverchallengeresp={}", hex(&answer)), Some(std::time::Duration::from_secs(10)))?;
    paired(&r)?;
    let pairing_secret = unhex(&xml::tag(&r, "pairingsecret").ok_or("no pairingsecret")?)?;
    check_host(&c, &server_cert, &client_challenge, &server_response, &pairing_secret)?;

    let mut secret = client_secret.to_vec();
    secret.extend(sign(&id.key, &client_secret)?);
    let r = host.get("pair", &format!("{base}&clientpairingsecret={}", hex(&secret)), Some(std::time::Duration::from_secs(10)))?;
    paired(&r)?;

    let r = host.get_tls(id, &server_cert, "pair", &format!("{base}&phrase=pairchallenge"), Some(std::time::Duration::from_secs(10)))?;
    paired(&r)?;
    Ok(server_cert)
}

/// A random 4-digit PIN.
pub fn new_pin() -> String {
    let n = u32::from_le_bytes(random::<4>()) % 10_000;
    format!("{n:04}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays Apollo's side of steps 2-5 with its own identity and checks the
    /// client's math against it, for SHA-256 and SHA-1 hosts.
    fn handshake(sha256: bool, host_pin: &str) -> Result<()> {
        let client = Identity::generate()?;
        let server = Identity::generate()?;
        let salt: [u8; 16] = random();
        let cc = PairCrypto::new(&salt, "4821", sha256)?;
        let hc = PairCrypto::new(&salt, host_pin, sha256)?;

        // Step 2, host: decrypt the client challenge, answer with hash || its own challenge.
        let client_challenge: [u8; 16] = random();
        let rc = hc.decrypt(&cc.encrypt(&client_challenge)?)?;
        let server_secret: [u8; 16] = random();
        let server_challenge: [u8; 16] = random();
        // hash || challenge, zero-padded to the AES block (36 -> 48 bytes for SHA-1).
        let mut plain = hc.hash(&[&rc, server.cert.signature().as_slice(), &server_secret])?;
        plain.extend_from_slice(&server_challenge);
        plain.resize(plain.len().div_ceil(16) * 16, 0);
        let dec = cc.decrypt(&hc.encrypt(&plain)?)?;
        let h = cc.hash_len();
        let (server_response, got_challenge) = (dec[..h].to_vec(), dec[h..h + 16].to_vec());
        let same_pin = host_pin == "4821";
        if same_pin {
            assert_eq!(got_challenge, server_challenge);
        }

        // Step 3: the host checks the client's answer later, against the client secret.
        let client_secret: [u8; 16] = random();
        let answer = hc.decrypt(&challenge_answer(&cc, &got_challenge, &client.cert, &client_secret)?)?;
        let mut expect = hc.hash(&[&server_challenge, client.cert.signature().as_slice(), &client_secret])?;
        expect.resize(32, 0);
        assert_eq!(answer == expect, same_pin);

        // Step 4, client: verify the host.
        let mut pairing_secret = server_secret.to_vec();
        pairing_secret.extend(sign(&server.key, &server_secret)?);
        check_host(&cc, &server.cert, &client_challenge, &server_response, &pairing_secret)
    }

    #[test]
    fn handshake_passes_with_the_right_pin() {
        handshake(true, "4821").unwrap();
        handshake(false, "4821").unwrap();
    }

    #[test]
    fn handshake_catches_a_wrong_pin() {
        // A host with another PIN derives another key: the client's decrypt of its
        // answer is garbage, and the hash check fails as "wrong PIN".
        let e = handshake(true, "1111").unwrap_err().to_string();
        assert!(e.contains("wrong PIN") || e.contains("in the middle"), "{e}");
    }

    #[test]
    fn pins_are_four_digits() {
        for _ in 0..50 {
            let p = new_pin();
            assert_eq!(p.len(), 4);
            assert!(p.chars().all(|c| c.is_ascii_digit()));
        }
    }
}
