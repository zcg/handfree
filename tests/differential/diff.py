#!/usr/bin/env python3
"""Differential test: run FreeHand (Python) and tokencode (Rust) on the same scripted model API and compare what each
sent, kept and reported.

Each scenario starts two fresh fake servers with the same script (FreeHand's own fakes from its tests/ directory),
runs one implementation against each, and compares, after taking out what differs by nature (temporary paths, the
session ID, timings): every request body, the transcript.json each wrote, meta.json's counters, the journal's events,
the exit code, stdout, and the `--json` events. It also opens tokencode's call trace with FreeHand's own reader and checks
that every request rebuilds to its recorded hash, and continues sessions across the two implementations.

    python3 tests/differential/diff.py --freehand ~/FreeHand --python ~/FreeHand/.venv/bin/python \
        --tokencode target/debug/tokencode [SCENARIO ...]

The Python interpreter must have FreeHand's dependencies (anthropic, rich, prompt_toolkit) and FreeHand installed so
that `<python> -m freehand` works.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ARGS = argparse.Namespace()
SCENARIOS: dict[str, object] = {}
KEY_ENV = "TOKENCODE_DIFF_KEY"


def scenario(fn):
    SCENARIOS[fn.__name__] = fn
    return fn


# ---- fake APIs -------------------------------------------------------------------------------------------------- #
class Scripted:
    """A Responses API whose script entries are output lists (as FreeHand's FakeResponses), or tuples:
    ("error", status, payload[, headers]), ("status", output, status, extra) for a non-"completed" response,
    ("raw", text, content_type) for a body as given, ("cut", output) for a stream that stops before
    response.completed, ("failed", code) for a response.failed event."""

    def __init__(self, script):
        import fakes
        self.script = list(script)
        self.requests: list[dict] = []
        self.headers: list[dict] = []
        srv = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)))
                srv.requests.append(body)
                srv.headers.append({k.lower(): v for k, v in self.headers.items()})
                k = len(srv.requests) - 1
                entry = srv.script[k] if k < len(srv.script) else [fakes.say("script exhausted")]
                if callable(entry):
                    entry = entry(body)
                if isinstance(entry, tuple) and entry[0] == "error":
                    fakes.send_json(self, entry[1], entry[2], entry[3] if len(entry) > 3 else None)
                    return
                if isinstance(entry, tuple) and entry[0] == "raw":
                    data = entry[1].encode()
                    self.send_response(200)
                    self.send_header("Content-Type", entry[2])
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                if isinstance(entry, tuple) and entry[0] == "hang":
                    import time
                    time.sleep(entry[1])
                    return
                if isinstance(entry, tuple) and entry[0] == "summary":
                    _, thought, entry = entry
                    summary = [{"type": "response.reasoning_summary_part.added"},
                               {"type": "response.reasoning_summary_text.delta", "delta": thought[:3]},
                               {"type": "response.reasoning_summary_text.delta", "delta": thought[3:]},
                               {"type": "response.reasoning_summary_part.done"}]
                    resp = {"id": f"resp{k}", "status": "completed", "model": "fake",
                            "output": [{"type": "reasoning", "id": f"rs{k}", "summary": [], "encrypted_content": "e"},
                                       *entry], "usage": {"input_tokens": 10, "output_tokens": 5}}
                    events = list(fakes.stream_events(resp))
                    fakes.send_sse(self, events[:1] + summary + events[1:])
                    return
                if isinstance(entry, tuple) and entry[0] == "failed":
                    fakes.send_sse(self, [{"type": "response.created", "response": {"id": "r", "output": []}},
                                          {"type": "response.failed", "response": {"error": {"code": entry[1],
                                                                                              "message": "bad"}}}])
                    return
                status, extra, cut = "completed", {}, False
                if isinstance(entry, tuple) and entry[0] == "status":
                    _, entry, status, extra = entry
                elif isinstance(entry, tuple) and entry[0] == "cut":
                    entry, cut = entry[1], True
                output = [{"type": "reasoning", "id": f"rs{k}", "summary": [], "encrypted_content": f"enc{k}"}] + list(entry)
                resp = {"id": f"resp{k}", "status": status, "model": "fake", "output": output,
                        "usage": {"input_tokens": 1000 + k, "input_tokens_details": {"cached_tokens": 900},
                                  "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 20}}, **extra}
                events = list(fakes.stream_events(resp))
                if status == "incomplete":
                    events[-1]["type"] = "response.incomplete"
                if cut:
                    events = events[:-1]
                if body.get("stream"):
                    fakes.send_sse(self, events)
                else:
                    fakes.send_json(self, 200, resp)

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        threading.Thread(target=self.httpd.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def server(kind: str, script):
    import fake_providers
    if kind == "responses":
        return Scripted(script)
    srv = fake_providers.FakeAnthropic(script) if kind == "anthropic" else fake_providers.FakeChat(script)
    return srv


def call(name, k, **args):
    import fakes
    return fakes.call(name, k, **args)


def say(text):
    import fakes
    return fakes.say(text)


# ---- running one side -------------------------------------------------------------------------------------------- #
class Run:
    def __init__(self, side: str, root: Path, srv, proc: subprocess.CompletedProcess, session: Path | None):
        self.side, self.root, self.srv, self.proc, self.session = side, root, srv, proc, session

    def transcript(self):
        return json.loads((self.session / "transcript.json").read_text())["items"]

    def meta(self):
        return json.loads((self.session / ".state" / "meta.json").read_text())

    def journal(self):
        path = self.session / "log" / "journal.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def side_env(root: Path) -> dict:
    env = {k: v for k, v in os.environ.items() if not k.startswith(("FREEHAND_", "OPENAI_", "ANTHROPIC_"))}
    env.update({"HOME": str(root / "home"), "FREEHAND_HOME": str(root / "fh"), KEY_ENV: "sk-test",
                "LANG": "C.UTF-8", "TZ": "UTC", "SHELL": "/bin/bash"})
    return env


PROMPT = None


def container(side: str, root: Path, kind: str, script, config: dict, task: str = "Create hello.txt containing hello.\n",
              setup=None, timeout: float = 120, interrupt_when_ready=None) -> Run:
    """A session laid out as FreeHand's container mode has it, run by `python agent.py` or `tokencode runtime`."""
    h, work = root / "session", root / "work"
    work.mkdir(parents=True, exist_ok=True)
    h.mkdir(parents=True)
    shutil.copyfile(Path(ARGS.freehand) / "src/freehand/prompt.md", h / "prompt.md")
    (h / "task.md").write_text(task)
    srv = server(kind, script)
    provider = {"responses": "openai-responses", "anthropic": "anthropic", "chat": "openai-chat"}[kind]
    cfg = {"api_base": srv.url, "model": "fake", "workdir": str(work), "bash_timeout_s": 20, "provider": provider,
           "api_key_env": KEY_ENV, "auth": "api_key", **config}
    (h / "config.json").write_text(json.dumps(cfg))
    if setup:
        setup(h, work)
    env = {**side_env(root), "FREEHAND_SESSION": str(h)}
    cmd = ([ARGS.python, str(Path(ARGS.freehand) / "src/freehand/runtime/agent.py")] if side == "py"
           else [ARGS.tokencode, "runtime"])
    try:
        if interrupt_when_ready:
            proc = interrupt_when(cmd, env, work, lambda: interrupt_when_ready(root), timeout)
        else:
            proc = subprocess.run(cmd, env=env, cwd=work, capture_output=True, text=True, timeout=timeout)
    finally:
        srv.close()
    return Run(side, root, srv, proc, h)


def interrupt_when(cmd, env, cwd, ready, timeout):
    """Runs cmd and sends it Ctrl-C (SIGINT, to the process alone) once `ready()` holds."""
    import signal
    import time
    p = subprocess.Popen(cmd, env=env, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                         stdin=subprocess.DEVNULL)
    deadline = time.time() + timeout
    while not ready() and time.time() < deadline and p.poll() is None:
        time.sleep(0.05)
    time.sleep(0.3)
    p.send_signal(signal.SIGINT)
    out, err = p.communicate(timeout=timeout)
    return subprocess.CompletedProcess(cmd, p.returncode, out, err)


def cli(side: str, root: Path, args: list[str], srv=None, cwd: Path | None = None, stdin: str | None = None,
        timeout: float = 120, interrupt_when_ready=None) -> Run:
    """`freehand ARGS` or `tokencode ARGS` with $FREEHAND_HOME under root."""
    cwd = cwd or root / "work"
    cwd.mkdir(parents=True, exist_ok=True)
    cmd = ([ARGS.python, "-m", "freehand"] if side == "py" else [ARGS.tokencode]) + args
    if interrupt_when_ready:
        proc = interrupt_when(cmd, side_env(root), cwd, lambda: interrupt_when_ready(root), timeout)
    else:
        proc = subprocess.run(cmd, env=side_env(root), cwd=cwd, capture_output=True, text=True, timeout=timeout,
                              input=stdin)
    sessions = sorted((root / "fh" / "sessions").glob("*"), key=lambda p: p.stat().st_mtime) \
        if (root / "fh" / "sessions").is_dir() else []
    return Run(side, root, srv, proc, sessions[-1] if sessions else None)


# ---- normalizing --------------------------------------------------------------------------------------------------- #
def own_name(text: str) -> str:
    """FreeHand's sign-in hints name `freehand login`; tokencode, which has the same command, names its own."""
    return text.replace("freehand login", "tokencode login").replace("sets Freehand up", "sets tokencode up")


def normalize(value, run: Run):
    """Takes out what differs between two runs by nature."""
    text = own_name(json.dumps(value))
    root = str(run.root)
    text = text.replace(json.dumps(root)[1:-1], "<ROOT>")
    if run.session is not None:
        text = text.replace(run.session.name, "<SID>")
    text = re.sub(r"\\u2026\[\d+ bytes omitted", r"…[N bytes omitted", text)
    text = re.sub(r"\[exit (-?\d+), \d+\.\d+s\]", r"[exit \1, <s>]", text)
    text = re.sub(r"\| \d+\.\d+ min elapsed", "| <min> min elapsed", text)
    text = re.sub(r"date: \d{4}-\d{2}-\d{2}", "date: <date>", text)
    text = re.sub(r"http://127\.0\.0\.1:\d+", "<URL>", text)
    data = json.loads(text)
    return scrub(data)


VOLATILE = {"ts", "latency_s", "duration_s", "t0", "elapsed_s", "session_id", "prompt_cache_key", "transcript_sha",
            "src_hash", "version", "model_latency_s", "retry_at", "request", "wait_s", "throttle_wait_s", "archive"}


def scrub(v):
    if isinstance(v, dict):
        return {k: ("<v>" if k in VOLATILE else scrub(x)) for k, x in v.items()}
    if isinstance(v, list):
        return [scrub(x) for x in v]
    return v


class Mismatch(AssertionError):
    pass


def same(label: str, py, tokencode, ordered: bool = True):
    a = json.dumps(py, indent=1, sort_keys=not ordered, ensure_ascii=False)
    b = json.dumps(tokencode, indent=1, sort_keys=not ordered, ensure_ascii=False)
    if a != b:
        import difflib
        diff = "\n".join(list(difflib.unified_diff(a.splitlines(), b.splitlines(), "freehand", "tokencode", lineterm=""))[:80])
        raise Mismatch(f"{label} differs:\n{diff}")


META_KEYS = ("turn", "status", "finish_summary", "model_calls", "input_tokens", "cached_tokens", "cache_write_tokens",
             "output_tokens", "reasoning_tokens", "cost_usd", "cost_known", "last_context_tokens", "tool_calls",
             "bash_calls", "transcript_edits", "crashes", "throttle_waits", "auth", "transcript_edit_pending")


def journal_view(run: Run):
    out = []
    for rec in run.journal():
        rec = {k: v for k, v in rec.items() if k not in ("ts", "latency_s", "duration_s", "request")}
        out.append(rec)
    return normalize(out, run)


def compare(py: Run, tokencode: Run, *, ordered_requests: bool = True, stdout: bool = True, journal: bool = True):
    if py.proc.returncode != tokencode.proc.returncode:
        raise Mismatch(f"exit code: freehand {py.proc.returncode}, tokencode {tokencode.proc.returncode}\n"
                       f"freehand stderr:\n{py.proc.stderr[-2000:]}\nmini stderr:\n{tokencode.proc.stderr[-2000:]}")
    if stdout:
        same("stdout", normalize(py.proc.stdout, py), normalize(tokencode.proc.stdout, tokencode))
    if py.srv is not None:
        same("requests", [normalize(b, py) for b in py.srv.requests], [normalize(b, tokencode) for b in tokencode.srv.requests],
             ordered=ordered_requests)
    if py.session is not None and (py.session / "transcript.json").exists() or (
            tokencode.session is not None and (tokencode.session / "transcript.json").exists()):
        same("transcript.json", normalize(py.transcript(), py), normalize(tokencode.transcript(), tokencode))
        pm, mm = py.meta(), tokencode.meta()
        same("meta.json", normalize({k: pm.get(k) for k in META_KEYS}, py), normalize({k: mm.get(k) for k in META_KEYS}, tokencode))
        if journal:
            same("journal.jsonl", journal_view(py), journal_view(tokencode))
        check_trace(tokencode)


def check_trace(run: Run):
    """FreeHand's own reader rebuilds every request tokencode recorded, to the hash tokencode recorded."""
    sys.path.insert(0, str(Path(ARGS.freehand) / "src"))
    from freehand.runtime import calltrace
    d = calltrace.trace_dir(run.session)
    reader = calltrace.Reader(d)
    for n in reader.requests:
        if not reader.check(n):
            raise Mismatch(f"trace request {n} of {d} does not rebuild to its hash")


TEMPS: list[Path] = []


def scratch(prefix: str) -> Path:
    """A temporary directory that lives until the scenario ends."""
    tmp = Path(tempfile.mkdtemp(prefix=prefix))
    TEMPS.append(tmp)
    return tmp


def both(fn, *args, **kwargs):
    tmp = scratch("tokencode-diff-")
    # Directory names of one length: the prompt names the transcript's path, and its size counts in estimates.
    return fn("py", tmp / "py", *args, **kwargs), fn("tokencode", tmp / "rs", *args, **kwargs)


def both_container(kind, script, config=None, **kw):
    py, tokencode = both(container, kind, script, config or {}, **kw)
    return py, tokencode


# ---- scenarios: the loop ------------------------------------------------------------------------------------------ #
@scenario
def bash_then_reply():
    py, tokencode = both_container("responses", [[call("bash", 1, command="echo hello > hello.txt && cat hello.txt",
                                                    description="Write hello")], [say("Done.")]])
    compare(py, tokencode)
    assert "hello" in json.dumps(tokencode.transcript())


@scenario
def tool_argument_problems():
    bad_json = {"type": "function_call", "id": "fc_x", "call_id": "call_x", "name": "bash", "arguments": "{\"command\": "}
    py, tokencode = both_container("responses", [[
        call("bash", 1, description="no command"), bad_json, call("frob", 2, x=1),
        call("bash", 3, command="true", timeout_s="soon"), call("bash", 4, command="true", timeout_s=0),
        call("bash", 5, command="printf 'a\\nb'", timeout_s="3"),
    ], [say("ok")]])
    compare(py, tokencode)


@scenario
def three_empty_replies_fail():
    compare(*both_container("responses", [[say(" \n")], [], [say("")]]))


@scenario
def empty_reply_after_a_tool_is_retried():
    compare(*both_container("responses", [[call("bash", 1, command="echo x")], [], [say("Finished.")]]))


@scenario
def cut_off_reply_gets_another_call():
    compare(*both_container("responses", [("status", [say("partial")], "incomplete",
                                             {"incomplete_details": {"reason": "max_output_tokens"}}),
                                            [say("whole")]]))


@scenario
def refusal_stops_the_run():
    refusal = {"type": "message", "id": "m", "role": "assistant", "content": [{"type": "refusal", "refusal": "no"}]}
    compare(*both_container("responses", [[refusal]]))


@scenario
def max_turns_and_status_line():
    compare(*both_container("responses", [[call("bash", 1, command="echo 1")]] * 3,
                            {"max_turns": 2, "context_window": 400000, "pricing_per_token":
                             {"input": 1e-5, "cached_input": 1e-6, "output": 5e-5}}))


@scenario
def max_cost_stops_the_run():
    compare(*both_container("responses", [[call("bash", 1, command="echo 1")]] * 3,
                            {"max_cost_usd": 0.0001, "model": "gpt-6-astra"}))


@scenario
def status_line_off_and_unknown_cost():
    compare(*both_container("responses", [[call("bash", 1, command="echo 1")], [say("ok")]], {"status_line": False}))


@scenario
def bash_timeout_kills_the_group():
    compare(*both_container("responses", [[call("bash", 1, command="sleep 30 & sleep 30", timeout_s=1)], [say("ok")]]))


@scenario
def long_output_is_truncated_in_the_middle():
    compare(*both_container("responses", [[call("bash", 1, command="seq 1 5000")], [say("ok")]],
                            {"tool_output_max_chars": 300}))


@scenario
def shell_environment_policy():
    compare(*both_container("responses", [[call("bash", 1, command="env | grep -c TOKENCODE_DIFF_KEY; echo $SET_ME")],
                                          [say("ok")]],
                            {"shell_environment_policy": {"ignore_default_excludes": False, "set": {"SET_ME": "yes"}}}))


@scenario
def model_edits_its_transcript_mid_turn():
    edit = ("python3 - <<'EOF'\nimport json, os\np = os.environ['FREEHAND_SESSION'] + '/transcript.json'\n"
            "d = json.load(open(p))\nd['items'] = d['items'][:1]\njson.dump(d, open(p, 'w'))\nEOF")
    compare(*both_container("responses", [[call("bash", 1, command=edit)], [say("ok")]]))


@scenario
def broken_transcript_edit_keeps_the_previous_context():
    edit = "echo 'not json' > \"$FREEHAND_SESSION/transcript.json\""
    compare(*both_container("responses", [[call("bash", 1, command=edit)], [say("ok")]]))


@scenario
def rejected_edit_restores_the_last_accepted_transcript():
    edit = ("python3 - <<'EOF'\nimport json, os\np = os.environ['FREEHAND_SESSION'] + '/transcript.json'\n"
            "d = json.load(open(p))\nd['items'].append({'type': 'bogus'})\njson.dump(d, open(p, 'w'))\nEOF")
    compare(*both_container("responses", [[call("bash", 1, command=edit)],
                                          ("error", 400, {"error": {"message": "Invalid input item type 'bogus'"}}),
                                          [say("ok")]]))


@scenario
def unpaired_call_is_repaired_on_resume():
    def setup(h, work):
        items = [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
                 {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\": \"ls\"}"}]
        (h / "transcript.json").write_text(json.dumps({"items": items}))
        (h / ".state").mkdir()
        (h / ".state" / "meta.json").write_text(json.dumps({"turn": 3, "status": "running"}))
    compare(*both_container("responses", [[say("resumed")]], setup=setup))


@scenario
def unpaired_rejection_repairs_and_retries():
    edit = ("python3 - <<'EOF'\nimport json, os\np = os.environ['FREEHAND_SESSION'] + '/transcript.json'\n"
            "d = json.load(open(p))\nd['items'].append({'type': 'function_call', 'call_id': 'lost', 'name': 'bash', "
            "'arguments': '{}'})\njson.dump(d, open(p, 'w'))\nEOF")
    # The edit is pending, so the 400 restores the last good transcript first; a second 400 then repairs nothing.
    compare(*both_container("responses", [[call("bash", 1, command=edit)],
                                          ("error", 400, {"error": {"message": "No tool output found for function call lost."}}),
                                          [say("ok")]]))


@scenario
def rejected_image_is_stripped():
    png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="

    def setup(h, work):
        items = [{"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "look"},
            {"type": "input_image", "image_url": f"data:image/png;base64,{png}", "detail": "auto"}]}]
        (h / "transcript.json").write_text(json.dumps({"items": items}))
        (h / ".state").mkdir()
        (h / ".state" / "meta.json").write_text(json.dumps({"turn": 0}))
    compare(*both_container("responses", [("error", 400, {"error": {"message": "Invalid image data"}}), [say("ok")]],
                            setup=setup))


