# Glint

Press PrtSc, drag, release, Ctrl+V. The picture is on the clipboard the moment you let go. Videos work the same way.

One 87 KB exe for 64-bit Windows 10 (1809 or later) and 11. No installer, no runtime, no administrator rights.

## First start

[Download `glint.exe`](https://github.com/dungdepchaivcl/glint/releases/latest/download/glint.exe) or
[build it](#build-and-test), put it in a folder where it can stay, and run it. It asks one question, once:

> **Let PrtSc open Glint?** &nbsp; ☑ Start Glint when I sign in to Windows

**Use Glint for PrtSc** switches off Windows' own "Use the Print screen key to open screen capture" option and
adds a sign-in task for your account. Win+Shift+S still opens Snipping Tool. Both can be undone in Glint's settings.

After that Glint starts silently with Windows and waits in the notification area. Click its icon to capture,
right-click it for autostart, shortcuts, settings and exit.

## Shortcuts

| Anywhere (can be changed) | |
|---|---|
| PrtSc | Copy a region |
| Shift+PrtSc | Annotate a region first |
| Ctrl+PrtSc | Copy the screen the pointer is on |
| Ctrl+Shift+PrtSc | Copy the active window |
| Ctrl+Alt+PrtSc | Record a region; press again to stop |

| While selecting | |
|---|---|
| Drag, release | Copy and close |
| Shift while releasing | Open the annotation toolbar instead |
| Click | Copy the highlighted window |
| R | Record the region instead of copying it |
| Ctrl+A | Whole screen |
| Arrow keys | Move the pointer by one pixel |
| Esc or right-click | Cancel |

| While annotating | |
|---|---|
| V P H L A R E B M T N | Move, pen, highlighter, line, arrow, rectangle, ellipse, black out, mosaic, text, number |
| 1–6, mouse wheel | Colour, thickness |
| Shift while drawing | Straight lines, squares, circles |
| Ctrl+Z, Ctrl+Y, Delete | Undo, redo, delete what is under the pointer |
| Ctrl+C or Enter, Ctrl+S | Copy and close, save as PNG, JPG or BMP |
| Ctrl+V | Paste text or a picture into the screenshot |

Use *black out* for secrets. Mosaic only makes text hard to read.

## Recording

Ctrl+Alt+PrtSc, or PrtSc and then R. Drag, and recording starts when you let go. A red border shows the region.
Stop with the button below it, the same shortcut or Glint's icon. The MP4 is saved in your Videos folder and is on the
clipboard, so Ctrl+V puts it into a chat, a mail or a folder.

30 pictures per second, H.264, with the mouse pointer and the sound the PC plays. The microphone is not recorded.
The border and the button are not part of the video (Windows 10 before version 2004 cannot hide them; there the
button shows if it lies inside the region).
Glint also completes the file when you sign out, the PC goes to sleep or less than 100 MB of disk space is left.

## Measured

i5-13420H, 1920×1200 at 125 %, Windows 11 build 26200, PC in normal use (about 20–30 % busy). Measured from
outside on the shipped exe with `bench/`. Medians, with p95 in brackets.

| | |
|---|---:|
| Release the mouse → picture on the clipboard, 800×500 | 1.8 ms (2.7) |
| Release the mouse → overlay gone, focus back, 800×500 | 6.8 ms (8.0) |
| Release the mouse → picture on the clipboard, full screen | 5.9 ms (7.3) |
| Trigger → frozen screen visible | 36 ms (49) |
| Sign-in task → shortcuts live | about 35 ms |
| Idle for 30 s | 0 ms CPU, 0 context switches |
| Private memory: idle after start / after 10 captures | 1.7 MB / 2.9 MB |
| Physical memory held while idle (private working set) | 0.4 MB / 0.6 MB |
| Private memory peak during a full-screen capture | 36 MB, returned afterwards |
| Executable | 88,576 bytes |

| Recording | 800×500 | Whole screen |
|---|---:|---:|
| Release the mouse → first picture | 0.4 to 2 s | 0.4 to 2 s |
| CPU time, of one core | 21 % | 37 % |
| Private memory, returned when the recording ends | 101 MB | 170 MB |
| Stop → file ready and on the clipboard | under 0.1 s | |
| Sound against picture | 20–41 ms late | |
| File size of a simple animation; films and games need more | 3 MB per minute | 3 MB per minute |

The time to open is mostly Windows handing over the screen contents. The GPU route (DXGI) took 74–77 ms when
started on demand, and is only faster if about 50 MB stay in use all the time, so Glint does not use it.

**Not a record for size.** Tools that only copy a region can be smaller: SSMatic states about 36–40 KB and Snip
50–60 KB. Nothing here was measured against other tools.

## Design notes

- **Idle:** `RegisterHotKey` and a blocked message loop. No keyboard hook, polling or timer.
- **PrtSc on Windows 11:** Windows gives the key to Snipping Tool while still reporting an app's own registration
  as successful. Glint therefore reads the Windows option, and tests each registration by trying to claim the same
  keys twice: only a real one refuses the second attempt. Refused keys are retried for up to 5 seconds.
- **Autostart:** a sign-in task instead of the `Run` key. In this PC's event log, Explorer reached the user's
  `Run` entries 46 to 110 seconds after sign-in (last four sign-ins).
- **Recording:** a second `glint.exe` that lives only as long as the recording, so the memory that video drivers hold on
  to is given back, and a driver crash cannot take the shortcuts down. Pictures come from DXGI (2 ms for the whole
  screen; GDI needs 20 to 30 ms and is the fallback) and go to the graphics card's H.264 encoder, or to Windows'
  own. Sound is a copy of what goes to the default speakers or headphones (WASAPI loopback, AAC at 160 kbit/s); Glint
  follows when that device changes. Glint converts the colours itself, which cut the CPU time to a quarter. While nothing moves, it stores two
  pictures per second.
- **Clipboard:** a complete 24-bit bitmap, owned by Windows, so it outlives Glint.
- **Security:** DLLs load only from System32. Glint never uses the network.

## Known limits

- Tested on one PC: Windows 11 build 26200, one monitor. Windows 10 and several monitors are supported in code
  but untested, as are a real sign-in, sleep and resume.
- Apps that play to something other than the default device, as some calls do, are not heard in recordings.
- Recording can take up to 2 seconds to begin, mostly spent opening screen access through the graphics card. The
  button says "Starting…" until then.
- Regions larger than 4096×2304 depend on the graphics card.
- Emoji typed as text show up as an empty box.
- The text tool edits at the end of the text only.
- HDR screens are captured as Windows converts them to SDR.
- The exe is not code-signed, so SmartScreen may warn when it was downloaded.

## Build and test

```powershell
cargo build --release          # target\release\glint.exe
cargo test                     # drawing and geometry, no windows
cargo run --release --manifest-path e2e\Cargo.toml     # drives the real exe; covers the screen for about 35 s
cargo run --release --manifest-path bench\Cargo.toml   # the numbers above; add a phase name such as "typical"
```

The last two need the release build first, and Glint must not be running.
