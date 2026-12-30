#!/usr/bin/env python3
"""Real Unix PTY checks of the panels around the composer: the status line, the
command palette, the file picker, the tool list, prompts queued during a turn,
the subagent panel, and choosing the hunks of an edit.
"""
import http.server
import json
from pathlib import Path
import re
import sys
import tempfile
import threading
import time
from smoke import Terminal


ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
LINES = [f"line {n}" for n in range(1, 41)]
EDITED = ["LINE TWO" if n == 2 else "LINE 38" if n == 38 else f"line {n}" for n in range(1, 41)]


def tool_calls(*calls):
    turn = len(Endpoint.requests)
    return {"tool_calls": [
        {"index": index, "id": f"call_{turn}_{index}", "type": "function",
         "function": {"name": name, "arguments": json.dumps(arguments)}}
        for index, (name, arguments) in enumerate(calls)
    ]}


class Endpoint(http.server.BaseHTTPRequestHandler):
    requests = []
    release = threading.Event()
    # Set once the test has seen the panel it holds these subagents for.
    panel_seen = threading.Event()
    wait_seen = threading.Event()

    def log_message(self, *_):
        pass

    def do_POST(self):
        value = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.requests.append(value)
        idx = len(self.requests)
        messages = value["messages"]
        called = [c["function"]["name"] for m in messages for c in m.get("tool_calls") or []]
        conversation = [
            m for m in messages
            if m["role"] != "system" and not (m.get("content") or "").startswith("[Builder runtime")
        ]
        newest = conversation[-1].get("content") or ""

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        if newest.startswith("edit two places"):
            self.send_delta(tool_calls(("read_file", {"path": "lines.txt"})))
            self.send_delta({}, "tool_calls")
        elif any((m.get("content") or "").startswith("edit two places") for m in conversation):
            if called[-1] == "read_file":
                self.send_delta(tool_calls(("edit_file", {
                    "path": "lines.txt", "old": "\n".join(LINES), "new": "\n".join(EDITED),
                })))
                self.send_delta({}, "tool_calls")
            else:
                self.send_delta({"content": "Edit answered."})
                self.send_delta({}, "stop")
        elif newest == "read both files" or (idx == 1 and "check @src/auth.rs#1-2" in newest):
            # Two calls at once make one batch of the tool list.
            self.send_delta(tool_calls(
                ("read_file", {"path": "src/auth.rs"}), ("read_file", {"path": "src/lib.rs"}),
            ))
            self.send_delta({}, "tool_calls")
        elif "Inspect src/" in newest and not any(m["role"] == "tool" for m in messages):
            self.send_delta(
                tool_calls(("read_file", {"path": "src/auth.rs"})),
                usage={"prompt_tokens": 1200, "completion_tokens": 100, "total_tokens": 1300},
            )
            self.send_delta({}, "tool_calls")
        elif any("Inspect src/" in (m.get("content") or "") for m in conversation):
            # Either of the two may get the slot, so both keep it until the test has looked.
            self.panel_seen.wait(20)
            self.send_delta(
                {"content": "Subagent verified the file."},
                usage={"prompt_tokens": 1500, "completion_tokens": 200, "total_tokens": 1700},
            )
            self.send_delta({}, "stop")
        elif "Foreground slow auth check." in newest and not any(
            m["role"] == "tool" for m in messages
        ):
            self.send_delta(
                {
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call_fg_read",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": '{"path":"src/auth.rs"}'},
                        },
                    ]
                },
                usage={"prompt_tokens": 600, "completion_tokens": 100, "total_tokens": 700},
            )
            self.send_delta({}, "tool_calls")
        elif any("Foreground slow auth check." in (m.get("content") or "") for m in conversation):
            self.wait_seen.wait(20)
            time.sleep(1.2)
            self.send_delta(
                {"content": "Slow foreground done."},
                usage={"prompt_tokens": 1100, "completion_tokens": 150, "total_tokens": 1250},
            )
            self.send_delta({}, "stop")
        elif any("Foreground fast lib check." in (m.get("content") or "") for m in conversation):
            time.sleep(0.05)
            self.send_delta(
                {"content": "Fast foreground done."},
                usage={"prompt_tokens": 400, "completion_tokens": 50, "total_tokens": 450},
            )
            self.send_delta({}, "stop")
        elif "delegate foreground work" in newest and not any(
            m["role"] == "tool" for m in messages
        ):
            self.send_delta({
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "call_fg_1",
                        "type": "function",
                        "function": {
                            "name": "subagent",
                            "arguments": json.dumps({
                                "description": "fg-slow",
                                "prompt": "Foreground slow auth check.",
                                "background": False,
                            }),
                        },
                    },
                    {
                        "index": 1,
                        "id": "call_fg_2",
                        "type": "function",
                        "function": {
                            "name": "subagent",
                            "arguments": json.dumps({
                                "description": "fg-fast",
                                "prompt": "Foreground fast lib check.",
                                "background": False,
                            }),
                        },
                    },
                ]
            })
            self.send_delta({}, "tool_calls")
        elif any("delegate foreground work" in (m.get("content") or "") for m in conversation):
            self.send_delta({"content": "Foreground delegation ok."})
            self.send_delta({}, "stop")
        elif "delegate parallel work" in newest and not any(
            m["role"] == "tool" for m in messages
        ):
            self.send_delta({
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "call_sub_1",
                        "type": "function",
                        "function": {
                            "name": "subagent",
                            "arguments": json.dumps({
                                "description": "inspect-auth",
                                "prompt": "Inspect src/auth.rs and summarize.",
                            }),
                        },
                    },
                    {
                        "index": 1,
                        "id": "call_sub_2",
                        "type": "function",
                        "function": {
                            "name": "subagent",
                            "arguments": json.dumps({
                                "description": "inspect-lib",
                                "prompt": "Inspect src/lib.rs and summarize.",
                            }),
                        },
                    },
                    {
                        "index": 2,
                        "id": "call_res_1",
                        "type": "function",
                        "function": {
                            "name": "research",
                            "arguments": json.dumps({
                                "request": {
                                    "operation": "observe",
                                    "artifacts": [
                                        {"path": "src/auth.rs", "selector": {"kind": "file"}}
                                    ],
                                }
                            }),
                        },
                    },
                ]
            })
            self.send_delta({}, "tool_calls")
        elif any("delegate parallel work" in (m.get("content") or "") for m in conversation):
            self.send_delta({"content": "Delegation summary ok."})
            self.send_delta({}, "stop")
        elif "slow interrupt me" in newest:
            self.send_delta({"content": "streaming partial "})
            self.wfile.flush()
            self.release.wait(10)
            return
        elif len(called) >= 2 and idx == 2:
            self.send_delta({"content": "Working... "})
            time.sleep(0.8)
            self.send_delta({"content": "Reply #1 ok."})
            self.send_delta({}, "stop")
        else:
            self.send_delta({"content": f"Reply #{idx} ok."})
            self.send_delta({}, "stop")

        try:
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except BrokenPipeError:
            pass

    def send_delta(self, delta, reason=None, usage=None):
        chunk = {"choices": [{"delta": delta, "finish_reason": reason}]}
        if usage is not None:
            chunk["usage"] = usage
        try:
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
            self.wfile.flush()
        except BrokenPipeError:
            pass


