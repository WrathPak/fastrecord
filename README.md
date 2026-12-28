# fastrecord

Replay buffer for Windows. Keeps the last couple minutes of your screen + audio in RAM and dumps it to an mp4 when you hit a hotkey, tap a button on your phone or ping it over the network.

I wanted Instant Replay without the bloat, accounts, or ads, and I wanted my button deck to be able to trigger it. So here it is.

Uses the GPU encoder (NVENC on my card) so it barely touches the CPU. Nothing gets written to disk until you save.

It also figures out when you're in a game and records just the game window instead of your whole screen. Alt-tab all you want, it stays on the game until you close it.

## download

Grab `fastrecord.exe` from [releases](https://github.com/WrathPak/fastrecord/releases/latest), put it wherever you want and run it. It shows up in the tray and opens its settings the first time. Click the tray icon to get back to them.

Windows will probably warn you because it isn't signed. Click More info, then Run anyway.

## settings

Click the tray icon and everything is in one window. Changes save by themselves.

![settings window](docs/settings.png)

| page | what's in it |
|---|---|
| Clips | play your recent clips, pick the folder they go in |
| Recording | clip length, quality, resolution, frame rate, sound, which monitor |
| Hotkeys | add, change or remove them |
| Games | what counts as a game and what doesn't |
| Phone | the code for your phone, plus the link and token for a control surface |
| General | start with Windows, notifications, save sound |

## hotkeys

- **Ctrl+Alt+S** save the buffer
- **Ctrl+Alt+R** turn the buffer on/off

Change them on the Hotkeys page. Click one and press the keys you want. You can add as many as you want, and one can save just the last 30 seconds or so instead of the whole buffer. If something else already uses those keys it tells you.

Middle and side mouse buttons work too. Clicks still go through to whatever you're doing.

Don't use Alt+F-keys if you have the NVIDIA App, it grabs most of them (Alt+F9, Alt+F10, etc).

## phone

No control surface and don't want to mess with hotkeys? You can save clips from your phone while you're in game. Nothing to install.

Go to Phone in settings and point your phone's camera at the code. You get a page with a big save button. Your phone needs to be on the same network as your PC, and if it won't load see [firewall](#firewall). The link has your token in it, so don't share it.

## game detection

By default it records your monitor until a game is in front, then swaps to the game window. Counts as a game if:

- Windows already knows it's a game (Game Bar's list)
- it's installed in a Steam, Epic, Xbox, GOG, Riot, EA or Ubisoft library
- it's fullscreen with no title bar and using DirectX/Vulkan/OpenGL
- you added it on the Games page

Browsers, Discord, launchers and that kind of stuff never count. If something gets picked up that shouldn't, add it under "Never treat as a game".

Want the whole screen always, or just one program? Change "What to record" on the Recording page.

The video size stays the same no matter what it's recording (game gets black bars if it doesn't fit), so swapping between screen and game doesn't wipe your buffer.

## save notification

When a clip saves you get a Windows notification ("Clip saved", with the length and file name). Click it to open the clip. The tray dot also flashes green for a second or two. If a save fails you get a notification saying why. You can turn it off under General.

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

- no GPU encoder? it uses your processor instead. works, but eats way more CPU, so drop the resolution to 1080p on the Recording page
- some games in true exclusive fullscreen or with anti-cheat block window capture. it'll fall back to recording the monitor for those
- game detection misses windowed games that aren't in a library folder or Game Bar's list. add them on the Games page

## config file

You shouldn't need it, but it's `%APPDATA%\fastrecord\config.toml`. You can open it from General > Advanced. If you edit it by hand, hit Reload there after.

Log is in the same folder, `fastrecord.log`, if something's acting weird.

## build it yourself

```
cargo build --release
```

Exe ends up in `target\release\fastrecord.exe`.

`.\install.ps1` copies it to `%LOCALAPPDATA%\Programs\fastrecord`, sets it to start with Windows and launches it. `.\install.ps1 -Uninstall` removes all that and leaves your config and clips alone.

## license

MIT
