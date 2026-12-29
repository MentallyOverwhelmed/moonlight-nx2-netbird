# Moonlight NX2 for NetBird

Stream PC games from Sunshine to **Nintendo Switch 2** over your local network or through **NetBird**, with controller, touch, 120 Hz / 4K hardware video decoding (AV1 / H.264), and stereo audio — all inside a single `.nro` without a background sysmodule.

Built upon **[moonlight-nx2](https://gitlab.com/Azkali/moonlight-nx2)** by
**[Azkali](https://gitlab.com/Azkali)**. Its NetBird client is built against
**[ThinNetBird](https://github.com/MentallyOverwhelmed/ThinNetBird)**, its own NetBird client.

## Preview

![NetBird settings panel](netbird-ui-preview.png)

| Sign in | SSO with QR |
| --- | --- |
| <img src="src/rust/ui/tests/golden/sign-in-chooser.png" width="480"> | <img src="src/rust/ui/tests/golden/sso-qr-in-subview.png" width="480"> |
| **Connected** | **Peers** |
| <img src="src/rust/ui/tests/golden/configured.png" width="480"> | <img src="src/rust/ui/tests/golden/peers.png" width="480"> |
| **Subnet routes** | **Exit node** |
| <img src="src/rust/ui/tests/golden/subnet-routes.png" width="480"> | <img src="src/rust/ui/tests/golden/exit-node.png" width="480"> |

---

## Built-in NetBird VPN

The full NetBird client (userspace WireGuard, direct P2P ICE/STUN with relay fallback,
management and signal clients) runs inside the Moonlight process, with a native
**Settings -> NetBird** panel:

- **NetBird VPN toggle:** start, pause or reconnect the VPN.
- **Setup key:** reusable NetBird setup key entered with the console keyboard.
- **Management URL:** official `https://api.netbird.io` or your self-hosted NetBird server.
- **Hostname:** the name this console shows in your NetBird network.
- **Subnet routes:** switch all advertised routes on/off, then choose individual routes from
  the peers that advertise them.
- **Direct P2P / relay:** direct ICE connectivity checks with host and server-reflexive
  (STUN) candidates, automatically falling back to the NetBird relay when no direct path
  is available.
- **Exit node:** pick None or one of the peers advertising an exit node.
- **Peers:** view every peer in the network with its overlay IPs and Direct / Relay / Idle
  tunnel state.
- **SSO with QR:** Device Authorization Flow shows a phone-scannable QR code, persists the
  resulting access token and signs in without typing a setup key.
- **Excluded routes:** comma-separated IPv4/IPv6 CIDRs kept outside the tunnel (for example `192.168.0.0/16,10.0.0.0/8`).

Settings and the generated peer identity are stored under `sdmc:/switch/moonlight-nx2/`
(`netbird.ini` and `netbird.state`). NetBird overlay traffic is intercepted at the socket
layer and carried through the tunnel; local LAN destinations outside the selected routes
stay on Horizon BSD sockets, so Sunshine discovery and normal LAN streaming keep working.

## Build

The NRO is built on an arm64 builder reachable over ssh, from the committed `HEAD`, against
the pinned Switch 2 SDK and Rust toolchain:

```sh
MOONLIGHT_BUILDER_HOST=my-arm64-box python3 src/rust/build-production.py
```

- `MOONLIGHT_BUILDER_HOST`: the builder's ssh host, `arm64-builder` by default.
- `MOONLIGHT_REMOTE_BUILDS`: the build root on the builder, `~/moonlight-builds` by default.
  It holds the Rust foundation and the SDK the script expects.
- `MOONLIGHT_BUILDS`: the local build root, `~/moonlight-builds` by default.

The NRO and its receipts land in `$MOONLIGHT_BUILDS/<build-id>/`.
`--release 1.0.0` names a release build with that version, which hbmenu shows; a suffix
such as `1.0.0-test1` marks a test build.
`--decode120` and `--tcp-video` are test builds.

### devkitPro's pacman

The same NRO also builds on x86_64 or arm64 in devkitPro's image, against the SDK
packages of devkitPro's repositories and the [ounce] repository of
[ounce-devkit](https://github.com/ouncebrew/ounce-devkit):

```sh
mkdir -p ~/moonlight-builds
docker run --rm -v "$PWD:/src" -v ~/moonlight-builds:/builds -e MOONLIGHT_BUILDS=/builds \
  -w /src docker.io/devkitpro/devkita64:20260219 sh -c '
    git config --global --add safe.directory /src
    git config --global url."https://github.com/".insteadOf ssh://git@github.com/
    python3 -B src/rust/build-devkit.py'
```

The script adds [ounce] to dkp-pacman, installs the pinned packages (`SDK_PACKAGES` in
`build.py`: libounce 20261127-1, OunceVK 20261123.1-1, libkaihen 20261201.1-1 and devkitA64
r30-1 with GCC 16.1) by their exact package URLs, checks the installed versions and the
hashes of the SDK files the NRO uses (`SDK_FILES`, the same pins as `build-production.py`),
installs the pinned Rust nightly, then builds the Rust archive and the NRO into a new
directory under `MOONLIGHT_BUILDS`. devkitPro's packages are only fetched when the image
lacks them; [ounce] is synced through its own pacman configuration. `--latest` builds
against the newest [ounce] packages instead.
The `url` line lets Cargo fetch its git dependencies without a GitHub ssh key.

## CI

`.gitlab-ci.yml` builds the NRO against the pinned SDK, checks `cargo fmt` and
`cargo clippy` (host and device) and runs the workspace tests on every push to `main` and
every merge request. GitLab's runners cannot reach pkg.devkitpro.org, so the jobs run in a
builder image made from `ci/builder.Dockerfile`, which adds the pinned devkitA64 to
devkitPro's image; the jobs then install only the [ounce] packages. The image lives in the
registry of a private project, `moonlight-nx2-builder`, whose job token allowlist lets this
project's pipelines pull it. When devkitPro's pins in `SDK_PACKAGES` change, rebuild it
where pkg.devkitpro.org is reachable, push it under a new tag and put its digest in
`.gitlab-ci.yml`:

```sh
docker build -f ci/builder.Dockerfile -t registry.gitlab.com/azkali/moonlight-nx2-builder:r30-YYYYMMDD .
docker push registry.gitlab.com/azkali/moonlight-nx2-builder:r30-YYYYMMDD
``` Downloaded packages are
kept in the CI cache. Scheduled pipelines build against the newest [ounce] packages, so a
release that breaks the app fails a pipeline. With `DEVKIT_NEWER_ONLY=1` a schedule builds
only when one of them is newer than its pin.
The NRO, its map and the build logs are kept as job artifacts.

A `v1.2.3` tag builds the release against the pinned SDK with
`build-devkit.py --release 1.2.3`, which packs `moonlight-nx2-1.2.3.zip` with the NRO,
`CHANGELOG.md` and `FEATURES.md` and writes its `.sha256`. Once the checks pass, the release
job creates the GitLab release with `CHANGELOG.md` as its notes and the zip in the package
registry. Before tagging, `CHANGELOG.md` must start with `# moonlight-nx2 1.2.3`.

The same source and SDK give the same NRO and zip on builders of the same architecture, so
a tag build can be checked locally on x86_64 with the `docker run` above and `--release`.
`build-production.py --release` against the pinned SDK stays the fallback.

## Run

The app needs the latest release of [kaiHEN](https://github.com/ouncebrew/kaihen).

Copy `moonlight-nx2.nro` to `switch/` on the SD card and start it from the homebrew
menu. **Find PCs** looks for Sunshine on the local network, and **Add a PC** takes an
address. If Sunshine runs on another port than 47989, as a second instance does, add the
PC as `address:port`, such as `192.168.1.20:51989`.

Pick the PC. The console shows a 4-digit PIN: open Sunshine's web UI on the PC, go to its
PIN page and enter it. The apps appear once Sunshine accepts it.

Each PC gets its own console identity, so several PCs pair side by side. **Forget this PC**
drops that PC's key and covers on the console. Its old entry stays in Sunshine's Clients list
and can be removed there. Pairing again needs a new PIN and makes a fresh identity, so it
never collides with the old entry.

## Sunshine

For router, PC and Sunshine settings that keep the stream smooth, see [NETWORK.md](NETWORK.md).

- **Codec (`H.264` recommended)**: By default the codec selector starts on **AV1**, which may fail to start or decode depending on the host GPU / Sunshine encoder setup. If a stream fails to start with **AV1**, go to **Settings -> Picture -> Video codec** and switch it to **H.264**.
- **Touch**: enable **Native Pen/Touch Support** under Input
  ([`native_pen_touch`](https://docs.lizardbyte.dev/projects/sunshine/latest/md_docs_2configuration.html#native_pen_touch)).
  On Linux Sunshine also needs access to uinput, for touch and for the controllers.
- **Controllers**: leave the gamepad type on automatic to get motion (see below).
- **120 Hz handheld**: when the handheld screen runs at the stream's rate, the app asks for
  119.88 fps (120000/1001) so the PC stays just under the screen. Give the PC's display a
  119.88 Hz mode too: at 120.00 Hz the capture repeats or skips a frame about every 8 s. A
  Sunshine that does not know the request ignores it and streams 120.00.

## Known issues

- **AV1 codec stream failure (use H.264 instead):**
  - On hardware testing, launching a stream with the default **AV1** codec can fail to connect or decode.
  - **Workaround:** Open **Settings -> Picture -> Video codec** and change it from **AV1** to **H.264** before starting a stream.

## Stream controls

- **Hold Plus+Minus for a second**: open the stream menu, unless **Hold + and - for menu**
  is off. Plus and Minus still reach the PC while held. Any player can open it.
- **L+R+Minus+Plus**: stop the stream at once and return to the apps. It always works.

The stream menu has **Disconnect**, which leaves the game running on the PC, **Quit app on
PC**, and **Show keyboard**, which types on the PC.

## Controllers

Up to four controllers play, in the Switch's player order with handheld as player 1, and
each keeps its player until it disconnects. Pads reach Sunshine with their motion sensors,
so by default it emulates a DualShock 4 (Windows) or DualSense (Linux) and games get gyro;
setting a gamepad type in Sunshine overrides that. PC rumble drives the pad's motors.

## Options

Open **Settings** before launching a game. An app can keep its own picture options.

| Option | Choices |
| --- | --- |
| Resolution | Automatic, 720p, 1080p; 1440p and 4K when docked |
| Frame rate | 120 fps (default) while the display runs at 120 Hz, as the handheld screen does, or 60 fps |
| Bitrate | Auto from the network test, or 5–40 Mbps in 2.5 Mbps steps, then 50, 60, 80, 100, 120 and 150 Mbps |
| Auto bitrate | Quality, Balanced (default) or Speed; Quality doubles Auto, Speed takes 60 %. Shown while Bitrate is Auto |
| Codec | AV1, with H.264 as the fallback |
| Play audio on the PC | On / Off |
| Optimise game settings | The PC display follows the stream's size and rate |
| Smooth motion | Evens out frame timing on the handheld screen for about 1.5 ms of delay; off by default |
| Quit host app on return | Disconnect also quits the app on the PC |
| Hold + and - for menu | On / Off |
| Stream info badge | A small badge with the stream mode over the video |
| Frame counter | Adds the frame rate and delays to the badge |
| Touch as mouse | Touches move the PC mouse instead of sending touch |
| Theme | System, light or dark |
| Rumble | On / Off |
| Rumble strength | Strength of the controller vibration |
| Button layout | Xbox (by position) or Nintendo (by label) |
| Joy-Con mouse | Off, Right or Left: that Joy-Con laid on a table moves the PC mouse |
| Mouse sensitivity | How fast the Joy-Con mouse moves |
| Virtual gamepad | On-screen controls in handheld mode, also in the stream menu |
| Gamepad opacity | How strongly the on-screen controls show, 20–80 % |
| Power | Auto, Battery saver or Performance; Auto keeps full clocks docked and saves battery handheld |

4K streams at 60 fps and needs AV1.

Wi-Fi power save is off while the app is in front, so the radio doesn't doze between
packets. It goes back on when you leave the app or quit.

## Touch

Touch works in handheld mode, with the Sunshine settings above. If the PC takes no touch,
the stream says so once on the badge.

With **Virtual gamepad** on, handheld streams show sticks, D-pad, face buttons, shoulders,
Plus, Minus and stick clicks over the picture. The PC gets it as an Xbox controller without
motion: player 1 when no controller is attached, otherwise the next free player. A finger
that lands on a control stays with it until lifted; touches anywhere else still reach the PC.
The sticks are analog: the knob follows the finger inside its ring and springs back on lift.

## Logs

Each launch writes `switch/moonlight-nx2/rust/runtime-<tick>.log` on the SD card. The third
line names the commit it was built from. Send the whole file with a bug report.

## Development

The shaders are in `src/rust/runtime/shaders`, compiled into `src/rust/runtime/prebuilt`.
After changing one, with glslc and spirv-val installed:

```sh
python3 src/rust/build-shaders.py --directory ~/moonlight-builds/<build-id> --install
```

The directory is a new one under `MOONLIGHT_BUILDS`.

`--check` compares the prebuilt files with the sources without compiling.

The fonts and the glyph atlas made from them are in `src/rust/ui/fonts`. With Pillow
installed, `python3 src/rust/ui/fonts/glyphs.py atlas` rewrites `glyphs.bin`.

`src/rust/host` and `build-pc-bundle.py` are the former PC helper. The app no longer uses
them; they stay only for the interop tests in `moonlight-nx2-dev`.

Tests, lab tools and design notes live in the separate `moonlight-nx2-dev` repository. It
also keeps the C sources its parity tests compare the Rust UI and wire code with, and the
Civilization VII payload, Node service and C helper this app replaced.

## Credits

- **NetBird VPN Integration (native userspace WireGuard + Moonlight UI)**: **MentallyOverwhelmed**.
- **Super Moonlight NX2**: **David Kalil Braga** ([@davidkalil10](https://github.com/davidkalil10)).
- **[moonlight-nx2](https://gitlab.com/Azkali/moonlight-nx2)**: Created by **[Azkali](https://gitlab.com/Azkali)**.
- **[smoltcp](https://github.com/smoltcp-rs/smoltcp)** and **[rustls](https://github.com/rustls/rustls)** — userspace TCP/IP stack and TLS.
- **[tailscale-rs](https://github.com/tailscale/tailscale-rs)** — vendored subset (BSD-3-Clause, see `src/rust/third_party/tailscale-rs/VENDORED.md`) used for WireGuard and crypto building blocks.
- [Moonlight](https://moonlight-stream.org/) — [moonlight-common-c](https://github.com/moonlight-stream/moonlight-common-c) and [moonlight-embedded](https://github.com/moonlight-stream/moonlight-embedded).
- [Sunshine](https://github.com/LizardByte/Sunshine) — game streaming host.
- [ENet](https://github.com/cgutman/enet) — networking.
- [M PLUS Rounded 1c](https://github.com/coz-m/MPLUS_FONTS) — font.

## Special thanks

- **[Azkali](https://gitlab.com/Azkali)** for creating [moonlight-nx2](https://gitlab.com/Azkali/moonlight-nx2).
- **[ave](https://gitlab.com/a)** and **kurumuz** for [kaiHEN](https://github.com/ouncebrew/kaihen) and the [ounce SDK](https://github.com/ouncebrew/ounce-devkit), which make Nintendo Switch 2 homebrew possible.

## Licence

See [LICENSE](LICENSE) and the [font licence](src/rust/ui/fonts/OFL.txt).

## Support

If you find **Super Moonlight NX2** and our Nintendo Switch 2 homebrew ports useful, consider buying me a coffee to support continued development and maintenance:

[![ko-fi](https://ko-fi.com/img/githubbutton_sm.svg)](https://ko-fi.com/davidkalil10)

👉 **[https://ko-fi.com/davidkalil10](https://ko-fi.com/davidkalil10)**

