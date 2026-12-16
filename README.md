# Lucent Obsidian (Sk1lie's Fork)

A native Rust glass dock that replaces the Windows 10 and 11 taskbar (x64) — no WebView, no browser engine.

> This is a fork of [Ayoub-Yone/Lucent-Obsidian](https://github.com/Ayoub-Yone/Lucent-Obsidian) (the native Rust successor to [Lucent](https://github.com/Ayoub-Yone/Lucent)). All credit for the original architecture and design goes to [Ayoub-Yone](https://github.com/Ayoub-Yone) and the upstream contributors.

### [Download from Releases](https://github.com/Sk1lie/Lucent-Obsidian/releases/latest)

1. On the Releases page, under **Assets**, download `LucentObsidian_<version>_x64-setup.exe`.
2. Run it. If SmartScreen warns you (the app is not code-signed), click **More info**, then **Run anyway**.
3. The bar appears at the bottom of the screen. Press **Ctrl + Alt + Shift + R** at any time to restore the Windows taskbar.

> **Note on updates:** The built-in updater in **Settings › About** is left unmodified and still points to the upstream `Ayoub-Yone/Lucent-Obsidian` repository. To keep the fork's features, update manually from [this fork's Releases](https://github.com/Sk1lie/Lucent-Obsidian/releases) instead of using the in-app updater.

Upstream community: [Original Discord](https://discord.gg/y2U57CQ5CC) · [Support Ayoub-Yone on Ko-fi](https://ko-fi.com/ayoubyone)

![The music player pulled off the bar, with live lyrics](docs/player.jpg)

## What's different in this fork

### New widgets

All new widgets follow a **zero-cost when idle** rule: if a widget is not in the dock, it uses 0% CPU, 0 background threads, and ~0 RAM. Background workers start lazily and stop/free resources immediately when no longer needed.

- **Ping & Speedtest (`ping`):** Live ICMP latency tile (`1×1` color-coded RTT, `2×1` with a 30-sample sparkline and packet-loss markers), jitter/min/avg/max/loss stats over 60 samples, selectable targets (`1.1.1.1`, `8.8.8.8`, default gateway, or custom host), configurable interval (`1` / `2` / `5` s), and an on-demand Download Speedtest via Cloudflare (`speed.cloudflare.com/__down`) with progress and cancel.
- **Screenshot, Eyedropper & OCR (`screenshot`):** Region, Window (`PrintWindow` with DWM frame cropping), and Full-screen capture with a fast Win32+GDI freeze-frame overlay (0 VRAM, multi-monitor negative coordinates & Per-Monitor DPI aware), ×8 color eyedropper (`#RRGGBB` and `rgb(...)`), offline text recognition via WinRT `Windows.Media.Ocr`, clipboard copy + auto-save to `Pictures\Screenshots`, and optional global hotkeys in Settings.
- **QR Generator (`qr`):** `1×1` tile with a flyout that renders a QR code from typed text or the clipboard (respects private clipboard entries from password managers, no background clipboard listener).
- **Phone Link (`phone-link`):** Local LAN HTTP + WebSocket companion — scan the QR code from your phone's browser with no app install required. Supports two-way clipboard text/links, streaming file transfers up to 256 MB (including drag-and-drop onto the dock tile to send files to the phone), and remote control (volume, media transport, PC lock). Protected by a 32-byte session token and restricted to private LAN subnets (`10/8`, `172.16/12`, `192.168/16`).
- **All Batteries (`all-batteries`):** Unified `auto`-width widget combining the laptop battery and connected wireless peripherals (mouse, headphones, keyboard, controller) in a single tile that smoothly expands and shrinks as devices connect or disconnect.

### Native Live Wallpaper engine (`lucent-wallpaper`)

- Hardware-accelerated desktop wallpaper renderer sitting behind desktop icons, supporting static images, Media Foundation hardware video, and real-time DX12 WGSL shaders.
- Includes the built-in 4× MSAA **`Liquid`** real-time ribbon shader (`builtin:liquid-ribbon`), with zero video memory buffer and seamless OLED-black animation.
- Wallpaper Engine `scene.pkg` support is intentionally excluded.

### Fixes & UX improvements

- **Idle efficiency:** Removed unconditional background polling of the per-app audio mixer (`Need::Mixer` now runs only while the `volume` flyout is open).
- **Search typing fix:** Fixed the Windows system beep (`MessageBeep`) when typing in dock Search or switching keyboard layouts (`Alt+Shift`).
- **Widget resizing:** Disabled accidental right-edge mouse drag-resizing on dock widgets; resizing (`1×1` / `2×1` / `3×1`) is done via the right-click context menu.
- **Antigravity AI quota widget:** Fixed `antigravity` quota polling for `agy` CLI v1.5.18 without requiring `useLocalCliCredentials`.

### Removed upstream widgets

To keep the dock focused and lean, the following widget groups (along with their pollers, secrets, and settings) were removed:

- **Social:** `gmail`, `x`, `youtube`, `instagram`, `tiktok`
- **Prayer:** `prayer`
- **Revenue:** `stripe`, `polar`, `dodo`, `datafast`
- **Dev:** `github`, `leetcode`, `api-counter`
- **Links:** `links`

## Core features (from upstream Lucent Obsidian)

- **Music on the bar.** The bar takes the colours of the cover and moves with the sound. Pull the player off the bar to place it anywhere, stretch it, and show synced lyrics.
- **Volume by scrolling.** Turn the wheel over an app's icon or over the music to change that app's volume only.
- **Pin by dragging.** Drag shortcuts (`.lnk` or `.url`), programs (`.exe`) or folders from the desktop or Explorer onto the bar. Release at the insertion marker to pin them. Keep the originals in place so the pins can open them.
- **File Shelf.** Drop files directly on the shelf to keep them one click away.
- **Games.** The bar hides in front of a game and gives its memory back while you play.
- **Your look.** Thirteen themes in glass, stone and plain colours, your own picture or GIF as the Start button or as an app's icon, a bar on any edge and on every screen.
- Pinned and open apps, search, calendar, weather, AI usage quotas, system stats, clipboard history, gaming hub, and more.

![The themes of Lucent Obsidian](docs/themes.jpg)

## Coming from Lucent 2.x

Run the installer from [Releases](https://github.com/Sk1lie/Lucent-Obsidian/releases/latest). Lucent Obsidian takes its place: the old app is uninstalled and your settings, pinned apps, widgets and pictures are copied on the first start. The old data stays in `%APPDATA%\lucent` as a backup.

If you installed Lucent with the `.msi` file, Windows asks for administrator rights to remove it.

Not in Lucent Obsidian yet: tray icons kept on the bar, custom CSS, and recipe import and export. [Lucent 2.1.6](https://github.com/Ayoub-Yone/Lucent/releases/tag/v2.1.6) stays available if you need them.

## Good to know

- Windows 10 or 11, 64-bit. Live glass needs Windows 10 version 2004 or later; older builds keep a frosted surface.
- **Ctrl + Alt + Shift + R** gives the Windows taskbar back at any time.
- No telemetry. Your data stays in `%APPDATA%\lucent-obsidian`.
- Lyrics are off by default: turning them on sends the title of the song that plays to [lrclib.net](https://lrclib.net).
- 14 languages, Arabic and Persian right to left.

## Verify the download

Each release's notes give the SHA-256 hash of the installer. To compare:

```powershell
Get-FileHash .\LucentObsidian_*_x64-setup.exe -Algorithm SHA256
```

## Build from source

Requirements: Windows 10 or 11 x64, Rust stable (MSVC), NSIS 3 for the installer.

```powershell
cargo test --workspace
cargo run --release -p lucent-app
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

The build goes to `C:\BuildCache\lucent-optimized` (see `.cargo/config.toml`).

## Antivirus transparency

An unsigned installer is sometimes flagged by one or two antivirus heuristics. These are the sensitive system APIs the app uses, and why:

| API | Why |
|---|---|
| DXGI desktop duplication, `WDA_EXCLUDEFROMCAPTURE` | The glass shows what is behind the bar. Frames stay in memory, never saved or sent. |
| `SetWinEventHook` | Know which window comes to the front, to hide the bar in front of a fullscreen game. |
| `SetWindowsHookEx` (mouse, keyboard) | The window animation on Minimize, the Windows key and Alt+Tab. Keys are never recorded. |
| `SendInput` | Paste a clipboard item, media keys, the Windows key. |
| `AddClipboardFormatListener` | Clipboard history. Copies from password managers are ignored. |
| `IcmpSendEcho2` (`iphlpapi`) | Optional `ping` widget latency measurement (only active while the widget is in the dock). |
| GDI `BitBlt`, `PrintWindow`, WinRT `OcrEngine` | On-demand `screenshot` widget capture, eyedropper, and offline OCR (nothing runs in the background). |
| Local `TcpListener` (port `47800`, private LAN only) | Optional `phone-link` widget, active only when explicitly switched on by the user. |

The app never reads or writes another program's memory and injects no code.

## Contributors (upstream)

Code in upstream Lucent Obsidian came from these people, through pull requests:

[levox00](https://github.com/levox00) · [Torfiy](https://github.com/Torfiy) · [74benet](https://github.com/74benet) · [xzcrpw](https://github.com/xzcrpw) · [Rutra09](https://github.com/Rutra09) · [gomeslxy](https://github.com/gomeslxy) · [QJChen-CN](https://github.com/QJChen-CN)

## Thanks (upstream)

To everyone who reported bugs and tested fixes on GitHub:

[antocaffa](https://github.com/antocaffa) · [Danat3](https://github.com/Danat3) · [danielc1304](https://github.com/danielc1304) · [DejaVuDarren](https://github.com/DejaVuDarren) · [dxrksin](https://github.com/dxrksin) · [F1nty-tech](https://github.com/F1nty-tech) · [gethetheh](https://github.com/gethetheh) · [IMMENSE-BUILDER](https://github.com/IMMENSE-BUILDER) · [Itsdawid14](https://github.com/Itsdawid14) · [knmaomao](https://github.com/knmaomao) · [Mete682](https://github.com/Mete682) · [mitoisgrowing](https://github.com/mitoisgrowing) · [ppholl](https://github.com/ppholl) · [SifouByte](https://github.com/SifouByte) · [tideter](https://github.com/tideter) · [TotallyNotSeif](https://github.com/TotallyNotSeif) · [worldwide22](https://github.com/worldwide22) · [xoteqh](https://github.com/xoteqh) · [zoyadzaka](https://github.com/zoyadzaka)

## License

[MIT](LICENSE). See [CREDITS.md](CREDITS.md).
