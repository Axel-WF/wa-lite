# WA Lite

A lightweight native WhatsApp client for Windows, written in Rust. It speaks the WhatsApp multi-device protocol directly via [whatsapp-rust](https://github.com/oxidezap/whatsapp-rust) and draws its UI with [egui](https://github.com/emilk/egui): no WebView, no browser engine, one small `wa-lite.exe`. The official Windows app is a web wrapper that uses 1–2 GB of RAM; WA Lite idles around 140 MB.

> **Unofficial client.** Not affiliated with, endorsed by, or connected to WhatsApp or Meta. Using an unofficial client may violate WhatsApp's Terms of Service and could get your account suspended. Use at your own risk.

## Features

- 1:1 and group chats with history synced from your phone; layout and dark theme modelled on the official app
- Replies, reactions, edit (15 min) and delete for everyone; WhatsApp text formatting and link previews
- Read receipts, typing indicators, online / last seen; search across chats and messages
- Photos, videos, documents, voice notes (play, pause, seek); profile pictures
- Stickers (favorites synced from your phone, recents, create from any image) and GIFs via GIPHY, played inline
- Paste or drop files anywhere to send them, with a caption preview
- Toast notifications, tray icon, optional start with Windows

Chats only: no calls, status, channels or communities.

## Build and run

Requires Windows with the MSVC toolchain and Rust 1.95+.

```
cargo build --release
target\release\wa-lite.exe
```

Scan the QR code from your phone (**Settings → Linked devices → Link a device**). Closing the window hides it to the tray. Data lives in `%LOCALAPPDATA%\WALite`; logging out unlinks the device and deletes it.

GIFs need a free [GIPHY API key](https://developers.giphy.com/), entered under **Settings → GIPHY API key**.

## Credits

Flag emoji use [Twemoji](https://github.com/jdecked/twemoji) graphics (© Twitter, Inc. and contributors, [CC-BY 4.0](https://creativecommons.org/licenses/by/4.0/)). GIF search is powered by GIPHY.

## License

[PolyForm Noncommercial 1.0.0](LICENSE): free to use, modify and share for noncommercial purposes; not for sale. Source-available, not OSI open source.
