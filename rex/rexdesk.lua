-- rexdesk's panes and keys for Rex (https://github.com/mac-lucky/rexdesk). Put this file in
-- ~/.config/rex and add to init.lua:
--
--   local rexdesk = require("rexdesk")
--   rexdesk.setup()
--   ... your own bindings ...
--   rexdesk.cmd_keys()   -- optional, last: Cmd shortcuts go to the remote machine
--
-- setup() options, all optional:
--   key      the key that opens and closes rexdesk ("shift+cmd+j"; false for none)
--   bin      the rexdesk binary (~/.local/bin/rexdesk)
--   command  what runs `connect` instead of bin: a wrapper that loads the keys from elsewhere
--   hosts    for rexdesk opened from a session on another Rex host: that host's label,
--            lowercased without spaces or punctuation -> the rexdesk host to connect to
-- cmd_keys() options:
--   keys     more keys to hand over, such as { "shift+cmd+b" }: ones your config binds that are
--            not Rex defaults

local M = {}
local toggle_key
local terminal = "com.superlogical.terminal"
local home = os.getenv("HOME")

-- The directory the pane last reported (OSC 7 file:// URL), or nil.
local function pane_dir(block_id)
  local r = rex.block.call(terminal, "pwd", { block_id = block_id })
  local dir = r and r.pwd and r.pwd:gsub("^file://[^/]*", ""):gsub("%%(%x%x)", function(h)
    return string.char(tonumber(h, 16))
  end)
  if dir ~= "" then return dir end
end

-- A program in a split beside the focused pane, in that pane's directory.
local function split_beside(ctx, label, command, ratio, env, exit)
  return rex.session.new_split{
    anchor_id = ctx.block_id, direction = "horizontal", side = "after", ratio = ratio, focus = true,
    layout = rex.layout.block{
      flavor = terminal .. ".shell", label = label,
      options = { command = command, cwd = pane_dir(ctx.block_id), env = env, exit = exit },
    },
  }
end

-- A connection may fail well after Rex's 250 ms "quick failure", which would close its pane with
-- the error: every failure counts as quick here. A disconnect (exit 0) closes the pane.
local rexdesk_exit = { quick_exit_threshold_ms = 4294967295 }

-- Found by label: with a wrapper command the pane's foreground process need not be rexdesk.
local function rexdesk_panes()
  local ids = {}
  for _, b in ipairs((rex.session.list_blocks{} or {}).blocks or {}) do
    if b.label == "rexdesk" then table.insert(ids, b.block_id) end
  end
  return ids
end

local rex_cli = home
  .. "/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex"

-- Another machine's screen beside this pane. `rexdesk connect` connects to the host that answers,
-- or asks which one when several do.
local function remote_desktop(connect, hosts, key)
  -- Rex for Mac runs these actions on this Mac even when the focused session is on another host
  -- (ctx.server set), but their rex.session calls go to that host, so a split there would run
  -- rexdesk on that machine. From a remote session the pane goes to a "rexdesk" session on this
  -- Mac instead: rexdesk_local runs through the local CLI (rex.exec runs here and `rex do` talks
  -- to this Mac's server), and the app is switched to that session.
  local rexdesk_return -- the remote session to go back to when the local rexdesk pane is closed

  rex.action{
    name  = "rexdesk_local",
    title = "rexdesk in this Mac's rexdesk session (used by Toggle rexdesk from a remote session)",
    args  = { host = "string?" },
    run   = function(_, args)
      local sessions, err = rex.call("session.list")
      if err ~= nil then error(err, 0) end
      local own
      for _, s in ipairs(sessions.sessions or {}) do
        local blocks = rex.call("session.list_blocks", { session_id = s.session_id })
        for _, b in ipairs((blocks or {}).blocks or {}) do
          if b.label == "rexdesk" then return { session_id = s.session_id } end
        end
        if s.label == "rexdesk" then own = s.session_id end
      end
      local command = { connect, "connect" }
      if args.host and args.host ~= "" then table.insert(command, args.host) end
      local layout = rex.layout.block{
        flavor = terminal .. ".shell", label = "rexdesk",
        options = { command = command, cwd = os.getenv("HOME"), exit = rexdesk_exit },
      }
      if own then
        local w, werr = rex.call("session.new_window", { session_id = own, layout = layout, window_label = "rexdesk" })
        if werr ~= nil then error(werr, 0) end
        return { session_id = own, window_id = w.window_id }
      end
      local s, serr = rex.call("session.create", {
        label = "rexdesk", initial_windows = { { layout = layout, window_label = "rexdesk" } },
      })
      if serr ~= nil then error(serr, 0) end
      return { session_id = s.session_id }
    end,
  }

  rex.action{
    name  = "rexdesk_toggle",
    title = "Toggle rexdesk (remote desktop)",
    run   = function(ctx)
      if ctx.server then
        local host = hosts[(ctx.server:lower():gsub("[^%w]", ""))] or ""
        local r, err = rex.exec({ rex_cli, "do", "rexdesk_local", "host=" .. host, "--json" },
          { env = { REX_BLOCK = false, REX_SESSION = false, REX_SERVER = false }, timeout = 15 })
        if r == nil then error(err, 0) end
        if not r.ok then error("rexdesk_local: " .. (r.stderr ~= "" and r.stderr or r.stdout), 0) end
        local out = rex.json.decode(r.stdout)
        rexdesk_return = ctx.session_id
        rex.client.queue("session.select", { session_id = out.session_id, window_id = out.window_id })
        return
      end
      local open = rexdesk_panes()
      if #open > 0 then
        for _, id in ipairs(open) do rex.call("block.close", { session_id = ctx.session_id, block_id = id }) end
        if rexdesk_return then
          rex.client.queue("session.select", { session_id = rexdesk_return })
          rexdesk_return = nil
        end
        return
      end
      split_beside(ctx, "rexdesk", { connect, "connect" }, 0.65, nil, rexdesk_exit)
    end,
  }
  if key then rex.bind(key, "rexdesk_toggle") end
end

-- A cua Space's desktop beside the agent's pane (`rexdesk cua`, the rexcua command). No key: the
-- Claude Code hook hooks/rexcua-open runs `rexcua show SPACE` when a session creates, starts or
-- drives a Space. One pane per Space, labelled rexcua:<space>; a second Space goes below the
-- first, so the agent's pane keeps its width, and focus stays where you type. A Space that stops
-- ends rexdesk with exit 0: the pane closes.
local function cua_spaces(bin)
  local function rexcua_panes()
    local panes = {}
    for _, b in ipairs((rex.session.list_blocks{} or {}).blocks or {}) do
      local space = b.label and b.label:match("^rexcua:(.+)$")
      if space then table.insert(panes, { id = b.block_id, space = space }) end
    end
    return panes
  end
  rex.action{
    name  = "rexcua_show",
    title = "Show a cua Space beside this pane (rexcua)",
    args  = { space = "string" },
    run   = function(ctx, args)
      if ctx.server then error("rexcua shows this Mac's Spaces in this Mac's sessions only", 0) end
      if not args.space:match("^[%w:._-]+$") then error("not a sandbox ref: " .. args.space, 0) end
      -- A bare name is the local sandbox's, so `dev` and `local:dev` share one pane.
      local space = args.space:find(":", 1, true) and args.space or ("local:" .. args.space)
      local open = rexcua_panes()
      for _, p in ipairs(open) do
        if p.space == space then return { block_id = p.id, opened = false } end
      end
      local layout = rex.layout.block{
        flavor = terminal .. ".shell", label = "rexcua:" .. space,
        options = {
          command = { bin, "cua", space, "--agent", ctx.block_id },
          cwd = os.getenv("HOME"), exit = rexdesk_exit,
        },
      }
      local ok
      if #open > 0 then
        ok = rex.session.new_split{
          anchor_id = open[#open].id, direction = "vertical", side = "after", focus = false, layout = layout,
        }
      else
        ok = rex.session.new_split{
          anchor_id = ctx.block_id, direction = "horizontal", side = "after", ratio = 0.65, focus = false, layout = layout,
        }
      end
      if not ok then error("rexcua: could not split beside " .. tostring(ctx.block_id), 0) end
      return { opened = true }
    end,
  }
  rex.action{
    name  = "rexcua_hide",
    title = "Close rexcua panes (one Space, or all)",
    args  = { space = "string?" },
    run   = function(ctx, args)
      local space = args.space
      if space and space ~= "" and not space:find(":", 1, true) then space = "local:" .. space end
      for _, p in ipairs(rexcua_panes()) do
        if not space or space == "" or p.space == space then
          rex.call("block.close", { session_id = ctx.session_id, block_id = p.id })
        end
      end
    end,
  }
end

function M.setup(opts)
  opts = opts or {}
  local bin = opts.bin or home .. "/.local/bin/rexdesk"
  local key = opts.key
  if key == nil then key = "shift+cmd+j" end
  toggle_key = key or nil
  remote_desktop(opts.command or bin, opts.hosts or {}, key)
  cua_spaces(bin)
end

-- In a rexdesk pane the Cmd shortcuts belong to the remote machine: Cmd+W closes the window
-- there, not the pane. Each key below is rebound to rexdesk_key, which writes it into a rexdesk
-- pane as Kitty keyboard press and release events (rexdesk holds Cmd there for it) and anywhere
-- else does what the key did before: the config's own binding when it has one, else Rex's default
-- (docs: reference/mac-actions). So call cmd_keys() after every other binding of a Cmd key. The
-- key that toggles rexdesk stays Rex's, so the pane can always be closed; what macOS keeps
-- (Cmd+Tab, Cmd+Space, Cmd+Q, Cmd+H, Cmd+M) never reaches Rex.
local key_defaults = {
  ["cmd+w"] = { "client.close" }, ["shift+cmd+w"] = { "client.window.close" },
  ["alt+cmd+w"] = { "client.tab.close" }, ["shift+cmd+n"] = { "client.window.new" },
  ["ctrl+cmd+f"] = { "client.window.fullscreen.toggle" }, ["shift+cmd+p"] = { "client.palette.toggle" },
  ["cmd+,"] = { "client.settings" }, ["shift+cmd+,"] = { "client.diagnostics" },
  ["shift+cmd+."] = { "client.notice.dismiss" }, ["cmd+n"] = { "session.new" },
  ["alt+cmd+n"] = { "session.new.on_host" }, ["cmd+k"] = { "session.switch" },
  ["shift+cmd+t"] = { "session.undo_close" }, ["cmd+r"] = { "session.refresh" },
  ["cmd+t"] = { "client.tab.new" }, ["shift+cmd+]"] = { "client.tab.next" },
  ["shift+cmd+["] = { "client.tab.previous" }, ["alt+cmd+u"] = { "client.tab.unread" },
  ["cmd+d"] = { "pane.split.right" }, ["shift+cmd+right"] = { "pane.split.right" },
  ["shift+cmd+left"] = { "pane.split.left" }, ["shift+cmd+up"] = { "pane.split.up" },
  ["shift+cmd+d"] = { "pane.split.down" }, ["shift+cmd+down"] = { "pane.split.down" },
  ["cmd+enter"] = { "pane.split.auto" }, ["alt+cmd+left"] = { "pane.focus.left" },
  ["alt+cmd+right"] = { "pane.focus.right" }, ["alt+cmd+up"] = { "pane.focus.up" },
  ["alt+cmd+down"] = { "pane.focus.down" }, ["cmd+]"] = { "pane.focus_next" },
  ["cmd+["] = { "pane.focus_previous" }, ["alt+cmd+["] = { "client.navigate.back" },
  ["alt+cmd+]"] = { "client.navigate.forward" }, ["alt+shift+cmd+left"] = { "pane.move.left" },
  ["alt+shift+cmd+right"] = { "pane.move.right" }, ["alt+shift+cmd+up"] = { "pane.move.up" },
  ["alt+shift+cmd+down"] = { "pane.move.down" }, ["alt+cmd+enter"] = { "pane.float" },
  ["alt+cmd+m"] = { "pane.minimize_floating" }, ["alt+shift+cmd+enter"] = { "pane.minimize_all_floating" },
  ["shift+cmd+enter"] = { "pane.zoom" }, ["cmd+p"] = { "pane.go_to" },
  ["ctrl+cmd+i"] = { "pane.insert_path" }, ["shift+cmd+c"] = { "pane.copy_mode.enter" },
  ["cmd+backspace"] = { "pane.send_key", { key = "ctrl+u" } },
  ["cmd+left"] = { "pane.send_key", { key = "ctrl+a" } },
  ["cmd+right"] = { "pane.send_key", { key = "ctrl+e" } },
  ["cmd+up"] = { "client.prompt.previous" }, ["cmd+down"] = { "client.prompt.next" },
  ["cmd+pageup"] = { "client.scroll.page_up" }, ["cmd+pagedown"] = { "client.scroll.page_down" },
  ["cmd+home"] = { "client.scroll.top" }, ["cmd+end"] = { "client.scroll.bottom" },
  ["cmd+y"] = { "client.quick_look" }, ["cmd+f"] = { "client.find.open" },
  ["cmd+g"] = { "client.find.next" }, ["shift+cmd+g"] = { "client.find.previous" },
  ["cmd+="] = { "client.font.increase" }, ["shift+cmd+="] = { "client.font.increase" },
  ["cmd+-"] = { "client.font.decrease" }, ["cmd+[Digit0]"] = { "client.font.reset" },
  ["cmd+/"] = { "client.sidebar.toggle" }, ["cmd+."] = { "client.sidebar.activity.toggle" },
  ["alt+cmd+f"] = { "client.sidebar.filter.focus" }, ["shift+cmd+s"] = { "client.tab_style.toggle" },
  ["alt+cmd+t"] = { "client.toolbar.reveal" }, ["alt+shift+cmd+t"] = { "client.pane_header.reveal" },
  ["shift+cmd+u"] = { "client.update.accept" }, ["alt+shift+cmd+u"] = { "client.update.accept_when_idle" },
  -- The Edit menu's keys: Rex gives them no keymap default, but these bindings do fire
  -- (`rex keymap` shows them on rexdesk_key), so Cmd+V reaches rexdesk as a key, not a paste.
  ["cmd+c"] = { "pane.copy" }, ["cmd+x"] = { "pane.copy" }, ["cmd+v"] = { "pane.paste" },
  ["cmd+a"] = { "pane.select_all" }, ["cmd+z"] = { "pane.send_key", { key = "cmd+z" } },
  ["shift+cmd+z"] = { "pane.send_key", { key = "shift+cmd+z" } },
}
for d = 1, 9 do key_defaults["cmd+[Digit" .. d .. "]"] = { "client.tab.goto", { index = d } } end

-- Kitty keyboard protocol: CSI code;mods u, with :3 for the release; mods is 1 + shift 1,
-- alt 2, ctrl 4, super 8.
local kitty_codes = { enter = 13, backspace = 127, tab = 9, escape = 27, space = 32 }
local kitty_csi = {
  up = "1;%sA", down = "1;%sB", right = "1;%sC", left = "1;%sD", home = "1;%sH", ["end"] = "1;%sF",
  pageup = "5;%s~", pagedown = "6;%s~",
}
local function kitty_events(key)
  local mods = 1
  for m in key:gmatch("(%a+)%+") do mods = mods + (({ shift = 1, alt = 2, ctrl = 4, cmd = 8 })[m] or 0) end
  local name = key:match("%+([^+]*)$") or key
  name = name:match("^%[Digit(%d)%]$") or name
  if kitty_csi[name] then
    return "\27[" .. kitty_csi[name]:format(mods) .. "\27[" .. kitty_csi[name]:format(mods .. ":3")
  end
  local code = kitty_codes[name] or (#name == 1 and name:byte())
  if code then return ("\27[%d;%du\27[%d;%d:3u"):format(code, mods, code, mods) end
end

local function is_rexdesk(block_id)
  if block_id == nil then return false end
  for _, b in ipairs((rex.session.list_blocks{} or {}).blocks or {}) do
    if b.block_id == block_id then
      if b.label == "rexdesk" then return true end
      break
    end
  end
  local p = rex.block.call(terminal, "process", { block_id = block_id })
  return p ~= nil and p.foreground ~= nil and p.foreground.name == "rexdesk"
end

-- The same key written with its modifiers in another order.
local function key_id(key)
  local mods, name = {}, key:match("%+([^+]*)$") or key
  for m in key:gmatch("(%a+)%+") do table.insert(mods, m) end
  table.sort(mods)
  return table.concat(mods, "+") .. "+" .. name
end

function M.cmd_keys(opts)
  local keys = {}
  for k, v in pairs(key_defaults) do keys[k] = v end
  for _, k in ipairs(opts and opts.keys or {}) do keys[k] = keys[k] or {} end

  local rexdesk_before = {}
  local function rexdesk_key_run(ctx, args)
    local seq = kitty_events(args.key)
    if seq and is_rexdesk(ctx.block_id) then
      local _, err = rex.block.call(terminal, "write", { block_id = ctx.block_id, data = seq })
      if err == nil then return end
    end
    local before = rexdesk_before[args.key]
    if before == nil then return end
    -- Names of config actions never contain a dot; the client's always do.
    if before[1]:find(".", 1, true) then rex.client.queue(before[1], before[2])
    else rex.invoke(before[1], before[2]) end
  end
  rex.action{
    name = "rexdesk_key",
    title = "Cmd Shortcut (rexdesk-aware)",
    description = "In a rexdesk pane, sends the shortcut to the remote machine; elsewhere does what it did before.",
    args = { key = "string" },
    run = rexdesk_key_run,
  }
  -- A held key runs an action again only if the action says it repeats, so the keys whose previous
  -- action repeats (the client's `repeats: true`, `rex -C <client> actions --json`) get this one:
  -- held Cmd+= keeps growing the font, held Cmd+Z keeps undoing on the remote.
  rex.action{
    name = "rexdesk_key_repeat",
    title = "Cmd Shortcut (rexdesk-aware, repeating)",
    description = "rexdesk_key for a key that repeats while held.",
    args = { key = "string" },
    repeats = true,
    run = rexdesk_key_run,
  }
  local repeating = {}
  for _, a in ipairs({
    "pane.send_key", "client.font.increase", "client.font.decrease", "client.find.next",
    "client.find.previous", "client.scroll.page_up", "client.scroll.page_down", "client.prompt.previous",
    "client.prompt.next", "client.tab.next", "client.tab.previous", "client.navigate.back",
    "client.navigate.forward", "pane.focus.left", "pane.focus.right", "pane.focus.up", "pane.focus.down",
    "pane.focus_next", "pane.focus_previous", "pane.move.left", "pane.move.right", "pane.move.up",
    "pane.move.down",
  }) do repeating[a] = true end
  local own_last = {}
  for _, b in ipairs(rex.bindings()) do
    if b.mode == nil or b.mode == "" then own_last[key_id(b.key)] = b end
  end
  for key, default in pairs(keys) do
    local last = own_last[key_id(key)]
    if toggle_key and key_id(key) == key_id(toggle_key) then
      -- Stays the way out of a rexdesk pane.
    elseif last and last.action then
      rexdesk_before[key] = { last.action, last.args }
    elseif last == nil and default[1] then
      rexdesk_before[key] = default
    end
    -- A key the config binds to a function stays as it is.
    if rexdesk_before[key] then
      rex.bind(key, repeating[rexdesk_before[key][1]] and "rexdesk_key_repeat" or "rexdesk_key", { key = key })
    end
  end
end

return M