@scenario
def rejected_reasoning_is_stripped():
    compare(*both_container("responses", [[call("bash", 1, command="echo 1")],
                                          ("error", 400, {"error": {"message": "encrypted content could not be verified"}}),
                                          [say("ok")]]))


@scenario
def rejected_effort_ends_the_turn():
    compare(*both_container("responses", [("error", 400, {"error": {"message": "Unsupported value: 'reasoning_effort'"}})]))


@scenario
def context_overflow_ends_as_context_full():
    compare(*both_container("responses", [("error", 400, {"error": {"code": "context_length_exceeded",
                                                                    "message": "too long"}})],
                            {"context_window": 1000}))


@scenario
def http_errors_in_words():
    compare(*both_container("responses", [("error", 401, {"error": {"message": "Incorrect API key provided"}})]))
    compare(*both_container("responses", [("error", 404, {"error": {"message": "no such model"}})]))
    compare(*both_container("responses", [("error", 429, {"error": {"code": "insufficient_quota", "message": "quota"}})]))


@scenario
def server_errors_use_the_request_retries():
    compare(*both_container("responses", [("error", 503, {"error": {"message": "busy"}})] * 2 + [[say("ok")]]))


@scenario
def rate_limit_with_advice_is_waited_out():
    compare(*both_container("responses", [("error", 429, {"error": {"code": "rate_limit_exceeded", "message": "slow"}},
                                           {"Retry-After": "0.3"}), [say("ok")]]))


