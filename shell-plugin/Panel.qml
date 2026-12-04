import QtQuick
import Quickshell
import qs.Commons
import qs.Commons as Commons
import qs.Ui

Panel {
  id: root
  moduleName: "io.github.opteon-sdc.omarchy-rdp"
  ipcTarget: "rdp"
  manageIpc: false

  Commons.Translations { id: strings; directory: Qt.resolvedUrl("i18n") }
  function tr(key, fallback) { return strings.t(key, fallback) }

  readonly property color foreground: bar ? bar.foreground : Color.foreground
  readonly property color urgent: bar ? bar.urgent : Color.urgent
  readonly property color dim: Qt.darker(foreground, 1.45)
  readonly property color accentColor: Color.accent
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family

  readonly property int panelWidth: Math.max(340, Math.min(800, Number(setting("panelWidth", 420)) || 420))
  readonly property bool hideWhenStopped: setting("hideWhenStopped", false) === true

  readonly property string glyphRemote: String.fromCodePoint(0xF08B9)     // nf-md-remote_desktop
  readonly property string glyphShare: String.fromCodePoint(0xF1483)      // nf-md-monitor_share
  readonly property string glyphAlert: String.fromCodePoint(0xF0026)      // nf-md-alert
  readonly property string glyphRefresh: String.fromCodePoint(0xF0450)    // nf-md-refresh
  readonly property string glyphRestart: String.fromCodePoint(0xF0709)    // nf-md-restart
  readonly property string glyphDisconnect: String.fromCodePoint(0xF0319) // nf-md-lan_disconnect
  readonly property string glyphCopy: String.fromCodePoint(0xF018F)       // nf-md-content_copy
  readonly property string glyphKey: String.fromCodePoint(0xF0306)        // nf-md-key
  readonly property string glyphTabConnect: String.fromCodePoint(0xF0317) // nf-md-lan
  readonly property string glyphTabSettings: String.fromCodePoint(0xF0493) // nf-md-cog

  readonly property var st: svc.st
  readonly property var cfg: svc.config
  readonly property bool alerting: svc.ok && (svc.failed || (st.credentialsError || "") !== "")

  // Seconds a session has lasted; ticks while someone is connected.
  property real now: Date.now()
  Timer {
    interval: 1000
    repeat: true
    running: svc.connected && root.opened
    onTriggered: root.now = Date.now()
  }
  function duration(since) {
    var s = Math.max(0, Math.floor(now / 1000 - since))
    var h = Math.floor(s / 3600)
    var m = Math.floor((s % 3600) / 60)
    if (h > 0) return tr("time.hours", "%1 h %2 min").arg(Commons.I18n.formatNumber(h)).arg(Commons.I18n.formatNumber(m))
    if (m > 0) return tr("time.minutes", "%1 min").arg(Commons.I18n.formatNumber(m))
    return tr("time.seconds", "%1 s").arg(Commons.I18n.formatNumber(s % 60))
  }

  // "100.71.2.3:51234" or "[fd7a::1]:51234" -> the address alone.
  function hostOf(peer) {
    var p = String(peer || "")
    var m = p.match(/^\[(.*)\]:\d+$/)
    if (m) return m[1]
    var i = p.lastIndexOf(":")
    return i > 0 && p.indexOf(":") === i ? p.slice(0, i) : p
  }
  function withPort(address) {
    var port = cfg.port || 3389
    var a = String(address).indexOf(":") >= 0 ? "[" + address + "]" : address
    return port === 3389 ? a : a + ":" + port
  }
  function kindLabel(kind) { return tr("kind." + kind, kind) }

  // Where a client can reach the server, given what it listens on.
  readonly property var reachable: {
    var list = st.addresses || []
    var bind = cfg.bind_address || "0.0.0.0"
    var out = []
    for (var i = 0; i < list.length; i++) {
      var a = list[i]
      var v6 = a.address.indexOf(":") >= 0
      if (bind === "::" || (bind === "0.0.0.0" && !v6) || bind === a.address) out.push(a)
    }
    return out
  }

  readonly property string stateText: {
    if (!svc.loaded) return tr("state.loading", "Loading…")
    if (!svc.ok) return tr("state.unavailable", "Not installed")
    if (!svc.configured) return tr("state.noPassword", "No password set")
    if (svc.failed) return tr("state.failed", "Failed to start")
    if (svc.starting) return tr("state.starting", "Starting…")
    if (svc.connected) return tr("state.connected", "Connected · %1").arg(hostOf(svc.session.peer))
    if (svc.session) return tr("state.loggingIn", "Login from %1…").arg(hostOf(svc.session.peer))
    if (svc.running) return tr("state.waiting", "Waiting for a connection")
    return tr("state.stopped", "Off")
  }

  function message(key) {
    var s = String(key || "")
    if (s === "cli_missing") return tr("error.cli", "omarchy-rdp was not found. Run ./install.sh in the omarchy-remote-desktop folder.")
    return s
  }

  // Tabs; the last one picked is kept while the shell runs.
  property string tab: String(setting("defaultTab", "connection"))
  readonly property var tabs: [
    { value: "connection", label: tr("tab.connection", "Connection"), icon: glyphTabConnect },
    { value: "settings", label: tr("tab.settings", "Settings"), icon: glyphTabSettings }
  ]
  readonly property string currentTab: tab === "settings" ? "settings" : "connection"
  function cycleTab(step) { tab = currentTab === "settings" ? "connection" : "settings" }

  visible: !(hideWhenStopped && svc.ok && !svc.running && !svc.starting)
  implicitWidth: visible ? button.implicitWidth : 0
  implicitHeight: button.implicitHeight

  RdpService {
    id: svc
    settings: root.settings
    fast: root.opened
    onNotified: function (what, peer) {
      var title = what === "connected" ? root.tr("notify.connected", "Remote desktop connected") : root.tr("notify.disconnected", "Remote desktop disconnected")
      Quickshell.execDetached(["notify-send", "-a", "Remote desktop", "-i", "preferences-desktop-remote-desktop", "--", title, root.hostOf(peer)])
    }
  }

  function togglePower() {
    if (!svc.ok || !svc.configured) return
    if (svc.running || svc.starting) svc.stop()
    else svc.start()
  }

  // `omarchy-shell rdp <function>`: the panel and the server, for keybindings.
  Commons.ShellIpc {
    target: "rdp"
    function open(): void { root.open() }
    function close(): void { root.close() }
    function show(): void { root.open() }
    function hide(): void { root.close() }
    function toggle(): void { root.toggle() }
    function start(): void { svc.start() }
    function stop(): void { svc.stop() }
    function restart(): void { svc.restart() }
    function togglePower(): void { root.togglePower() }
  }

  onOpenedChanged: if (opened) Qt.callLater(function () { keyCatcher.forceActiveFocus() })

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.alerting ? root.glyphAlert : (svc.connected ? root.glyphShare : root.glyphRemote)
    opacity: svc.running || svc.starting || root.alerting ? 1 : 0.55
    active: svc.connected || root.alerting
    tooltipText: root.tr("title", "Remote desktop") + " · " + root.stateText
    onPressed: function (b) {
      if (b === Qt.MiddleButton) root.togglePower()
      else root.toggle()
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: keyCatcher
    contentWidth: panel.fittedContentWidth(Style.space(root.panelWidth))
    contentHeight: panel.fittedContentHeight(column.implicitHeight, Style.space(1100))

    PanelKeyCatcher {
      id: keyCatcher
      anchors.fill: parent
      onCloseRequested: root.close()
      onTabRequested: function (direction) { root.switchPanel(direction) }
      onMoveRequested: function (dx, dy) { if (dx !== 0) root.cycleTab(dx) }
      onActivateRequested: root.togglePower()
      onTextKey: function (t) {
        var key = String(t).toLowerCase()
        if (key === " ") root.togglePower()
        else if (key === "r") svc.refresh()
      }

      Flickable {
        anchors.fill: parent
        contentWidth: width
        contentHeight: column.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds

        Column {
          id: column
          width: parent.width
          spacing: Style.space(14)

          // ---------- Hero ----------
          Item {
            width: parent.width
            implicitHeight: Math.max(heroIcon.implicitHeight, heroLabels.implicitHeight, powerSwitch.implicitHeight)

            Label {
              id: heroIcon
              text: svc.connected ? root.glyphShare : root.glyphRemote
              color: root.alerting ? root.urgent : (svc.connected ? root.accentColor : root.foreground)
              opacity: svc.running || root.alerting ? 1 : 0.6
              font.pixelSize: Style.font.display
              anchors.left: parent.left
              anchors.verticalCenter: parent.verticalCenter
            }

            Column {
              id: heroLabels
              anchors.left: heroIcon.right
              anchors.leftMargin: Style.space(14)
              anchors.right: powerSwitch.left
              anchors.rightMargin: Style.space(10)
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(2)

              Label {
                width: parent.width
                text: root.tr("title", "Remote desktop")
                font.pixelSize: Style.font.title
                font.bold: true
                elide: Text.ElideRight
              }
              Label {
                width: parent.width
                text: root.stateText.toUpperCase()
                color: svc.connected ? root.accentColor : root.dim
                font.pixelSize: Style.font.caption
                font.bold: true
                font.letterSpacing: 1.2
                elide: Text.ElideRight
              }
            }

            ToggleSwitch {
              id: powerSwitch
              visible: svc.ok && svc.configured
              checked: svc.running || svc.starting || svc.pending === "start"
              busy: svc.pending === "start" || svc.pending === "stop" || svc.pending === "restart"
              foreground: root.foreground
              anchors.right: parent.right
              anchors.verticalCenter: parent.verticalCenter
              onToggled: root.togglePower()

              PanelToolTip {
                visible: powerSwitch.containsMouse
                text: svc.running ? root.tr("action.stop", "Stop the server") : root.tr("action.start", "Start the server")
              }
            }
          }

          // ---------- Problems ----------
          Banner {
            visible: (st.credentialsError || "") !== ""
            text: st.credentialsError || ""
          }
          Banner {
            visible: svc.failed && (st.credentialsError || "") === ""
            text: root.tr("error.failed", "The server stopped with an error. See: journalctl --user -u omarchy-rdp")
          }
          Banner {
            visible: svc.commandError !== ""
            text: svc.commandError
          }
          Banner {
            visible: svc.loaded && !svc.ok
            text: root.message(svc.lastError)
          }

          // ---------- First run ----------
          Column {
            visible: svc.ok && !svc.configured && (st.credentialsError || "") === ""
            width: parent.width
            spacing: Style.space(10)

            Label {
              width: parent.width
              wrapMode: Text.WordWrap
              color: root.dim
              font.pixelSize: Style.font.bodySmall
              text: root.tr("setup.help", "Choose the user name and password RDP clients log in with. It is separate from your Linux password; use at least 12 characters.")
            }
            Button {
              iconText: root.glyphKey
              text: root.tr("action.setPassword", "Set a password")
              fontSize: Style.font.bodySmall
              foreground: root.foreground
              fontFamily: root.fontFamily
              bordered: true
              onClicked: { svc.setPassword(); root.close() }
            }
          }

          // ---------- Session ----------
          Rectangle {
            visible: svc.session !== null
            width: parent.width
            implicitHeight: sessionText.implicitHeight + Style.space(18)
            radius: Style.space(6)
            color: "transparent"
            border.width: 1
            border.color: svc.connected ? Qt.rgba(root.accentColor.r, root.accentColor.g, root.accentColor.b, 0.7)
              : Qt.rgba(root.foreground.r, root.foreground.g, root.foreground.b, 0.18)

            Column {
              id: sessionText
              anchors.left: parent.left
              anchors.right: disconnectButton.left
              anchors.leftMargin: Style.space(12)
              anchors.rightMargin: Style.space(10)
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(4)

              Label {
                width: parent.width
                text: svc.session ? root.hostOf(svc.session.peer) : ""
                font.pixelSize: Style.font.bodySmall
                font.bold: true
                elide: Text.ElideRight
              }
              Label {
                width: parent.width
                text: {
                  var s = svc.session
                  if (!s) return ""
                  if (!s.active) return root.tr("session.loggingIn", "Logging in…")
                  var t = root.tr("session.since", "Connected for %1").arg(root.duration(s.since))
                  if (s.width > 0) t += " · " + s.width + "×" + s.height
                  return t
                }
                color: root.dim
                font.pixelSize: Style.font.caption
                elide: Text.ElideRight
              }
            }

            Button {
              id: disconnectButton
              anchors.right: parent.right
              anchors.rightMargin: Style.space(8)
              anchors.verticalCenter: parent.verticalCenter
              iconText: root.glyphDisconnect
              text: root.tr("action.disconnect", "Disconnect")
              tooltipText: root.tr("action.disconnectHelp", "Restarts the server, which ends the session")
              fontSize: Style.font.caption
              foreground: root.foreground
              fontFamily: root.fontFamily
              bordered: true
              enabled: svc.pending === ""
              onClicked: svc.restart()
            }
          }

          // ---------- Pending settings ----------
          Rectangle {
            visible: svc.running && st.restartNeeded === true
            width: parent.width
            implicitHeight: Math.max(restartText.implicitHeight, restartButton.implicitHeight) + Style.space(14)
            radius: Style.space(6)
            color: Qt.rgba(root.accentColor.r, root.accentColor.g, root.accentColor.b, 0.1)
            border.width: 1
            border.color: Qt.rgba(root.accentColor.r, root.accentColor.g, root.accentColor.b, 0.5)

            Label {
              id: restartText
              anchors.left: parent.left
              anchors.right: restartButton.left
              anchors.margins: Style.space(10)
              anchors.verticalCenter: parent.verticalCenter
              text: svc.session ? root.tr("restart.connected", "Changed settings apply after a restart, which ends the current session.")
                : root.tr("restart.idle", "Changed settings apply after a restart.")
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }
            Button {
              id: restartButton
              anchors.right: parent.right
              anchors.rightMargin: Style.space(8)
              anchors.verticalCenter: parent.verticalCenter
              iconText: root.glyphRestart
              iconSpinning: svc.pending === "restart"
              text: root.tr("action.restart", "Restart")
              fontSize: Style.font.caption
              foreground: root.foreground
              fontFamily: root.fontFamily
              bordered: true
              enabled: svc.pending === ""
              onClicked: svc.restart()
            }
          }

          // ---------- Tabs ----------
          PanelSeparator { visible: svc.ok; foreground: root.foreground }

          ButtonGroup {
            visible: svc.ok
            width: parent.width
            options: root.tabs.map(function (t) { return { value: t.value, label: t.label } })
            value: root.currentTab
            foreground: root.foreground
            fontFamily: root.fontFamily
            fontSize: Style.font.bodySmall
            focusable: false
            onChanged: function (v) { root.tab = v }
          }

          // Connection: where to connect, who logs in, how to check the certificate.
          Column {
            visible: svc.ok && root.currentTab === "connection"
            width: parent.width
            spacing: Style.space(8)

            SectionLabel { text: root.tr("connection.addresses", "Connect to") }

            Repeater {
              model: root.reachable
              CopyRow {
                required property var modelData
                label: root.kindLabel(modelData.kind) + " · " + modelData.interface
                value: root.withPort(modelData.address)
              }
            }
            Label {
              visible: root.reachable.length === 0
              width: parent.width
              text: root.tr("connection.noAddress", "%1 is not an address of this machine right now.").arg(cfg.bind_address || "")
              color: root.urgent
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }

            Item { width: 1; height: Style.space(2) }
            InfoPair { label: root.tr("connection.user", "User"); value: st.user || "–" }
            InfoPair { label: root.tr("connection.port", "Port"); value: String(cfg.port || 3389) }
            CopyRow {
              visible: (st.fingerprint || "") !== ""
              label: root.tr("connection.fingerprint", "Certificate (SHA-256)")
              value: st.fingerprint || ""
              small: true
            }
            Label {
              width: parent.width
              text: root.tr("connection.fingerprintHelp", "Compare this with what your client shows the first time you connect.")
              color: root.dim
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }

            Item { width: 1; height: Style.space(2) }
            Toggle {
              width: parent.width
              label: root.tr("connection.autostart", "Start with the desktop")
              description: root.tr("connection.autostartHelp", "Runs the server whenever you are logged in.")
              checked: st.enabled === true
              enabled: svc.configured && svc.pending === ""
              foreground: root.foreground
              fontFamily: root.fontFamily
              titleSize: Style.font.bodySmall
              onClicked: svc.setEnabled(!(st.enabled === true))
            }
            Button {
              visible: svc.configured
              iconText: root.glyphKey
              text: root.tr("action.changePassword", "Change password")
              fontSize: Style.font.bodySmall
              foreground: root.foreground
              fontFamily: root.fontFamily
              bordered: true
              onClicked: { svc.setPassword(); root.close() }
            }
          }

          // Settings: written to config.toml, applied with a restart.
          Column {
            visible: svc.ok && root.currentTab === "settings"
            width: parent.width
            spacing: Style.space(8)

            SectionLabel { text: root.tr("settings.listen", "Listen on") }
            ButtonGroup {
              width: parent.width
              options: {
                var out = [{ value: "0.0.0.0", label: root.tr("settings.everywhere", "Everywhere") }]
                var seen = { "0.0.0.0": true }
                var list = st.addresses || []
                for (var i = 0; i < list.length; i++) {
                  var a = list[i]
                  if (a.address.indexOf(":") >= 0 || seen[a.address]) continue
                  seen[a.address] = true
                  out.push({ value: a.address, label: root.kindLabel(a.kind), tooltip: a.address + " (" + a.interface + ")" })
                }
                var b = cfg.bind_address || "0.0.0.0"
                if (!seen[b]) out.push({ value: b, label: b })
                return out
              }
              value: cfg.bind_address || "0.0.0.0"
              foreground: root.foreground
              fontFamily: root.fontFamily
              fontSize: Style.font.caption
              focusable: false
              onChanged: function (v) { svc.setConfig("bind_address", v) }
            }
            Label {
              width: parent.width
              text: (cfg.bind_address || "0.0.0.0") === "0.0.0.0" || cfg.bind_address === "::"
                ? root.tr("settings.listenAllHelp", "Reachable on every network this machine is on. Over the internet, prefer Tailscale or WireGuard.")
                : root.tr("settings.listenOneHelp", "Only reachable through %1.").arg(cfg.bind_address)
              color: root.dim
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }

            SectionLabel { visible: svc.outputs.length > 1; text: root.tr("settings.monitor", "Monitor") }
            ButtonGroup {
              visible: svc.outputs.length > 1
              width: parent.width
              options: {
                var out = [{ value: "", label: root.tr("settings.firstMonitor", "First") }]
                for (var i = 0; i < svc.outputs.length; i++) {
                  var o = svc.outputs[i]
                  out.push({ value: o.name, label: o.name, tooltip: o.width + "×" + o.height })
                }
                return out
              }
              value: cfg.output || ""
              foreground: root.foreground
              fontFamily: root.fontFamily
              fontSize: Style.font.caption
              focusable: false
              onChanged: function (v) { svc.setConfig("output", v) }
            }

            SectionLabel { text: root.tr("settings.picture", "Picture") }
            Row {
              width: parent.width
              spacing: Style.space(8)
              Label {
                width: parent.width - fpsGroup.width - parent.spacing
                anchors.verticalCenter: parent.verticalCenter
                text: root.tr("settings.fps", "Frames per second")
                font.pixelSize: Style.font.bodySmall
                elide: Text.ElideRight
              }
              ButtonGroup {
                id: fpsGroup
                options: root.choices([15, 30, 60], cfg.fps || 30).map(function (v) { return { value: String(v), label: String(v) } })
                value: String(cfg.fps || 30)
                foreground: root.foreground
                fontFamily: root.fontFamily
                fontSize: Style.font.caption
                focusable: false
                onChanged: function (v) { svc.setConfig("fps", v) }
              }
            }
            SettingToggle {
              key: "h264"
              label: root.tr("settings.h264", "H.264 video")
              description: root.tr("settings.h264Help", "Much less bandwidth for scrolling and video. Text is sharpened losslessly once the screen is still.")
            }
            Row {
              visible: cfg.h264 === true
              width: parent.width
              spacing: Style.space(8)
              Label {
                width: parent.width - bitrateGroup.width - parent.spacing
                anchors.verticalCenter: parent.verticalCenter
                text: root.tr("settings.bitrate", "H.264 bitrate")
                font.pixelSize: Style.font.bodySmall
                elide: Text.ElideRight
              }
              ButtonGroup {
                id: bitrateGroup
                options: root.choices([4000, 8000, 16000], cfg.h264_bitrate || 8000).map(function (v) {
                  return { value: String(v), label: Commons.I18n.formatNumber(v / 1000, v % 1000 ? 1 : 0) + " Mbit/s" }
                })
                value: String(cfg.h264_bitrate || 8000)
                foreground: root.foreground
                fontFamily: root.fontFamily
                fontSize: Style.font.caption
                focusable: false
                onChanged: function (v) { svc.setConfig("h264_bitrate", v) }
              }
            }
            SettingToggle {
              key: "overlay_cursor"
              label: root.tr("settings.overlayCursor", "Cursor in the picture")
              description: root.tr("settings.overlayCursorHelp", "Shows the real cursor shape, but it lags behind by one round trip.")
            }

            SectionLabel { text: root.tr("settings.sharing", "Sharing") }
            SettingToggle {
              key: "clipboard"
              label: root.tr("settings.clipboard", "Clipboard")
              description: root.tr("settings.clipboardHelp", "Copy and paste text and images both ways.")
            }
            SettingToggle {
              key: "audio"
              label: root.tr("settings.audio", "Sound on the client")
              description: root.tr("settings.audioHelp", "Desktop sound plays on the connected computer.")
            }
            SettingToggle {
              visible: cfg.audio === true
              key: "audio_play_locally"
              label: root.tr("settings.audioLocal", "Also play here")
              description: root.tr("settings.audioLocalHelp", "Keep sound on this machine's speakers during a session.")
            }
            SettingToggle {
              visible: cfg.audio === true
              key: "audio_lossless"
              label: root.tr("settings.audioLossless", "Lossless sound")
              description: root.tr("settings.audioLosslessHelp", "About 1.5 Mbit/s instead of 400 kbit/s.")
            }

            Label {
              width: parent.width
              text: svc.autoApply ? root.tr("settings.autoApply", "Changes restart the server by themselves while nobody is connected.")
                : root.tr("settings.manualApply", "Changes apply after a restart.")
              color: root.dim
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }
          }
        }
      }
    }
  }

  function choices(base, extra) {
    var out = base.slice()
    if (out.indexOf(extra) < 0) out.push(extra)
    return out.sort(function (a, b) { return a - b })
  }

  component Label: Text {
    textFormat: Text.PlainText
    color: root.foreground
    font.family: root.fontFamily
    font.pixelSize: Style.font.body
  }

  component SectionLabel: Text {
    textFormat: Text.PlainText
    width: parent ? parent.width : 0
    color: root.dim
    font.family: root.fontFamily
    font.pixelSize: Style.font.caption
    font.bold: true
    font.letterSpacing: 1.2
    font.capitalization: Font.AllUppercase
    topPadding: Style.space(4)
  }

  component Banner: Rectangle {
    property string text: ""
    width: parent ? parent.width : 0
    implicitHeight: bannerText.implicitHeight + Style.space(16)
    radius: Style.space(6)
    color: Qt.rgba(root.urgent.r, root.urgent.g, root.urgent.b, 0.15)
    border.width: 1
    border.color: Qt.rgba(root.urgent.r, root.urgent.g, root.urgent.b, 0.5)

    Text {
      id: bannerText
      textFormat: Text.PlainText
      anchors.fill: parent
      anchors.margins: Style.space(8)
      text: root.glyphAlert + "  " + parent.text
      color: root.urgent
      font.family: root.fontFamily
      font.pixelSize: Style.font.bodySmall
      wrapMode: Text.WordWrap
    }
  }

  component SettingToggle: Toggle {
    property string key: ""
    width: parent ? parent.width : 0
    checked: root.cfg[key] === true
    enabled: svc.ok
    foreground: root.foreground
    fontFamily: root.fontFamily
    titleSize: Style.font.bodySmall
    onClicked: svc.setConfig(key, !(root.cfg[key] === true))
  }

  // A label and a value; click to copy the value.
  component CopyRow: Rectangle {
    id: copyRow
    property string label: ""
    property string value: ""
    property bool small: false
    property bool copied: false
    width: parent ? parent.width : 0
    implicitHeight: copyText.implicitHeight + Style.space(12)
    radius: Style.space(6)
    color: copyMouse.containsMouse ? Qt.rgba(root.foreground.r, root.foreground.g, root.foreground.b, 0.08) : "transparent"
    border.width: 1
    border.color: Qt.rgba(root.foreground.r, root.foreground.g, root.foreground.b, copyMouse.containsMouse ? 0.45 : 0.18)
    Behavior on color { ColorAnimation { duration: Style.duration(120) } }

    Column {
      id: copyText
      anchors.left: parent.left
      anchors.right: copyIcon.left
      anchors.leftMargin: Style.space(10)
      anchors.rightMargin: Style.space(8)
      anchors.verticalCenter: parent.verticalCenter
      spacing: Style.space(2)
      Text {
        textFormat: Text.PlainText
        width: parent.width
        text: copyRow.label
        color: root.dim
        font.family: root.fontFamily
        font.pixelSize: Style.font.caption
        elide: Text.ElideRight
      }
      Text {
        textFormat: Text.PlainText
        width: parent.width
        text: copyRow.value
        color: root.foreground
        font.family: root.fontFamily
        font.pixelSize: copyRow.small ? Style.font.caption : Style.font.bodySmall
        font.bold: !copyRow.small
        wrapMode: copyRow.small ? Text.WrapAnywhere : Text.NoWrap
        elide: copyRow.small ? Text.ElideNone : Text.ElideRight
      }
    }
    Text {
      id: copyIcon
      textFormat: Text.PlainText
      anchors.right: parent.right
      anchors.rightMargin: Style.space(10)
      anchors.verticalCenter: parent.verticalCenter
      text: copyRow.copied ? root.tr("action.copied", "Copied") : root.glyphCopy
      color: copyRow.copied || copyMouse.containsMouse ? root.accentColor : root.dim
      font.family: root.fontFamily
      font.pixelSize: copyRow.copied ? Style.font.caption : Style.font.bodySmall
    }
    Timer { id: copiedTimer; interval: 1500; onTriggered: copyRow.copied = false }
    MouseArea {
      id: copyMouse
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: { svc.copy(copyRow.value); copyRow.copied = true; copiedTimer.restart() }
    }
  }

  component InfoPair: Item {
    property string label: ""
    property string value: ""
    width: parent ? parent.width : 0
    implicitHeight: Math.max(pairLabel.implicitHeight, pairValue.implicitHeight)

    Text {
      id: pairLabel
      textFormat: Text.PlainText
      anchors.left: parent.left
      anchors.right: pairValue.left
      anchors.rightMargin: Style.space(8)
      elide: Text.ElideRight
      text: parent.label
      color: root.foreground
      opacity: 0.6
      font.family: root.fontFamily
      font.pixelSize: Style.font.bodySmall
    }
    Text {
      id: pairValue
      textFormat: Text.PlainText
      anchors.right: parent.right
      text: parent.value
      color: root.foreground
      font.family: root.fontFamily
      font.pixelSize: Style.font.bodySmall
    }
  }
}
