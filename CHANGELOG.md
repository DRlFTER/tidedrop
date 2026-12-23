# Changelog

This file follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Send and receive folders: drop or paste one, or "Send with Tidedrop" on a
  folder in Explorer. Empty folders are left out, and one folder can hold up
  to 5000 files.
- What you receive can be copied to the clipboard, ready to paste: files and
  folders, a picture also as a picture, text, links and Wi-Fi passwords. The
  app asks once, the first time you open it, and it stays off until you say
  yes.
- A settings page, behind the gear: device name, direct link, the folder
  received files are saved in, and whether they're copied.
- Drag what you receive straight off the popup into a folder, an email or a
  chat: files, folders, pictures, text and links. The file stays where it was
  saved.
- Files waiting for a device can be dragged out of the window again, into a
  folder or another app or onto a device, or copied with Ctrl+C.
- Choose the folder received files are saved in. Its name is on the button
  at the bottom of the window, which opens it.
- Send to a phone by QR code: scan it with the phone's camera and the phone
  appears, with no Bluetooth needed on the PC. For desktop PCs and Bluetooth
  adapters that can't wake phones.

### Changed
- The "Direct link" switch moved from the main window to Settings.

### Fixed
- With "Direct link" on, the PC was invisible to phones if Windows refused to
  send the Bluetooth beacon. It is now announced on the network then.
- A PC connected by cable is announced on the network, as well as over
  Bluetooth.
- A phone on "Use this PC's Wi-Fi" couldn't see the PC to send to it.
- A network connected, or reconnected, while the app was running could stay
  unnoticed.
- The PC doesn't see the phone: the log now says why the Bluetooth beacon was
  refused, which network adapters are in use, and which devices couldn't be
  reached.
- The PC could stop being found over Bluetooth after standby until the app
  was restarted. The link is now checked and rebuilt.
- Sending an empty file left the transfer unfinished.

## [1.1.0] - 2026-12-14

### Changed
- The app is now called Tidedrop (it was "Quick Share for Windows"). The setup
  program upgrades an installed copy in place, and your device name, switches
  and network carry over. Portable copy: turn off its two tray menu options
  and quit it before starting the new one.

## [1.0.0] - 2026-12-12

### Added
- A setup program: installs the app with a Start menu shortcut, and optionally
  starts it with Windows, adds the Explorer menu entry and allows it through
  Windows Firewall. Uninstalls from Windows Settings.

## [0.2.0] - 2026-12-12

First public release. Tested with a Galaxy S24.

### Added
- Send and receive files, text and links with Quick Share on Android, over the
  shared Wi-Fi network, with a PIN to compare.
- Direct link: a phone finds the PC over Bluetooth and the transfer moves to the
  PC's own Wi-Fi network, with no router needed.
- "Use this PC's Wi-Fi": a QR code for the phone to join the PC, to send to it
  when the two share no network.
- "Faster": pause this PC's 2.4 GHz Wi-Fi during a large transfer
  (experimental).
- Tray app with drag and drop onto a device, paste from the clipboard,
  "Send with Quick Share" in Explorer and start with Windows.
- Previews for received photos and videos.
- Visibility choice (everyone, 10 minutes, no one) and a device name you can
  change.
- Windows Firewall warning with a one-click fix.
