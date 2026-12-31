# Coalesce

Drag a window up against another one and let go. It snaps on, resizes to fit,
and the two become a group that moves, resizes and minimizes as one. For
macOS and Windows.

Inspired by a window-management concept video by designer David Oti.

## Install

**Mac** (macOS 11 or later, Apple silicon or Intel). Paste this into Terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/TheLukeler/Coalesce/main/scripts/install-mac.sh | bash
```

The first time it opens, macOS asks you to allow Coalesce under
**System Settings > Privacy & Security > Accessibility**. That permission is
what lets any app move and resize other apps' windows. Coalesce starts working
the moment you switch it on.

**Windows** (10 or 11). Paste this into PowerShell:

```powershell
irm https://raw.githubusercontent.com/TheLukeler/Coalesce/main/scripts/install-windows.ps1 | iex
```

Or download `Coalesce.exe` from the
[latest release](https://github.com/TheLukeler/Coalesce/releases/latest) and
run it. Windows will say it does not recognise the app, because the .exe is
not code-signed: choose **More info**, then **Run anyway**. Either way the app
copies itself into your own Programs folder (no administrator rights), adds a
Start menu entry, and lives in the notification area by the clock.

## Use

| Do this | And this happens |
| --- | --- |
| Drag a window against the side of another | It snaps on and takes that side's height (or width) |
| Drag a window above or below one that is already in a group | That spot splits in two |
| Drag a wide window along a whole side of a group | It runs the full length of that side |
| Drag the edge between two grouped windows | Both sides resize together |
| Drag any window in a group | The whole group moves |
| Hold **Alt** (Windows) or **Option** (Mac) while dragging | That one window comes out of its group |
| Hold **Shift** while dragging | No snapping this time |
| Minimize a window in a group | The rest of the group goes with it |
| Click a window in a group | The whole group comes forward |

As a window nears another, a liquid outline reaches between them and a faint
shape shows where it will land.

The menu (menu bar on Mac, tray icon on Windows) has switches for snapping,
the outline, animation, minimizing together and coming forward together, plus
**Ungroup all windows**, start at login, and the log file.

## Updates

Coalesce checks for a new version every time it opens. If there is one it
downloads it, checks the file against the SHA-256 published with the release,
swaps itself, and restarts. There is nothing to click.

## Limits

- Windows that open and minimize still use the system's own animations.
  Neither macOS nor Windows lets another app replace those.
- The outline is drawn on a see-through layer above your windows, so it can
  trail a fast drag by a frame.
- Full-screen and maximized windows are left alone, and so are windows that
  cannot be resized.
- On Windows, apps running as administrator cannot be moved by a normal app.
- A window that refuses to go as small as its place in a group gets the room
  it needs, and its neighbours give way.

## How it is built

One Rust codebase. `src/engine.rs`, `src/layout.rs` and `src/snap.rs` hold all
of the behaviour and contain no operating-system code, so the same logic runs
on both platforms and is covered by unit tests that run anywhere.
`src/glow.rs` draws the outline in software. `src/platform/windows` and
`src/platform/macos` are the thin layers that watch for drags and move
windows.

```sh
cargo test --lib                      # behaviour tests, any OS
cargo build --release                 # the app, on Windows or macOS
cargo run --release --features sim --bin coalesce-sim -- frames
                                      # replay a scripted session to PNG frames
```

Every push is built on GitHub's Windows and macOS machines. Each build then
runs `--self-test`, which opens two real windows and snaps, moves, resizes and
minimizes them through the real code, and fails the build if a window ends up
anywhere other than where it was meant to.

Pushing a tag such as `v0.2.0` (matching the version in `Cargo.toml`)
publishes a release. Installed copies pick it up the next time they open.

### Signing on macOS

macOS ties the Accessibility permission to the app's signing identity. To keep
that identity the same from version to version, the build signs with a
certificate stored in the repository secrets `MACOS_CERT_P12` (base64) and
`MACOS_CERT_PASSWORD` when they are present. Without them it signs ad hoc with
a fixed designated requirement. Neither is an Apple Developer ID, which is why
a browser download shows a warning and the Terminal install does not.

## Trouble

Open the menu and choose the log file. It records every snap that did not go
to plan, every window that would not move, and every update check.
