//! The client identity a GameStream host trusts after pairing: an RSA key and
//! a self-signed certificate. The key is a credential. `rexdesk identity new`
//! makes one and keeps it in the login Keychain; REXDESK_CLIENT_KEY and
//! REXDESK_CLIENT_CERT (PEM), when set, are used instead.

use crate::Result;
use crate::keychain::{self, Store};
use openssl::asn1::Asn1Time;
use openssl::bn::BigNum;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::x509::{X509, X509NameBuilder};

pub const KEY_ENV: &str = "REXDESK_CLIENT_KEY";
pub const CERT_ENV: &str = "REXDESK_CLIENT_CERT";
/// The Keychain account: one item with the key and the certificate, so the two
/// never come from different identities.
const ACCOUNT: &str = "client-identity";

pub struct Identity {
    pub cert: X509,
    pub key: PKey<Private>,
    /// The certificate as PEM text: pairing sends it hex-encoded.
    pub cert_pem: Vec<u8>,
}

impl Identity {
    /// RSA 2048 and SHA-256, the subject hosts expect, valid 20 years (hosts
    /// ignore expiry anyway).
    pub fn generate() -> Result<Identity> {
        let key = PKey::from_rsa(Rsa::generate(2048)?)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", "NVIDIA GameStream Client")?;
        let name = name.build();
        let mut b = X509::builder()?;
        b.set_version(2)?;
        let serial = BigNum::from_u32(0)?.to_asn1_integer()?;
        b.set_serial_number(&serial)?;
        b.set_subject_name(&name)?;
        b.set_issuer_name(&name)?;
        b.set_pubkey(&key)?;
        let (from, until) = (Asn1Time::days_from_now(0)?, Asn1Time::days_from_now(365 * 20)?);
        b.set_not_before(&from)?;
        b.set_not_after(&until)?;
        b.sign(&key, MessageDigest::sha256())?;
        let cert = b.build();
        let cert_pem = cert.to_pem()?;
        Ok(Identity { cert, key, cert_pem })
    }

    /// The identity from the environment, else from the login Keychain.
    pub fn load() -> Result<Identity> {
        Identity::load_from(keychain::env(KEY_ENV), keychain::env(CERT_ENV), &keychain::Login)
    }

    fn load_from(key: Option<String>, cert: Option<String>, store: &dyn Store) -> Result<Identity> {
        match (key, cert) {
            (Some(key), Some(cert)) => Identity::from_pem(&key, &cert).map_err(|e| format!("{KEY_ENV} and {CERT_ENV}: {e}").into()),
            (Some(_), None) => Err(format!("{KEY_ENV} is set and {CERT_ENV} is not").into()),
            (None, Some(_)) => Err(format!("{CERT_ENV} is set and {KEY_ENV} is not").into()),
            (None, None) => {
                let both = store.get(ACCOUNT)?.ok_or("no client identity yet: run `rexdesk identity new`")?;
                Identity::from_pem(&both, &both).map_err(|e| format!("the client identity in the Keychain: {e}").into())
            }
        }
    }

    fn from_pem(key: &str, cert: &str) -> Result<Identity> {
        let key = PKey::private_key_from_pem(key.as_bytes()).map_err(|_| "no PEM private key in it")?;
        let cert = X509::from_pem(cert.as_bytes()).map_err(|_| "no PEM certificate in it")?;
        if !cert.public_key()?.public_eq(&key) {
            return Err("the certificate does not belong to the key".into());
        }
        let cert_pem = cert.to_pem()?;
        Ok(Identity { cert, key, cert_pem })
    }

    /// The key and the certificate as PEM text.
    fn pems(&self) -> Result<(String, String)> {
        Ok((String::from_utf8(self.key.private_key_to_pem_pkcs8()?)?, String::from_utf8(self.cert_pem.clone())?))
    }

    fn fingerprint(&self) -> Result<String> {
        Ok(self.cert.digest(MessageDigest::sha256())?.iter().map(|b| format!("{b:02x}")).collect())
    }
}

/// Whether stdout is a pipe or socket (never a terminal or a file).
pub fn stdout_is_pipe() -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::fstat(1, &mut st) } == 0;
    ok && matches!(st.st_mode & libc::S_IFMT, libc::S_IFIFO | libc::S_IFSOCK)
}

/// `rexdesk identity new [--rotate | --print]` and `rexdesk identity check`.
pub fn command(args: &[String]) -> Result<()> {
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["new"] => create(false),
        ["new", "--rotate"] => create(true),
        ["new", "--print"] => print_new(),
        ["check"] => {
            println!("client identity ok, certificate sha256 {}", Identity::load()?.fingerprint()?);
            Ok(())
        }
        _ => Err("identity takes new [--rotate | --print] or check".into()),
    }
}

/// A new identity into the Keychain.
fn create(rotate: bool) -> Result<()> {
    let id = Identity::generate()?;
    let (key, cert) = id.pems()?;
    keychain::store_new(&keychain::Login, ACCOUNT, &format!("{key}{cert}"), rotate)?;
    println!("client identity stored in the login Keychain, certificate sha256 {}", id.fingerprint()?);
    println!("Next: rexdesk pair HOST{}", if rotate { " for every host, and remove the old client in its web UI" } else { "" });
    Ok(())
}

/// A new identity as JSON for a secret manager of your own, kept nowhere here.
fn print_new() -> Result<()> {
    // Only into a pipe: a terminal would show the key, a file would keep it on disk.
    if !stdout_is_pipe() {
        return Err("this prints a private key: pipe it into your secret manager".into());
    }
    let (key, cert) = Identity::generate()?.pems()?;
    print!("{}", serde_json::json!({ "key": key, "cert": cert }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::tests::Memory;

    #[test]
    fn generates_a_self_signed_identity() {
        let id = Identity::generate().unwrap();
        assert!(id.cert.verify(&id.key).unwrap());
        let subject: Vec<String> = id.cert.subject_name().entries().map(|e| e.data().to_string().unwrap()).collect();
        assert_eq!(subject, vec!["NVIDIA GameStream Client"]);
        assert!(id.pems().unwrap().1.starts_with("-----BEGIN CERTIFICATE-----"));
    }

    #[test]
    fn loads_from_the_environment_then_the_store() {
        let (given, stored) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let m = Memory::default();
        let none = Identity::load_from(None, None, &m).err().unwrap().to_string();
        assert!(none.contains("rexdesk identity new"), "{none}");
        let (key, cert) = stored.pems().unwrap();
        m.set(ACCOUNT, &format!("{key}{cert}")).unwrap();
        assert_eq!(Identity::load_from(None, None, &m).unwrap().cert_pem, stored.cert_pem);
        let (key, cert) = given.pems().unwrap();
        assert_eq!(Identity::load_from(Some(key.clone()), Some(cert), &m).unwrap().cert_pem, given.cert_pem);
        // Half an identity, or two halves of different ones, is an error, never a silent fallback.
        assert!(Identity::load_from(Some(key.clone()), None, &m).is_err());
        assert!(Identity::load_from(Some(key), Some(stored.pems().unwrap().1), &m).is_err());
    }
}
