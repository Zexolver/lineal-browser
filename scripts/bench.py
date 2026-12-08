#!/usr/bin/env python3
"""Measure `lineal --dump` on URLs: wall time, per-run peak RSS, output size, text preview.

usage: scripts/bench.py [--bin PATH] [--profile NAME] [--preview N] [--width W] URL...

With --profile the run uses that profile (and its HTTP cache); set LINEAL_DATA to keep it out of
your real data folder. Without it every run is ephemeral, i.e. cold.
"""
import argparse, os, subprocess, tempfile, time

ap = argparse.ArgumentParser()
ap.add_argument("--bin", default="target/release/lineal")
ap.add_argument("--preview", type=int, default=0, help="print first N non-blank lines")
ap.add_argument("--width", default="120")
ap.add_argument("--flag", action="append", default=[], help="extra lineal flag, repeatable (e.g. --flag=--no-blocking)")
ap.add_argument("--profile", help="run inside this profile (enables the cache)")
ap.add_argument("--timeout", type=float, default=90)
ap.add_argument("urls", nargs="+")
a = ap.parse_args()

print(f"{'url':58} {'secs':>6} {'rss MB':>7} {'lines':>6} {'exit':>5}")
for url in a.urls:
    with tempfile.TemporaryFile("w+") as fo, tempfile.TemporaryFile("w+") as fe:
        t = time.monotonic()
        p = subprocess.Popen([a.bin, "--dump", "-w", a.width] + a.flag + (["-p", a.profile] if a.profile else []) + [url], stdout=fo, stderr=fe)
        code = "TO"
        while time.monotonic() - t < a.timeout:
            pid, status, ru = os.wait4(p.pid, os.WNOHANG)
            if pid:
                code = os.waitstatus_to_exitcode(status)
                break
            time.sleep(0.02)
        else:
            p.kill()
            _, _, ru = os.wait4(p.pid, 0)
        secs = time.monotonic() - t
        fo.seek(0); fe.seek(0)
        out, err = fo.read(), fe.read()
    print(f"{url[:58]:58} {secs:6.2f} {ru.ru_maxrss/1024:7.1f} {out.count(chr(10)):6} {code!s:>5}")
    if a.preview:
        for l in [l for l in out.splitlines() if l.strip()][: a.preview]:
            print("    | " + l)
        if err.strip():
            print("    ! " + err.strip().splitlines()[-1])
