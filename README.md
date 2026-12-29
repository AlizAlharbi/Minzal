<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-en-dark.svg">
  <img src="docs/images/logo-en-light.svg" alt="Minzal" height="84">
</picture>

### A fast download manager for Windows and Linux, in Arabic and English

[**Download**](https://github.com/AlizAlharbi/Minzal/releases/latest) · [Guide](docs/GUIDE.md) · [How it works](docs/ARCHITECTURE.md) · [العربية](README.ar.md)

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/window-dark.png">
  <img src="docs/images/window-light.png" alt="The Minzal window with a list of downloads" width="860">
</picture>

<br><br>

</div>

Minzal downloads one file over many connections at once, and keeps going after a
crash or a lost connection. It takes over downloads from your browser, saves
videos from the web and downloads torrents. It is written in Rust and runs as a
small native program.

The name is Arabic: منزال, "the downloading tool".

## What it does

- **Fast.** Up to 64 connections for a file, 32 by default. Fast connections take
  over the work of slow and stuck ones.
- **Picks up where it stopped.** Downloads go on after a pause, restart, crash or power
  cut, and with a new link when the old one has expired.
- **Works with your browser.** The extension for Chrome, Edge, Brave, Vivaldi, and
  Opera hands downloads to Minzal and finds videos on a page. In Firefox it has to be
  loaded again after each start, until Mozilla has signed it.
- **Videos.** YouTube, TikTok, Instagram, X and many other sites, with a choice of
  quality, subtitles, only the sound, or a whole playlist.
- **Torrents.** Magnet links and `.torrent` files, with a choice of files.
- **Part of a ZIP.** See what is inside a ZIP on the server and download only the
  files you want.
- **Queues and limits.** Several queues with their own days and hours, speed
  limits, and a data allowance such as 10 GB a day.
- **Arabic throughout.** The app, the installer and the extension are laid out from
  right to left in Arabic.
- **Looks at home.** Light and dark follow your system, and on Windows the accent
  color does too.

<table>
  <tr>
    <td width="38%"><img src="docs/images/zip.png" alt="Choosing three files inside a ZIP"></td>
    <td width="62%"><img src="docs/images/arabic.png" alt="Minzal in Arabic, from right to left"></td>
  </tr>
  <tr>
    <td align="center">Take only some files out of a ZIP</td>
    <td align="center">Arabic, from right to left</td>
  </tr>
</table>

Checksums, archives, a site grabber, proxies, a command line and the rest are in
the [guide](docs/GUIDE.md#everything-it-does).

## Install

Everything is in the
[latest release](https://github.com/AlizAlharbi/Minzal/releases/latest). After
installing, open Minzal once, then
[connect your browser](docs/GUIDE.md#connect-the-browser).

### Windows

Needs 64-bit Windows 10 or 11.

Run `Minzal-0.6.0-setup.exe`, or unpack the ZIP and open `minzal.exe`. Windows warns
that the program is not signed. Choose **More info**, then **Run anyway**.

### Linux

Needs a 64-bit (x86-64) system with glibc 2.31 or newer, such as Ubuntu 20.04,
Debian 11 or later.

On Debian, Ubuntu, Mint and their relatives:

    sudo apt install ./minzal_0.6.0_amd64.deb

On other distributions, without root:

    tar xf Minzal-0.6.0-linux-x86_64.tar.gz
    ./Minzal-0.6.0-linux-x86_64/install.sh

What differs from Windows is in the [guide](docs/GUIDE.md#minzal-on-linux).

## Speed

Median seconds for a 100 MB file, measured on 26 December 2026 on one Windows PC.
Internet Download Manager ran with the settings it had, about 8 connections.
Lower is better.

| Line | Minzal, up to 32 connections | Minzal, 8 connections | IDM, about 8 connections |
|---|--:|--:|--:|
| Simulated: far server, 150 ms away | **3.57** | 4.03 | 5.83 |
| Simulated: server limits each connection | **1.80** | 5.92 | 7.04 |
| Simulated: connections of uneven speed | **2.12** | 6.66 | 8.67 |
| Internet: server in New Jersey, 3 rounds | **8.20** | 27.93 | 29.42 |

Most of the gain comes from using more connections. No download manager is faster
than your line, and where one connection already fills it there is nothing to win.
All results, including those where Minzal was slower, and how to repeat them are in
[bench/RESULTS.md](bench/RESULTS.md).

## Privacy

Minzal needs no account and shows no ads. It contacts the sites you download from,
and GitHub to fetch and update the video tools once you save videos from sites. While a
torrent runs, others can see your internet address, as with every torrent program.

## Build it yourself

Needs Rust 1.95 or newer and a C compiler: on Windows the Visual Studio C++ build
tools, on Debian and Ubuntu `build-essential`.

    git clone https://github.com/AlizAlharbi/Minzal
    cd Minzal
    cargo build --release

Then copy the `extension` folder next to the program in `target/release`. On Linux,
`tools/package.sh` makes the Windows files and `tools/package-linux.sh` the Linux ones.

    cargo test --workspace                     engine, core and window logic
    node --test tests/browser/rules.test.cjs   rules of the extension

| Folder | |
|---|---|
| `crates/minzal-engine` | Moves the bytes: splitting, protocols, retries, writing |
| `crates/minzal-core` | List, queues, schedule, settings, database, torrents |
| `crates/minzal-app` | Window and tray |
| `crates/minzal-cli`, `crates/minzal-host` | Command line, and the link to the browser |
| `extension` | Browser extension |
| `bench` | Line simulator and comparison |
| `vendor` | Changed copies of [two other crates](vendor/README.md) |

Found a problem or missing something? [Open an issue](https://github.com/AlizAlharbi/Minzal/issues).

## Thanks

The window is made with [Slint](https://slint.dev), torrents use
[librqbit](https://github.com/ikatson/rqbit), and videos from sites use
[yt-dlp](https://github.com/yt-dlp/yt-dlp), [Deno](https://deno.com) and
[FFmpeg](https://ffmpeg.org).

## License

Minzal is free software under the [GNU General Public License, version 3](LICENSE).
You may use, change and share it. Changed versions that you share must be open
source under the same license. The crates in `vendor` keep their own licenses.
