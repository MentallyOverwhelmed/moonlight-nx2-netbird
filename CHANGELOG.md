# moonlight-nx2 1.2.3

Changes since 1.2.2. Needs the latest kaiHEN release.

## Streaming
- Docked, the stream no longer stutters for stretches of several minutes, with a repeated and a skipped frame up to once a second. The PC's frames came right at the point where the app reads them once a refresh, and the two clocks drift so slowly that a stream stayed there for minutes. When a frame comes in late at that point, the app now keeps one spare frame for 10 s, so the next late one still has something to show. Near that point the picture is one frame later, about 10 ms more latency. Handheld with VRR is unchanged.
  - Measured docked at 1080p60 through a capture card. Not tested handheld.
  - Whether a 10 s hold costs less latency than a 30 s one just off that point is not settled yet.

## Logs
- `edge splits/refreshes` on the `stream: pacing` line: late frames at the read point, and refreshes the spare frame was kept.

# moonlight-nx2 1.2.2

Changes since 1.2.1. Needs the latest kaiHEN release.

## Streaming
- After a lost frame the app asked for a keyframe again every 33 ms until one came, so one loss could bring several keyframes in a row. A request now stands for 200 ms.
- Smooth motion: when the PC sends only new frames and the game skips a refresh, the frame after the gap is held to its place instead of shown at once. This needs a Sunshine that sends only new frames, which is proposed upstream and not in a Sunshine release yet. With a regular stream pacing is unchanged.
  - Not tested on the console against stock Sunshine yet.
- AMD GPUs with AV1: set Sunshine to `vaapi_rc = cbr` and `vaapi_strict_rc_buffer = enabled`. Its default lets frames grow many times over the average, and the console cannot decode those in time. See NETWORK.md.

## Logs
- `idr_held` on the `stream: link` line: requests the 200 ms hold kept from repeating.
- A `stream: timestamps` line each second: capture gaps, `skipped_ticks` and `spacing_error`.

# moonlight-nx2 1.2.1

Changes since 1.2.0. Needs the latest kaiHEN release.

## Streaming
- Fixes Wi-Fi power save staying on for the rest of the session after the console slept. On wake the app came back before Wi-Fi did, so turning power save off failed and was never tried again. The app now tries again for about 30 s, and turns it off again each time a stream starts.

## Logs
- `wlan:` lines for the retries: one when a retry works, one when they give up, and `after retries=N` when another change took over.

# moonlight-nx2 1.2.0

Changes since 1.1.0. Needs the latest kaiHEN release.

## Streaming
- Lower latency handheld at 120 Hz: with VRR a second frame stood in the decoder behind the one on screen, because the PC sends a little faster than the screen takes frames. The app now drops one frame when that queue stands, and decode at 1080p120 AV1 went from about 8 ms to 4.4 ms. It drops only for a queue that really stands, not for a single slow frame.
- Handheld at 120 Hz the app asks the PC for 119.88 fps, so frames never queue behind the screen. Give the PC's display a 119.88 Hz mode too: at 120.00 Hz the capture repeats or skips a frame about every 8 s. A Sunshine that doesn't know the request streams 120 as before.
- Video that arrives while the app waits for the screen or the decoder is read right away, instead of waiting for the next frame's turn.
- Video is received on its own thread too: socket reads, decryption and reassembly leave the frame loop, about 0.3-0.4 ms a frame at Balanced and 0.65-0.8 ms at Quality.
  - Restart, focus loss and long sessions with the thread on are not tested on the console yet.
- Audio plays from its own thread, so a busy frame no longer starves it.
- Controller and touch changes go to the PC as soon as the app sees them, also while it waits for the screen or the decoder, and quick presses between two frames are no longer missed. Motion alone still goes once a frame, so the waits no longer send about 110 gyro-only packets a second.
- Wi-Fi power save is off while the app is in front, so the radio doesn't doze between packets. It goes back on when you leave the app or quit, and off again when you come back or the console wakes.
- Sunshine on another port: add a PC as `address:port`, such as a second Sunshine instance. Find PCs keeps the port a PC advertises.

## Settings
- Auto bitrate leans to Quality, Balanced or Speed: Quality doubles Auto, Speed takes 60 %. Shown under Bitrate while it is Auto; Balanced stays the default.
- Smooth motion, in Settings > This console: even frame timing on the handheld screen. It holds a frame about 1.5 ms; read to present measured 9.5 ms on Battery saver and 6.8 ms on Performance. Video that comes during the hold goes to the decoder right away, and an early frame doesn't reset its clock, so present gaps stay even. Off by default; docked it does nothing.

