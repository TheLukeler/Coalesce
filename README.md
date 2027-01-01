# Coalesce

Drag a window up against another one and let go. It snaps on, resizes to fit,
and the two become a group that moves, resizes and minimizes as one, held in
a frame of liquid glass. For macOS and Windows.

Inspired by a window-management concept video by designer David Oti.

## Install

**Mac** (macOS 11 or later, Apple silicon or Intel). Paste this into Terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/TheLukeler/Coalesce/main/scripts/install-mac.sh | bash
```

The first time it opens, macOS asks you to allow Coalesce under
**System Settings > Privacy & Security > Accessibility**. That permission is
what lets any app move and resize other apps' windows. Coalesce starts working
the moment you switch it on, and that is the only thing it ever asks.

If you download `Coalesce-mac.zip` from the releases page in a browser
instead, drag Coalesce into Applications before opening it. Opened straight
from Downloads it runs from a temporary copy, where it can neither open at
login nor update itself, and it says so.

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

### After that, nothing

Coalesce has no window. It starts by itself when you sign in, sits behind a
small icon (menu bar on a Mac, notification area on Windows) and keeps itself
up to date. On Windows it shows one small notification the first time it
runs, to say it is there. On a Mac the permission request is the only thing
it shows, though macOS adds a notice of its own that Coalesce can now run in
the background. It does not ask whether to start at login: it does, and the
switch to stop it is in its menu.

If a Mac ever takes the Accessibility permission away, the menu bar icon
turns into a warning sign and the menu gains a shortcut to the setting.
Coalesce does not put a message on screen when macOS opens it at login.

If it ever crashes, it starts itself again without a word. If the fresh copy
crashes too within two minutes it stays down until it is next opened, and the
log says why.

### Removing it

**Windows:** Settings > Apps > Installed apps > Coalesce > Uninstall.
**Mac:** switch off **Open at Login** in its menu, choose **Quit Coalesce**,
and drag Coalesce from Applications to the Trash.

## Use

| Do this | And this happens |
| --- | --- |
| Drag a window against the side of another | It snaps on and takes that side's height (or width) |
| Drag a window above or below one that is already in a group | That spot splits in two |
| Drag a wide window along a whole side of a group | It runs the full length of that side |
| Hold a window over the title bar of another, full size or not | Glass runs along the bar, then pours over the right half. Let go and the two share the space side by side, the one you dragged on the right |
| Drag the seam between two grouped windows | Both sides resize together |
| Click the seam | The liquid snaps and the two come apart |
| Maximize a grouped window or send it full screen | It leaves the group for good. The others stay where they are |
| Drag any window in a group | The whole group moves |
| Hold **Alt** (Windows) or **Option** (Mac) and drag a window in a group | That one window pulls away, still held by the liquid. Let go and it springs back; pull further and it tears free. It will not rejoin that group until you have let go of it |
| Hold **Shift** while dragging | No snapping this time |
| Minimize a window in a group | The rest of the group goes with it |
| Click a window in a group | The whole group comes forward |

### The glass

As a window nears another, a band of tinted glass grows round both and the
two facing edges swell toward each other. Close enough to snap, they join in
a bridge, and a faint sheet shows where the window will land. Let go and the
liquid spreads along the new seam. A group keeps a frame of the same glass
round it and between its windows for as long as it stays a group, so you can
always see what belongs together.

The glass is see-through and tinted, with a bright rim. It does not blur
what is behind it.

The menu (menu bar on Mac, tray icon on Windows) has switches for snapping,
the glass, keeping a frame round groups, animation, minimizing together and
coming forward together, plus **Ungroup all windows**, **Bring lost windows
back** (for any window that has ended up where the mouse cannot reach it),
start at login, and the log file.

### In place of Windows Snap

While Coalesce runs on Windows it stands in for parts of Windows' own Snap:
tiling a window dragged to an edge or a corner, maximizing one dragged to the
top, and the layouts offered over the maximize button and at the top of the
screen. **Replace Windows Snap** in the menu turns that off. Everything is put
back as it was when Coalesce quits or is removed. The Windows key with an
arrow still tiles windows. Windows may only notice the change to the layouts
over the maximize button after you next sign in.

## Updates

Coalesce checks for a new version every time it opens. If there is one it
downloads it, checks the file against the SHA-256 published with the release,
swaps itself, and restarts. There is nothing to click and nothing is shown.

Because it opens at login and then runs for days, it also looks again every
six hours, and within a couple of minutes if a check failed (at login the
network is often not up yet). Restarting forgets which windows are grouped,
so a downloaded update waits for a moment when none are.

## Limits

- Windows that open and minimize still use the system's own animations.
  Neither macOS nor Windows lets another app replace those.
- The glass is drawn by Coalesce on see-through layers of its own, while
  each window is drawn by its own app, so the two can part company by a frame
  or so when things move fast. A group's frame fades while you drag the group
  quickly and comes back as you slow down.
- A group's frame sits just above that group's windows, so anything in front
  of the group is in front of its frame too. On a Mac that turns out not to
  allow that ordering, the frame floats instead and only shows while its
  group is in front (the log says so if it happens).
- Full-screen and maximized windows are left alone, and so are windows that
  cannot be resized.
- On Windows, apps running as administrator cannot be moved by a normal app.
- A window that refuses to go as small as its place in a group gets the room
  it needs, and its neighbours give way.

## How it is built

One Rust codebase. `src/engine.rs`, `src/layout.rs` and `src/snap.rs` hold all
of the behaviour and contain no operating-system code, so the same logic runs
on both platforms and is covered by unit tests that run anywhere.
`src/glow.rs` draws the glass in software: windows are shapes in a distance
field, merged with a smooth union that is pulled harder between two windows
that are coming together, and shaded as glass from the same field.
`src/platform/windows` and `src/platform/macos` are the thin layers that watch
for drags, move windows, and keep each picture of glass in its own overlay
window at the right place in the stacking order.

```sh
cargo test --lib                      # behaviour tests, any OS
cargo build --release                 # the app, on Windows or macOS
cargo run --release --features sim --bin coalesce-sim -- frames
                                      # replay a scripted session to PNG frames
```

Every push is built on GitHub's Windows and macOS machines. Each build then
runs `--self-test`, which opens two real windows and snaps, moves, resizes,
tugs, tears apart and minimizes them through the real code, and fails the
build if a window ends up anywhere other than where it was meant to. It also
checks that each group's glass is on screen, covers what it should and sits
directly above its windows. Further steps make the app replace itself with
an "update" and restart, fall over on purpose and come back, and on Windows
install itself and register to start at sign-in.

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
