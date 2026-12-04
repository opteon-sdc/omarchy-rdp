import QtQuick
import Quickshell
import Quickshell.Io

// Reads the server's state with `omarchy-rdp status` and changes it with
// systemctl and `omarchy-rdp config`. Commands run one at a time, as argv,
// never through a shell.
Item {
  id: root

  property var settings: ({})
  property bool fast: false   // the panel is open: poll more often

  function setting(name, fallback) {
    var value = settings ? settings[name] : undefined
    return value === undefined || value === null || value === "" ? fallback : value
  }

  readonly property string cli: {
    var p = String(setting("cliPath", ""))
    return p !== "" ? p : Quickshell.env("HOME") + "/.local/bin/omarchy-rdp"
  }
  readonly property bool notify: setting("notify", true) === true
  readonly property bool autoApply: setting("autoApply", true) === true

  // Last good `omarchy-rdp status`.
  property var st: ({})
  property var outputs: []
  property bool loaded: false
  property string lastError: ""   // why the last status call failed
  property string pending: ""     // action in flight: start, stop, restart, enable, disable, config:<key>
  property string commandError: ""

  readonly property bool ok: loaded && lastError === ""
  readonly property bool running: ok && st.running === true
  readonly property string service: ok ? String(st.service || "") : ""
  readonly property bool starting: service === "activating" || service === "reloading"
  readonly property bool failed: service === "failed"
  readonly property var session: running && st.session && typeof st.session === "object" ? st.session : null
  readonly property bool connected: session !== null && session.active === true
  readonly property bool configured: ok && (st.user || "") !== ""
  readonly property var config: ok && st.config ? st.config : ({})

  signal updated()

  function plain(s, max) {
    return String(s === undefined || s === null ? "" : s).replace(/</g, "‹").replace(/>/g, "›").slice(0, max || 64)
  }

  function accept(d) {
    var c = d.config && typeof d.config === "object" ? d.config : {}
    var kb = c.keyboard && typeof c.keyboard === "object" ? c.keyboard : {}
    var s = d.session && typeof d.session === "object" ? d.session : null
    var addrs = []
    var as = Array.isArray(d.addresses) ? d.addresses : []
    for (var i = 0; i < as.length && addrs.length < 16; i++) {
      var a = as[i] || {}
      if (!/^[0-9a-fA-F:.]{2,45}$/.test(String(a.address))) continue
      addrs.push({
        interface: plain(a.interface, 32),
        address: String(a.address),
        kind: ["tailscale", "wireguard", "lan", "other"].indexOf(String(a.kind)) >= 0 ? String(a.kind) : "other"
      })
    }
    var next = {
      service: plain(d.service, 16),
      enabled: d.enabled === true,
      running: d.running === true,
      started: Number(d.started) || 0,
      restartNeeded: d.restart_needed === true,
      output: plain(d.output, 64),
      session: s ? {
        peer: plain(s.peer, 64),
        since: Number(s.since) || 0,
        active: s.active === true,
        width: Number(s.width) || 0,
        height: Number(s.height) || 0
      } : null,
      user: plain(d.user, 64),
      credentialsError: plain(d.credentials_error, 300),
      fingerprint: plain(d.fingerprint, 100),
      configPath: plain(d.config_path, 260),
      addresses: addrs,
      config: {
        port: Number(c.port) || 3389,
        bind_address: plain(c.bind_address, 45),
        output: plain(c.output, 64),
        fps: Number(c.fps) || 30,
        overlay_cursor: c.overlay_cursor === true,
        h264: c.h264 === true,
        h264_bitrate: Number(c.h264_bitrate) || 8000,
        clipboard: c.clipboard === true,
        audio: c.audio === true,
        audio_play_locally: c.audio_play_locally === true,
        audio_lossless: c.audio_lossless === true,
        keyboard: { layout: plain(kb.layout), variant: plain(kb.variant), options: plain(kb.options) }
      }
    }
    announce(st, next)
    st = next
    lastError = ""
    loaded = true
    updated()
  }

  // A notification when someone logs in or leaves: the desktop is being shared.
  function announce(prev, next) {
    if (!notify || !loaded) return
    var was = prev.session && prev.session.active ? prev.session.peer : ""
    var now = next.session && next.session.active ? next.session.peer : ""
    if (was === now) return
    if (now !== "") notified("connected", now)
    else notified("disconnected", was)
  }
  signal notified(string what, string peer)

  // ---- polling

  property bool pollAgain: false
  function refresh() {
    if (poll.running) { pollAgain = true; return }
    poll.command = [cli, "status"]
    poll.running = true
  }

  Process {
    id: poll
    stdout: StdioCollector { id: pollOut; waitForEnd: true }
    stderr: StdioCollector { id: pollErr; waitForEnd: true }
    onExited: function (code) {
      var doc = null
      try { doc = JSON.parse(String(pollOut.text || "").trim()) } catch (e) {}
      if (code === 0 && doc && typeof doc === "object") {
        root.accept(doc)
      } else {
        var err = String(pollErr.text || "").trim()
        root.lastError = code === 127 || err === "" ? "cli_missing" : root.plain(err.split("\n")[0], 300)
        root.loaded = true
      }
      if (root.pollAgain) { root.pollAgain = false; Qt.callLater(root.refresh) }
    }
  }

  Timer {
    interval: root.fast || root.pending !== "" || root.starting ? 1500 : Math.max(3, Number(root.setting("refresh", 5)) || 5) * 1000
    running: true
    repeat: true
    triggeredOnStart: true
    onTriggered: root.refresh()
  }

  onFastChanged: if (fast) { refresh(); loadOutputs() }
  onCliChanged: refresh()

  function loadOutputs() {
    if (!outputsProc.running) outputsProc.running = true
  }

  Process {
    id: outputsProc
    command: [root.cli, "outputs", "--json"]
    stdout: StdioCollector { id: outputsOut; waitForEnd: true }
    onExited: function (code) {
      var list = []
      try {
        var doc = JSON.parse(String(outputsOut.text || "").trim())
        for (var i = 0; Array.isArray(doc) && i < doc.length && i < 16; i++) {
          var o = doc[i] || {}
          if (!/^[A-Za-z0-9_.-]{1,32}$/.test(String(o.name))) continue
          list.push({ name: String(o.name), width: Number(o.width) || 0, height: Number(o.height) || 0 })
        }
      } catch (e) {}
      if (code === 0) root.outputs = list
    }
  }

  // ---- actions

  property var _queue: []

  function run(name, argv) {
    var q = _queue.slice()
    q.push({ name: name, argv: argv })
    _queue = q
    _next()
  }

  function _next() {
    if (cmd.running || _queue.length === 0) return
    var q = _queue.slice()
    var job = q.shift()
    _queue = q
    pending = job.name
    cmd.command = job.argv
    cmd.running = true
  }

  Process {
    id: cmd
    stderr: StdioCollector { id: cmdErr; waitForEnd: true }
    onExited: function (code) {
      var name = root.pending
      root.pending = ""
      if (code === 0) {
        root.commandError = ""
      } else {
        var lines = String(cmdErr.text || "").trim().split("\n")
        root.commandError = root.plain(lines[lines.length - 1] || ("exit " + code), 300)
        commandErrorClear.restart()
      }
      if (code === 0 && name.indexOf("config:") === 0) root.scheduleApply()
      Qt.callLater(root._next)
      root.refresh()
    }
  }

  Timer {
    id: commandErrorClear
    interval: 15000
    onTriggered: root.commandError = ""
  }

  function systemctl(verb) {
    var args = ["systemctl", "--user"]
    if (verb === "enable" || verb === "disable") args.push(verb, "--now")
    else args.push(verb)
    run(verb, args.concat(["omarchy-rdp.service"]))
  }
  function start() { systemctl("start") }
  function stop() { systemctl("stop") }
  function restart() { systemctl("restart") }
  function setEnabled(on) { systemctl(on ? "enable" : "disable") }

  readonly property var configKeys: [
    "port", "bind_address", "output", "fps", "overlay_cursor", "h264", "h264_bitrate",
    "clipboard", "audio", "audio_play_locally", "audio_lossless"
  ]
  function setConfig(key, value) {
    var v = typeof value === "boolean" ? (value ? "true" : "false") : String(value)
    if (configKeys.indexOf(key) < 0 || v.length > 64 || v.charAt(0) === "-") return
    // Show the new value straight away; the next status read confirms it.
    var c = Object.assign({}, st.config || {})
    c[key] = typeof value === "boolean" ? value : (typeof c[key] === "number" ? Number(value) : v)
    st = Object.assign({}, st, { config: c })
    run("config:" + key, [cli, "config", key, v])
  }

  // Settings take effect on a restart. Without a client nothing is lost, so
  // do it by itself, once the clicking has settled.
  function scheduleApply() {
    if (autoApply) applyTimer.restart()
  }
  Timer {
    id: applyTimer
    interval: 1500
    onTriggered: {
      if (root.pending !== "" || root._queue.length > 0) { applyTimer.restart(); return }
      if (root.running && root.session === null) root.restart()
    }
  }

  // The password is typed in a terminal, never through the shell.
  function setPassword() {
    if (!/^[A-Za-z0-9_.\/~+-]+$/.test(cli)) return
    Quickshell.execDetached(["omarchy-launch-floating-terminal-with-presentation",
      cli + " set-password && systemctl --user try-restart omarchy-rdp.service"])
  }

  function copy(text) {
    Quickshell.execDetached(["wl-copy", "--", String(text)])
  }
}