def choose_hunks(binary, home, root):
    """Hunks are chosen with ↓ and Space; only a letter and Enter answer."""
    path = root / "lines.txt"
    path.write_text("\n".join(LINES) + "\n")
    terminal = Terminal(binary, home, root)
    try:
        terminal.expect("Ask Buildog")
        for keys, answer in ((b"\r", "Denied"), (b"\x1b[B y\r", "Allowed")):
            mark = len(terminal.output)
            terminal.send("edit two places\r")
            terminal.expect("Hunk 1/2", mark)
            terminal.expect("Type a letter, then Enter", mark)
            terminal.send(keys)
            after = terminal.expect(answer, mark)
            terminal.expect("Edit answered.", after)
            terminal.expect("Ask Buildog", after)
            text = path.read_text()
            allowed = answer == "Allowed"
            assert ("LINE TWO" in text) == allowed, text
            assert "LINE 38" not in text, text
    finally:
        terminal.close()


def main():
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/buildog").resolve()
    endpoint = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Endpoint)
    with tempfile.TemporaryDirectory(prefix="builder-nextgen-") as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir()
        (root / "src").mkdir()
        (root / "src" / "auth.rs").write_text("fn token_one() {}\nfn token_two() {}\nfn token_three() {}\n")
        (root / "src" / "lib.rs").write_text("pub mod auth;\n")
        (home / "config.toml").write_text(f'''default_profile = "local"
[profiles.local]
base_url = "http://127.0.0.1:{endpoint.server_port}/v1"
model = "nextgen-test"
context_tokens = 100000
max_output_tokens = 1024
[profiles.local.pipeline]
subagent_parallel = 1
''')
        terminal = Terminal(binary, home, root, args=("--approval", "trust"))
        threading.Thread(target=endpoint.serve_forever, daemon=True).start()
        try:
            terminal.expect("Ask Buildog")
            terminal.expect("● local ·")
            terminal.expect("^K Palette")

            # 1. Ctrl+K opens the palette over the draft; Esc gives the draft back
            terminal.send("half a thought")
            mark = len(terminal.output)
            terminal.send(b"\x0b")
            terminal.expect("Command Palette", mark)
            terminal.expect("/help", mark)
            mark = len(terminal.output)
            terminal.send(b"\x1b")
            terminal.expect("half a thought", mark)
            terminal.send(b"\x15")

            # 2. File picker with a line range, and a prompt queued during the turn
            mark = len(terminal.output)
            terminal.send("check @auth#1-2")
            terminal.expect("src/auth.rs", mark)
            terminal.expect("#1-2", mark)
            terminal.send("\t")
            terminal.expect("@src/auth.rs#1-2", mark)
            terminal.send("\r")

            # Wait until turn #1's post-tool model reply is mid-stream, then queue turn #2.
            terminal.expect("Working...", mark)
            time.sleep(0.05)
            terminal.send("follow up queued\r")
            terminal.expect("↳ Queued: follow up queued", mark)
            terminal.expect("Reply #1 ok.", mark)
            terminal.expect("Running queued:", mark)
            after = terminal.expect("Reply #3 ok.", mark)
            terminal.expect("Ask Buildog", after)

            assert len(Endpoint.requests) == 3, f"expected 3 model calls, got {len(Endpoint.requests)}"
            conv0 = [
                m for m in Endpoint.requests[0]["messages"]
                if m["role"] != "system" and not (m.get("content") or "").startswith("[Builder runtime")
            ]
            conv2 = [
                m for m in Endpoint.requests[2]["messages"]
                if m["role"] != "system" and not (m.get("content") or "").startswith("[Builder runtime")
            ]
            assert "fn token_one()" in conv0[-1]["content"] and "fn token_three()" not in conv0[-1]["content"]
            assert conv2[-1]["content"] == "follow up queued"

            # 3. The tool list of the last turn, folded and unfolded with Ctrl+O
            mark = len(terminal.output)
            terminal.send("read both files\r")
            after = terminal.expect("Reply #5 ok.", mark)
            terminal.expect("2 tools completed", after)
            terminal.expect("[^O expand]", after)
            expand_mark = len(terminal.output)
            terminal.send(b"\x0f")
            terminal.expect("[^O collapse]", expand_mark)
            terminal.expect("├─ Read file src/auth.rs", expand_mark)
            terminal.expect("└─ Read file src/lib.rs", expand_mark)
            collapse_mark = len(terminal.output)
            terminal.send(b"\x0f")
            terminal.expect("[^O expand]", collapse_mark)

            # 4. A paste during a turn is one draft, and Ctrl+C gives back what
            #    was queued instead of sending it.
            for command, answer in (("/cancel", "Pending turn cancelled"), ("/clear", "Cleared (")):
                req_count_before = len(Endpoint.requests)
                mark = len(terminal.output)
                terminal.send("slow interrupt me\r")
                terminal.expect("streaming partial", mark)
                terminal.send("queued before the stop\r")
                terminal.expect("Queued: queued before the stop", mark)
                terminal.send(b"\x1b[200~pasted one\n/clear\npasted two\x1b[201~")
                time.sleep(0.05)
                terminal.send(b"\x03")
                after = terminal.expect("Paused. Send a follow-up", mark)
                for text in ("queued before the stop", "pasted one", "/clear", "pasted two"):
                    terminal.expect(text, after)
                time.sleep(0.15)
                assert len(Endpoint.requests) == req_count_before + 1, "a queued prompt was sent"
                for _ in range(8):
                    terminal.send(b"\x15\x7f")
                mark = len(terminal.output)
                terminal.send(command + "\r")
                after = terminal.expect(answer, mark)
                terminal.expect("Ask Buildog", after)

            # 5. The subagent panel: starts minimized below chat, expands with Ctrl+T
            mark = len(terminal.output)
            terminal.send("delegate parallel work\r")
            terminal.expect("Subagents ·", mark, timeout=12)
            after = terminal.expect("Delegation summary ok.", mark, timeout=12)
            terminal.expect("Ask Buildog", after)
            terminal.expect("Subagents ·", after)
            terminal.expect("1/1 slots busy", after)
            terminal.expect("[^T expand]", after)
            terminal.expect("^T Agents", after)

            # Expand with Ctrl+T to inspect individual subagents & slot wait
            expand_mark = len(terminal.output)
            terminal.send(b"\x14")
            terminal.expect("[^T toggle", expand_mark)
            terminal.expect("waiting for slot", expand_mark)
            terminal.expect("working", expand_mark)
            terminal.expect("tok", expand_mark)
            terminal.expect("Subagent", expand_mark)
            terminal.expect("Research", expand_mark)

            clean_seg = ANSI_RE.sub(
                "", terminal.output[mark:].decode("utf-8", errors="replace")
            )
            clean_lines = [ln for ln in clean_seg.splitlines() if ln.strip()]
            assert not any("✓ Subagent" in ln and "│" not in ln for ln in clean_lines), (
                f"Static inline ✓ Subagent leaked into chat scrollback:\n{clean_seg}"
            )
            assert not any("✓ Research" in ln and "│" not in ln for ln in clean_lines), (
                f"Static inline ✓ Research leaked into chat scrollback:\n{clean_seg}"
            )

            # Collapse back to 1 row, then expand again for section 6
            collapse_mark = len(terminal.output)
            terminal.send(b"\x14")
            terminal.expect("[^T expand]", collapse_mark)
            reopen_mark = len(terminal.output)
            terminal.send(b"\x14")
            terminal.expect("[^T toggle", reopen_mark)
            Endpoint.panel_seen.set()

            # 6. Two foreground subagents share one slot: the second waits, and its
            #    time counts only its own work.
            clear_mark = len(terminal.output)
            terminal.send("/clear\r")
            after_clear = terminal.expect("Cleared (", clear_mark)
            terminal.expect("Ask Buildog", after_clear)

            fg_mark = len(terminal.output)
            terminal.send("delegate foreground work\r")
            terminal.expect("waiting for slot", fg_mark, timeout=12)
            Endpoint.wait_seen.set()
            fg_done = terminal.expect("Foreground delegation ok.", fg_mark, timeout=15)
            terminal.expect("Ask Buildog", fg_done)
            terminal.expect("fg-slow", fg_done)
            terminal.expect("fg-fast", fg_done)

            fg_turn_clean = ANSI_RE.sub(
                "", terminal.output[fg_mark:fg_done].decode("utf-8", errors="replace")
            )
            assert "1/1 slots busy" in fg_turn_clean, fg_turn_clean
            assert "working" in fg_turn_clean, fg_turn_clean
            assert "waiting for slot" in fg_turn_clean, fg_turn_clean
            assert "2 working" not in fg_turn_clean, (
                f"Queued foreground agent falsely reported as working:\n{fg_turn_clean}"
            )

            fg_final_clean = ANSI_RE.sub(
                "",
                re.sub(
                    r"\x1b\[\d+;\d+H",
                    "\n",
                    terminal.output[fg_done:].decode("utf-8", errors="replace"),
                ),
            )
            # The tool list names the subagents too, on "├─" and "└─" rows.
            panel_lines = [
                ln
                for ln in fg_final_clean.splitlines()
                if "│" in ln and "├─" not in ln and "└─" not in ln
            ]
            slow_lines = [ln for ln in panel_lines if "fg-slow" in ln]
            fast_lines = [ln for ln in panel_lines if "fg-fast" in ln]
            assert slow_lines and fast_lines, fg_final_clean
            slow_line = slow_lines[-1]
            fast_line = fast_lines[-1]
            assert "done" in slow_line and "tok" in slow_line, slow_line
            assert "done" in fast_line and "tok" in fast_line, fast_line

            def parse_secs(row_line):
                m = re.search(r"(\d+(?:\.\d+)?)(ms|s)\s*│", row_line)
                assert m, f"Missing active duration in row: {row_line}"
                val = float(m.group(1))
                return val / 1000.0 if m.group(2) == "ms" else val

            slow_secs = parse_secs(slow_line)
            fast_secs = parse_secs(fast_line)
            assert slow_secs >= 1.0, f"Expected fg-slow >= 1.0s, got {slow_secs} ({slow_line})"
            assert fast_secs < slow_secs, (
                f"fg-fast took {fast_secs}s, so its wait was counted ({fast_line})"
            )

            mark = len(terminal.output)
            terminal.send("/exit\r")
            terminal.expect("Saved. Continue with", mark)
            choose_hunks(binary, home, root)
            print("PASS: panels, palette, file picker, tool list, queue, subagents and hunk picker")
        finally:
            for held in (Endpoint.release, Endpoint.panel_seen, Endpoint.wait_seen):
                held.set()
            terminal.close()
            endpoint.shutdown()
            endpoint.server_close()


if __name__ == "__main__":
    main()
