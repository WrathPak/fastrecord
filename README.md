# fastrecord

Replay buffer for Windows. Keeps the last couple minutes of your screen + audio in RAM and dumps it to an mp4 when you hit a hotkey, tap a button on your phone or ping it over the network.

I wanted Instant Replay without the bloat, accounts, or ads, and I wanted my button deck to be able to trigger it. So here it is.

Uses the GPU encoder (NVENC on my card) so it barely touches the CPU. Nothing gets written to disk until you save.

It also figures out when you're in a game and records just the game window instead of your whole screen. Alt-tab all you want, it stays on the game until you close it.

## download

Grab `fastrecord.exe` from [releases](https://github.com/WrathPak/fastrecord/releases/latest), put it wherever you want and run it. It shows up in the tray and opens its settings the first time. Click the tray icon to get back to them.

Windows will probably warn you because it isn't signed. Click More info, then Run anyway.

## settings

Clip length, quality, hotkeys, games, your clips, phone setup, all in one window. Everything saves as you change it. To set a hotkey, click it and press the keys you want. If something else already uses them it tells you.

![settings window](docs/settings.png)

## build

```
cargo build --release
```

Exe ends up in `target\release\fastrecord.exe`. Runs in the tray, no console. Only one copy runs at a time.

## install / start with windows

After building, run `.\install.ps1` in PowerShell. It copies the exe to `%LOCALAPPDATA%\Programs\fastrecord`, sets it to start with Windows and launches it. `.\install.ps1 -Uninstall` removes all that and leaves your config and clips alone.

You can also flip "Start with Windows" in the tray menu, or run the exe with `--enable-startup` / `--disable-startup` (it sets or clears the setting and exits).

## hotkeys

- **Ctrl+Alt+S** save the buffer
- **Ctrl+Alt+R** turn the buffer on/off

Don't use Alt+F-keys if you have the NVIDIA App, it grabs most of them (Alt+F9, Alt+F10, etc).

Change them in the config. You can add as many as you want:

```toml
[[hotkeys]]
keys = "Ctrl+Alt+S"
action = { type = "save" }

[[hotkeys]]
keys = "F13"
action = { type = "save", seconds = 30 }

[[hotkeys]]
keys = "Ctrl+Alt+R"
action = { type = "toggle" }
```

Actions are `save` (add `seconds` if you want less than the full buffer), `toggle`, `start`, `stop`.

Key names are pretty forgiving. `ctrl+shift+s`, `F13`-`F24`, `Win+Alt+1`, `Ctrl+Numpad5`, `PageUp`, `Del`, whatever. If something else already owns a combo it just won't register, check the log.

Mouse buttons work too: `Mouse4`, `Mouse5`, `MouseMiddle`, and with modifiers like `Ctrl+Mouse4`. Clicks still go through to whatever you're doing.

## save notification

When a clip saves you get a Windows notification ("Clip saved", with the length and file name). Click it to open the clip. The tray dot also flashes green for a second or two. If a save fails you get a notification saying why. Turn the notification off with `notify = false`.

## game detection

Default is `capture = "auto"`. It records your monitor until a game is in front, then swaps to the game window. Counts as a game if:

- Windows already knows it's a game (Game Bar's list)
- it's installed in a Steam, Epic, Xbox, GOG, Riot, EA or Ubisoft library
- it's fullscreen with no title bar and using DirectX/Vulkan/OpenGL
- you put it in `games`

Browsers, Discord, launchers and that kind of stuff never count. If something gets picked up that shouldn't, put it in `ignore`.

```toml
[video]
capture = "auto"
games = ["mygame.exe"]
ignore = ["someplayer.exe"]
```

Want one specific window always? `capture = "window"` and `window = "cs2.exe"` (exe or part of the title). Want the whole screen always? `capture = "monitor"`.

The video size stays the same no matter what it's recording (game gets black bars if it doesn't fit), so swapping between screen and game doesn't wipe your buffer.

## config

`%APPDATA%\fastrecord\config.toml`. Gets made the first time you run it, with a random API token. Edit it, then hit Reload under General > Advanced in settings.

