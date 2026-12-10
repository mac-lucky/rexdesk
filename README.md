# rexdesk

Another machine's screen in a [Rex](https://www.superlogical.com/rex) pane, driven with your Mac's mouse and
keyboard. It can show:

- a PC running [Apollo](https://github.com/ClassicOldSong/Apollo) or
  [Sunshine](https://github.com/LizardByte/Sunshine), over the Moonlight protocol
- another Mac, through a small agent you install there
- a local [cua](https://github.com/trycua/cua) sandbox, beside the coding agent that drives it

VideoToolbox decodes the stream and Kitty graphics over shared memory put it in the pane, at up to 60 fps.

rexdesk is a hobby project. It is not affiliated with Rex, Moonlight, Apollo, Sunshine or cua.

## What it does not do

- Sound, game controllers, and games that capture the mouse (Rex cannot lock the pointer).
- More than about 2.1 megapixels: Rex draws a bigger Kitty image as a faint ghost, so larger screens are scaled down.
- Cmd+Tab, Cmd+Space, Cmd+Q, Cmd+H and Cmd+M. macOS keeps those.
- cua sandboxes that run somewhere else.

## Install

You need an Apple silicon Mac with Rex 1.0, the Xcode command line tools, Rust 1.88 or newer,
[just](https://just.systems) and jq.

```sh
git clone https://github.com/mac-lucky/rexdesk
cd rexdesk
just install       # rexdesk and rexcua, into ~/.local/bin
just install-rex   # rexdesk.lua, into ~/.config/rex
```

Put `~/.local/bin` on your PATH if it is not there yet (in zsh, `path+=(~/.local/bin)` in `~/.zshrc`).

Add rexdesk to `~/.config/rex/init.lua`, then run `rex config reload`:

```lua
local rexdesk = require("rexdesk")
rexdesk.setup()

-- your other bindings

rexdesk.cmd_keys()
```

`setup()` binds Shift+Cmd+J, which opens and closes the pane. `cmd_keys()` is optional and goes last. It sends
shortcuts such as Cmd+W to the remote machine while a rexdesk pane has focus, and leaves them alone everywhere else.
The options are at the top of `rex/rexdesk.lua`.

## Connect to a PC

1. Make the identity your PC will know this Mac by: `rexdesk identity new`
2. Run `rexdesk hosts` once. It creates `~/.config/rexdesk/config.toml`; add your PC there:

   ```toml
   [hosts.gaming-pc]
   address = "192.168.1.20"
   virtual_display = true    # Apollo only: a display the size of the pane
   ```

3. `rexdesk pair gaming-pc` shows a PIN. Type it into the PC's web UI at `https://192.168.1.20:47990`.
4. Apollo gives full rights only to the first client it ever paired. If rexdesk is not the first, allow it to launch
   apps and use the mouse and keyboard on Apollo's Clients page. `rexdesk hosts` says what is missing.

5. Connect with Shift+Cmd+J.

Disconnecting leaves the desktop session running on the PC, and the next connection resumes it. With `virtual_display`,
connecting from a pane of another size starts it again instead.

A host can also set `app` (what to start, by its title in Apollo or Sunshine; `"Desktop"` if not set), `fps` (60) and
`bitrate_kbps` (20000). The last two work for a Mac too.

## Connect to another Mac

That Mac needs Apple silicon, macOS 14 or newer and Rex, and has to show up in `rex hosts` here. On this Mac you also
need a codesigning certificate; the Apple Development one Xcode makes for a free account is enough.

1. Make the key the two Macs share: `rexdesk agent-key new`
2. Run `rexdesk hosts` once. It creates `~/.config/rexdesk/config.toml`; add the other Mac there:

   ```toml
   [hosts.other-mac]
   kind = "agent"
   rex_server = "other-mac"    # its name in `rex hosts`
   ```

3. `just install-agent other-mac` builds and signs the agent, copies it over and starts it.
4. Connect with Shift+Cmd+J. The first time, the other Mac asks to allow Screen Recording and Accessibility for
   `rexdesk-agent`. Allow both there and connect again.

### Who can use the agent

The agent can see the screen and type, so it checks who is asking. A connection has to come from a program signed by
Rex's developer, and has to prove that it has the shared key. The key sits in both Macs' Keychains, and the agent is
built to accept only that one.

It does not protect you from programs already running under your own account. On this Mac, one could have rexdesk hand
it the key. On the other Mac, the traffic between the Rex server and the agent is not encrypted after the check, so one
could put its own socket in the agent's place, pass the check on to the real agent, and watch a session.

## cua sandboxes

`rexcua show local:dev` opens a sandbox's desktop beside the current pane. Ctrl+S in it saves a screenshot and types
its path into the pane you opened it from. The pane closes when the sandbox stops.

To have Claude Code open the pane whenever it creates, starts or drives a sandbox, run
`hooks/rexcua-open/install.sh`. It adds a hook to `~/.claude/settings.json` and keeps a backup.

## Keys

| Key | What it does |
|---|---|
| Shift+Cmd+J | opens or closes the pane |
| Ctrl+Option+Shift+Q | disconnects |
| Cmd | is Ctrl on a PC (or the Windows key, with `cmd = "win"`), and Cmd on a Mac |
| Cmd+V | on a PC or a Mac, pastes what you copied here since you connected |
| Option+Tab, Option+Space | are Cmd+Tab and Cmd+Space on a Mac |

Cmd+V works this way only with `cmd_keys()`. A PC gets the text typed out, up to 512 KiB. If you have copied nothing
new since the last paste, it pastes the remote machine's own clipboard, and it skips text that a password manager marks
as concealed.

Edit > Paste types whatever is on this Mac's clipboard, passwords included. Without `cmd_keys()`, so does Cmd+V.
Nothing is ever copied back from the remote machine.

## Where things are

- Keys are in the login Keychain, under `rexdesk`. After a rebuild macOS may ask whether the new binary can read them.
  To keep them in a password manager instead, set `REXDESK_CLIENT_KEY`, `REXDESK_CLIENT_CERT` and `REXDESK_AGENT_KEY`
  when you run rexdesk. `rexdesk identity new --print` and `rexdesk agent-key new --print` make them.
- Hosts and their pinned certificates are in `~/.config/rexdesk`.
- If something fails to connect, look in `~/.cache/rexdesk/connect.log`.

## Uninstall

On another Mac that runs the agent:

```sh
launchctl bootout gui/$(id -u)/com.user.rexdesk-agent
rm ~/Library/LaunchAgents/com.user.rexdesk-agent.plist ~/.local/bin/rexdesk-agent
rm -r ~/.rexdesk
security delete-generic-password -s rexdesk-agent
```

Then remove `rexdesk-agent` from Screen Recording and Accessibility in System Settings.

On this Mac, take rexdesk out of `~/.config/rex/init.lua` and the hook, if you added it, out of
`~/.claude/settings.json`. Then:

```sh
rm ~/.local/bin/rexdesk ~/.local/bin/rexcua ~/.config/rex/rexdesk.lua
rm -r ~/.config/rexdesk ~/.cache/rexdesk
security delete-generic-password -s rexdesk -a client-identity
security delete-generic-password -s rexdesk -a agent-key
```

## Development

`just check` runs the formatter, clippy and the tests. The VideoToolbox tests make their clip with ffmpeg and are
skipped without it.

`rexdesk play clip.h264` tests decoding and drawing without a remote machine, `just bench` measures what the terminal
keeps up with, and `just probe` shows which mouse and keyboard events reach the pane.

The wire format between rexdesk and the agent is described at the top of `agent/main.swift`. Change it together with
`src/agent.rs`.

## License

Copyright (C) 2026 mac-lucky. GPL-3.0, because it links
[moonlight-common-c](https://github.com/moonlight-stream/moonlight-common-c). Third-party licenses are in
[THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES).