@scenario
def interrupted_streams_reconnect():
    compare(*both_container("responses", [("cut", [say("half")]), ("cut", []), [say("whole")]]))


@scenario
def failed_streams_retry_then_stop():
    compare(*both_container("responses", [("failed", "server_error"), [say("ok")]]))
    compare(*both_container("responses", [("failed", "insufficient_quota")]))


@scenario
def unfinished_json_reply_is_retried():
    compare(*both_container("responses", [("raw", json.dumps({"status": "in_progress", "output": []}),
                                           "application/json"), [say("ok")]], {"stream": False}))


@scenario
def unreadable_reply_is_retried_once():
    compare(*both_container("responses", [("raw", "{not json", "application/json")] * 2, {"stream": False}))


@scenario
def nothing_listening_locally():
    import socket
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    compare(*both_container("responses", [], {"api_base": f"http://127.0.0.1:{port}/v1"}), stdout=False)


@scenario
def reasoning_summaries_are_journaled_and_streamed():
    compare(*both_container("responses", [("summary", "Thinking it over.", [call("bash", 1, command="echo a")]),
                                          ("summary", "Done now.", [say("ok")])], {"reasoning_summary": "auto"}))
    py, tokencode = cli_pair([("summary", "Considering.", [say("The answer.")])], ["-p", "q", "--json"])
    events = lambda run: [scrub(normalize(json.loads(line), run)) for line in run.proc.stdout.splitlines()]
    same("--json events", events(py), events(tokencode))


