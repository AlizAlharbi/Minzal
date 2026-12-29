# Speed results

## Against other command line programs, on Linux

Measured on 26 December 2026 with `python3 bench/compare.py`: Minzal 0.1.0,
aria2 1.37, axel 2.17 and curl 8, on one Linux machine with 4 processor cores.
Median seconds of 5 rounds; lower is better. curl ran once on the first three
lines. Every file was compared with the original afterwards.

| Line | File | Minzal | axel, 32 connections | aria2, 16 connections | curl, 1 connection |
|---|---|---|---|---|---|
| Far server: 150 ms away, 500 Mbit/s line | 100 MB | 3.07 | 3.54 | 3.07 | 9.49 |
| Server gives each connection 20 Mbit/s | 100 MB | 2.04 | **1.98** | 4.02 | 49.58 |
| Connections get 40, 24, 12 or 4 Mbit/s | 100 MB | **2.42** | 3.31 | 4.86 | 28.46 |
| No limits, same machine | 1500 MB | **1.33** | 2.13 | 2.99 | 1.51 |

What this says:

* Against one connection, the gain depends on the line: 3 times on the far
  server, 12 to 24 times where the server limits each connection, and next to
  nothing (12%) where nothing holds it back.
* Minzal's own ideas matter most when connections differ in speed, which is
  what mirrors and busy servers do: 27% less time than axel.
* On a far, fast line it is level with aria2, and where every connection gets
  the same share axel is as fast (3% ahead).
* aria2 allows no more than 16 connections to one server, so it is at a
  disadvantage in the second and third lines.

What it does not say:

* The lines are simulated by `bench/netsim`: delay, slow start and speed limits
  per connection and in all. Packet loss is not simulated.

## Against Internet Download Manager, on Windows

Measured on 26 December 2026 with `bench/compare-idm.ps1` on a Windows PC.
Median seconds; lower is better. IDM ran with the settings it had, which gave
it about 8 connections. Minzal ran twice: with its default of up to 32, and with 8
to compare the method alone.

| Line | File | Minzal | Minzal, 8 connections | IDM |
|---|---|---|---|---|
| Far server: 150 ms away, 500 Mbit/s line | 100 MB | **3.57** | 4.03 | 5.83 |
| Server gives each connection 20 Mbit/s | 100 MB | **1.80** | 5.92 | 7.04 |
| Connections get 40, 24, 12 or 4 Mbit/s | 100 MB | **2.12** | 6.66 | 8.67 |
| No limits, same machine | 1000 MB | 0.64 | **0.59** | 1.92 |
| Internet: Vultr, New Jersey (3 rounds) | 100 MB | **8.20** | 27.93 | 29.42 |
| Internet: Hetzner, USA (one run only) | 100 MB | **13.78** | 17.54 | 14.04 |

What this says:

* Most of the gain comes from using more connections, where a server allows
  them. With the same number, Minzal needed 16 to 31% less time on the first three
  lines and 5% less on the real one.
* IDM allows up to 32 connections in its settings. It was not measured that way.
* On a server where one connection is fast or many are unwelcome, there is
  nothing to win. OVH blocked the PC after many connections, and one connection
  was far quicker than Minzal there. With 1, 2, 4 and 8 connections, 100 MB took
  5.7, 15.4, 29.3 and 38.4 seconds (one run each, so the later ones may have
  suffered from the earlier ones). A look at one run on 28 December showed why:
  after a few requests OVH answers 429 with "wait 10 seconds", and 0.2.0 stood
  still for that time. Since 0.3.0 the first connection carries on meanwhile. One
  run each on that day: 36.6 s with 0.2.0 and 8 connections, 6.5 s with 0.3.0 and
  its default of 32, 3.9 s with a single one.
* The internet results are few and depend on the time of day.

## Memory, on Windows

Private bytes of the open window on the same PC, the last 0.1 and 0.2.0:

| | 0.1 | 0.2.0 |
|---|---|---|
| After the start | 103 MB | 12 MB |
| After the start, only in the tray | not measured | 4 MB |
| Most during a 1000 MB download from the same machine | not measured | 55 MB |
| 10 seconds after it | not measured | 17 MB |
| 10 seconds after 200 more downloads | not measured | 20 MB |

The smaller buffers cost no speed: the simulated lines above took the same time
or up to 9% less.

## When the internet drops

On the same PC, 0.4.0 with 32 connections went from 15 MB/s to 0.5 MB/s after a
cut of 6 seconds, because it took the broken connections for a server that wants
fewer. 0.5.0 opens all of them again. The engine's test
`all_connections_come_back_after_the_line_was_down` checks this.
