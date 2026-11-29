# TS Remote - project status

This file is the single record of progress. Read it before starting work and
update it before finishing. Status words: `NOT_STARTED`, `IN_PROGRESS`,
`BLOCKED`, `PENDING_TEST`, `PASS`, `FAILED`.

`PASS` means: implemented, and verified by the tests named in the "Tests"
column. It never means more than those tests cover.

## 1. Project

| Item | Value |
|---|---|
| Project | TS Remote |
| Version | 0.2.12 (local regression and ZIP verified; no public release) |
| Goal | practical remote control with the feature set of "UU Remote"; devices come from the Tailscale tailnet |
| Working mode | straight towards the finished product; no stage gates (owner's decision, 2026-11-28). Honest test status stays mandatory |
| Deliverable | **one program, `tsremote.exe`** (window, service, desktop agent, command line) |
| Current work | 0.2.12: one-row toolbar, virtual-monitor add/remove and exact-mode offer through the background, per-monitor follow, disconnect on exit, background stop on quit, clipboard/keyboard diagnostics. **Physical two-machine acceptance, the real driver changes on an installed VDD, and physical-display detaching for "only virtual" remain pending.** |
| Branch | `develop` (work), `main` |
| Rust | 1.100.0, target `x86_64-pc-windows-msvc` |
| Platform | Windows 10/11 x64 |
| Last update | 2026-11-29 (Asia/Shanghai) |

## 2. Progress (historical 0.2.0 baseline)

Sections 2–8 below retain the original baseline record. Their feature counts,
open-problem conclusions and package paths are historical, not the current
0.2.10 acceptance result. Sections 9 onward record subsequent work and evidence.

| Module | Status | Done | Tests |
|---|---|---:|---|
| Workspace | PASS | 100% | `cargo clippy/fmt` clean; release build of the single `tsremote.exe` (17 MB) |
| Core | PASS | 100% | 24 unit tests |
| Protocol | PASS | 100% (control, screen, input, sound, clipboard, files, screen description) | 52 unit tests + 4 golden-vector tests |
| Tailscale | PASS (one machine) | 100% | 38 unit tests + 3 tests against the real Tailscale of the dev machine. Path detection for a real direct/DERP/relay peer under traffic: PENDING_TEST |
| Network (QUIC) | PASS (loopback, own Tailscale address) | 100% | 3 unit + 15 integration tests; 1 test on the real Tailscale interface. Between two devices: PENDING_TEST |
| Security | PASS | 100% | 45 unit tests (TLS, pairing, auth, DPAPI, trust store) |
| Session | PASS (loopback) | 100% | 10 unit + 30 integration tests incl. simulated outages, pictures, input, sound, clipboard text, files and the screen description between paired devices, and their permissions. Real network loss between two devices: PENDING_TEST |
| Platform | PASS (non-elevated paths) | 100% | 40 unit tests + 1 clipboard test on a real, separate clipboard. The file picker dialog cannot be tested automatically. Service install/start/stop and CreateProcessAsUser: PENDING_TEST |
| IPC | PASS | 100% | 13 unit tests + daemon integration tests |
| Single program | PASS (console mode) | 100% | 5 tests start the real `tsremote.exe` as service, agent and command line tool in separate processes; window start verified by hand |
| Service | PENDING_TEST | 100% | console mode: daemon integration tests + real-process tests. **As an installed Windows service: never run** |
| Agent | PENDING_TEST | attach, desktop report, screen sharing, input | console mode: started by the service from the same file, attaches, reports desktop, exits with the service; capture thread tested against the real desktop (automated). **Started from session 0: never run** |
| GUI | PENDING_TEST | devices, sessions, pairing, remote screen | back end tested against a real daemon; 11 tests of the keyboard / mouse translation; remote screen seen once in the real window (loopback, see section 5). Start / install / uninstall buttons: start verified by hand, **install and uninstall (UAC) never run**. **Clicking and typing in the window, and its appearance, not tried by a person** |
| CLI | PASS (console mode) | 100% | 7 unit tests + real-process tests of commands and exit codes; elevated `service` commands never run |
| Installer | PENDING_TEST | `service install` (copy, register, optional firewall rule), scripts, MSI definition | refuses cleanly without elevation (automated). **Never run elevated; firewall rule never applied; MSI never built** |
| Capture | PASS (this machine) | one display, DXGI Desktop Duplication | 2 tests against the real desktop (3840x2160). Secure desktop (UAC, lock screen), mode changes, several displays: PENDING_TEST |
| Codec | PASS (this machine) | H.264 and AAC, Microsoft software encoders and decoders | H.264: 4 unit + 3 round-trip tests (synthetic 42.6 dB; real desktop 4K to 1080p 48.9 dB). AAC: 4 tests (two tones through encoder and decoder keep level and channel; a decoder that joins late and loses every tenth frame keeps the tone). Hardware encoders: NOT_STARTED |
| Input | PASS (this machine) | SendInput: mouse, wheel, keys, text; pointer positions on any display; shape of the pointer | 7 tests incl. a harmless real injection and the mapping of positions to displays left of, above and beside the main one (arithmetic only). Elevated windows and the secure desktop cannot be reached (Windows rule) |
| Several displays | PENDING_TEST | list, choice in the window, pointer mapping | the list of displays reaches the viewer and a display that does not exist ends sharing cleanly (real-process test). **This machine has one display: showing and controlling a second display has never run** |
| Pointer shape | PENDING_TEST | arrow, text, hand, resize, wait, ... of the remote pointer shown by the local one | reading the shape on the real desktop and its way to the viewer are tested; **that the pointer in the window really changes was not looked at** |
| Remote screen, end to end | PASS (loopback, one machine) | view + control | real-process test: one `tsremote.exe` views the real desktop of another and presses a key there; input is refused once viewing stops. **Two machines: PENDING_TEST. Latency and behaviour on a real network: not measured** |
| Clipboard (text) | PENDING_TEST | both directions while a screen is controlled | reading, writing and change detection: PASS on a real Windows clipboard of a separate window station (the owner's clipboard is never used by tests that cannot restore it). Routing and permission between devices: PASS (session test). **The whole path agent - service - viewer on the interactive clipboard: test written, skipped on this machine** because the owner's clipboard held a picture; it runs when the clipboard holds text or nothing |
| File transfer | PASS (loopback, one machine) | controller to controlled device | session test (7 cases: several chunks, empty file, unsafe names, wrong size, refusal, reverse direction, missing permission); agent test (saved complete or not at all, no overwrite); real-process test: `tsremote send-file` sends 3 MB, a name in another script and an empty file, the agent of the other instance saves them unchanged. **In the window: button, dialog, drag and drop and progress are implemented but were never tried by a person. Two machines, large files and a slow network: PENDING_TEST** |
| Sound | PASS (loopback, one machine) | sound of the controlled device, heard at the controlling one; optional temporary mute on the controlled speakers | WASAPI: a tone played on the real output device is found in the loopback capture (3 tests). End to end with two real `tsremote.exe`: 40 frames arrive in order and decode; switching off ends the stream. Speaker mute leases restore the original state on stop/disconnect. **Never listened to by a person: quality, delay against the picture and behaviour on a real network are unknown. Two machines: PENDING_TEST** |
| Virtual display | PENDING | add a temporary display matching the controller's resolution | The protocol, UI state and cleanup path are present, but this build has no signed virtual-display driver. The controlled host reports the limitation and leaves existing third-party displays untouched. |
| `tsremote-transfer` | - | - | unused placeholder crate: file transfer lives in the session layer |
| GitHub | PASS | 100% | private repository created, both branches pushed, history scanned for secrets |
| CI (GitHub Actions) | BLOCKED | workflows written | no run has started (account budget); see ISSUE-011 |

Automated tests: **342 passed, 0 failed**, plus 5 tests that need the real
Tailscale of the machine (`#[ignore]` by default) - all 5 passed when last run
(before the merge into one program; the code they cover did not change).

## 3. Completed work

### Functions

* TSRP 1.0: 32-byte header, postcard bodies, extension block, per-type size
  limits checked before allocation, reserved numbers for later features,
  probe datagrams.
* Tailscale: `TailscaleProvider` trait; CLI back end using only
  `status --json`, `whois --json`, `ping`; tolerant parser; path
  (direct / DERP / peer relay / unknown) derived with the rules of the
  official CLI; distinct errors for not installed / not running / timeout.
* Security: Ed25519 device identity, `DeviceId = SHA-256(SPKI)`; mutual
  TLS 1.3 with key pinning; SPAKE2 pairing bound to identities and TLS
  channel binding; HMAC authentication; DPAPI-protected key and trust store.
* QUIC: listener bound to one explicit address (wildcard refused), connector
  with optional pin, framed control stream, datagrams, close codes.
* Sessions: handshake, Tailscale node verification (fail closed),
  authorization on every create/resume, heartbeat RTT, datagram loss probes,
  heartbeat timeout, reconnect with jittered back-off, single-use resume
  token, resume window, limits, isolation, shutdown.
* Service daemon: SCM entry point and console mode, listener supervision
  following Tailscale state and address, control pipe with read/modify
  policy, agent pipe, agent supervision, path monitor, single-instance lock,
  ownership check of the machine data directory.
* Agent: verifies the pipe server, hello, desktop report, state sync;
  screen sharing on a thread of its own (capture, shrink by an integer
  factor, H.264, frame-rate pacing, key frame on request, back-pressure
  from the viewer's network); performs keyboard and mouse events.
* Remote screen: `VideoRequest` / `VideoPacket` / `VideoStop` /
  `InputEvents`; pictures on a QUIC stream of their own; the service
  routes pictures agent -> session -> viewer and input the other way;
  permissions `VIEW_SCREEN` and `CONTROL_INPUT` per paired device; input
  is accepted only from the device that currently views the screen and
  is never logged or sent to control-pipe clients.
* Clipboard: text copied on either device appears on the other while its
  screen is controlled (`Clipboard` message, permission `clipboard`, at
  most 256 KiB). Only text copied after viewing started is sent; what was
  on a clipboard before stays private. Watch-only mode exchanges nothing.
  Pictures and copied files are not synchronised.
* Sound: what the controlled device plays (WASAPI loopback on its default
  output) is encoded as AAC-LC, 48 kHz stereo, 128 kbit/s, and sent as
  QUIC datagrams, one 21 ms frame each (`AudioRequest`, datagram channel
  0x20, permission `audio`). The window decodes and plays it with at
  most a quarter of a second queued. Silence is not sent. The "Sound"
  box in the window switches it; it starts off when both ends are the
  same computer.
* Displays and pointer: the controlled device describes its screen
  (`ScreenInfo`: displays, the one shared, shape of the mouse pointer).
  The window offers the displays for selection when there are several,
  maps pointer positions to the display being shown, and gives the local
  pointer the shape the remote one has.
* File transfer: the controlling device sends files to the controlled
  one (`FileOffer` / `FileChunk` / `FileEnd` / `FileResult`, each file on
  a QUIC stream of its own, permission `file-transfer`). The desktop
  agent - not the service - saves them as the logged-on user in
  `Downloads\TS Remote`, under a temporary name until complete, never
  overwriting. From the window (button, drag and drop, progress, cancel)
  or with `tsremote send-file <session> <files>`.
* CLI: status, devices, sessions, trusted, ping, connect, view, disconnect,
  send, pair, revoke, allow, deny, watch, service *, diagnostics, shutdown.
* GUI: devices, sessions, paired devices, log; pairing, connect, ping,
  messages, allow/deny, revoke; **"Remote control"** per device: connects
  and shows the remote screen scaled to the window, with keyboard, mouse,
  wheel, typed text of other scripts, a "Send keys" menu (Alt+Tab, Windows
  key, ...), picture quality presets, watch-only mode and full screen.
  `tsremote view <device>` opens the window directly on a device.
* Scripts: build, install, uninstall, start-service, stop-service; WiX
  package definition; three GitHub Actions workflows.

### Files

Everything in the repository was created in this stage (2026-11-27/28):
`apps/` (1 executable, 3 libraries), `crates/` (13 libraries, 2 of them placeholders),
`tests/`, `configs/default.toml`, `installer/`, `.github/workflows/`,
`docs/`, `README.md`, `CLAUDE.md`, `LICENSE`. About 23 600 lines of Rust.
See `git log` for the per-module commits.

### Decisions

| Decision | Reason |
|---|---|
| Extra crate `tsremote-ipc` | shared pipe protocol for service, agent, GUI and CLI |
| Body encoding: postcard | compact, serde-based, bounded decoding |
| Device keys Ed25519, self-signed certificate + pinning | no certificate authority needed; identity = public key |
| Pairing with SPAKE2 + TLS channel binding | a short code must not be guessable offline or relayable |
| Pairing is one-way | the device showing the code grants access; least privilege |
| rustls with `ring` (not aws-lc) | no NASM/CMake needed to build on Windows |
| rustls 0.23 / spake2 0.4 (not the newer pre-releases) | newest versions were alpha / dev releases |
| Messages added to the brief: `PairConfirm`, `PairComplete`, `SessionAccept`, `Text` | key confirmation in both directions; a payload to verify two-way communication |
| Tailscale via CLI, not LocalAPI | officially supported, stable enough, behind a trait so it can be replaced |
| Console mode and `--loopback` | development and automated tests without installation or a second machine |
| Listener and connector refuse wildcard addresses | the service must never listen on public interfaces |
| No firewall rule by default | system changes need the user's approval; optional `-AddFirewallRule` |
| LICENSE: all rights reserved (private) | conservative default until the user chooses a license |
| No code from `uu-remote-linux` | GPL; there is no video code yet. See `THIRD_PARTY_LICENSES.md` |
| **Changes to the original brief (owner, 2026-11-28)** | |
| One program instead of four executables | the owner wants a single entry point; four files were awkward to test and distribute. `tsremote-gui`, `-service`, `-agent` became libraries hosted by `apps/tsremote` |
| GUI subsystem for `tsremote.exe` | a double-click must not flash a console. Cost: an interactive shell does not wait for the program; scripts must capture output or wait explicitly |
| Stage gates dropped | the owner wants the finished product, not a stop after each stage. Unverified parts stay marked PENDING |
| `service install` copies the program to `%ProgramFiles%\TS Remote` and can add a firewall rule (`--firewall`, Tailscale ranges only) | one-click installation from the window; both happen only after the user confirms the UAC prompt |
| "Start TS Remote" in the window runs the service for the current user | usable without administrator rights |
| Pictures travel on a reliable QUIC stream, not in datagrams (differs from the brief) | no fragmentation and loss handling of our own; a slow network slows the capture down instead of corrupting pictures. Cost: on a lossy path a lost packet delays the pictures behind it. Revisit after measurements between two machines |
| Software H.264 (Microsoft encoder / decoder) only for now | works on every Windows 10/11 with the media features; hardware encoders are asynchronous transforms and need another driving loop |
| Pictures are shrunk by whole factors (box filter) | cheap and sharp; a 4K desktop becomes 1080p. Arbitrary sizes would need a real scaler |
| Pictures cross the local pipes as base64 in JSON | keeps one message format on the pipes; about 33 % overhead on local memory copies only |
| The clipboard is polled (sequence number, every 300 ms / every frame) instead of a clipboard listener window | no hidden window and message loop in the agent; the cost is one cheap call per poll |
| Sound travels in datagrams, pictures on a stream | a lost sound frame is a 21 ms gap nobody waits for; a lost piece of a picture would corrupt everything up to the next key frame |
| AAC (Media Foundation) instead of Opus | no C library to build and ship; the codec is part of Windows like the H.264 one. Cost: about 50 ms more delay than Opus, and frames of 1024 samples |
| One fixed sound format (48 kHz, stereo, 16 bit); Windows converts at both ends | nothing to negotiate, and a decoder can start with any frame |
| The remote pointer is not drawn into the picture; its shape is sent as one of 14 standard kinds and shown by the local pointer | the local pointer has no delay and stays sharp at any scale. Cost: a program's own pointer shapes (a brush in a paint program) appear as an arrow |
| Files go one way only: from the controlling to the controlled device | the controlled device is the one that granted access; letting it write files on its controller would turn the permission around. Fetching files from the remote device needs a file browser and is planned separately |
| Received files are written by the agent, not by the service | an installed service runs as LocalSystem; the file must belong to the user at the desktop and land in that user's download folder |
| No resume of interrupted transfers | a transfer that is cut short is discarded and has to be sent again. QUIC already repairs loss; resume matters for very large files on unstable links and is left for later |
| Pairing grants viewing and control together | what a remote control tool is for; separate switches per device are planned with the permission page |
| One viewer per device at a time | a second viewer would fight over the mouse; the newest request wins |

### Changes made to the development machine

* Rust 1.100.0 installed for the current user with the official `rustup`
  installer (SHA-256 verified). Nothing else was installed or changed: no
  service, no firewall rule, no Tailscale setting, no administrator action.

## 4. Open problems

| ID | Module | Problem | Tried | Conclusion | Next step |
|---|---|---|---|---|---|
| ISSUE-001 | Verification | nothing has ever run between two computers | everything possible on one machine | **unverified on real devices** | user provides a second Windows PC with Tailscale; run `docs/testing.md` scenarios A-E |
| ISSUE-002 | Service | never installed or run as a Windows service | `tsremote service install` and `install.ps1` verified to refuse without elevation; SCM query works | needs administrator approval | with the user's approval run `install.ps1` elevated, then the "Service and agent" table of `docs/testing.md` |
| ISSUE-003 | Agent | `WTSQueryUserToken` + `CreateProcessAsUser` path never executed | unit test confirms the token call is refused for a non-SYSTEM process; console mode uses a child process instead | can only run under LocalSystem | part of ISSUE-002; also test logoff/logon and killing the agent |
| ISSUE-004 | Installer | MSI never built; `Package.wxs` unverified | `build-msi.ps1` reports the missing tool cleanly | WiX and the .NET SDK are not installed | ask before installing WiX (`dotnet tool install --global wix`); build, install, upgrade, uninstall |
| ISSUE-005 | GUI | not looked at by a person | window opens, connects, title correct, stays alive | layout problems cannot be found automatically | owner opens `tsremote.exe` and reports; fix findings |
| ISSUE-006 | Network | Windows Firewall may block inbound UDP 49321 on the Tailscale interface | not tested (needs two machines) | unknown | during ISSUE-001 test with and without `-AddFirewallRule`; document the result |
| ISSUE-007 | Environment | at the start of work Tailscale on the dev machine reported `NoState` ("unable to connect to the coordination server") for some minutes, then recovered by itself. The machine runs a local HTTP proxy and Cloudflare WARP | observed only; nothing changed | may affect direct paths and makes "Tailscale not ready" a realistic state | watch during ISSUE-001; the listener supervisor handles the state (tested with a simulated provider) |
| ISSUE-008 | Licenses | full license texts of the 239 dependencies are not shipped | overview generated | required before distributing binaries to others | generate with `cargo-about` before a public release |
| ISSUE-009 | Security | no independent review; `spake2` crate is unaudited | documented in `security.md` | acceptable for personal use, stated openly | review before any wider distribution |
| ISSUE-010 | Packaging | executables are unsigned, have no icon and no version resource; `assets/icons` is empty | - | cosmetic for V0.1 | add icon and version resource (V1.0 "complete installer") |
| ISSUE-011 | CI | GitHub Actions cannot start jobs: the account has no Actions budget this month (billing message on both runs) | workflows pushed; both runs ended with 0 steps | not a code problem; the three workflow files are **unverified** until a run actually starts | when the budget is back: push without `[skip ci]` or `gh workflow run ci.yml --ref develop`, fix what the first real run shows |
| ISSUE-012 | Installer | `tsremote service install` (copy to Program Files, firewall rule via `netsh`) and the window's install / uninstall buttons were never executed | code paths up to the elevation check are tested | needs administrator approval | part of ISSUE-002 |
| ISSUE-013 | CLI | `tsremote.exe` is a GUI-subsystem program: an interactive PowerShell / cmd prompt returns before its output is complete | documented in README; output works when captured or with `Start-Process -Wait` | inherent to one file for window and command line | none planned; revisit only if it proves annoying |
| ISSUE-014 | Product | not built: fetching files from the remote device, pictures and files on the clipboard, the microphone, hardware video encoders, bit-rate adaptation, a permissions page per device, connection history, icon | - | the work ahead | section 6 |
| ISSUE-015 | Remote screen | pointer shapes that are not standard Windows pointers (drawn by a program) are shown as an arrow; a pointer the remote program hides stays visible | standard shapes are sent and shown since 0.2.0 | acceptable | send the pointer bitmap if it proves to matter |
| ISSUE-016 | Remote screen | a second display has never been shown or controlled: the development machine has one | list of displays, selection and the position arithmetic are tested | **unverified with real displays** (also: displays with different scaling) | test on a machine with two displays |
| ISSUE-017 | Remote screen | UAC prompts, the lock screen and elevated windows cannot be seen or controlled by an agent in the user session | Windows rule (secure desktop, UIPI) | needs an agent that runs as SYSTEM on the secure desktop | after the installed service is verified (ISSUE-002) |
| ISSUE-018 | Remote screen | no bit-rate adaptation; fixed presets; latency never measured | - | fine on loopback, unknown on a real network | measure between two machines (ISSUE-001), then adapt to RTT and stream back-pressure |
| ISSUE-023 | Sound | the remote sound used to keep playing on the controlled device as well | 0.2.8 speaker-mute lease | **resolved for the current output endpoints**; the original mute state is restored when the session ends. |
| ISSUE-024 | Sound | sound and picture are not synchronised with each other; each is played as soon as it arrives | - | fine while both delays are small; unknown on slow paths | measure between two machines; if needed delay the sound to the picture's timestamps |
| ISSUE-025 | Sound | the default output device is chosen when sharing starts; a device change during a session (headphones plugged in) is not followed | - | sound stops until the screen is viewed again | watch for device changes |
| ISSUE-021 | File transfer | nobody is logged on at the controlled device: there is no agent, so files are refused ("no place to save the file") | by design for now | acceptable | revisit with unattended access |
| ISSUE-022 | File transfer | pieces of a file cross the local pipes as base64 in JSON; throughput on a fast network is limited by that, not by QUIC. Never measured | - | fine for documents; unknown for multi-gigabyte files | measure between two machines; if needed, a binary framing for file pieces on the pipes |
| ISSUE-020 | Clipboard | the end-to-end clipboard check (`one_instance_views...` in `apps/tsremote/tests/exe.rs`) has not run on this machine: it skips itself when the clipboard holds something it cannot restore, which was the case | parts verified separately (see section 2) | **path as a whole unverified** | run `cargo test -p tsremote --test exe one_instance_views -- --nocapture` while the clipboard holds text; it must not print "clipboard part skipped" |
| ISSUE-019 | Remote screen | Windows keeps Ctrl+Alt+Del, Win+L and (in a window) Alt+Tab / the Windows key for the local machine | "Send keys" menu sends Alt+Tab, Windows key, Ctrl+Shift+Esc; Ctrl+Alt+Del cannot be injected with SendInput | partly solved | low-level keyboard hook in full screen; Ctrl+Alt+Del needs the SYSTEM agent (ISSUE-017) |

No test is failing.

## 5. Test evidence

Recorded in `docs/test-results/2026-11-28-v0.1-single-machine/`.

| What | Command | Result |
|---|---|---|
| Unit and integration tests | `cargo test --workspace` | 342 passed, 0 failed, 5 ignored (with remote screen, input, sound, clipboard, file transfer, displays and pointer). Two tests skip their clipboard part on this machine, see ISSUE-020 |
| Lint / format | `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check` | clean |
| Real Tailscale (this machine) | `cargo test -p tsremote-tailscale --test real_cli -- --ignored` | 3 passed: discovery of the real tailnet (7 peers), whois, ping |
| Real Tailscale interface | `cargo test -p tsremote-tests --test network -- --ignored` | 2 passed: QUIC handshake on the Tailscale address; no answer on 127.0.0.1 |
| Release build | `cargo build --workspace --release --target x86_64-pc-windows-msvc` | one executable, `tsremote.exe`, 17 MB |
| Single program, by hand | copy of `tsremote.exe` alone in an empty folder | no arguments: window opens; `service console`: service + agent (same file, 3 processes); `status`, `shutdown` work; no process left |
| Release, console mode, real Tailscale | `tsremote diagnostics`, `devices`, `connect` | listener on the Tailscale address, agent connected, 8 devices listed; connect to an unpaired peer refused with instructions; connect to a peer without TS Remote times out after 10 s |
| Local package 0.1.0 (foundation; replaced by 0.2.0) | `installer\scripts\build.ps1 -Zip` | all checks passed, then `dist\TSRemote-0.1.0-x64.zip`; extracted copy verified (`sha256sum -c`, console-mode start). See `local-package.txt` |
| Two instances, loopback | see `loopback-two-instances-release.txt` | pairing, wrong code, messages both ways, RTT, ping, one-way permission, restart + reconnect, revoke, single instance |
| Remote screen, automated | `cargo test -p tsremote --test exe one_instance_views` | two real `tsremote.exe` (loopback): B receives 20 pictures of A's real desktop, they decode and are not blank; F24 pressed by B is down on A's desktop and up again; after "stop" no picture arrives and input is not performed |
| Sound, automated | `cargo test -p tsremote-audio`, `cargo test -p tsremote --test exe one_instance_views` | on the real sound device of this machine: a tone 66 dB below full scale is played and found in the loopback capture; with two real `tsremote.exe` the viewing side receives 40 AAC frames in order that decode to at least 20 frames of samples, and none after switching the sound off. The tests cannot say how it sounds |
| File transfer, automated | `cargo test -p tsremote --test exe files_sent` | two real `tsremote.exe` (loopback): `send-file` with a 3 MB file, a file with a Chinese name and an empty file; the agent of the other instance saves all three unchanged; same name again becomes `name (2)`; a missing file and the reverse direction fail with exit code 1; no unfinished file is left |
| Package 0.2.0 | `installer\scripts\build.ps1 -Zip` | format, clippy and all 342 tests passed, then `dist\TSRemote-0.2.0-x64.zip` (one file, `tsremote.exe`, 19.7 MB). Started from the package folder: `--version` prints 0.2.0; two instances on loopback, paired, `tsremote view` showed the desktop at 1920x1080, 30 fps, with the toolbar (quality, Control, Sound - off because both ends are this computer -, Send keys, Full screen, Send files, Stop viewing). Seen through a reduced capture of the window; nothing in it was clicked |
| Remote screen, in the window | release build, instances `demo-a` (agent) and `demo-b`, `tsremote view 127.0.0.1:<port>` | the window showed this machine's desktop: 3840x2160 shrunk to 1920x1080, 29 fps, about 125 kbit/s on a nearly static desktop, correct proportions. Looked at through a reduced capture of the window, not by the owner; clicking and typing in the window not tried |

| Question | Answer |
|---|---|
| Test device | one PC: Windows 10 Pro 10.0.19045 x64, Tailscale 1.104.7 |
| Network | single machine; loopback and the machine's own Tailscale address |
| Real two machines? | **No** |
| Direct path used between two devices? | **No** (not tested) |
| DERP / peer relay used? | **No** (not tested) |
| Elevated / installed service? | **No** |

### Verification on real devices (foundation)

| Scenario | Status | Note |
|---|---|---|
| A - same LAN, two machines | PENDING | needs a second PC |
| B - different networks | PENDING | needs a second PC |
| C - DERP or peer relay | PENDING | needs a second PC and a relayed path |
| D - network loss and recovery | PENDING | simulated version passes (UDP relay); real one not run |
| E - security (two machines) | PENDING | automated equivalents pass on loopback |
| Service and agent (installed) | PENDING | needs administrator approval |

## 6. Next tasks (in order)

Development (no waiting):

1. Clipboard: done for text; pictures and files later.
2. File transfer: sending is done; fetching files from the remote device
   (file browser) and resume are open.
3. Sound: streaming and temporary remote-speaker mute are done; the
   microphone and following device changes remain open (ISSUE-025).
4. Several displays and the pointer shape: built; verification with two
   displays is open (ISSUE-016).
5. Quality: bit-rate adaptation and measurements (ISSUE-018), hardware
   encoders, a real scaler.
6. Permissions page (view / control / clipboard / files per paired device),
   connection history, icon and version resource (ISSUE-010).
7. Keyboard hook for system keys in full screen: implemented; physical
   two-machine verification remains open (ISSUE-019).

Verification, as soon as the owner can provide it (does not block the above):

* a look at the window and a try of "Remote control" (ISSUE-005). On one
  PC: `tsremote --instance a service console --loopback --port 49401`,
  the same with `b` / `49402 --no-agent`, `tsremote --instance a pair`,
  `tsremote --instance b connect 127.0.0.1:49401 --pair <code>`, then
  `tsremote --instance b view 127.0.0.1:49401`;
* approval to install the service on this PC from the window or with
  `tsremote service install --firewall` (ISSUE-002, -003, -012);
* a second Windows PC in the tailnet for the two-machine scenarios of
  `docs/testing.md` (ISSUE-001, -006);
* GitHub Actions budget (ISSUE-011); WiX for the MSI (ISSUE-004).

## 7. Report format

Each work session ends with: 1. what was completed, 2. new files,
3. changed files, 4. build result, 5. test result, 6. open problems,
7. effect on stage acceptance, 8. next concrete tasks, 9. update of this file.

## 8. Git and GitHub

| Item | Value |
|---|---|
| Remote | <https://github.com/afox12/TSRemote> (private), created 2026-11-28 |
| Branches | `main` (default; skeleton, core, protocol, Tailscale) and `develop` (all V0.1 work), both pushed |
| Latest commit | head of `develop`; see `git log -1` |
| Sync | `develop` and `main` are in sync with `origin` after each work session |
| Tags | none (V0.1 not accepted) |
| Release | none. Local package: `dist\TSRemote-0.2.0-x64.zip` containing the single `tsremote.exe` (built by `installer\scripts\build.ps1 -Zip`, not committed) |
| Last CI run | **BLOCKED** - runs 46045090087 (CI) and 46045090067 (Windows build) on `develop` did not start: "recent account payments have failed or your spending limit needs to be increased". No job step ran, so they say nothing about the code |

Until GitHub Actions is usable again, the checks of `ci.yml` are run locally
by `installer\scripts\build.ps1` (format, clippy, tests, release build).
Commits pushed in the meantime carry `[skip ci]` to avoid runs that cannot
start.

## 9. 2026-11-29 — 0.2.8 continuation

Current evidence: [0.2.7 local verification](test-results/2026-11-29-v0.2.7-single-machine/README.md) and [0.2.8 local verification](test-results/2026-11-29-v0.2.8-local/README.md).

Implemented and retained in this build:

* A separate remote-control window now owns one tab per device, with top-bar
  switching and cleanup when a tab or the window closes. Existing devices can
  be opened again without starting a duplicate session.
* Tailscale devices can authenticate directly without pairing codes. Each
  device has a persisted allow/deny decision; removing a device first revokes
  its local control permission and only then hides it from the list.
* Display-mode lists, follow-controller display selection, nested custom
  quality in MB/s, system-key forwarding, the fullscreen edge-docked button,
  microphone routing and focused text clipboard sync.
* Temporary remote-speaker mute uses a lease and restores the host's original
  mute state when the session ends. Virtual-display requests remain explicit
  and safe: the agent reports that a signed driver is unavailable rather than
  changing or removing another display device.
  Physical device acceptance is separate from the automated results below.
* Overflow recovery revokes uncertain capture ownership, stops capture/audio,
  discards the command tail and fences concurrent ownership changes. Agent
  input overflow immediately invalidates queued input. GUI input/clipboard
  carry view generations through both queues; a timed-out barrier cancels
  and joins the old sender before another view can start.
* Playback uses a bounded queue and synchronous stop gate. Microphone route
  generations reject stale device-open completions and audio frames. Sound
  subscriptions are aggregated per local window so muting or closing one
  does not silence another; the last listener stops the remote audio stream.
* Explicit User/Machine pairing-data selection survives upgrades. Both
  stores remain separate and are preserved; no keys or trust files were
  merged, overwritten or removed during this work session.
* **Decision:** application version and minimum compatible background
  version are separate. `MIN_BACKGROUND_VERSION` is currently `0.2.8`,
  because this build needs the new backend behavior. Future UI-only builds
  can retain that minimum and reuse a running compatible background. A
  stopped compatible service is started without replacement. Unknown
  versions do not cause replacement, and newer compatible versions are not
  downgraded. Diagnostics still report incompatible IPC and mismatched
  background/desktop-agent versions. No extra executable or service was added.

| Verification | Result | Evidence / scope |
|---|---|---|
| Format and lint | PASS | `cargo fmt --all --check`; workspace/all-target clippy with `-D warnings` |
| Workspace tests | PASS | `cargo test --workspace --locked` completed with no failures; Tailscale-dependent cases were ignored |
| Release and package | PASS | x64 release and ZIP; 11 extracted files checked against the manifest; packaged executable matches release output and reports `tsremote 0.2.8` |
| Desktop loopback | PASS (one machine) | Workspace real-process test views and controls the desktop of an isolated second instance; does not cover a real network or second PC |
| GUI appearance and physical operation | PENDING_TEST | Automated UI logic tests pass; visual layout and physical multi-display acceptance still need a person and suitable hardware |
| Uninstall safeguards | PASS (read-only) | `installer/tests/uninstall-safety.ps1`; no uninstall or system configuration changes performed |
| Codec performance | PASS (benchmark only) | 3838×1858 → 1920×928, 60 fps request, 180/180 decoded after 6 warmup frames; software encoder/decoder; CPU 3.1094 s, wall 3.6016 s on 4 logical CPUs. This is not whole-application CPU usage or a real-network frame-rate result |

No installed Windows service, firewall rule, Tailscale setting or driver was
changed by this session. Actual SCM upgrade/reuse, UAC/secure desktop,
physical multi-monitor following, hardware codecs, remote-app microphone
recording, full uninstall and real two-machine direct/DERP acceptance remain
PENDING_TEST. Sources are uncommitted; no public release or version tag was made.

## 10. 2026-11-29 — 0.2.9 regression and local package

Evidence: [0.2.9 local verification](test-results/2026-11-29-v0.2.9-local/README.md).

Implemented local/controlled-host virtual-display installation with embedded
signed driver, device registration and result reporting; real resolution and
refresh-rate selectors; supported CBR and bounded video queues with IDR
recovery; DXGI first-pointer-notification handling and GDI fallback; concurrent
background reuse, tray activation and hidden-window input/microphone cleanup.
The application and minimum compatible background are both 0.2.9.

The resumed regression found an intermittent GUI test assumption: a first
IDR can be accepted by Media Foundation before any image is returned. Two
recovery tests now mirror the existing capture path's IDR plus two warmup
frames. Old dependent pictures are still excluded by exact count and the
recovered image still has to meet its original white-pixel threshold.
Repeated targeted verification passed 200/200 cases, followed by all 93 GUI
library tests and the complete workspace regression.

| Verification | Result | Evidence / scope |
|---|---|---|
| Format and lint | PASS | Format check and workspace/all-target clippy with warnings denied |
| Workspace tests | PASS | 555 passed, 0 failed, 6 ignored; codec and display availability required |
| Installer safeguards | PASS | Virtual-display package/signature and uninstall safety checks; no installation performed |
| Release and ZIP | PASS | x64 release; 13 ZIP files checked against manifest and folder; extracted EXE matches release |
| Extracted-package startup | PASS | Program, isolated console service and desktop agent report 0.2.9; loopback listener and agent connected; clean shutdown |
| GitHub delivery | Target: `origin/develop` | Source and sanitized validation records; no version tag or GitHub Release |

The ZIP is `dist/TSRemote-0.2.9-x64.zip` (9,529,080 bytes); the executable is
`dist/TSRemote-0.2.9-x64/tsremote.exe` (23,836,160 bytes). Hashes and sanitized
test output are retained with the evidence. Real driver installation/UAC,
physical multi-display switching, hardware codecs and actual two-machine
LAN/Tailscale/DERP frame rate and latency remain PENDING_TEST. No installed
service, firewall rule, Tailscale setting or display topology was changed.

## 11. 2026-11-29 — 0.2.10 display and input continuation

Evidence: [0.2.10 local verification](test-results/2026-11-29-v0.2.10-local/README.md).
Application and minimum background are 0.2.10; local IPC is 2 and TSRP is 1.5.

Implemented bounded composite capture, per-monitor native windows and input
mapping, actual-capture-aware cropping after virtual-display selection,
periodic topology reporting, and per-monitor mode caches. The continuation
review repaired a missing render call which prevented detached windows from
opening, stale topology/capture-target state, and unsupported-peer requests.

Keyboard/clipboard changes forward modifiers and Windows shortcuts, order
clipboard writes before paste input, reject unsynchronizable text without
dropping key releases, and release held input when focus is lost. Software
H.264 decoding now uses the required low-latency property type and has a
first-IDR output regression. Installer diagnostics preserve native stage/error
codes, trust the validated pinned signing leaf, avoid forced reinstalls, and
treat an already-current driver as unchanged rather than failed.

IPC event subscriptions require the exact negotiated local version, with an
explicit upgrade error for legacy clients. Basic status remains readable for
startup upgrade discovery; existing IPC checks reject older desktop agents.

| Verification | Result | Evidence / scope |
|---|---|---|
| Format and lint | PASS | Workspace format and all-target Clippy, warnings denied |
| Workspace tests | PASS | 571 passed, 0 failed, 6 ignored; codec/display required |
| Installer safeguards | PASS | Pinned package/signature, native result branches and uninstall boundaries; no install |
| Release and ZIP | PASS | x64 EXE 24,452,608 bytes; ZIP 9,713,765 bytes; 13 files verified |
| Extracted-package startup | PASS | Service and agent 0.2.10, IPC 2; isolated loopback, clean shutdown |
| Source delivery | Target origin/develop | Source and sanitized verification records; no tag or public release |

Local package: `dist/TSRemote-0.2.10-x64.zip`. ZIP SHA-256:
`f3f4134617068091b0ee05dea1bd1b4c7761b25e42347530364fb1e0cbe48502`.

Runtime virtual-monitor add/remove and Windows system DPI changes remain
unsupported. OnlyVirtual selects a capture target and leaves physical displays
active. No UU Remote private protocol was captured or replicated. Actual
driver installation/reboot behavior, physical multi-monitor window/input
acceptance and two-machine direct/DERP performance remain PENDING_TEST. No
installed service, firewall, Tailscale configuration, driver or physical
display topology was changed by this session.

## 12. 2026-11-29 — 0.2.11 single-row toolbar, virtual-monitor add/remove, keyboard and fullscreen

Application and minimum background are 0.2.11; local IPC is 2 and TSRP is 1.3.
The window needs the 0.2.11 background because monitor add/remove is now
performed there.

Implemented:

* The monitor tabs ("显示屏 1 · 3838×1858", "虚拟屏 2 · 1920×1080", "＋ 虚拟屏")
  share the single connection toolbar row. The separate strip row is gone, so
  the picture starts below one line of chrome. Drag-to-detach and the right
  click menu are unchanged; the hint moved into the hover text.
* **Runtime virtual-monitor add/remove.** The controlling device sends the
  existing `HostDisplayAction::AddVirtual` / `RemoveVirtual`; the background
  (LocalSystem) runs the new embedded `virtual-display-monitors.ps1`, which
  edits only `monitors/count` of `vdd_settings.xml` (bounded to
  `MAX_VIRTUAL_MONITORS = 4`) and restarts the `Root\MttVDD` adapter, then asks
  the agent to refresh its list immediately and again after 2 s and 6 s. The
  result reaches the window as `VirtualDisplayInstallResult` and as a notice.
  The driver is never removed and no other setting is touched. If the captured
  display disappears, the agent falls back to composite capture instead of
  failing every frame.
* **Virtual monitors follow the controlled computer's resolution.** A monitor
  created with "＋ 虚拟屏" is switched to the size of the controlled computer's
  own screen (the physical monitor at the desktop origin) as soon as it appears,
  and every virtual tab offers "使用被控端分辨率" for a later re-apply. The
  window reads that size from the reported monitor geometry and picks the exact
  driver mode, or the closest one, then applies it with the ordinary
  `DesktopConfigure` path, so the temporary-mode lease restores it at the end
  of the view. When the driver does not advertise the exact size, the notice
  says which mode was used.
* **Keyboard capture.** Focus moving to another window of this program now
  moves the capture owner instead of latching a disarm, and another program in
  front pauses capture without setting the F8 state. Win chords (Win+V) are
  captured and forwarded with a regression test. `Ctrl+Alt+F` is consumed by
  the viewer (a flag polled by the window, not a replay) and never reaches the
  remote desktop or the local shell.
* **Clipboard.** Before injecting a paste the agent retries a momentarily
  contended clipboard four times (15 ms each). If it is still busy, only the
  paste trigger of that batch is dropped: typing and key releases still arrive
  instead of the whole batch being discarded.
* **Fullscreen.** "隐藏工具栏" is replaced by one real fullscreen state. It
  hides the device tab bar, the connection toolbar, the window decorations and
  the taskbar, leaving only the floating button; `Ctrl+Alt+F` or `F8` exits.
  Three UI tests assert the single row and the picture-only window.

| Verification | Result | Evidence / scope |
|---|---|---|
| Format and lint | PASS | `cargo fmt --all --check`; workspace/all-target Clippy, warnings denied |
| New UI tests | PASS | `monitor_tabs_and_connection_controls_share_one_toolbar_row`, `fullscreen_keeps_only_the_floating_button_and_the_picture`, `fullscreen_hides_the_device_bar_above_the_picture` |
| Virtual-follow tests | PASS | `a_virtual_monitor_takes_the_controlled_computers_resolution` (sends `DesktopConfigure` with the host size), `a_new_virtual_monitor_waits_for_the_next_topology_report` |
| Keyboard and agent tests | PASS | `windows_chords_reach_the_remote_desktop_and_never_the_local_shell`, `the_fullscreen_chord_stays_local_and_plain_f_still_reaches_the_remote`, `losing_the_foreground_pauses_capture_without_latching_the_f8_disarm`, `a_contended_clipboard_drops_only_the_paste_trigger_of_one_batch` |
| Workspace tests | 2 FAILED (environment) | 103 GUI and every other suite pass. `tsremote-codec --test roundtrip the_real_desktop_survives_encoding_and_decoding` fails on this machine's live 4K desktop: idle P-frames settle at ~20 KB against the test's 25 %-of-IDR bound, which the same test met earlier in this session on a plainer desktop. `tsremote-input injecting_a_pointer_move_reaches_windows` fails while the physical pointer is being moved and passes when it is still. Codec, capture and input sources were not changed by this build; the tests were not weakened |
| Release and ZIP | PASS | x64 EXE 24,450,048 bytes; 14 files verified against the manifest (the monitor-count script and the 0.2.11 testing guide included); packaged EXE matches the release output |
| Extracted-package startup | PASS | Packaged console service reports 0.2.11, loopback listener up, clean `shutdown` |
| Real driver monitor-count change | PENDING_TEST | The virtual display driver is not installed on this machine and changing a display topology needs the owner's consent. The script's edit and adapter restart have never run against a real installed VDD |
| Physical keyboard/fullscreen acceptance | PENDING_TEST | Needs two machines and a person: Win+V, Ctrl+C/V, Ctrl+Alt+F and the taskbar-free fullscreen |
| Virtual monitor at the host resolution | PENDING_TEST | The window-side request is covered by tests; applying it to a real virtual adapter was never seen because no VDD is installed here. A host size the driver does not advertise falls back to the closest mode |

Local package: `dist/TSRemote-0.2.11-x64.zip`. ZIP SHA-256:
`4cdff160c45faf3307e1dbe17c12820a93a6b7a963485aafe5d6abac71baac4a`.

**Decision:** creating or removing a monitor is executed by the background, not
by the desktop agent, because only LocalSystem may restart a display device;
the agent keeps reporting geometry and falls back to composite capture.
Windows system DPI changes remain unsupported. No installed service, firewall
rule, Tailscale setting, driver or display topology was changed by this
session.

## 13. 2026-11-29 — 0.2.12 owner feedback round: display row, virtual monitors, exit

Application and minimum background are 0.2.12; local IPC is 2 and TSRP is 1.3.
The window needs the 0.2.12 background: monitor add/remove and the exact-mode
offer run there.

Implemented from the owner's report:

* **One top row.** A single device needs no device tab bar any more; the
  toolbar already names the peer and carries `✕ 退出远控并断开`. The tab bar
  returns only when a second device is open.
* **Virtual monitors keep the controlled computer's size.** The follow request
  now asks the background for the exact mode (`EnsureVirtualMode`) when the
  driver was installed without it: `virtual-display-monitors.ps1 -Action mode`
  appends the resolution to `vdd_settings.xml` (existing entries kept) and
  restarts the adapter; the window applies the mode when the refreshed list
  arrives. A non-virtual monitor still uses the closest supported mode and says
  so.
* **Follow is per monitor.** `follow_local_display` is now `(session, display)`,
  so following one remote monitor never changes another one; switching monitors
  keeps each one's own choice.
* **Leaving a view disconnects.** 退出远控, the toolbar `✕` and closing a device
  tab send `StopVideo` **and** `Disconnect`; a detached monitor window still
  only stops its own picture.
* **Quitting stops the background.** New preference "退出程序时停止被控后台"
  (default on) runs the elevated `service stop` while quitting, so the computer
  is not controllable until the program is started again. Development
  instances are untouched.
* **Virtual-monitor feedback.** Device changes have their own pending state and
  label ("正在被控端新增/删除虚拟屏…", "正在为被控端虚拟屏添加该分辨率…")
  instead of the driver-install spinner; the result always clears it, a 90 s
  timeout explains what to check, and an add that Windows never enumerates is
  reported instead of spinning forever.
* **Clipboard and keyboard.** The main remote window keeps the clipboard in
  step while another program is in front (a detached window still syncs only
  while focused), so copy-here/paste-there works; a failed keyboard hook is
  reported once with an actionable notice instead of silently leaking
  shortcuts.

| Verification | Result | Evidence / scope |
|---|---|---|
| Format and lint | PASS | `cargo fmt --all --check`; workspace/all-target Clippy, warnings denied |
| GUI tests | PASS | 107 passed, including `following_one_monitor_never_changes_another` and `a_virtual_monitor_without_the_size_asks_the_driver_to_add_it` |
| Other suites | PASS | protocol 62, platform 85 (1 ignored), service, agent, audio, capture, codec, session, network |
| Real desktop codec test | FAILED (environment) | `the_real_desktop_survives_encoding_and_decoding` on this machine's live 4K desktop; unchanged by this round and not weakened |
| Release and ZIP | PASS | x64 EXE 24,496,640 bytes; 14 files verified against the manifest, including `TESTING_0.2.12.zh-CN.md` |
| Real driver add/remove/ensure-mode | PENDING_TEST | No VDD on this machine; the script paths were never executed against a real adapter |
| Two-machine keyboard/clipboard/fullscreen | PENDING_TEST | Needs a person and two computers |

Local package: `dist/TSRemote-0.2.12-x64.zip`. ZIP SHA-256:
`48fd3736c5a0e6434d4890ddedb0aa1694fbe5c666c546e2eeb8d8b4e30e9092`.

**Deferred, with reason:** "仅使用虚拟屏" still only changes the capture target.
Turning the physical displays off and back on needs `SetDisplayConfig` with a
crash-safe topology journal; a failed restore would leave the controlled
computer with a dark screen, so it is not added in this round. The background
also still uses the stock tray icon because the program embeds no icon resource.

## 14. 2026-11-29 — 9-item bugfix & virtual-display topology round

Implemented in source (compilation and Windows tests are `BLOCKED` on this macOS host without `cargo`/`rustc`):

1. **Keyboard & clipboard:** Extended `is_extended` and scan-code population in `tsremote-input` / `tsremote-platform/src/keyboard.rs`; fixed `TextWatcher::snapshot`/`poll_with` to clear `synced` on empty/non-text clipboards; fixed `screen_tab` so pending remote clipboard updates are applied before paste and empty/non-text local clipboards no longer block `Ctrl+V` on the remote desktop.
2. **Virtual display resolution auto-config & closest-mode fallback:** Fixed `sync_local_display` (`virtual_mode_requested` separated from `follow_attempt`) so `ConfigureDesktop` runs after `EnsureVirtualMode` refreshes the mode list; fixed `matching_mode` so `2160×1440` does not fall back to `800×600`.
3. **Per-display follow-local resolution:** Changed `follow_local_display` to `HashMap<(u64, u8), bool>` keyed per `(session, display)` with explicit `active_display` resolution.
4. **Immediate disconnect on exit:** Added `StopVideo` + `Disconnect` on `RemoteWorkspace` `close_requested`, `App::drop`, and `Backend` `closing` teardown.
5. **Tray icon & service exit lifecycle:** Added `hInstance` + `RETRY_TIMER` fallback in `tray.rs` with `"打开主界面"` / `"退出软件"` menu items; updated `local::stop_background` to send `Request::Shutdown` over the control pipe before stopping any running SCM service; handled `stop_background` even when quitting during startup.
6. **Virtual display add/remove flows:** Updated `virtual-display-monitors.ps1` to disable `Root\MttVDD` when count reaches 0 and re-enable when adding from 0; verified removal in `monitor.rs` and refreshed both `HostDisplayState` and `HostDevicesState`.
7. **Single-row top toolbar:** Tightened `floating.rs` toolbar spacing, height, and `.truncate()` on peer name so narrow windows stay single-line.
8. **Only-virtual-display mode with snapshot restore:** Added `DisplayTopologyLease` (`QueryDisplayConfig` / `SetDisplayConfig` + crash-safe `topology-restore-session-{session}.json`) in `display_mode.rs`, wired into `DesktopSettings`, `screen.rs`, and `display_controls.rs` so physical displays are always restored before virtual displays are turned off.
9. **Auto-reclaim virtual displays on session end:** Tracked `session_virtual_monitors` in `tsremote-service` (`state.rs`, `daemon.rs`, `monitor.rs`) and reclaimed them after `StopCapture` / session close / timeout restores physical displays.

| Verification | Result | Evidence / scope |
|---|---|---|
| `cargo check --workspace` / `cargo test` | BLOCKED | macOS host has no `cargo`/`rustc` toolchain and cannot compile/run Windows-only `windows-rs` crates; must be run on Windows 10/11 x64. |