@scenario
def unreachable_service_with_a_wait_cap():
    import socket
    probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        probe.connect(("192.0.2.1", 9))
        ip = probe.getsockname()[0]
    finally:
        probe.close()
    if ip.startswith("127."):
        print("  skipped: no address besides loopback")
        return
    s = socket.socket()
    s.bind((ip, 0))
    port = s.getsockname()[1]
    s.close()
    compare(*both_container("responses", [], {"api_base": f"http://{ip}:{port}/v1", "retry_budget_s": 2}))
    compare(*both_container("responses", [], {"api_base": f"http://{ip}:{port}/v1", "unbounded_connection_retries": False,
                                              "request_max_retries": 0, "stream_max_retries": 1}))


@scenario
def progress_updates_remind_after_silence():
    script = [[call("bash", 1, command="echo 1")]] * 6 + [[say("done")]]
    compare(*both_container("responses", script, {"progress_updates": True}))


@scenario
def compaction_summarizes_old_context():
    big = "x" * 3000
    script = [[call("bash", 1, command=f"echo {big}")], [call("bash", 2, command=f"echo {big}")],
              [call("bash", 3, command="echo 3")], [say("## Goal\nsummary")], [say("done")]]
    compare(*both_container("responses", script, {"compaction": {"enabled": True, "threshold_tokens": 2000,
                                                                  "keep_recent_tokens": 100}}))


