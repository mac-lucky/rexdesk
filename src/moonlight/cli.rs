//! `rexdesk pair <host>` and `rexdesk hosts`.

use super::host::{self, parse_serverinfo};
use super::http::Host;
use super::identity::Identity;
use super::pair;
use crate::Result;
use crate::config::{Config, pinned_path};
use openssl::x509::X509;
use std::time::Duration;

pub fn pair_host(name: &str) -> Result<()> {
    let cfg = Config::load()?;
    let hc = cfg.host(name)?;
    let id = Identity::load()?;
    let mut host = Host { address: hc.address.clone(), https_port: 47984, unique_id: cfg.unique_id.clone() };
    let info =
        parse_serverinfo(&host.get("serverinfo", "", Some(Duration::from_secs(5))).map_err(|e| format!("{name} ({}): {e}", hc.address))?);
    host.https_port = info.https_port;
    let pin = pair::new_pin();
    println!("Pairing with {} ({}, {}).", info.hostname, hc.address, info.app_version);
    println!("Open the host's web UI (https://{}:47990), PIN page, and enter:\n\n    {pin}\n", hc.address);
    println!("Name the client \"{}\" there. Waiting...", cfg.device_name);
    let cert = pair::pair(&host, &id, &info.app_version, &cfg.device_name, &pin)?;
    let path = pinned_path(name)?;
    std::fs::create_dir_all(path.parent().ok_or("no config dir")?)?;
    std::fs::write(&path, cert.to_pem()?)?;
    println!("Paired; host certificate pinned in {}.", path.display());
    let si = parse_serverinfo(&host.get_tls(&id, &cert, "serverinfo", "", Some(Duration::from_secs(5)))?);
    if let Some(m) = host::missing_permissions(si.permission) {
        println!("Next: {m}. Apollo gives only the first client it ever paired full rights.");
    }
    Ok(())
}

pub fn list_hosts() -> Result<()> {
    let cfg = Config::load()?;
    cfg.need_hosts()?;
    let id = Identity::load();
    for (name, hc) in &cfg.hosts {
        if hc.kind == "agent" {
            let server = hc.rex_server.clone().unwrap_or_default();
            let state = if crate::agent::reachable(&server) { "Rex server up (agent: rexdesk-agent)" } else { "Rex server unreachable" };
            println!("{name:<18} {:<15} {state}", format!("rex:{server}"));
            continue;
        }
        let host = Host { address: hc.address.clone(), https_port: 47984, unique_id: cfg.unique_id.clone() };
        let pinned = std::fs::read(pinned_path(name)?).ok().and_then(|p| X509::from_pem(&p).ok());
        let state = match host.get("serverinfo", "", Some(Duration::from_secs(2))) {
            Err(_) => "off or unreachable".to_string(),
            Ok(x) => {
                let info = parse_serverinfo(&x);
                let tls = match (&id, &pinned) {
                    (Ok(id), Some(cert)) => {
                        let h = Host { https_port: info.https_port, ..host };
                        match h.get_tls(id, cert, "serverinfo", "", Some(Duration::from_secs(3))) {
                            Ok(x) => match host::missing_permissions(parse_serverinfo(&x).permission) {
                                Some(m) => format!("paired; {m}"),
                                None => "paired, ready".to_string(),
                            },
                            Err(e) => format!("pinned but refused ({e})"),
                        }
                    }
                    (Err(e), Some(_)) => format!("paired, but {e}"),
                    (_, None) => format!("not paired: rexdesk pair {name}"),
                };
                format!("{} {}: {tls}", info.hostname, info.app_version)
            }
        };
        println!("{name:<18} {:<15} {state}", hc.address);
    }
    Ok(())
}

/// Which configured hosts answer `/serverinfo` right now, probed in parallel.
pub fn online_hosts(cfg: &Config) -> Vec<String> {
    let probes: Vec<_> = cfg
        .hosts
        .iter()
        .map(|(name, hc)| {
            let host = Host { address: hc.address.clone(), https_port: 47984, unique_id: cfg.unique_id.clone() };
            let name = name.clone();
            let server = (hc.kind == "agent").then(|| hc.rex_server.clone().unwrap_or_default());
            std::thread::spawn(move || match server {
                // An agent host is up when its Rex server answers.
                Some(s) => crate::agent::reachable(&s).then_some(name),
                None => host.get("serverinfo", "", Some(Duration::from_secs(2))).ok().map(|_| name),
            })
        })
        .collect();
    probes.into_iter().filter_map(|p| p.join().ok().flatten()).collect()
}

/// The host to connect to when none was named: the only one that answers
/// (a PC that dual-boots runs one OS at a time), a choice when several do, and a wait
/// while none does (say, right after waking it). Runs before the pane turns
/// into a screen, as plain lines.
pub fn pick_host(cfg: &Config) -> Result<String> {
    cfg.need_hosts()?;
    let mut waited = false;
    loop {
        let online = online_hosts(cfg);
        match online.len() {
            1 => return Ok(online[0].clone()),
            0 => {
                if !waited {
                    let names: Vec<&str> = cfg.hosts.keys().map(String::as_str).collect();
                    println!("No host answers ({}). Waiting for one; q + Enter gives up.", names.join(", "));
                    waited = true;
                }
                if read_line_within(Duration::from_secs(3))?.is_some_and(|l| l.trim() == "q") {
                    return Err("no host".into());
                }
            }
            _ => {
                for (i, n) in online.iter().enumerate() {
                    println!("  {}  {n}", i + 1);
                }
                println!("Which one? (number + Enter)");
                let Some(l) = read_line_within(Duration::from_secs(600))? else { continue };
                if let Some(n) = l.trim().parse::<usize>().ok().and_then(|i| online.get(i.wrapping_sub(1))) {
                    return Ok(n.clone());
                }
            }
        }
    }
}

/// One line from stdin if it is typed within `wait`. Reads on this thread
/// only when poll(2) says stdin is readable: a reader thread left blocked here
/// would keep reading once the pane is in raw mode and steal the session's
/// key releases and graphics replies.
fn read_line_within(wait: Duration) -> Result<Option<String>> {
    let mut fds = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    let n = unsafe { libc::poll(&mut fds, 1, wait.as_millis().min(i32::MAX as u128) as i32) };
    if n <= 0 {
        return Ok(None);
    }
    // Cooked mode: readable means a whole line (or EOF) is there.
    read_line_from(&mut std::io::stdin().lock()).map(Some)
}

/// One line from `r`. EOF is an error, not an empty line: the pane is gone,
/// so a wait for a host must end instead of probing on and connecting later.
fn read_line_from(r: &mut impl std::io::BufRead) -> Result<String> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Err("input closed".into());
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eof_ends_the_wait() {
        assert!(read_line_from(&mut std::io::Cursor::new(&b""[..])).is_err());
        assert_eq!(read_line_from(&mut std::io::Cursor::new(&b"q\n"[..])).unwrap(), "q\n");
    }
}
