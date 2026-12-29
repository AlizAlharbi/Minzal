# Changed copies of other people's crates

Each change is marked with `MINZAL:` in the source.

- `librqbit-dualstack-sockets` 0.7.0 (Apache-2.0,
  <https://github.com/ikatson/librqbit-dualstack-sockets>): falls back to IPv4 on
  systems without IPv6, where torrents would otherwise not start at all, and does
  not share its TCP port with other programs on Windows. The copy can go once the
  original does the same.
- `i-slint-core` 1.19.1 (used here under GPL-3.0-only, like Minzal
  itself, <https://github.com/slint-ui/slint>): lays windows out from right to
  left for Arabic, see `mirror.rs`. Slint has nothing for this yet. The tests are
  left out of the copy.