@scenario
def compaction_after_an_overflow():
    big = "y" * 2000
    script = [[call("bash", 1, command=f"echo {big}")], [call("bash", 2, command="echo 2")],
              ("error", 400, {"error": {"message": "prompt is too long: 9999 tokens"}}),
              [say("summary of the work")], [say("done")]]
    compare(*both_container("responses", script, {"compaction": {"enabled": True, "keep_recent_tokens": 10}}))


@scenario
def non_streaming_responses():
    compare(*both_container("responses", [[call("bash", 1, command="echo a")], [say("ok")]],
                            {"stream": False, "reasoning_summary": "auto", "max_output_tokens": 999,
                             "parallel_tool_calls": False, "prompt_cache_key": False,
                             "accounts": {"gw-": "team"}, "model": "gw-gpt-6-astra"}))


def bash_started(root: Path) -> bool:
    return any(root.rglob("log/outputs/t001_c1.txt"))


@scenario
def ctrl_c_in_container_mode_is_a_crash():
    compare(*both_container("responses", [[call("bash", 1, command="sleep 30")]],
                            interrupt_when_ready=bash_started), journal=False)


@scenario
def hooks_block_and_observe_commands():
    def settings_with_hooks(root, work):
        log = root / "hook.log"
        (root / "fh" / "config.json").write_text(json.dumps({"hooks": {
            "pre_bash": [{"command": f"cat >> {log}; grep -q forbidden {log} && {{ echo 'not that' >&2; exit 3; }}; true",
                          "timeout_s": 5}],
            "post_bash": [f"cat >> {log}"]}}))
    py, tokencode = cli_pair([[call("bash", 1, command="echo allowed")], [call("bash", 2, command="echo forbidden")],
                         [say("ok")]], ["-p", "go"], cwd_setup=settings_with_hooks)
    compare(py, tokencode)
    events = lambda run: [scrub(normalize(json.loads(line), run)) for line in (run.root / "hook.log").read_text().splitlines()]
    # Deliberate difference: FreeHand's headless run tells hooks the runtime's default workdir (/app), read before
    # the session's config.json is loaded; tokencode tells them the session's own working directory.
    fixed = [{**e, "cwd": "<ROOT>/work"} if e.get("cwd") == "/app" else e for e in events(py)]
    same("hook events", fixed, events(tokencode))


