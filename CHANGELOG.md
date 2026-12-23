# Changelog

This file follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and
versions follow [Semantic Versioning](https://semver.org/).

## [1.2.0] - 2026-12-23

To update, download the setup program and run it over your installed copy. There's no need to uninstall first, and your settings are kept.

### Added

#### Send and receive folders

<img src="https://raw.githubusercontent.com/DRlFTER/tidedrop/v1.2.0/docs/1.2.0/folders.png" width="320" alt="A folder waiting to be sent, above three nearby devices">

1. Drop a folder onto the window, paste it with Ctrl+V, or right-click it in Explorer and choose **Send with Tidedrop**.
2. Click the phone or PC to send it to.

A folder sent from the phone arrives with its subfolders. Empty folders are left out, and one folder can hold up to 5000 files.

#### Send by QR code, without Bluetooth on the PC

<img src="https://raw.githubusercontent.com/DRlFTER/tidedrop/v1.2.0/docs/1.2.0/qr-code.png" width="320" alt="The window showing a QR code with a file waiting below it">

For desktop PCs, and for Bluetooth adapters that can't wake phones.

1. Drop your files onto the window.
2. Click **Phone not listed?** (or **Show QR code**).
3. Scan the code with the phone's camera. The files send as soon as the phone appears.

The phone and PC need to be on the same network. A cabled PC needs a router that puts cabled and Wi-Fi devices together, which guest networks usually don't. If you can't share a network, choose **Use this PC's Wi-Fi** under the code.

#### Copy what you receive

<img src="https://raw.githubusercontent.com/DRlFTER/tidedrop/v1.2.0/docs/1.2.0/clipboard.png" width="320" alt="The question asking whether to copy what you receive">

1. Choose **Turn on** when the app asks, or switch on **Copy what you receive** in Settings.
2. Receive something, then paste it with Ctrl+V.

Works with files, folders, pictures (also as a picture), text, links and Wi-Fi passwords. It stays off until you say yes, because it replaces what you had copied.

#### Drag files out

<img src="https://raw.githubusercontent.com/DRlFTER/tidedrop/v1.2.0/docs/1.2.0/drag-out.png" width="320" alt="The popup after receiving a photo, saved and copied">

- Drag anywhere on a received card into a folder, an email or a chat. The file stays where it was saved.
- Files still waiting to be sent can be dragged out of the window again, or onto a device, or copied with Ctrl+C.

#### Settings, and a save folder of your choice

<img src="https://raw.githubusercontent.com/DRlFTER/tidedrop/v1.2.0/docs/1.2.0/settings.png" width="320" alt="The settings page: device name, direct link, save folder and copy switch">

1. Click the gear at the bottom of the window.
2. Set the device name, direct link, where received files are saved and whether they're copied.

To change the save folder, choose **Change** under **Save received files to**. The button at the bottom of the window shows the folder's name and opens it. **Use Downloads** goes back to the default.

### Changed
- The "Direct link" switch moved from the main window to Settings.

### Fixed
- With "Direct link" on, the PC was invisible to phones if Windows refused to send the Bluetooth beacon. It is now announced on the network then.
- A PC connected by cable is announced on the network, as well as over Bluetooth.
- A phone on "Use this PC's Wi-Fi" couldn't see the PC to send to it.
- A network connected, or reconnected, while the app was running could stay unnoticed.
- The PC could stop being found over Bluetooth after standby until the app was restarted. The link is now checked and rebuilt.
- Sending an empty file left the transfer unfinished.
- When the PC doesn't see the phone, the log now says why the Bluetooth beacon was refused, which network adapters are in use, and which devices couldn't be reached.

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
