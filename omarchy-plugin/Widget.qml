// SPDX-License-Identifier: MIT
import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui

// Nimbus (iCloud sync) status for the Omarchy bar.
// Icon state comes from ~/.local/state/nimbus/last-run.json (written by
// nimbus-run via the systemd timer); click opens a panel with
// details and a "Sync now" action, styled like the built-in network/agents
// panels (hero row + section + rows).
Panel {
  id: root
  property string home: Quickshell.env("HOME")
  moduleName: "io.github.NSJohansson.nimbus"
  ipcTarget: "io.github.NSJohansson.nimbus"
  manageIpc: false

  property string icon: "\uf0c2"   // nf-fa-cloud
  property bool ok: true
  property string lastTime: "never"
  property string lastError: ""
  property int count: 0
  property string nextSync: "not scheduled"
  property bool running: false
  property bool errorState: false
  property int photos: 0
  property int videos: 0
  property int documents: 0

  function refresh() {
    if (!statusProc.running) statusProc.running = true
  }

  function syncNow() {
    syncProc.running = true
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  Process {
    id: statusProc
    command: [Quickshell.env("HOME") + "/.local/bin/nimbus-status"]
    stdout: StdioCollector {
      onStreamFinished: {
        try {
          var s = JSON.parse(text.trim())
          root.icon = s.icon
          root.ok = s.ok
          root.lastTime = s.lastTime
          root.lastError = s.error
          root.count = s.count
          root.nextSync = s.nextSync
          root.running = s.running
          root.errorState = !s.ok
          root.photos = s.photos
          root.videos = s.videos
          root.documents = s.documents
        } catch (e) {}
      }
    }
  }

  Process {
    id: syncProc
    command: ["systemctl", "--user", "start", "nimbus.service"]
    onExited: root.refresh()
  }

  Timer {
    interval: 30000
    running: true
    repeat: true
    triggeredOnStart: true
    onTriggered: root.refresh()
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.icon
    slotSize: Style.bar.statusSlot
    hasVisualContent: true
    tooltipText: root.errorState
      ? "Nimbus sync error — click for details"
      : "Nimbus sync OK — last run " + root.lastTime
    onPressed: function(pressedButton) {
      if (pressedButton === Qt.LeftButton) root.toggle()
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    bar: root.bar
    owner: root
    open: root.opened
    contentWidth: panel.fittedContentWidth(Style.space(340))
    contentHeight: panel.fittedContentHeight(panel.loadedContentHeight)

    content: Column {
      anchors.left: parent.left
      anchors.right: parent.right
      anchors.top: parent.top
      spacing: Style.space(12)

      // ---------- Hero: cloud icon + "Nimbus (iCloud)" + status caption ----------
      Row {
        width: parent.width
        spacing: Style.space(14)

        Text {
          textFormat: Text.PlainText
          text: root.icon
          color: root.errorState ? root.bar.urgent : root.bar.foreground
          font.family: root.bar.fontFamily
          font.pixelSize: Style.font.display
          anchors.verticalCenter: parent.verticalCenter
        }

        Column {
          width: parent.width - parent.children[0].implicitWidth - parent.spacing
          spacing: Style.space(2)
          Text {
            textFormat: Text.PlainText
            text: "Nimbus (iCloud)"
            color: root.bar.foreground
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.title
            font.bold: true
          }
          Text {
            textFormat: Text.PlainText
            text: root.running ? "SYNCING NOW\u2026" : (root.errorState ? "LAST SYNC FAILED" : "SYNCED")
            color: root.errorState ? root.bar.urgent : Qt.darker(root.bar.foreground, 1.4)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.caption
            font.bold: true
            font.letterSpacing: 1.2
          }
        }
      }

      // ---------- STATUS ----------
      Text {
        textFormat: Text.PlainText
        text: "STATUS"
        color: Qt.darker(root.bar.foreground, 1.4)
        font.family: root.bar.fontFamily
        font.pixelSize: Style.font.caption
        font.bold: true
        font.letterSpacing: 1.2
      }

      Column {
        width: parent.width
        spacing: Style.space(6)

        Row {
          width: parent.width
          Text {
            textFormat: Text.PlainText
            text: "Last sync"
            color: Qt.darker(root.bar.foreground, 1.4)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
          }
          Text {
            textFormat: Text.PlainText
            text: root.lastTime
            color: root.bar.foreground
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
            horizontalAlignment: Text.AlignRight
            width: parent.width - parent.children[0].implicitWidth
            elide: Text.ElideRight
          }
        }

        Row {
          width: parent.width
          Text {
            textFormat: Text.PlainText
            text: "Next sync"
            color: Qt.darker(root.bar.foreground, 1.4)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
          }
          Text {
            textFormat: Text.PlainText
            text: root.nextSync
            color: root.bar.foreground
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
            horizontalAlignment: Text.AlignRight
            width: parent.width - parent.children[0].implicitWidth
            elide: Text.ElideRight
          }
        }

        Text {
          textFormat: Text.PlainText
          visible: root.lastError !== ""
          text: "Last error: " + root.lastError
          color: root.bar.urgent
          font.family: root.bar.fontFamily
          font.pixelSize: Style.font.body
          wrapMode: Text.Wrap
          width: parent.width
        }

        Button {
          text: "Sync now"
          bordered: true
          foreground: root.bar.foreground
          onClicked: { root.syncNow(); root.close() }
        }
      }

      // ---------- divider ----------
      Rectangle {
        width: parent.width
        height: 1
        color: Qt.darker(root.bar.foreground, 2.2)
        opacity: 0.6
      }

      // ---------- DATA SYNCED ----------
      Text {
        textFormat: Text.PlainText
        text: "DATA SYNCED"
        color: Qt.darker(root.bar.foreground, 1.4)
        font.family: root.bar.fontFamily
        font.pixelSize: Style.font.caption
        font.bold: true
        font.letterSpacing: 1.2
      }

      Column {
        width: parent.width
        spacing: Style.space(6)

        Row {
          width: parent.width
          Text {
            textFormat: Text.PlainText
            text: "Photos"
            color: Qt.darker(root.bar.foreground, 1.4)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
          }
          Text {
            textFormat: Text.PlainText
            text: String(root.photos)
            color: root.bar.foreground
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
            horizontalAlignment: Text.AlignRight
            width: parent.width - parent.children[0].implicitWidth
          }
        }

        Row {
          width: parent.width
          Text {
            textFormat: Text.PlainText
            text: "Videos"
            color: Qt.darker(root.bar.foreground, 1.4)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
          }
          Text {
            textFormat: Text.PlainText
            text: String(root.videos)
            color: root.bar.foreground
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
            horizontalAlignment: Text.AlignRight
            width: parent.width - parent.children[0].implicitWidth
          }
        }

        Row {
          width: parent.width
          Text {
            textFormat: Text.PlainText
            text: "Documents"
            color: Qt.darker(root.bar.foreground, 1.4)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
          }
          Text {
            textFormat: Text.PlainText
            text: String(root.documents)
            color: root.bar.foreground
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.body
            horizontalAlignment: Text.AlignRight
            width: parent.width - parent.children[0].implicitWidth
          }
        }

        Row {
          spacing: Style.space(8)
          Button {
            text: "Photos"
            bordered: true
            foreground: root.bar.foreground
            onClicked: { Quickshell.execDetached(["xdg-open", home + "/Pictures/iCloud"]); root.close() }
          }
          Button {
            text: "Videos"
            bordered: true
            foreground: root.bar.foreground
            onClicked: { Quickshell.execDetached(["xdg-open", home + "/Videos/iCloud"]); root.close() }
          }
          Button {
            text: "Documents"
            bordered: true
            foreground: root.bar.foreground
            onClicked: { Quickshell.execDetached(["xdg-open", home + "/Documents/iCloud"]); root.close() }
          }
        }
      }
    }
  }
}