@scenario
def session_lock_refuses_a_second_writer():
    import fcntl

    def run(side, root):
        def setup(h, work):
            (h / ".state").mkdir()
            lock = open(h / ".state" / "session.lock", "a+")
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            setup.lock = lock
        return container(side, root, "responses", [[say("never")]], {}, setup=setup)
    py, tokencode = both(run)
    assert py.proc.returncode == tokencode.proc.returncode == 1, (py.proc.returncode, tokencode.proc.returncode)
    assert not py.srv.requests and not tokencode.srv.requests
    assert "already running" in (py.root / "session/log/harness.log").read_text()
    assert "already running" in (tokencode.root / "session/log/harness.log").read_text()


# ---- scenarios: Anthropic and Chat Completions -------------------------------------------------------------------- #
def claude(cfg=None):
    return {"model": "claude-opus-5-5", **(cfg or {})}


@scenario
def anthropic_tool_and_thinking():
    import fake_providers as fp
    script = [[fp.thinking("Plan.", "sig1"), fp.text("Running."), fp.tool_use("bash", 1, command="echo hi")],
              [fp.thinking("Done.", "sig2"), fp.text("All done.")]]
    compare(*both_container("anthropic", script, claude({"reasoning_summary": "auto"})), ordered_requests=False)


@scenario
def anthropic_old_model_and_notes():
    import fake_providers as fp
    script = [[fp.tool_use("bash", 1, command="echo hi")], [fp.text("ok")]]
    compare(*both_container("anthropic", script, {"model": "claude-sonnet-4-5", "parallel_tool_calls": False}),
            ordered_requests=False)


@scenario
def anthropic_cut_stream_is_retried():
    import fake_providers as fp
    script = [("cut", [fp.thinking("I'm thinking", "")]), [fp.text("Done.")]]
    compare(*both_container("anthropic", script, claude()), ordered_requests=False)


@scenario
def anthropic_max_tokens_call_is_not_run():
    import fake_providers as fp
    script = [([fp.tool_use("bash", 1, command="echo hi")], "max_tokens"), [fp.text("ok")]]
    compare(*both_container("anthropic", script, claude()), ordered_requests=False)


@scenario
def anthropic_refusal():
    import fake_providers as fp
    script = [([fp.text("partial")], "refusal", {"type": "refusal", "category": "cyber"})]
    compare(*both_container("anthropic", script, claude()), ordered_requests=False)


@scenario
def anthropic_errors():
    compare(*both_container("anthropic", [("error", 529, {"type": "error", "error": {"type": "overloaded_error",
                                                                                     "message": "Overloaded"}}),
                                          [{"type": "text", "text": "ok"}]], claude()), ordered_requests=False)
    compare(*both_container("anthropic", [("error", 400, {"type": "error", "error": {
        "type": "invalid_request_error", "message": "messages.1.content.0: Invalid `signature` in `thinking` block"}}),
        [{"type": "text", "text": "ok"}]], claude()), ordered_requests=False)


@scenario
def anthropic_without_a_key():
    compare(*both_container("anthropic", [], claude({"api_key_env": "TOKENCODE_DIFF_NO_SUCH_KEY"})), ordered_requests=False)


@scenario
def chat_tool_calls_and_reasoning():
    script = [{"content": "Let me look.", "reasoning": "think", "tool_calls": [("bash", {"command": "echo a"}),
                                                                               ("bash", {"command": "echo b"})]},
              {"content": "Done."}]
    compare(*both_container("chat", script))


@scenario
def chat_interleaved_reasoning_models():
    script = [{"reasoning": "r1", "tool_calls": [("bash", {"command": "echo a"})]}, {"content": "Done."}]
    compare(*both_container("chat", script, {"model": "deepseek-v4-pro", "reasoning_effort": "high"}))
    compare(*both_container("chat", script, {"model": "kimi-k2.6", "reasoning_effort": "off", "max_output_tokens": 50}))


@scenario
def chat_json_reply_and_stream_options_fallback():
    compare(*both_container("chat", [("json", {"content": "plain"})]))
    reject = ("error", 400, {"error": {"message": "Unrecognized request argument: stream_options"}})
    compare(*both_container("chat", [reject, {"content": "ok"}]))


@scenario
def chat_mistral_and_request_extra():
    script = [{"tool_calls": [("bash", {"command": "echo a"})]}, {"content": "Done."}]
    compare(*both_container("chat", script, {"model": "mistral-large-4", "request_extra": {"temperature": 0.2}}))


# ---- scenarios: the command line ---------------------------------------------------------------------------------- #
def cli_pair(script, args, kind="responses", settings=None, cwd_setup=None, stdin=None, interrupt_when_ready=None):
    def run(side, root):
        srv = server(kind, script)
        try:
            (root / "fh").mkdir(parents=True)
            (root / "fh" / "config.json").write_text(json.dumps(settings or {}))
            work = root / "work"
            work.mkdir(parents=True)
            if cwd_setup:
                cwd_setup(root, work)
            provider = {"responses": "openai-responses", "anthropic": "anthropic", "chat": "openai-chat"}[kind]
            full = [a.replace("{url}", srv.url) for a in args] + [
                "--provider", provider, "--api-base", srv.url, "--model", "fake", "--api-key-env", KEY_ENV]
            return cli(side, root, full, srv=srv, stdin=stdin, interrupt_when_ready=interrupt_when_ready)
        finally:
            srv.close()
    return both(run)


@scenario
def print_mode_new_session():
    py, tokencode = cli_pair([[call("bash", 1, command="echo hi")], [say("The answer.")]], ["-p", "do it"])
    compare(py, tokencode)
    for run in (py, tokencode):
        cfg = json.loads((run.session / "config.json").read_text())
        info = json.loads((run.session / "session.json").read_text())
        assert cfg["project_instructions"] is False and info["interactive"] is False, run.side
    same("config.json", normalize(json.loads((py.session / "config.json").read_text()), py),
         normalize(json.loads((tokencode.session / "config.json").read_text()), tokencode))


