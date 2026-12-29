# How Minzal works, and why

Minzal is a desktop download manager written in Rust. Windows is the first
target; the engine and core are portable and are also built and tested on Linux.

## 1. How Internet Download Manager works, and where time is lost

IDM's own description of its method
(https://www.internetdownloadmanager.com/support/segmentation.html):

| IDM does this | Where time can be lost | What Minzal does |
|---|---|---|
| A free connection takes **half** of the largest unfinished segment | Half is only right when both connections are equally fast | Splits so that both sides **finish at the same moment**, from measured speeds and connection set-up time |
| Segments are saved separately, then **joined** at the end | Every byte is written twice, and a large file waits at 100% | Writes each byte **once**, at its final position. Finishing is a rename |
| The user picks the number of connections | Too few is slow, too many gets you blocked | **Measures** throughput and adds connections only while that helps. Backs off when a server pushes back |
| A slow connection is helped by splitting its segment | A connection that is completely stuck still owns its bytes | A stalled connection has its **whole** remainder taken over |

A download manager cannot exceed the line speed. It wins when one connection
cannot fill the line: servers that limit each connection, long distances and
packet loss. On a fast nearby server a browser is just as quick, and any tool
that claims otherwise is wrong.

## 2. Layers

Dependencies only point downwards. Nothing below `minzal-app` knows a window exists.

```
 browser extension ──stdin/stdout──▶ minzal-host ─┐
 terminal ─────────────────────────▶ minzal-cli ──┤ private pipe / socket
                                                ▼
                 minzal-app    window, tray, dialogs (Slint)
                     │
                 minzal-core   list, queues, schedule, categories, settings,
                     │  │    database, grabber, browser set-up
                     │  └─── torrent, on top of librqbit
                 minzal-engine moves bytes: one transfer, start to finish
```

| Crate | Owns | Must not know about |
|---|---|---|
| `minzal-engine` | HTTP, FTP, HLS, splitting, retry, speed limits, disk writes | Database, queues, UI |
| `minzal-core` | Everything that outlives one transfer | UI |
| `minzal-app` | Presentation only | Protocols, SQL |
| `minzal-cli`, `minzal-host` | Thin clients of the same pipe | Everything else |

### Inside the engine

The parts that decide things are plain data structures with no I/O and no clock
(time is passed in), so they are tested exhaustively without a network:

* `ranges`: a set of byte ranges.
* `plan`: who is downloading which bytes, how to split, when to take over.
* `tuner`: how many connections to use.

The first answer could always go on to the end of the file. Some servers count
requests and answer the rest with "wait ten seconds"; then that connection
carries on through whatever the others did not get, instead of everything
standing still.

The parts that do I/O are thin: `net`, `source` (HTTP), `ftp`, `hls`, `writer`,
`limiter`.
`transfer` ties them together. A new protocol is one new `Source` variant.

## 3. Rules that keep downloads correct

1. **A byte counts as done only after it is on disk.** Progress is recorded
   from the writer, never from the network. A checkpoint flushes the file
   *first* and records progress *second*, so a power cut can lose about a second
   of work but can never leave a hole in a file that claims to be complete.
2. **Every partial response is checked** against the range asked for, the
   total size, and the file's identity (ETag or Last-Modified). A file that
   changed on the server is reported, never mixed with the old one.
3. **A file has its real name only when it is complete.** Until then it is
   `name.minzal-part`.
4. **Names from servers are untrusted.** Path parts, reserved Windows names
   and control characters are removed before a name touches the disk.
5. **Cookies and passwords stay with their site.** They are dropped when a
   redirect leads to another host, and are encrypted at rest on Windows.
6. **No open port for control.** The browser and command line talk to the app
   over a pipe private to the signed-in user, so a web page cannot reach it.
   The only port that is ever open is the one for torrents, and only while a
   torrent runs and half a minute after.
7. **Only a queue that ends by itself may end the computer's day.** If the user
   paused or moved its last download, or another queue still works, nothing is
   put to sleep, shut down or closed.

## 4. Decisions

| Decision | Why | Cost accepted |
|---|---|---|
| HTTP/1.1 for segments | HTTP/2 puts all segments on one TCP connection, which defeats splitting | HTTP/2 is used only if a server insists |
| Sparse files on NTFS | Without this, Windows zero-fills up to the first write near the end of a file | Slight fragmentation on hard disks |
| SQLite for state | Survives crashes; one file | Compiles some C |
| Slint for the window | Native, one executable, no bundled browser, and shapes Arabic and other right-to-left names correctly | Needs the "Made with Slint" credit or GPL |
| Own process for the browser link | Browsers require it; it holds no logic | One more small executable |

### Torrents

`minzal-core/src/torrent` decides; the crate `librqbit` speaks the protocol.
Writing our own would have taken months and been worse. What Minzal adds:

* **One session, started late.** Nothing listens or announces before the first
  torrent runs. A changed port or proxy ends the session, and the torrents go on
  in a new one.
* **Own storage** (`store.rs`). Files carry the part suffix until they are
  complete. Names are cleaned: librqbit refuses `..`, but not a folder called
  `C:`, which on Windows would lead out of the download folder. Pieces reach
  into files that were not chosen; those bytes go to the data folder instead of
  appearing as broken files.
* **Own record of finished pieces** (`<hash>.have`). It is written after the
  files were flushed, together with their sizes and times, and deleted while the
  torrent runs. If it is missing (a crash) or a file was touched, every piece is
  checked again. librqbit's own quick check only notices unreadable files, not
  wrong contents.
* **Limits.** librqbit has its own speed limiter. The common limit is divided
  between torrents and other downloads by number, and what torrents really use
  is charged to the common limiter, so together they stay below it.
* **A proxy is never bypassed.** With a SOCKS5 proxy, everything that works
  without one (incoming connections, DHT, local search, UDP trackers) is off.
  With another kind of proxy, torrents are refused.
* **Sharing** after the end is off unless it is asked for. While downloading,
  parts are always given to others, because that is how BitTorrent works.

Not supported: BitTorrent v2-only torrents, web seeds, and uTP.

### Video sites

`minzal-core/src/site` turns a page into addresses, and the engine downloads them.

* **yt-dlp finds the addresses.** Sites such as YouTube change every few weeks,
  and yt-dlp follows them faster than one program could. Minzal runs it as a
  separate program, only to look at a page.
* **Fetched when first needed** (`tools.rs`), from the projects' own releases,
  and used only if the published SHA-256 matches. It is updated when it is four
  days old or fails.
* **Minzal moves the bytes.** Picture and sound are fetched side by side with the
  normal engine and joined by FFmpeg without re-encoding. Only live streams and
  the like are left to yt-dlp.
* **Sign-ins are used last.** Cookies from the browser are tried only if the
  site refuses without them. They are written to a file only while yt-dlp runs.

### Files out of a ZIP

`minzal-core/src/inside.rs` reads the list at the end of a ZIP with two or three
small requests. `Job::skip` tells the engine which bytes nobody needs. They count
as done from the start, so splitting, resuming and checking work as always. The
chosen files are then taken out of the part, which is mostly a hole. Files with
a password or a rare method are refused beforehand.

### A line that breaks off

Refused and broken connections normally mean that a server wants fewer of them.
But if none of them delivers anything, the line is down, and the number that the
server allows is not touched (`Transfer::line_down`). After the engine gives up,
the download rests without a place in the queue, and is tried again at growing
distances. What never delivered a byte fails after three tries.

### Window

* **In front and centered** (`place.rs`). A window that asks something opens in
  the middle of the screen with the mouse, never relative to a minimized or hidden
  main window, and above the browser that caused it. The browser link passes on
  its right to do that.
* **An early start.** While the question about name and folder is open, the file
  is already downloading under a temporary name. `Manager::start_early` keeps it
  out of the list, and `decide` or `discard` ends that.
* **Drawn by the processor.** On Linux this took 8 MB instead of 57 MB for an
  idle window, because no graphics driver is loaded.
* **Own title bar.** Moving, snapping and resizing are still done by the
  system, so they behave as in other programs.
* **Notifications are let go properly.** One thread shows all of them and keeps
  the last eight. Before one is dropped its click handler is removed, because
  otherwise Windows keeps three handles for each.
* **Finished files** are dragged as the shell's own objects, so other programs
  can't tell them from files dragged out of Explorer.
* The window looks at the list four times a second while something moves, and
  every ten seconds otherwise.

### Arabic

Texts are written in English in the code and translated in the app: `@tr` in the
window files, `tr!` in Rust, both from `lang/ar/LC_MESSAGES/minzal-app.po`,
which is built into the program. The core knows no languages. Its messages are
translated where they are shown (`lang::message`), and a test fails when one of
them has no Arabic text. Slint cannot mirror windows, so the copy in `vendor`
does it in one place: what is laid out from left to right is placed from the
right when it is drawn and when the mouse is over it (`mirror.rs`).

### From Haul to Minzal

Up to version 0.5 the app was called Haul. At its first start Minzal asks a
running Haul to quit, renames its data folder and database, and goes on with
its `.haul-part` files. The extension asks for the old name of the link until it
has loaded its new files, so the link answers to both. The installer stays in
the old folder, because the browser loads the extension from there. All of this
is in `haul.rs` and `minzal.nsi`, and can go once nobody updates from 0.5.

## 5. Not included yet

HTTP/3, DASH video outside the known sites, NTLM sign-in, automatic updates.
DRM-protected video is out of scope for good.
