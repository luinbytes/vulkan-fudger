#!/usr/bin/env python3
"""Checks a built vulkan-fudger executable as Steam's fossilize_replay runs it.

usage: python3 -I ci/check-release.py <vulkan-fudger executable>

Needs a C compiler (`cc`) for the stand-in fossilize_replay, which records the exact argv
it is started with (a script cannot see its own argv[0]).
"""
import os
import struct
import subprocess
import sys
import tempfile
import zlib

BIN = os.path.abspath(sys.argv[1])
STANDIN_C = rb"""
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
int main(int argc, char **argv) {
    for (int i = 1; i + 1 < argc; i++)
        if (!strcmp(argv[i], "--on-disk-pipeline-cache")) {
            /* Driver probe: a version-one pipeline cache header followed by driver data. */
            static const unsigned char h[32] = {32, 0, 0, 0, 1, 0, 0, 0, 0xde, 0x10, 0, 0, 4, 0x25, 0, 0,
                0x60, 0x89, 0xe5, 0xed, 0xcd, 0x19, 0x80, 0xf7, 0x6f, 0x9c, 0x57, 0xee, 0xaf, 0x41, 0x84, 0x9b};
            FILE *f = fopen(argv[i + 1], "wb");
            return !(f && fwrite(h, 1, 32, f) == 32 && fwrite("data", 1, 4, f) == 4 && !fclose(f));
        }
    FILE *f = fopen(getenv("VF_ARGV_OUT"), "wb");
    for (int i = 0; i < argc; i++)
        fwrite(argv[i], 1, strlen(argv[i]) + 1, f);
    return f == NULL || fclose(f) != 0;
}
"""
ME, OTHER = 0xFDFF79ED289FE4E7, 0x1234


def entry(tag, h, payload):
    stored = zlib.compress(payload)
    return b"%024x%016x" % (tag, h) + struct.pack("<4I", len(stored), 2, zlib.crc32(stored), len(payload)) + stored


def archive(*entries):
    return b"\x81FOSSILIZEDB\0\0\0\x06" + b"".join(entries)


def pipeline(h):
    return entry(6, h, b'{"version":6,"graphicsPipelines":{"%016x":{"basePipelineHandle":"0000000000000000"}}}' % h)


def link(n, app, h):
    return entry(8, n, b'{"version":6,"link":{"application":"%016x","tag":6,"hash":"%016x"}}' % (app, h))


failures = []


def check(name, ok, detail=""):
    print(f"{'ok  ' if ok else 'FAIL'} {name}{': ' + detail if detail and not ok else ''}")
    if not ok:
        failures.append(name)


with tempfile.TemporaryDirectory() as w:
    standin = os.path.join(w, "fossilize_replay")
    subprocess.run(["cc", "-O1", "-x", "c", "-o", standin, "-"], input=STANDIN_C, check=True)
    local, crowd = os.path.join(w, "local.foz"), os.path.join(w, "crowd.foz")
    with open(local, "wb") as f:
        f.write(archive(entry(0, ME, b"{}"), pipeline(1)))
    with open(crowd, "wb") as f:
        f.write(archive(entry(0, ME, b"{}"), entry(0, OTHER, b"{}"), pipeline(1), pipeline(2), pipeline(3),
                        link(1, ME, 1), link(2, OTHER, 1), link(3, ME, 2), link(4, OTHER, 2), link(5, OTHER, 3)))

    def run(name, args, argv0=b"/steam/fossilize_replay", **env):
        d = os.path.join(w, name)
        os.makedirs(os.path.join(d, "rc"))
        e = {k: v for k, v in os.environ.items() if not k.startswith(("FOSSILIZE", "VULKAN_FUDGER", "XDG_"))}
        e.update(HOME=os.path.join(d, "home"), XDG_CACHE_HOME=os.path.join(d, "cache"), VF_ARGV_OUT=os.path.join(d, "argv"),
                 FOSSILIZE_REPLAY_WRAPPER=BIN, FOSSILIZE_REPLAY_WRAPPER_ORIGINAL_APP=standin, **env)
        args = [a.replace(b"@", d.encode()) for a in args]
        p = subprocess.run([argv0, *args], executable=BIN, env=e, cwd=d, capture_output=True, timeout=120)
        try:
            got = open(e["VF_ARGV_OUT"], "rb").read().split(b"\0")[:-1]
        except FileNotFoundError:
            got = None
        return p, [argv0, *args], got

    def steam(*extra):
        return [local.encode(), crowd.encode(), b"--spirv-val", b"--num-threads", b"4", b"--replayer-cache", b"@/rc/replay_cache",
                b"--device-index", b"0", b"--timeout-seconds", b"10", b"--implicit-whitelist", b"0", *extra]

    home = os.path.join(w, "status-home")
    os.makedirs(home)
    e = {k: v for k, v in os.environ.items() if not k.startswith(("FOSSILIZE", "XDG_"))}
    p = subprocess.run([BIN, "status"], env={**e, "HOME": home}, capture_output=True, text=True)
    check("status", p.returncode == 0 and "hook configured: no" in p.stdout, p.stdout + p.stderr)

    odd = [b"", b"\xff\xfe non-UTF-8"]
    p, sent, got = run("pass-through", [*steam(), *odd])
    check("pass-through argv byte-identical", got == sent, f"{got!r} != {sent!r}")
    p, sent, got = run("disabled", [*steam(), *odd], argv0=b"/steam/fossilize_replay\xff", VULKAN_FUDGER_DISABLE="1")
    check("disabled argv byte-identical", got == sent, f"{got!r} != {sent!r}")

    # Whitelist: the local capture and --implicit-whitelist go, everything else stays byte for
    # byte (argv[0] and an empty option value included), and the whitelist is appended.
    p, sent, got = run("whitelist", steam(b"--on-disk-validation-whitelist", b""), argv0=b"/steam/fossilize_replay\xff")
    kept = [sent[0], *sent[2:12], b"--on-disk-validation-whitelist", b""]
    ok = got is not None and got[:-4] == kept and got[-4] == b"--on-disk-replay-whitelist" and got[-2:] == [
        b"--on-disk-replay-whitelist-mask", b"2c1"]
    check("whitelist argv keeps the original bytes", ok, f"{got!r}")

    p, sent, got = run("crowd-only", [crowd.encode(), b"--replayer-cache", b"@/rc/replay_cache", b"--device-index", b"0"])
    ok = got is not None and got[:-4] == sent and got[-4] == b"--on-disk-replay-whitelist" and got[-2:] == [
        b"--on-disk-replay-whitelist-mask", b"2c0"]
    check("crowd-only argv carries the whitelist with mask 2c0", ok, f"{got!r}")

sys.exit(1 if failures else 0)
