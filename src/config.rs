//! `~/.config/rexdesk/config.toml`: this client's GameStream id and the hosts
//! it knows, created with an example on first use. Pinned host certificates
//! (public, from pairing) sit beside it in `pinned/<host>.pem`. Nothing secret
//! is stored here: the keys are in the login Keychain (see keychain.rs).

use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct HostConfig {
    /// "moonlight" (Apollo, Sunshine) or "agent" (rexdesk-agent on a Mac, reached
    /// through `rex -S <rex_server> forward`).
    #[serde(default = "default_kind")]
    pub kind: String,
    /// LAN address or DNS name (moonlight).
    #[serde(default)]
    pub address: String,
    /// The Rex host label whose server reaches the agent (agent).
    #[serde(default)]
    pub rex_server: Option<String>,
    /// The agent's socket on that host (agent).
    #[serde(default = "default_socket")]
    pub socket: String,
    /// The host app to start, matched by title.
    #[serde(default = "default_app")]
    pub app: String,
    /// Apollo only: create a virtual display at the pane's size.
    #[serde(default)]
    pub virtual_display: bool,
    #[serde(default = "default_bitrate")]
    pub bitrate_kbps: u32,
    #[serde(default = "default_fps")]
    pub fps: u32,
    /// What the Mac's Cmd key becomes on the host: "ctrl" (Cmd+C copies) or "win".
    #[serde(default = "default_cmd")]
    pub cmd: String,
}

fn default_kind() -> String {
    "moonlight".into()
}
fn default_socket() -> String {
    "~/.rexdesk/agent.sock".into()
}
fn default_app() -> String {
    "Desktop".into()
}
fn default_bitrate() -> u32 {
    20_000
}
fn default_fps() -> u32 {
    60
}
fn default_cmd() -> String {
    "ctrl".into()
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub struct Config {
    /// The client id hosts key pairing and sessions by (16 hex digits).
    pub unique_id: String,
    /// How hosts list this client.
    #[serde(default = "default_device")]
    pub device_name: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, HostConfig>,
}

fn default_device() -> String {
    "rexdesk".into()
}

const EXAMPLE: &str = r#"
# The machines rexdesk connects to: uncomment and change one of these.

# A PC running Apollo or Sunshine. Then: rexdesk pair gaming-pc
# [hosts.gaming-pc]
# address = "192.168.1.20"
# virtual_display = true    # Apollo only: a display the size of the pane
# cmd = "ctrl"              # what this Mac's Cmd key is there: "ctrl" or "win"

# A Mac running rexdesk-agent (scripts/install-agent.sh), reached through its Rex server.
# [hosts.other-mac]
# kind = "agent"
# rex_server = "other-mac"  # its name in `rex hosts`
"#;

pub fn dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/rexdesk"))
}

impl Config {
    /// A config with no hosts yet.
    fn new(unique_id: String) -> Config {
        Config { unique_id, device_name: default_device(), hosts: BTreeMap::new() }
    }

    /// The file's first contents: this config and the commented example.
    fn first_text(&self) -> Result<String> {
        Ok(format!("{}{EXAMPLE}", toml::to_string_pretty(self)?))
    }

    /// Loads the config, writing one with a fresh id and the example the first time.
    pub fn load() -> Result<Config> {
        let path = dir()?.join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut id = [0u8; 8];
                openssl::rand::rand_bytes(&mut id)?;
                let cfg = Config::new(id.iter().map(|b| format!("{b:02X}")).collect());
                std::fs::create_dir_all(dir()?)?;
                std::fs::write(&path, cfg.first_text()?)?;
                Ok(cfg)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// An error that says what to do when no host is configured.
    pub fn need_hosts(&self) -> Result<()> {
        if self.hosts.is_empty() { Err("no hosts yet: add one to ~/.config/rexdesk/config.toml (it has examples)".into()) } else { Ok(()) }
    }

    pub fn host(&self, name: &str) -> Result<&HostConfig> {
        self.need_hosts()?;
        self.hosts.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.hosts.keys().map(String::as_str).collect();
            format!("no host {name:?} in ~/.config/rexdesk/config.toml (known: {})", known.join(", ")).into()
        })
    }
}

pub fn pinned_path(host: &str) -> Result<PathBuf> {
    Ok(dir()?.join("pinned").join(format!("{host}.pem")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_config_has_no_hosts_and_says_so() {
        let cfg = Config::new("0123456789ABCDEF".into());
        assert_eq!(toml::from_str::<Config>(&cfg.first_text().unwrap()).unwrap(), cfg);
        assert!(cfg.need_hosts().is_err());
        assert!(cfg.host("x").unwrap_err().to_string().contains("no hosts yet"));
    }

    #[test]
    fn the_example_is_a_config() {
        let cfg = Config::new("0123456789ABCDEF".into());
        // Uncommented: the lines that are TOML, without the ones that explain.
        let on = |l: &str| l.strip_prefix("# ").filter(|l| l.starts_with('[') || l.contains(" = ")).unwrap_or(l).to_string();
        let text: Vec<String> = cfg.first_text().unwrap().lines().map(on).collect();
        let cfg: Config = toml::from_str(&text.join("\n")).unwrap();
        assert!(cfg.need_hosts().is_ok());
        assert!(cfg.host("gaming-pc").unwrap().virtual_display);
        assert_eq!(cfg.host("other-mac").unwrap().kind, "agent");
        assert!(cfg.host("nope").unwrap_err().to_string().contains("gaming-pc"));
        assert_eq!(toml::from_str::<Config>(&toml::to_string_pretty(&cfg).unwrap()).unwrap(), cfg);
    }

    #[test]
    fn missing_fields_take_defaults() {
        let cfg: Config = toml::from_str("unique_id = \"AB\"\n[hosts.x]\naddress = \"10.0.0.1\"\n").unwrap();
        let h = cfg.host("x").unwrap();
        assert_eq!((h.app.as_str(), h.fps, h.bitrate_kbps, h.cmd.as_str()), ("Desktop", 60, 20_000, "ctrl"));
        assert_eq!(cfg.device_name, "rexdesk");
    }
}
