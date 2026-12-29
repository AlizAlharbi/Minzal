#!/usr/bin/env python3
"""Times Minzal's engine against other downloaders over simulated lines.

    cargo build --release -p minzal-engine --example get && cargo build --release -p netsim
    python3 bench/compare.py                  every line, 5 rounds
    python3 bench/compare.py --only far --rounds 3

Needs curl, aria2c, axel and nginx (or give --origin with a server that has the
test files). Every result is compared with the original byte by byte. The tools
take turns within a round, so that a busy moment does not hit only one of them.
curl runs once on the simulated lines, because its time there hardly varies.
"""

import argparse
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RELEASE = ROOT / "target/release"

# name: (what it stands for, round trip ms, Mbit/s per connection, Mbit/s in all, uneven, MB)
LINES = {
    "far": ("150 ms away, 500 Mbit/s line", 150, 0, 500, 0, 100),
    "limited": ("server gives each connection 20 Mbit/s", 60, 20, 0, 0, 100),
    "uneven": ("connections get 40, 24, 12 or 4 Mbit/s in turn", 60, 40, 0, 1, 100),
    "direct": ("no limits, same machine", 0, 0, 0, 0, 1500),
}


def commands(url, out):
    aria2 = ["aria2c", "-q", "--file-allocation=none", "--allow-overwrite=true", "-d", str(out.parent), "-o", out.name]
    return {
        "minzal": [RELEASE / "examples/get", url, out, "32"],
        "axel -n 32": ["axel", "-q", "-n", "32", "-o", out, url],
        "aria2 -x 16": [*aria2, "-x16", "-s16", "-k1M", url],
        "curl": ["curl", "-s", "-o", out, url],
    }


def clean(out):
    for f in out.parent.glob(out.name + "*"):
        f.unlink()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--only", choices=LINES, action="append")
    p.add_argument("--rounds", type=int, default=5)
    args = p.parse_args()

    work = Path(tempfile.mkdtemp(prefix="minzal-bench-"))
    www = work / "www"
    www.mkdir()
    work.chmod(0o755)  # nginx reads it as another user
    (work / "nginx.conf").write_text(
        f"daemon off; pid {work}/pid; error_log {work}/error.log; worker_processes 2; events {{ worker_connections 1024; }}\n"
        f"http {{ access_log off; sendfile on; server {{ listen 127.0.0.1:8190; root {www}; }} }}\n"
    )
    origin = subprocess.Popen(["nginx", "-c", work / "nginx.conf"], stderr=subprocess.DEVNULL)
    relay = None
    try:
        for name in args.only or LINES:
            title, rtt, each, total, uneven, megabytes = LINES[name]
            source = www / f"{megabytes}.bin"
            if not source.exists():
                with source.open("wb") as f:
                    for _ in range(megabytes):
                        f.write(os.urandom(1 << 20))
            port, relay = 8190, None
            if name != "direct":
                port = 8191
                numbers = [str(n) for n in (rtt, each, total, uneven)]
                relay = subprocess.Popen([RELEASE / "netsim", f"127.0.0.1:{port}", "127.0.0.1:8190", *numbers])
            time.sleep(0.4)
            if relay and relay.poll() is not None:
                sys.exit("the line simulator did not start; is port 8191 in use?")
            out = work / "result"
            tools = commands(f"http://127.0.0.1:{port}/{source.name}", out)
            times = {t: [] for t in tools}
            for r in range(args.rounds):
                for tool, command in tools.items():
                    if tool == "curl" and r > 0 and name != "direct":
                        continue  # One slow connection takes the same time every round.
                    clean(out)
                    began = time.monotonic()
                    done = subprocess.run(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    times[tool].append(time.monotonic() - began)
                    if done.returncode:
                        sys.exit(f"{tool} failed: {' '.join(map(str, command))}")
                    if subprocess.run(["cmp", "-s", out, source]).returncode:
                        sys.exit(f"{tool} saved a wrong file")
            clean(out)
            if relay:
                relay.terminate()
                relay.wait()
            print(f"\n{name}: {title}, {megabytes} MB, {args.rounds} rounds")
            for tool, t in sorted(times.items(), key=lambda x: statistics.median(x[1])):
                spread = f"from {min(t):.2f} to {max(t):.2f}" if len(t) > 1 else "one run"
                print(f"  {tool:12} {statistics.median(t):6.2f} s   ({spread})", flush=True)
    finally:
        if relay and relay.poll() is None:
            relay.terminate()
        origin.terminate()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