@scenario
def print_mode_json_events():
    py, tokencode = cli_pair([[call("bash", 1, command="echo hi")], [say("The answer.")]], ["-p", "do it", "--json"])
    events = lambda run: [scrub(normalize(json.loads(line), run)) for line in run.proc.stdout.splitlines()]
    same("--json events", events(py), events(tokencode))
    compare(py, tokencode, stdout=False)


@scenario
def print_mode_json_retries_and_edits():
    edit = ("python3 - <<'EOF'\nimport json, os\np = os.environ['FREEHAND_SESSION'] + '/transcript.json'\n"
            "d = json.load(open(p))\nd['items'] = d['items'][:1]\njson.dump(d, open(p, 'w'))\nEOF")
    script = [("error", 503, {"error": {"message": "busy"}}), [call("bash", 1, command=edit)], [], [say("ok")]]
    py, tokencode = cli_pair(script, ["-p", "go", "--json"])
    events = lambda run: [scrub(normalize(json.loads(line), run)) for line in run.proc.stdout.splitlines()]
    same("--json events", events(py), events(tokencode))
    compare(py, tokencode, stdout=False)


@scenario
def print_mode_reads_stdin_and_errors_go_to_stderr():
    py, tokencode = cli_pair([("error", 401, {"error": {"message": "bad key"}})], ["-p", "-"], stdin="from stdin")
    compare(py, tokencode)
    same("stderr tail", own_name(py.proc.stderr.strip().splitlines()[-1]), tokencode.proc.stderr.strip().splitlines()[-1])


@scenario
def trusted_folder_brings_its_instructions():
    def trusted(root, work):
        (work / "AGENTS.md").write_text("Always be brief.\n")
        (root / "fh" / "config.json").write_text(json.dumps({"projects": {str(work.resolve()): "trusted"}}))
        skill = root / "fh" / "skills" / "deploy"
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text("---\nname: deploy\ndescription: >\n  Ship it\n  safely\n---\nbody\n")
    py, tokencode = cli_pair([[say("ok")]], ["-p", "hi"], cwd_setup=trusted)
    compare(py, tokencode)
    assert "Always be brief." in json.dumps(tokencode.srv.requests[0])


@scenario
def untrusted_folder_is_named_on_stderr():
    py, tokencode = cli_pair([[say("ok")]], ["-p", "hi"], cwd_setup=lambda root, work: (work / "AGENTS.md").write_text("x"))
    compare(py, tokencode)
    assert "not trusted" in py.proc.stderr and "not trusted" in tokencode.proc.stderr


@scenario
def missing_key_is_refused_before_any_request():
    def run(side, root):
        (root / "fh").mkdir(parents=True)
        return cli(side, root, ["-p", "hi", "--json", "--provider", "anthropic"])
    py, tokencode = both(run)
    same("stdout", own_name(py.proc.stdout), tokencode.proc.stdout)
    same("stderr", own_name(py.proc.stderr), tokencode.proc.stderr)
    assert py.proc.returncode == tokencode.proc.returncode == 2


@scenario
def continue_and_resume_across_implementations():
    """A session either one started is continued by the other: same layout, same files."""
    tmp = scratch("tokencode-diff-cross-")
    for first, second in (("py", "tokencode"), ("tokencode", "py")):
        root = tmp / f"{first}-{second}"
        srv = server("responses", [[call("bash", 1, command="echo one")], [say("first")], [say("second")],
                                   [say("third")]])
        try:
            (root / "fh").mkdir(parents=True)
            common = ["--provider", "openai-responses", "--api-base", srv.url, "--model", "fake",
                      "--api-key-env", KEY_ENV]
            a = cli(first, root, ["-p", "start"] + common)
            assert a.proc.returncode == 0 and a.proc.stdout.strip() == "first", (first, a.proc.stderr)
            b = cli(second, root, ["-c", "-p", "again"] + common)
            assert b.proc.returncode == 0 and b.proc.stdout.strip() == "second", (second, b.proc.stderr)
            c = cli(first, root, ["--resume", a.session.name[:15], "-p", "more"] + common)
            assert c.proc.returncode == 0 and c.proc.stdout.strip() == "third", (first, c.proc.stderr)
            assert "Ignored for a resumed session" in b.proc.stderr
            items = json.loads((a.session / "transcript.json").read_text())["items"]
            users = [i for i in items if i.get("role") == "user"]
            assert [u["content"][0]["text"] for u in users[1:]] == ["again", "more"], users
            for prev, req in zip(srv.requests, srv.requests[1:]):
                sent = [x for x in req["input"] if x.get("role") != "developer"]
                before = [x for x in prev["input"] if x.get("role") != "developer"]
                assert sent[:len(before)] == before, "a later request must extend the earlier one"
            check_trace(Run(second, root, srv, b.proc, a.session))
        finally:
            srv.close()


@scenario
def ctrl_c_in_print_mode_closes_the_open_call():
    py, tokencode = cli_pair([[call("bash", 1, command="sleep 30")]], ["-p", "wait"], interrupt_when_ready=bash_started)
    compare(py, tokencode)


@scenario
def ctrl_c_while_waiting_for_the_service():
    sent = lambda root: any(p.stat().st_size for p in root.rglob("requests.jsonl"))
    py, tokencode = cli_pair([("hang", 20)], ["-p", "wait"], interrupt_when_ready=sent)
    compare(py, tokencode)
    assert tokencode.proc.returncode == 130


