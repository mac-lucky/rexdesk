mod agent;
mod bench;
mod clipboard;
mod config;
mod cpu;
mod cua;
mod keychain;
mod keys;
mod latency;
mod moonlight;
mod play;
mod probe;
mod record;
mod screen;
mod scroll_source;
mod term;
mod video;

use std::process::ExitCode;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const USAGE: &str = "\
usage: rexdesk bench [--fps N] [--seconds N] [--sizes WxH,WxH...] [--record]
       rexdesk probe-input
       rexdesk connect [HOST] [--mode WxH] [--fps N] [--take-over]
       rexdesk cua SPACE [--agent BLOCK] [--fps N]
       rexdesk pair HOST
       rexdesk hosts
       rexdesk identity new [--rotate | --print] | check
       rexdesk agent-key new [--rotate | --print] | check | sha256 | export
       rexdesk play FILE.h264|FILE.hevc [--fps N] [--loop] [--codec h264|hevc]

bench        draws synthetic frames into this pane over Kitty graphics shared memory
             and reports what the terminal kept up with
probe-input  shows and logs the mouse and keyboard events this pane receives
play         decodes an Annex B H.264/HEVC file with VideoToolbox and shows it here
connect      streams HOST (Apollo, Sunshine or a Mac with rexdesk-agent) into this pane;
             ctrl+opt+shift+q disconnects
cua          streams a cua Space (a sandbox ref such as local:dev) into this pane; with
             --agent, ctrl+s types a screenshot's path into that block (the rexcua command)
pair         pairs with HOST by PIN and pins its certificate
hosts        lists the configured hosts and whether they answer and are paired
identity     the client identity Apollo and Sunshine pair with
agent-key    the key rexdesk-agent on another Mac asks for (scripts/install-agent.sh)

Both keys live in the login Keychain. --print writes a new one as JSON, and export the agent
key, to a pipe only; REXDESK_CLIENT_KEY with REXDESK_CLIENT_CERT, and REXDESK_AGENT_KEY, when
set, are used instead of the Keychain. Hosts are in ~/.config/rexdesk/config.toml.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = match args.first().map(String::as_str) {
        Some("bench") => bench::Options::parse(&args[1..]).and_then(bench::run),
        Some("probe-input") => probe::run(),
        Some("play") => play::Options::parse(&args[1..]).and_then(play::run),
        Some("connect") => moonlight::session::ConnectOptions::parse(&args[1..]).and_then(|(n, o)| moonlight::session::run(&n, o)),
        Some("cua") => cua::Options::parse(&args[1..]).and_then(cua::run),
        Some("pair") => args.get(1).ok_or_else(|| "pair needs a host name".into()).and_then(|n| moonlight::cli::pair_host(n)),
        Some("hosts") => moonlight::cli::list_hosts(),
        Some("identity") => moonlight::identity::command(&args[1..]),
        Some("agent-key") => agent::key_command(&args[1..]),
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // connect opened the log: every way it fails lands there too.
            if matches!(args.first().map(String::as_str), Some("connect" | "cua")) {
                moonlight::session::log(&format!("connect failed: {e}"));
            }
            eprintln!("rexdesk: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `~/.cache/rexdesk`, created on demand: where reports go.
pub fn cache_dir() -> Result<std::path::PathBuf> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let dir = std::path::PathBuf::from(home).join(".cache/rexdesk");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
