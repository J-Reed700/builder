#!/usr/bin/env python3
"""Real Unix PTY verification for Phase 1 Next-Gen Terminal UI upgrades:
- status dock (`● profile · pct% ctx` + `^K Palette · ! Shell · Shift+⏎ Newline`)
- Ctrl+K palette toggle & Esc dismiss
- ! Shell badge
- @ fuzzy picker with #line anchor
- collapsible ToolTimeline (`[▸ expand]` <-> `[▾ collapse]` + `├─`/`└─` via Ctrl+O)
- mid-stream prompt queue + clearing queued prompts on ^C + /cancel and /clear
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


class Endpoint(http.server.BaseHTTPRequestHandler):
    requests = []
    release = threading.Event()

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

        if idx == 1 and "check @src/auth.rs#1-2" in newest:
            # Return two parallel read_file tool calls so ToolTimeline captures a real batch.
            self.send_delta({
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "call_r1",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": '{"path":"src/auth.rs"}'},
                    },
                    {
                        "index": 1,
                        "id": "call_r2",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": '{"path":"src/lib.rs"}'},
                    },
                ]
            })
            self.send_delta({}, "tool_calls")
        elif "Inspect src/auth.rs and summarize." in newest and not any(
            m["role"] == "tool" for m in messages
        ):
            self.send_delta({
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "call_sub_read",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": '{"path":"src/auth.rs"}'},
                    },
                ]
            }, usage={"prompt_tokens": 1200, "completion_tokens": 100, "total_tokens": 1300})
            self.send_delta({}, "tool_calls")
        elif any("Inspect src/auth.rs and summarize." in (m.get("content") or "") for m in conversation):
            time.sleep(0.8)
            self.send_delta(
                {"content": "Subagent verified auth.rs."},
                usage={"prompt_tokens": 1500, "completion_tokens": 200, "total_tokens": 1700},
            )
            self.send_delta({}, "stop")
        elif any("Inspect src/lib.rs and summarize." in (m.get("content") or "") for m in conversation):
            self.send_delta(
                {"content": "Subagent verified lib.rs."},
                usage={"prompt_tokens": 900, "completion_tokens": 100, "total_tokens": 1000},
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


def main():
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/builder").resolve()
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
            terminal.expect("Ask Builder")
            terminal.expect("● local ·")
            terminal.expect("^K Palette")

            # 1. Ctrl+K palette toggle and Esc dismiss
            mark = len(terminal.output)
            terminal.send(b"\x0b")
            terminal.expect("Command Palette", mark)
            terminal.expect("/help", mark)
            mark = len(terminal.output)
            terminal.send(b"\x1b")
            terminal.expect("ctrl+u clear", mark)

            # 2. !cmd shell badge
            mark = len(terminal.output)
            terminal.send("!cargo test")
            terminal.expect("! Shell", mark)
            terminal.send(b"\x15")

            # 3. @ fuzzy picker with #1-2 line anchor + parallel tool batch + mid-stream queue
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
            terminal.expect("Ask Builder", after)

            # 4. Collapsible ToolTimeline rendered in viewport and toggled via Ctrl+O
            terminal.expect("2 tools completed", mark)
            terminal.expect("[▸ expand]", mark)
            expand_mark = len(terminal.output)
            terminal.send(b"\x0f")
            terminal.expect("[▾ collapse]", expand_mark)
            terminal.expect("├─ read_file src/auth.rs", expand_mark)
            terminal.expect("└─ read_file src/lib.rs", expand_mark)
            collapse_mark = len(terminal.output)
            terminal.send(b"\x0f")
            terminal.expect("[▸ expand]", collapse_mark)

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

            # 5. Mid-stream queue cleared on ^C + /cancel (must NOT fire queued prompt)
            req_count_before = len(Endpoint.requests)
            mark = len(terminal.output)
            terminal.send("slow interrupt me\r")
            terminal.expect("streaming partial", mark)
            terminal.send("should be discarded on cancel\r")
            time.sleep(0.05)
            terminal.send(b"\x03")
            after = terminal.expect("Paused. Send a follow-up", mark)
            terminal.expect("Ask Builder", after)
            mark = len(terminal.output)
            terminal.send("/cancel\r")
            after = terminal.expect("Pending turn cancelled", mark)
            terminal.expect("Ask Builder", after)
            time.sleep(0.15)
            assert len(Endpoint.requests) == req_count_before + 1, (
                f"Queued prompt fired after /cancel: {len(Endpoint.requests)} vs {req_count_before + 1}"
            )

            # 6. Mid-stream queue cleared on ^C + /clear (must NOT fire queued prompt)
            req_count_before = len(Endpoint.requests)
            mark = len(terminal.output)
            terminal.send("slow interrupt me\r")
            terminal.expect("streaming partial", mark)
            terminal.send("should be discarded on clear\r")
            time.sleep(0.05)
            terminal.send(b"\x03")
            after = terminal.expect("Paused. Send a follow-up", mark)
            terminal.expect("Ask Builder", after)
            mark = len(terminal.output)
            terminal.send("/clear\r")
            after = terminal.expect("Cleared (", mark)
            terminal.expect("Ask Builder", after)
            time.sleep(0.15)
            assert len(Endpoint.requests) == req_count_before + 1, (
                f"Queued prompt fired after /clear: {len(Endpoint.requests)} vs {req_count_before + 1}"
            )

            # 7. Expandable Active Agents Control Center + waiting-for-slot vs working + Ctrl+T
            mark = len(terminal.output)
            terminal.send("delegate parallel work\r")
            terminal.expect("Active Agents Control Center", mark, timeout=12)
            after = terminal.expect("Delegation summary ok.", mark, timeout=12)
            terminal.expect("Ask Builder", after)
            terminal.expect("Active Agents Control Center", after)
            terminal.expect("1/1 slots busy", after)
            terminal.expect("waiting for slot", after)
            terminal.expect("working", after)
            terminal.expect("tok", after)
            terminal.expect("Subagent", after)
            terminal.expect("Research", after)
            terminal.expect("^T Agents", after)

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

            toggle_mark = len(terminal.output)
            terminal.send(b"\x14")
            terminal.expect("[^T expand]", toggle_mark)
            expand_mark = len(terminal.output)
            terminal.send(b"\x14")
            terminal.expect("[^T toggle", expand_mark)

            # 8. Two parallel foreground subagents (background=false) with slot_parallel=1:
            #    verifies live waiting_for_slot during turn and independent active work durations!
            clear_mark = len(terminal.output)
            terminal.send("/clear\r")
            after_clear = terminal.expect("Cleared (", clear_mark)
            terminal.expect("Ask Builder", after_clear)

            fg_mark = len(terminal.output)
            terminal.send("delegate foreground work\r")
            terminal.expect("waiting for slot", fg_mark, timeout=12)
            fg_done = terminal.expect("Foreground delegation ok.", fg_mark, timeout=15)
            terminal.expect("Ask Builder", fg_done)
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
                "", terminal.output[fg_done:].decode("utf-8", errors="replace")
            )
            slow_lines = [ln for ln in fg_final_clean.splitlines() if "fg-slow" in ln and "│" in ln]
            fast_lines = [ln for ln in fg_final_clean.splitlines() if "fg-fast" in ln and "│" in ln]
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
            assert fast_secs < 0.8, (
                f"Expected queued fg-fast < 0.8s active work time, got {fast_secs} ({fast_line})"
            )

            mark = len(terminal.output)
            terminal.send("/exit\r")
            terminal.expect("Saved. Continue with", mark)
            print("PASS: Next-gen Terminal UI (status dock, Ctrl+K, ! Shell, @ fuzzy #line, ToolTimeline Ctrl+O, Subagent/Research dock Ctrl+T, mid-stream queue + /cancel & /clear cleanup)")
        finally:
            Endpoint.release.set()
            terminal.close()
            endpoint.shutdown()
            endpoint.server_close()


if __name__ == "__main__":
    main()