| setting | what it does |
|---|---|
| `buffer_seconds` | how much to keep (default 120) |
| `save_dir` | where clips go (default `Videos\fastrecord`) |
| `file_prefix` | file name prefix, `clip_2026-12-09_21-04-11.mp4` |
| `start_enabled` | start buffering on launch |
| `save_sound` | ding when a clip saves |
| `notify` | Windows notification when a clip saves or fails (default true) |
| `video.capture` | `auto`, `monitor` or `window` (see above) |
| `video.window` | exe or title for `window` mode |
| `video.games` / `video.ignore` | force stuff in or out of game detection |
| `video.encoder` | `auto`, `hardware` or `software` |
| `video.monitor` | 0 is your main monitor |
| `video.fps` | default 60 |
| `video.bitrate_kbps` | default 40000 |
| `video.keyframe_interval_s` | lower = clips start closer to exactly N seconds back |
| `video.capture_cursor` | show the mouse |
| `video.max_width` | downscale, 0 = native |
| `audio.system_audio` | record what you hear |
| `audio.bitrate_kbps` | aac bitrate |
| `api.enabled` | turn the http api on/off |
| `api.bind` | `0.0.0.0` for other devices on your network, `127.0.0.1` for just this pc |
| `api.port` | default 7878 |
| `api.token` | needed on every request |

Log is at `%APPDATA%\fastrecord\fastrecord.log` if something's acting weird.

## phone

No control surface and don't want to mess with hotkeys? You can save clips from your phone while you're in game. Nothing to install.

Go to Phone in settings and point your phone's camera at the code. You get a page with a big save button. Your phone needs to be on the same network as your PC, and if it won't load see [firewall](#firewall). The link has your token in it, so don't share it.

## api

This is how you trigger it from a control surface (stream deck or whatever you have), an ESP32, a script, anything that can open a url. [M18 Deck](https://github.com/WrathPak/streamdock-m18) is one example, it has a button that shows the buffer and saves clips. The token and a ready to use save link are under Phone in settings.

Token goes in any of these:
- `?token=...` on the url (easiest for microcontrollers)
- `Authorization: Bearer ...`
- `X-Token: ...`

GET or POST both work, so a dumb device can just hit a url.

| route | does |
|---|---|
| `/` | phone control page |
| `/api/save` | save the buffer. `?seconds=30` for just the last 30 |
| `/api/toggle` | buffer on/off |
| `/api/start` | buffer on |
| `/api/stop` | buffer off |
| `/api/status` | json with running, buffered seconds, resolution, fps, last clip, etc |
| `/api/clips` | last 20 clips |

Everything returns json. Saves within a second of each other get ignored so a bouncy button won't make 3 clips.

```
curl "http://192.168.1.20:7878/api/save?token=YOURTOKEN"
curl "http://192.168.1.20:7878/api/save?seconds=30&token=YOURTOKEN"
curl -H "Authorization: Bearer YOURTOKEN" http://192.168.1.20:7878/api/status
```

### esp32 button

```cpp
#include <WiFi.h>
#include <HTTPClient.h>

const char* WIFI_SSID = "your-wifi";
const char* WIFI_PASS = "your-pass";
const char* URL = "http://192.168.1.20:7878/api/save?token=YOURTOKEN";
const int BUTTON_PIN = 4; // button to GND

void setup() {
  pinMode(BUTTON_PIN, INPUT_PULLUP);
  WiFi.begin(WIFI_SSID, WIFI_PASS);
  while (WiFi.status() != WL_CONNECTED) delay(250);
}

void loop() {
  if (digitalRead(BUTTON_PIN) == LOW) {
    HTTPClient http;
    http.begin(URL);
    http.GET();
    http.end();
    delay(1500);
  }
  delay(10);
}
```

## firewall

First run, Windows will ask about the firewall. Allow it on Private networks or nothing else on your network can reach it.

Don't port forward this. It's plain http with a token, fine for home, not for the internet. If you want it away from home use Tailscale or a VPN.

## known stuff

- no GPU encoder? set `encoder = "software"` (or leave it on auto). works, but eats way more CPU, so drop `max_width` to 1920
- some games in true exclusive fullscreen or with anti-cheat block window capture. it'll fall back to recording the monitor for those
- game detection misses windowed games that aren't in a library folder or Game Bar's list. add them to `games`

## license

MIT