## Builds
- Built with the 20261127 SDK: libounce 20261127, OunceVK 20261123.1 and GCC 16.
- CI builds in its own builder image, with the SDK packages pinned and checked.

## Logs
- `threads:` at startup with the cores and priorities the threads get.
- The pacing and stages lines show how long frames and packets waited, the drain line what stood behind each dropped frame, and `pacer=` with Smooth motion.
- The audio line counts the audio thread's turns and late wakes.
- The input line shows how long input waited, `from_waits` sends and what the polls cost.
- The stages line shows what receiving and decoding cost by unit size, and a `stream: receive thread` line the receive thread's turns, ring stalls and core.
- A `stream: host` line each second splits jitter into the PC's capture, encode and send, from Sunshine's frame headers.
- `wlan:` lines each time power save is set, with the result and how long it took.
- The stream open line shows the requested bitrate and Auto's aim, and the direct line `fps_x100`.

# moonlight-nx2 1.1.0

Changes since 1.0.1. Needs kaiHEN release `20261114c` or later.

## Streaming
- Lower latency after a burst: when the decoder fell a few frames behind, the queue stayed full and cost about 33 ms docked at 60 Hz and 17 ms handheld at 120 Hz. It now drains back to one frame in flight, skipping at most one frame at a time and at most once every 30 frames, so catching up doesn't stutter.
- 120 fps docked on TVs that do 1440p120 or 1080p120, even when the console outputs 4K60. There Auto stays at 2160p60 and the Frame rate row reads "120 below 4K"; picking 120 streams 1440p120 and switches the TV to 120 Hz.
- 1440p H.264 is offered at 120 fps. If the frame counter stays well under 120, use 60.
- Keyframes up to 4 MiB decode above 1080p, not only at 4K, so big scene cuts at 1440p no longer drop.
- When the PC keeps sending keyframes too big for the console, the app asks for new ones less often and shows a note to lower the bitrate, instead of asking every half second.
- A stream whose PC sent no video now says so and points at the PC's firewall, instead of saying the console could not play it.

## Touch
- Touches carry pressure, contact size and rotation, so two-finger scrolling and pinching work on hosts that read them, such as Sunshine on Linux.
- Opening the stream menu or leaving the app cancels the fingers on the PC, so no touch stays stuck down.
- Virtual gamepad: on-screen sticks, D-pad, face and shoulder buttons in handheld mode, sent as an extra Xbox controller. Turn it on in Settings > Controls or the stream menu, with its opacity. The face buttons wear the Xbox colours, the sticks are analog (the knob follows the finger inside its ring and springs back on lift), and a held control lights up clearly. A finger that lands on a control stays with it; every other touch still reaches the PC.

## Settings
- Power: Auto, Battery saver or Performance, in Settings > Picture and the stream menu. Performance keeps the console's full clocks while streaming; Auto uses it docked and Battery saver handheld. Battery saver keeps full clocks docked at 120 fps, and goes straight back to them if a stream falls behind.
- Manual bitrate goes past 40 Mbps: 50, 60, 80, 100, 120 and 150 Mbps. The Bitrate row notes when the network test measured less than the chosen rate.
- The stream menu's rows are full size again and the list scrolls, with Disconnect and Quit at the bottom. Drag to scroll, tap to pick.

## Docs
- NETWORK.md: the VA-API `vaapi_strict_rc_buffer` setting for AMD on Linux, and what 4K and 120 fps cost in latency.

## Logs
- `video: drained queue frames=N wait_ms=…` when the decode queue drains.
- `clocks: profile=performance|saver` when a stream starts or the profile changes, and `reason=keep-stock` or `reason=behind` when the clocks are set.
- `display: modes supported=[…]` with each display context.
- `input: virtual pad on|off player=N`, `virtual_pad=` on the input line, and `pad: redraws=N updates=N us=N` each second the gamepad changed.

# moonlight-nx2 1.0.1

Changes since 1.0.0. Needs kaiHEN release `20261114c` or later.

## Streaming
- Fixes 4K streams stopping for a moment after a big scene change, when the PC sent a frame larger than the decoder took. At 4K, frames up to 4 MiB now decode; a larger one is skipped and the PC sends a fresh keyframe.

## Builds
- Release builds no longer contain paths from the build machine.
- Releases are built by CI against the public ounce devkit.

## Logs
- When the decoder stops on a bad call, the log says which check failed and which frame it was on.
- The stream video line counts skipped oversized frames as `decoder_oversize`.