@scenario
def fork_leaves_the_original_session():
    """tokencode -p --resume ID --fork (FreeHand forks only in its interactive mode, so this checks tokencode alone)."""
    tmp = scratch("tokencode-diff-fork-")
    srv = server("responses", [[say("first")], [say("in the fork")]])
    try:
        (tmp / "fh").mkdir(parents=True)
        common = ["--provider", "openai-responses", "--api-base", srv.url, "--model", "fake", "--api-key-env", KEY_ENV]
        a = cli("tokencode", tmp, ["-p", "start"] + common)
        before = (a.session / "transcript.json").read_text()
        b = cli("tokencode", tmp, ["--resume", a.session.name, "--fork", "-p", "branch"] + common)
        assert b.proc.returncode == 0 and b.proc.stdout.strip() == "in the fork", b.proc.stderr
        assert (a.session / "transcript.json").read_text() == before
        forks = [d for d in (tmp / "fh" / "sessions").iterdir() if d != a.session]
        assert len(forks) == 1
        title = json.loads((forks[0] / "session.json").read_text())["title"]
        assert title == "start (branch)", title
        # FreeHand opens the fork as one of its own sessions.
        c = cli("py", tmp, ["--resume", forks[0].name, "-p", "x"] + common)
        assert c.proc.returncode == 0, c.proc.stderr
    finally:
        srv.close()


@scenario
def one_session_across_the_waves():
    """tokencode alone, end to end: a skill and an MCP server reach the first message, the model calls the server through
    `tokencode mcp call`, and the session that run made is listed, exported, verified and counted."""
    tmp = scratch("tokencode-diff-waves-")
    tokencode = str(Path(ARGS.tokencode).resolve())
    fake_mcp = str(Path(__file__).resolve().parent.parent / "fixtures" / "fake_mcp.py")
    skill = tmp / "fh" / "skills" / "deploy" / "SKILL.md"
    skill.parent.mkdir(parents=True)
    skill.write_text("---\nname: deploy\ndescription: How we ship.\n---\nRun make ship.\n")
    added = cli("tokencode", tmp, ["mcp", "add", "files", "--", "python3", fake_mcp])
    assert added.proc.returncode == 0, added.proc.stderr
    command = f"{tokencode} mcp call files echo '{{\"text\": \"across\"}}'"
    srv = server("responses", [[call("bash", 1, command=command)], [say("done")]])
    try:
        common = ["--provider", "openai-responses", "--api-base", srv.url, "--model", "fake", "--api-key-env", KEY_ENV]
        run = cli("tokencode", tmp, ["-p", "ship it"] + common, srv)
        assert run.proc.returncode == 0 and run.proc.stdout == "done\n", run.proc.stderr
        first = json.dumps(srv.requests[0]["input"][0])
        assert "<skills>" in first and "- deploy: How we ship." in first, first
        assert "<mcp_servers>" in first and "- files" in first and f"{tokencode} mcp call" in first, first
        outputs = [it["output"] for it in srv.requests[1]["input"] if it.get("type") == "function_call_output"]
        assert any("across | roots: -32601" in o for o in outputs), outputs
        sid = run.session.name
        listed = cli("tokencode", tmp, ["sessions", "list", "--all"])
        assert listed.proc.returncode == 0 and sid in listed.proc.stdout and "ship it" in listed.proc.stdout, listed.proc
        exported = cli("tokencode", tmp, ["sessions", "export", sid])
        assert exported.proc.returncode == 0 and "across | roots: -32601" in exported.proc.stdout, exported.proc
        verified = cli("tokencode", tmp, ["trace", sid, "--verify"])
        assert verified.proc.stdout.strip() == "2 of 2 requests rebuild exactly as sent", verified.proc
        stats = cli("tokencode", tmp, ["stats", "--days", "1"])
        row = [line.split() for line in stats.proc.stdout.splitlines() if line.startswith("Freehand")]
        assert stats.proc.returncode == 0 and row and row[0][1:3] == ["1", "2"], stats.proc.stdout
        check_trace(run)
    finally:
        srv.close()


# ---- main ---------------------------------------------------------------------------------------------------------- #
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--freehand", required=True, help="FreeHand's repository (its tests/ holds the fakes)")
    parser.add_argument("--python", required=True, help="a Python with FreeHand installed")
    parser.add_argument("--tokencode", required=True, help="the tokencode binary")
    parser.add_argument("--keep", action="store_true", help="keep the temporary directories")
    parser.add_argument("scenarios", nargs="*")
    parser.parse_args(namespace=ARGS)
    ARGS.tokencode = str(Path(ARGS.tokencode).resolve())
    sys.path.insert(0, str(Path(ARGS.freehand) / "tests"))
    names = ARGS.scenarios or list(SCENARIOS)
    failed = []
    for name in names:
        try:
            SCENARIOS[name]()
            print(f"ok    {name}")
        except Exception as exc:  # noqa: BLE001
            failed.append(name)
            print(f"FAIL  {name}\n{exc if isinstance(exc, Mismatch) else traceback.format_exc()}")
        finally:
            for tmp in TEMPS:
                if ARGS.keep:
                    print(f"  kept {tmp}")
                else:
                    shutil.rmtree(tmp, ignore_errors=True)
            TEMPS.clear()
    print(f"\n{len(names) - len(failed)} of {len(names)} scenarios match" + (f"; failed: {' '.join(failed)}" if failed else ""))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
