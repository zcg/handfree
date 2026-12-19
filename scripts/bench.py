#!/usr/bin/env python3
"""Startup/session benchmark for handfree, against a local scripted Chat Completions server.

Measures four CLI operations (the same shape as FreehandR's benchmark):
  1. `--version`
  2. a new session with `-p "Get ready."`
  3. resuming it with `-p "Read value.txt."` (the model asks for `cat value.txt`)
  4. `sessions export <id>`

No network, API key or model is needed: a loopback server scripts the model. Prints median / p95 wall time and
median peak RSS per operation. Run from any directory:

    python scripts/bench.py --bin target/release/handfree.exe --trials 7
"""
from __future__ import annotations

import argparse
import ctypes
import http.server
import json
import os
import pathlib
import shutil
import statistics
import subprocess
import tempfile
import threading
import time

READY = "Get ready."
READ = "Read value.txt."
ANSWER = "The value is 42."


def sse(chunks):
    body = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks) + "data: [DONE]\n\n"
    return body.encode()


def chunk(delta, finish=None):
    out = {"id": "bench", "object": "chat.completion.chunk", "created": 0, "model": "bench",
           "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    return out


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        n = int(self.headers.get("content-length", "0"))
        body = json.loads(self.rfile.read(n) or b"{}")
        messages = body.get("messages", [])
        last = messages[-1] if messages else {}
        tool = any(m.get("role") == "tool" for m in messages)
        if tool:
            data = sse([chunk({"role": "assistant", "content": ANSWER}), chunk({}, "stop")])
        elif READ in str(last.get("content", "")):
            call = {"index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "bash", "arguments": json.dumps({"command": "cat value.txt"})}}
            data = sse([chunk({"role": "assistant", "tool_calls": [call]}), chunk({}, "tool_calls")])
        else:
            data = sse([chunk({"role": "assistant", "content": "Ready."}), chunk({}, "stop")])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.send_response(404)
        self.end_headers()


class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [("cb", ctypes.c_ulong), ("PageFaultCount", ctypes.c_ulong),
                ("PeakWorkingSetSize", ctypes.c_size_t), ("WorkingSetSize", ctypes.c_size_t),
                ("QuotaPeakPagedPoolUsage", ctypes.c_size_t), ("QuotaPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t), ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                ("PagefileUsage", ctypes.c_size_t), ("PeakPagefileUsage", ctypes.c_size_t)]


def peak_rss_bytes(proc):
    """Current/peak working set of a running child (Windows) or VmHWM (Linux)."""
    if os.name == "nt":
        handle = getattr(proc, "_handle", None)
        owned = False
        if not handle:
            handle = ctypes.windll.kernel32.OpenProcess(0x0400 | 0x0010, False, proc.pid)
            owned = True
        if not handle:
            return None
        try:
            pmc = PROCESS_MEMORY_COUNTERS()
            pmc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS)
            if ctypes.windll.psapi.GetProcessMemoryInfo(int(handle), ctypes.byref(pmc), pmc.cb):
                return int(pmc.PeakWorkingSetSize)
        finally:
            if owned:
                ctypes.windll.kernel32.CloseHandle(handle)
        return None
    try:
        text = pathlib.Path(f"/proc/{proc.pid}/status").read_text()
        for line in text.splitlines():
            if line.startswith("VmHWM:"):
                return int(line.split()[1]) * 1024
    except OSError:
        pass
    return None


def run(cmd, cwd, env):
    started = time.perf_counter()
    proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    peak = 0
    while proc.poll() is None:
        value = peak_rss_bytes(proc)
        if value:
            peak = max(peak, value)
        time.sleep(0.001)
    out, err = proc.communicate()
    elapsed = time.perf_counter() - started
    value = peak_rss_bytes(proc)
    if value:
        peak = max(peak, value)
    return proc.returncode, out.decode("utf-8", "replace"), err.decode("utf-8", "replace"), elapsed, peak


def percentile(values, p):
    if not values:
        return float("nan")
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, int(round((p / 100.0) * (len(ordered) - 1)))))
    return ordered[index]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--bin", default="target/release/handfree.exe", help="handfree binary to measure")
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--json", action="store_true", help="print raw JSON instead of a table")
    args = parser.parse_args()
    binary = str(pathlib.Path(args.bin).resolve())
    if not pathlib.Path(binary).exists():
        raise SystemExit(f"binary not found: {binary}")

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}/v1"

    cases = ["version", "new session", "resume + bash", "export"]
    samples = {name: {"ms": [], "rss": []} for name in cases}
    for trial in range(args.warmup + args.trials):
        scratch = pathlib.Path(tempfile.mkdtemp(prefix="handfree-bench-"))
        home = scratch / "home"
        work = scratch / "work"
        home.mkdir()
        work.mkdir()
        (work / "value.txt").write_text("42\n", encoding="utf-8")
        env = dict(os.environ, FREEHAND_HOME=str(home), BENCH_API_KEY="bench")
        model_args = [binary, "--provider", "openai-chat", "--api-base", base,
                      "--model", "bench-model", "--api-key-env", "BENCH_API_KEY"]
        try:
            steps = []
            rc, out, err, secs, rss = run([binary, "--version"], work, env)
            assert rc == 0, f"version failed: {err}"
            steps.append(("version", secs, rss))
            rc, out, err, secs, rss = run(model_args + ["-p", READY], work, env)
            assert rc == 0 and "Ready." in out, f"new session failed ({rc}): {out} {err}"
            sessions = sorted((home / "sessions").iterdir(), key=lambda p: p.stat().st_mtime)
            assert sessions, "no session was created"
            sid = sessions[-1].name
            steps.append(("new session", secs, rss))
            rc, out, err, secs, rss = run(model_args + ["--resume", sid, "-p", READ], work, env)
            assert rc == 0 and ANSWER in out, f"resume failed ({rc}): {out} {err}"
            steps.append(("resume + bash", secs, rss))
            rc, out, err, secs, rss = run([binary, "sessions", "export", sid], work, env)
            assert rc == 0 and READY in out, f"export failed ({rc}): {out} {err}"
            steps.append(("export", secs, rss))
            if trial >= args.warmup:
                for name, secs, rss in steps:
                    samples[name]["ms"].append(secs * 1000.0)
                    if rss:
                        samples[name]["rss"].append(rss)
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
    server.shutdown()

    rows = []
    for name in cases:
        ms = samples[name]["ms"]
        rss = samples[name]["rss"]
        rows.append({
            "command": name,
            "median_ms": round(statistics.median(ms), 2),
            "p95_ms": round(percentile(ms, 95), 2),
            "peak_rss_mib": round(statistics.median(rss) / (1024 * 1024), 2) if rss else None,
            "trials": len(ms),
        })
    if args.json:
        print(json.dumps({"binary": binary, "rows": rows}, indent=2))
    else:
        print(f"binary: {binary} · trials: {args.trials} (warmup {args.warmup})")
        print(f"{'command':<16} {'median':>10} {'p95':>10} {'peak RSS':>12}")
        for row in rows:
            rss = f"{row['peak_rss_mib']:.2f} MiB" if row["peak_rss_mib"] is not None else "n/a"
            print(f"{row['command']:<16} {row['median_ms']:>8.2f} ms {row['p95_ms']:>8.2f} ms {rss:>12}")


if __name__ == "__main__":
    main()
