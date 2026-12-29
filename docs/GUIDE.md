# Using Minzal

## Install

On Windows, run `Minzal-…-setup.exe`, or unpack the ZIP anywhere and open `minzal.exe`.
Windows shows a SmartScreen warning because the program is not signed: choose
**More info**, then **Run anyway**.

On Linux, install the `.deb` with `sudo apt install ./minzal_…_amd64.deb`, or unpack
the `.tar.gz` and run `install.sh`, which needs no root.

Minzal follows the language of your system. To choose Arabic or English
yourself, open Settings > General > Language.

On Windows, versions up to 0.5 were called Haul. Install Minzal over it: it keeps the list, the
settings, unfinished downloads and the connected browser, and removes Haul. With
the ZIP, copy the new files over the old folder.

## Connect the browser

Open Minzal once first. The extension is in the `extension` folder next to
the program; Settings > Browser shows where.

* **Chrome, Edge, Brave, Vivaldi, Opera**: open `chrome://extensions`, switch on
  *Developer mode*, choose *Load unpacked* and pick that folder.
* **Firefox**: open `about:debugging#/runtime/this-firefox`, choose *Load
  Temporary Add-on* and pick `manifest.json`. Firefox forgets it when it
  closes. To keep it, the extension has to be signed by Mozilla, which is free
  but needs an account at addons.mozilla.org.

Hold **Alt** while you click to leave one download to the browser. Private
windows are always left alone.

## Minzal on Linux

Only the x86-64 version has been built. These things differ from Windows:

* Finished files can't be dragged out of the window, and links can't be dropped on it.
  Use **Open**, **Folder** and paste instead.
* The accent color of the desktop is not followed, and the taskbar shows no progress.
* On Wayland, the desktop decides where windows open, so they may not be in the middle.
* Some desktops, such as GNOME, show no tray icons. If you closed the window, open Minzal
  from the menu again and it comes back.
* Saved passwords are not encrypted. Only your user account can read the file.
* FFmpeg comes from your distribution. Install its `ffmpeg` package for videos from
  YouTube and others that keep picture and sound apart.
* Browsers installed as Snap or Flatpak are shut off from other programs and may not
  reach Minzal. Firefox on Ubuntu is a Snap. Browsers from a `.deb` or `.rpm` are not.
* To open magnet links with Minzal, choose it in the settings of your desktop, or run
  `xdg-mime default minzal.desktop x-scheme-handler/magnet application/x-bittorrent`.

To remove it, run `sudo apt remove minzal`, or `install.sh --remove`. The list and
settings stay in `~/.local/share/Minzal`.

## Open magnet links and torrent files

Paste a magnet link, or choose a `.torrent` file under **Add**. To make Windows
open them with Minzal, use the button under Settings > Torrents. When the first
torrent starts, Windows may ask whether others may connect to Minzal. Torrents also
work without that, but may be slower.

Others can download from you while a torrent downloads, up to the limit in the
settings (1 MB/s at first). They can see your internet address, as with every
torrent program. Minzal stops sharing when the download is complete, unless you
choose otherwise.

## Save videos from YouTube, TikTok, Instagram, X and others

Paste the address of the page under **Add**, or use the button of the
extension, then choose the quality, subtitles or only the sound. Minzal also
recognizes Facebook, Vimeo, Reddit, Dailymotion, Twitch and others. On any other
page, press **Find a video on it**: [yt-dlp](https://github.com/yt-dlp/yt-dlp)
knows many more sites, and searches those it does not know. The first
time, Minzal fetches yt-dlp and Deno (about 70 MB together), and on Windows FFmpeg (about
95 MB) when a site keeps picture and sound apart, as YouTube does. It checks
them against their published checksums and keeps them up to date.

These sites change often, so a video may fail until yt-dlp catches up. Private
videos need the browser button, which passes your sign-in for that one page.
Save only what you may: most of these sites limit it in their terms, and many
videos are protected by copyright.

## Everything it does

| | |
|---|---|
| Speed | Up to 64 connections for a file, 32 by default. Fast ones take over from slow and stuck ones. Mirrors can be used together |
| Resume | After a pause, restart, crash or power cut. Waits for a lost connection, and goes on with a new link when the old one has expired. Checks that the file on the server is still the same one |
| Browser | Takes over downloads with their cookies, finds videos on a page, downloads all links of a page. The button over videos fades while you watch, and can be hidden for a site or everywhere |
| Video | Files, and HLS streams with a choice of quality. Pieces are joined, and saved as MP4 when FFmpeg is installed |
| Video sites | YouTube, TikTok, Instagram, X and others: choice of quality, subtitles, only the sound, whole playlists |
| While you choose | The question about name and folder opens in front, in the middle of the screen, and the download already runs behind it |
| Progress | A small window with a graph of the speed, time left, pause and the pieces, and progress on the button in the taskbar |
| Same file again | Minzal says since when you have it, and opens it or goes on with it |
| When it is done | A window with Open, Unpack and Show in folder, from which the file can be dragged into any program. A notification when Minzal is in the tray. Both can be switched off |
| Looks | Light, dark and the accent colour follow Windows, also while it runs. Light or dark can be chosen |
| Language | Arabic, from right to left, and English. Follows the display language of Windows unless you choose one in Settings > General. The browser extension and the installer speak Arabic too |
| Torrents | Magnet links and `.torrent` files, from disk or a web address. Choice of files, trackers, DHT, sharing up to a chosen amount |
| Queues | Several, each with its own number of downloads, days and hours, and an action when it ends |
| Part of a ZIP | Shows what is in a ZIP on the server, and downloads only the files you choose |
| Second thoughts | Undo after removing. Deleted files go to the Recycle Bin |
| Archives | ZIP, 7z and TAR, and RAR with the program that Windows 11 brings or 7-Zip. Each into its own folder |
| Lists | Categories by file type with their own folders, search, link ranges such as `part[01-20].zip`, links from the clipboard or dropped on the window, text files with links and exports of IDM. Files can be renamed and moved from the list |
| Site grabber | Finds files by type, several links deep |
| Limits | Speed for everything or for one download, and a data allowance such as 10 GB in 24 hours. Shows how much was downloaded today and in 30 days |
| Network | HTTP, HTTPS, FTP, FTPS, BitTorrent; HTTP and SOCKS proxies; passwords encrypted by Windows, and remembered for a site if you want |
| Checks | SHA-256, SHA-1 and MD5; a command after each download, such as a virus scanner |
| Command line | `minzal-cli get URL` works alone; `add`, `list`, `pause` and others control the open app |

## What it doesn't do

Compared with Internet Download Manager, Minzal has no drop target on the desktop,
NTLM sign-in, dial-up or automatic updates. DASH video works only on the sites that
yt-dlp knows. Video protected by DRM will never be supported.
