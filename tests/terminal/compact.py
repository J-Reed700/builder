#!/usr/bin/env python3
"""Real PTY: automatic/manual compaction, original history, persisted checkpoint."""
import http.server
import json
from pathlib import Path
import sys
import tempfile
import threading
import time
from smoke import Terminal


class Endpoint(http.server.BaseHTTPRequestHandler):
    requests = []
    normal = 0
    summaries = 0

    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.requests.append(request)
        summary = request["messages"][0]["content"].startswith("Write a concise factual handoff")
        if summary:
            assert "tools" not in request
            self.__class__.summaries += 1
            if self.summaries == 4:
                # The manual /compact: long enough to type a draft meanwhile.
                time.sleep(1)
            text = "x" * 10000 if self.summaries == 2 else "Source inspection completed. Preserve the user's requested scope and verify current files."
        else:
            self.__class__.normal += 1
            text = "evidence " * 2000 if self.normal <= 2 else "Task completed."
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        value = {"choices": [{"delta": {"content": text}, "finish_reason": None}]}
        self.wfile.write(f"data: {json.dumps(value)}\n\n".encode())
        reason = "length" if summary and self.summaries == 1 else "stop"
        final = {"choices": [{"delta": {}, "finish_reason": reason}]}
        self.wfile.write(f"data: {json.dumps(final)}\n\ndata: [DONE]\n\n".encode())


def main():
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/buildog").resolve()
    endpoint = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Endpoint)
    with tempfile.TemporaryDirectory(prefix="builder-compact-") as directory:
        root = Path(directory)
        home = root / "home"
        home.mkdir()
        (home / "config.toml").write_text(f'''default_profile = "local"
[profiles.local]
base_url = "http://127.0.0.1:{endpoint.server_port}/v1"
model = "compact-test"
tools = false
context_tokens = 16000
max_output_tokens = 4096
''')
        terminal = Terminal(binary, home, root)
        threading.Thread(target=endpoint.serve_forever, daemon=True).start()
        try:
            terminal.expect("Ask Buildog")
            terminal.send("/status\r")
            terminal.expect_row("Compaction", "auto at 75%")
            terminal.expect("Ask Buildog", terminal.output.find(b"auto at 75%"))
            mark = len(terminal.output)
            terminal.send("inspect source\r")
            after = terminal.expect("evidence evidence", mark)
            terminal.expect("Ask Buildog", after)
            mark = len(terminal.output)
            terminal.send("continue inspection\r")
            terminal.expect("Summarizing", mark)
            terminal.expect("Summary hit output limit", mark)
            terminal.expect("retrying with 8.0k tokens", mark)
            terminal.expect("Summary over target", mark)
            after = terminal.expect("Compacted ·", mark)
            summary_requests = [r for r in Endpoint.requests if r["messages"][0]["content"].startswith("Write a concise factual handoff")]
            # The first allowance is a quarter of the 16k window, below the
            # profile's 4096; the retry doubles it, within the context the
            # prompt and the headroom leave, and the shortening keeps it.
            first, retry, shortening = (r["max_tokens"] for r in summary_requests[:3])
            assert first == 4000, first
            assert first < retry <= 2 * first, retry
            assert summary_requests[0]["messages"] == summary_requests[1]["messages"]
            # The shortening retry sends the same instructions and evidence, and
            # only ends differently.
            system, shorter_system = (r["messages"][0] for r in summary_requests[1:3])
            assert system == shorter_system
            evidence, shorter_evidence = (
                r["messages"][1]["content"].rsplit("\n\n[End of the transcript fragment. ", 1)
                for r in summary_requests[1:3]
            )
            assert evidence[0] == shorter_evidence[0]
            assert "much shorter" not in evidence[1] and "much shorter" in shorter_evidence[1]
            assert shortening == retry, shortening
            terminal.expect("Ask Buildog", after)
            mark = len(terminal.output)
            terminal.send("/compact\r")
            started = terminal.expect("Compaction started", mark)
            terminal.expect("Ask Buildog", started)
            terminal.send("draft while compacting")
            terminal.expect("draft while compacting", started)
            after = terminal.expect("Compacted ·", started)
            # The composer alone draws while it is up: a progress bar of its
            # own would land on the draft, which the finished line leaves whole.
            assert b"Summarizing" not in terminal.output[started:], "a progress bar drew over the composer"
            # An unchanged row is not drawn again, so typing on shows the draft was kept.
            terminal.send("!")
            terminal.expect("draft while compacting!", after)
            cleared = len(terminal.output)
            terminal.send("\x15")
            terminal.expect("Ask Buildog", cleared)
            assert Endpoint.normal == 2, "Manual compaction executed the task"
            mark = len(terminal.output)
            terminal.send("/history archived\r")
            terminal.expect("inspect source", mark)
            after = terminal.expect("evidence evidence", mark)
            terminal.expect("Ask Buildog", after)
            terminal.send("/exit\r")
            terminal.expect("Saved. Continue with", mark)
            terminal.close()
            terminal = None
            terminal = Terminal(binary, home, root, args=("resume",))
            terminal.expect("Ask Buildog")
            mark = len(terminal.output)
            terminal.send("finish now\r")
            after = terminal.expect("Task completed.", mark)
            terminal.expect("Ask Buildog", after)
            context = Endpoint.requests[-1]["messages"]
            assert any("Compacted handoff" in (m.get("content") or "") for m in context)
            assert context[-1]["content"] == "finish now"
            assert not any("evidence evidence" in (m.get("content") or "") for m in context)
            terminal.send("/exit\r")
            terminal.expect("Saved. Continue with", mark)
            print("PASS: compaction output-limit and oversized-handoff recovery, default auto-compaction, manual /compact with a draft kept, original history, checkpoint resume, latest instruction retained")
        finally:
            if terminal is not None:
                terminal.close()
            endpoint.shutdown()
            endpoint.server_close()


if __name__ == "__main__":
    main()
