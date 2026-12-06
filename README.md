# EZ-smooth 0.3.0

Live 2x frame generation for any video player window, without the blur at shot changes.

**Download:** `EZ-smooth-v0.3.0.exe` from the Releases page. It is one file (12.5 MB) with
everything inside: RIFE v4.6 and its weights, the GPU shaders, the fonts. Nothing is
installed or unpacked. Needs Windows 11 and a DirectX 11 graphics card (Windows 10 is
untested).

## Use it
1. Start `EZ-smooth-v0.3.0.exe` and play a video in your player.
2. Press **Smooth a window**, then click the player within 5 seconds.
   Or bring the player to the front and press **Ctrl+Alt+F**.
3. To stop, press **Stop** or **Ctrl+Alt+F** again. Closing EZ-smooth stops it too.

EZ-smooth also sits in the taskbar's notification area (the hidden icons, under the ^
arrow). Click it to bring the window back; right-click it for Open, Smooth a window or
Stop, and Exit.

While it runs, EZ-smooth's picture sits exactly over the player's video area and moves
with it. Clicks go through to the player, so its controls work as usual. Windows in front
of the player stay in front.

## What it promises
- **Real frames untouched.** Every frame the player shows reaches the screen unchanged:
  a straight GPU copy, with no scaling, colour change or filtering. Made frames only go
  between real frames.
- **No glitch at shot changes.** No frame is made between two different shots: the last
  real frame of the old shot stays up for that slot. The checks, in order:
  - a jump in brightness or in colour across the whole picture;
  - a sudden jump in pixel change;
  - RIFE failing to line the two frames up.

  Anything uncertain counts as a shot change. A false alarm only holds one real frame a
  little longer.
- **Sound in sync.** The smoothed picture runs a little behind the player (the look-ahead).
  With Sound on **Sync**, EZ-smooth plays the player's sound late by the same amount. It
  measures the picture's delay all the time and holds the sound to it, checked against
  what the sound device actually plays.

## The window
- **The card** shows the player's title and size; the rates (for example
  `23.976 → 48 fps   180 Hz   RIFE 9.5 ms`); how many shot changes were kept clean and
  frames made; and the sound's state (`In sync, 83 ms behind the player`).
- **The footer** shows a tip when your refresh rate can't pace the doubled rate evenly.
  For example, at 180 Hz a 48 fps picture alternates 3 and 4 refreshes per frame; 144 or
  240 Hz would be even.

## Settings
They apply at once, even while running, and are kept in `%APPDATA%\EZ-smooth\settings.txt`.

| Setting | Choices | What it does |
|---|---|---|
| Motion detail | Auto, Full, Half | How finely motion is worked out. Half works at half resolution: faster, a little less detail in made frames. Auto uses Half above about 2.4 megapixels (bigger than 1080p). |
| Look-ahead | 80, 120, 160 ms | How far the picture trails the player. It needs the next real frame before it can make the one in between. Raise it for very low frame rates, very large videos, a slower graphics card, or a sound device that asks for it. |
| Sound | Sync, Off | Sync delays the player's sound to match the picture. Off leaves the sound alone, so it runs ahead of the picture by the look-ahead. |
| Sound offset | −200 to +200 ms, in 5 ms steps | Extra sound delay. Only for a player whose own sound and picture are out of step. |
| Graphics card | Automatic, or a card by name | Automatic takes the fastest. |
| Frame rate counter | Off, On | Shows pictures per second and the video's own rate at the video's top left. It is drawn in its own layer above the frames; the frames themselves are never drawn on. The dot is green while frames are being made. |

| Check for updates | Check | Asks GitHub for a newer version, only when you click. If there is one, it asks before downloading anything; the new exe is saved next to this one, and it asks again before opening it. Nothing happens on its own. |

The counter can read one less for a second after a shot change, because no frame is made
across the cut.

## How the sound sync works
- EZ-smooth records the player's own sound (Windows' per-app capture) and plays it back
  late, at the original level.
- Meanwhile the player itself is turned down to near silence (1/100,000).
- The timing is held to the sound device's own mix of the player, so the device's
  buffering doesn't throw it off.

The player's volume is put back when smoothing stops or EZ-smooth closes. If EZ-smooth is
killed, a small guard process puts it back, and so does the next start (from
`%LOCALAPPDATA%\EZ-smooth\volumes.txt`).

If a player ever stays quiet:
- run `EZ-smooth-v0.3.0.exe --audio-sessions | Out-Host` to see every app's level, or
- raise the player in Windows' volume mixer.

## Verified
Tested on a Radeon RX 9070 XT and Ryzen 7 9800X3D, with a 3440×1440 display at 180 Hz,
on Windows 11 25H2.

