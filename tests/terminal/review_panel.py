#!/usr/bin/env python3
"""Ctrl+C in a `/review --models` panel ends the panel, not just one reviewer,
a reviewer runs no command while the session is in plan mode, and it is neither
offered subagents nor told to use them.

Run after cargo build: python3 tests/terminal/review_panel.py [path/to/builder]
"""
import http.server
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
from smoke import Terminal


class Endpoint(http.server.BaseHTTPRequestHandler):
    """Model `first` reviews and reports, `second` never finishes its answer,
    and `runner` is `first` after it has asked to run a command."""
    requests = []
    release = threading.Event()

    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.requests.append(request)
        messages = request["messages"]
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if request["model"] == "second":
            self.event({"content": "second is still reading"})
            self.wfile.flush()
            self.release.wait(20)
            return
        called = [call["function"]["name"] for m in messages for call in m.get("tool_calls") or []]
        if any("Multi-model /review panel of" in (m.get("content") or "") for m in messages):
            self.event({"content": "Follow-up answered."})
        elif request["model"] == "runner" and "shell" not in called:
            self.call("shell", {"command": "touch ran-in-plan-mode.txt"})
        elif "read_file" not in called:
            self.call("read_file", {"path": "app.py"})
        elif "review_report" not in called:
            brief = next(m["content"] for m in messages if m["role"] == "user" and "Checklist" in m["content"])
            items = [{"id": item, "status": "checked", "evidence_call_ids": ["call_read_file"]}
                     for item in re.findall(r"^\W*([A-Z]\d+)\. ", brief, re.M)]
            assert items, brief
            self.call("review_report", {"summary": "Nothing wrong here.", "items": items, "findings": []})
        else:
            self.event({"content": "First review is done."})
        self.event({}, "tool_calls" if self.asked_tool else "stop")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    asked_tool = False

    def call(self, name, arguments):
        self.asked_tool = True
        self.event({"tool_calls": [{"index": 0, "id": f"call_{name}", "type": "function",
            "function": {"name": name, "arguments": json.dumps(arguments)}}]})

    def event(self, delta, reason=None):
        value = {"choices": [{"delta": delta, "finish_reason": reason}]}
        self.wfile.write(f"data: {json.dumps(value)}\n\n".encode())


def offers_subagents(request):
    """Whether the request has the `subagent` tool, and whether its system
    messages speak of one."""
    system = " ".join(m.get("content") or "" for m in request["messages"] if m["role"] == "system")
    return ("subagent" in [tool["function"]["name"] for tool in request["tools"]],
            "subagent" in system.lower())


def git(root, *arguments):
    subprocess.run(["git", "-c", "user.name=Test", "-c", "user.email=test@example.com",
                    "-C", str(root), *arguments], check=True, capture_output=True)


def main():
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/builder").resolve()
    endpoint = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Endpoint)
    with tempfile.TemporaryDirectory(prefix="builder-panel-") as directory:
        home = Path(directory) / "home"
        root = Path(directory) / "project"
        home.mkdir()
        root.mkdir()
        (root / "app.py").write_text("print('one')\n")
        git(root, "init", "-q")
        git(root, "add", "app.py")
        git(root, "commit", "-qm", "First")
        (root / "app.py").write_text("print('two')\n")
        (home / "config.toml").write_text(f'''default_profile = "local"
[profiles.local]
base_url = "http://127.0.0.1:{endpoint.server_port}/v1"
model = "first"
context_tokens = 100000
max_output_tokens = 1024
''')
        terminal = Terminal(binary, home, root, args=("--approval", "trust"))
        threading.Thread(target=endpoint.serve_forever, daemon=True).start()
        try:
            terminal.expect("Ask Builder")
            mark = len(terminal.output)
            terminal.send("/review --models first,second,third\r")
            after = terminal.expect("first · no findings", mark, timeout=20)
            after = terminal.expect("second is still reading", after, timeout=20)
            terminal.send(b"\x03")
            after = terminal.expect("second · incomplete: stopped with ctrl+c", after)
            # The review that finished is still compared, and says who did not.
            after = terminal.expect("Review comparison", after)
            terminal.expect("Nothing wrong here.", after)
            terminal.expect("not run: the panel was stopped", after)
            terminal.expect("Ask Builder", after)
            assert not any(request["model"] == "third" for request in Endpoint.requests), \
                "Ctrl+C only skipped to the next reviewer"

            mark = len(terminal.output)
            terminal.send("what did they find?\r")
            after = terminal.expect("Follow-up answered.", mark)
            terminal.expect("Ask Builder", after)
            context = Endpoint.requests[-1]["messages"]
            assert any("Nothing wrong here." in (m.get("content") or "") for m in context), \
                "The comparison is not part of the conversation"
            # The session itself may delegate; a reviewer, a child session, cannot.
            assert offers_subagents(Endpoint.requests[-1]) == (True, True)
            reviewers = [request for request in Endpoint.requests[:-1] if request.get("tools")]
            assert {request["model"] for request in reviewers} == {"first", "second"}
            for request in reviewers:
                assert offers_subagents(request) == (False, False), \
                    f"Reviewer {request['model']} (tool offered, prompt mentions it): {offers_subagents(request)}"

            # Stopped before anyone finished: nothing to compare or to add.
            mark = len(terminal.output)
            terminal.send("/review --models second,third\r")
            after = terminal.expect("second is still reading", mark, timeout=20)
            terminal.send(b"\x03")
            after = terminal.expect("stopped before any reviewer finished", after)
            terminal.expect("Ask Builder", after)
            assert b"Review comparison" not in terminal.output[mark:]
            assert not any(request["model"] == "third" for request in Endpoint.requests)
            # The session approves every command, but plan mode refuses them all.
            mark = len(terminal.output)
            terminal.send("/plan on\r")
            after = terminal.expect("Plan mode is on", mark)
            after = terminal.expect("Ask Builder", after)
            terminal.send("/review --models runner\r")
            after = terminal.expect("runner · no findings", after, timeout=20)
            terminal.expect("Ask Builder", after)
            assert not (root / "ran-in-plan-mode.txt").exists(), \
                "A reviewer ran a command while the session was in plan mode"

            mark = len(terminal.output)
            terminal.send("/exit\r")
            terminal.expect("Saved. Continue with", mark)
            print("PASS: Ctrl+C ends the whole review panel, finished reviews are compared and kept in the conversation, plan mode holds for reviewers, and reviewers have no subagents")
        finally:
            terminal.close()
            Endpoint.release.set()
            endpoint.shutdown()
            endpoint.server_close()


if __name__ == "__main__":
    main()