**Built-in test player, in a window** (1280×720, 23.976 fps, a shot change every 2 s):
- 48 fps out, with RIFE taking 9 to 11 ms per made frame.
- Every shot change kept clean.
- No frame late.

**Built-in test player, full screen** (3440×1440, so Half detail):
- 48 fps out, with RIFE taking about 14.5 ms per made frame.
- No frame late, off its slot, or unseen.
- 6 of 6 shot changes kept clean. One of these differs only in colour (same picture,
  new hue); the colour check was added for exactly that case.

**Chrome playing a 1080p test clip** (24 fps, with sound):
- Every shot change in the clip kept clean.
- 48 fps out.
- Sound held to the picture.

**Sound:**
- The picture's delay measured 83 ms at the 80 ms look-ahead, and the sound was held at
  83 ms ("In sync").
- The sound offset is followed: +10 ms gives 93 ms.
- Sound can be switched off and back on while running.
- In the sound test, the delayed copy reached the device's mix exactly at the set delay
  (100.00 ms set, 100.00 ms measured).

**RIFE:**
- Matches the reference RIFE (rife-ncnn-vulkan) to within half-precision noise: 43.7 dB on
  a test pattern, 61.6 dB on a pan.
- 1080p at Full detail takes about 13.4 ms per made frame.

**The window:** Smooth then click, the hotkey (start, stop, and the warning when EZ-smooth
itself is in front), every setting, the graphics-card menu, and the frame-rate counter.

## Not yet tried
- Players other than Chrome (mpv, VLC, MPC-HC, PotPlayer, the Media Player app) and real
  films.
- Other refresh rates, display scaling above 100%, several monitors, and Windows 10.

## Limits
- **HDR.** Frames are captured as 8-bit SDR, so HDR video would lose its HDR. Play HDR
  video with Windows HDR off.
- **Protected streams** (Netflix and the like in a browser, some disc players) capture as
  black, so they can't be smoothed.
- **Delay.** The picture, and with Sync the sound, runs about 83 ms behind the player. That
  is fine for video, not for games.
- **Very fast sources.** A source too fast to double within the refresh rate (for example
  60 fps on a 60 Hz screen) is shown as is, and the card says so.
- **Uneven pacing.** At refresh rates that aren't a multiple of the doubled rate, frames
  are paced unevenly (Lossless Scaling has the same limit).

## Command-line tools
For checking and testing; the window needs none of them. The exe is a windowed app, so in
PowerShell pipe its output to see it, for example
`.\EZ-smooth-v0.3.0.exe --adapters | Out-Host`.

| Option | What it does |
|---|---|
| `--version`, `--licenses` | Version; licenses of the RIFE weights and fonts inside. |
| `--adapters` | Graphics cards, fastest first, with their IDs and memory. |
| `--attach "<title text>" [--seconds N] [--flow auto\|full\|half] [--lookahead MS] [--sound on\|off] [--sound-offset MS]` | Smooths the first window whose title contains the text and prints a status line every second. |
| `--test-player [--size WxH] [--fps F] [--cut-every FRAMES] [--fullscreen] [--sound LEVEL]` | A moving test pattern with shot changes (and quiet ticks with `--sound`), to try EZ-smooth on. |
| `--check-update` | Shows the latest version on GitHub. Downloads nothing. |
| `--audio-sessions` | Every app's sound level on every output. Changes nothing. |
| `--audio-test` | Measures the sound sync with test sounds. This plays sound. |
| `--rife <a.bgra> <b.bgra> <w> <h> <out.bgra> [--half] [--bench N]` | RIFE on two raw frames; with `--bench`, its speed. |

For diagnosis:
- `EZSMOOTH_TRACE=<file>` logs every frame decision, including each shot-change check.
- `EZSMOOTH_AUDIO_LOG=<file>` logs the sound sync.

## Build
1. Rust (stable, MSVC). The shaders are compiled during the build with Windows' own
   shader compiler, and the icon, version and manifest are made then too.
2. `.\build-release.ps1` builds and writes `release\EZ-smooth-v<version>.exe`.

## Licenses
- RIFE v4.6 weights from rife-ncnn-vulkan: MIT.
- Geist, Geist Mono and Plus Jakarta Sans fonts: SIL Open Font License 1.1.

The texts are in `assets\` and inside the exe (`--licenses`).

## Versions
- **0.3.0**: renamed to EZ-smooth; an icon in the notification area with Open, Smooth or
  Stop, and Exit; Check for updates in the settings (only when you click, and only with
  your yes).
- **0.2.0**: live. A window in the EZ-vert style with Lossless Scaling's workflow; RIFE on
  Direct3D 11 compute; colour-aware shot-change checks; sound delayed with the picture.
- **0.1.x**: an offline renderer that wrote a 2x file.
