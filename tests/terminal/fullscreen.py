#!/usr/bin/env python3
"""Uses the full-screen interface as a person does, and checks what is on the
screen and how soon it is there.

Run after cargo build: python3 tests/terminal/fullscreen.py [path/to/buildog] [scenario...]
Every scenario is a process of its own, and they run side by side.
"""
import http.server
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time
from screen import Screen
from smoke import Terminal

# What a person would call at once, with room for a busy CI machine.
PROMPT = 1.5
WHEEL_UP, WHEEL_DOWN = 64, 65
LINES_PER_TICK = 3
CTRL_B, CTRL_C, CTRL_K, CTRL_O, CTRL_T, CTRL_U = "\x02", "\x03", "\x0b", "\x0f", "\x14", "\x15"
ESC, PAGE_UP, PAGE_DOWN = "\x1b", "\x1b[5~", "\x1b[6~"
JUMP = "↓ Jump to latest"
SIDEBAR = "Session "
PALETTE = "◆ Commands"
SOURCE = "fn limit() -> u32 {\n    10\n}\n"


class Endpoint(http.server.BaseHTTPRequestHandler):
    """A model that does what the last message asks."""

    release = threading.Event()
    models_wait = threading.Event()
    models_wait.set()
    prompts = []

    def log_message(self, *_):
        pass

    def do_GET(self):
        """Forty models, the first time slowly."""
        if not self.models_wait.is_set():
            self.models_wait.set()
            self.release.wait(20)
        found = self.path.endswith("/models")
        body = json.dumps({"data": [{"id": f"model-{n:02}"} for n in range(1, 41)]}).encode()
        try:
            self.send_response(200 if found else 404)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_POST(self):
        value = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        messages = [
            m for m in value["messages"]
            if m["role"] != "system" and not str(m.get("content") or "").startswith("[Buildog runtime")
        ]
        asked = max(i for i, m in enumerate(messages) if m["role"] == "user")
        prompt = str(messages[asked]["content"])
        self.prompts.append(prompt)
        if str(value["messages"][0]["content"]).startswith("Write a concise factual handoff"):
            self.release.wait(20)
        try:
            self.answer(prompt, called=sum(bool(m.get("tool_calls")) for m in messages[asked:]))
            self.wfile.write(b"data: [DONE]\n\n")
        except (BrokenPipeError, ConnectionResetError):
            pass

    def answer(self, prompt, called):
        command, _, rest = prompt.partition(" ")
        if command == "rows":
            first, last = map(int, rest.split())
            for start in range(first, last + 1, 20):
                self.say("".join(row(n) for n in range(start, min(start + 20, last + 1))))
        elif command == "trickle":
            for n in range(5001, 6000):
                if self.release.wait(0.02):
                    break
                self.say(row(n))
            self.say("\nTrickle ended.")
        elif called < len(calls := self.calls(command, rest)):
            name, arguments = calls[called]
            self.send({"tool_calls": [{
                "index": 0, "id": f"call_{len(self.prompts)}", "type": "function",
                "function": {"name": name, "arguments": json.dumps(arguments)},
            }]})
            return self.send({}, "tool_calls")
        elif calls:
            self.say(f"{command.capitalize()} answered.")
        else:
            self.say(f"Answer to {prompt}.")
        self.send({}, "stop")

    def calls(self, command, rest):
        """The tools to call for `command`, one after the other."""
        if command == "edit":
            return [
                ("read_file", {"path": "limit.rs"}),
                ("edit_file", {"path": "limit.rs", "old": "    10", "new": f"    {rest}"}),
            ]
        if command == "long_edit":
            body = "\n".join(f"pub const LINE_{n:02}: usize = {n};" for n in range(1, 28)) + "\n"
            return [("write_file", {"path": "big.rs", "content": body})]
        if command == "script":
            lines = [f"echo line {n:03}" for n in range(1, int(rest))]
            return [("shell", {"command": "\n".join([*lines, "echo the-end > ran.txt"])})]
        if command == "delegate":
            return [("subagent", {"description": "count rows", "prompt": f"rows {rest}",
                                  "background": False})]
        if command == "choose":
            options = [f"Option {n:02} " + "with a long reason " * 6 + f"end{n:02}"
                       for n in range(1, int(rest) + 1)]
            return [("ask_user", {"questions": [{"question": "Which one?", "options": options}]})]
        return []

    def say(self, text):
        self.send({"content": text})

    def send(self, delta, finish=None):
        event = {"choices": [{"delta": delta, "finish_reason": finish}]}
        self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        self.wfile.flush()


def row(n):
    # Formatted, since formatting is what makes a line cost something to draw.
    return f"- row {n:04} calls `limit()` in **src/limit.rs**\n"


class App:
    """The running app, with a person's hands and eyes."""

    def __init__(self, binary, root, port, args=("--auto",), size=(140, 40), stderr=None, env=None):
        self.terminal = Terminal(binary, root / "home", root / "work", color=True, args=args,
                                 stderr=stderr, env=env)
        self.terminal.resize(*size)
        self.screen = Screen(*size)
        self.seen = 0

    # Eyes

    def look(self, wait=0.01):
        self.terminal.drain(wait)
        new = bytes(self.terminal.output[self.seen:])
        self.seen += len(new)
        self.screen.feed(new)
        return bool(new)

    def watch(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.look()

    def until(self, what, seen, within=PROMPT):
        """Wait for `seen()` to hold, and return how long that took."""
        started = time.monotonic()
        while not seen():
            took = time.monotonic() - started
            assert took < within, f"{what}: not after {within}s. The screen:\n{self.screen.text()}"
            self.look()
        return time.monotonic() - started

    def shows(self, text, within=PROMPT):
        return self.until(f"expected {text!r}", lambda: self.screen.find(text), within)

    def hides(self, text, within=PROMPT):
        return self.until(f"expected no {text!r}", lambda: not self.screen.find(text), within)

    def rows(self):
        """The numbers of the transcript rows on the screen, top to bottom."""
        return [int(n) for n in re.findall(r"• row (\d{4})|- row (\d{4})", self.screen.text())
                for n in n if n]

    def top(self):
        rows = self.rows()
        return rows[0] if rows else None

    def box(self):
        """The first line of what the message box holds."""
        rows = [line.strip() for line in self.screen.lines()]
        inside = [row.startswith("▌ ") or row == "▌" for row in rows]
        assert any(inside), f"no message box:\n{self.screen.text()}"
        # It is below the messages, which have the same rail.
        row = len(rows) - 1 - inside[::-1].index(True)
        while row and inside[row - 1]:
            row -= 1
        # The sidebar is beside it.
        return re.split(r" {4,}", rows[row][1:].strip())[0]

    # Hands

    def press(self, keys):
        self.terminal.send(keys)

    def ask(self, prompt):
        self.press(prompt)
        self.until(f"typed {prompt!r}", lambda: self.box() == prompt)
        self.press("\r")

    def wheel(self, button, ticks=1):
        self.press(f"\x1b[<{button};30;12M" * ticks)

    def click(self, text):
        found = self.screen.find(text)
        assert found, f"nothing to click at {text!r}:\n{self.screen.text()}"
        x, y = found[0] + 1, found[1]
        self.press(f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m")

    def drag(self, x1, y1, x2, y2):
        """Press left button at (x1, y1), drag under ?1002h to (x2, y2), and release."""
        self.press(f"\x1b[<0;{x1};{y1}M\x1b[<32;{x2};{y2}M\x1b[<0;{x2};{y2}m")

    def leave(self):
        self.press("/exit\r")
        return self.terminal.expect("Saved. Continue with", timeout=8)

    # Things several scenarios start with

    def ready(self):
        self.shows("Ask Buildog", 20)
        return self

    def fill(self, first, last):
        self.ask(f"rows {first} {last}")
        self.shows(f"row {last:04}", 20)
        self.shows("Ask Buildog", 8)


def moved(app, before, lines, what):
    """The view goes exactly `lines` from `before`, and stays there."""
    app.until(what, lambda: app.top() == before + lines)
    app.watch(0.4)
    assert app.top() == before + lines, f"{what}: it went on to {app.top()} afterwards"


def scroll(start):
    """A long chat follows the wheel, the page keys and the jump button."""
    app = start().ready()
    for n in range(4):
        app.fill(n * 300 + 1, n * 300 + 300)
    bottom = app.top()
    app.wheel(WHEEL_UP)
    moved(app, bottom, -LINES_PER_TICK, "one tick up")
    app.wheel(WHEEL_UP, 40)
    moved(app, bottom, -41 * LINES_PER_TICK, "a flick up")
    app.wheel(WHEEL_DOWN, 20)
    moved(app, bottom, -21 * LINES_PER_TICK, "a flick down")
    app.press(PAGE_UP)
    moved(app, bottom, -21 * LINES_PER_TICK - 10, "Page Up")
    app.press(PAGE_DOWN)
    moved(app, bottom, -21 * LINES_PER_TICK, "Page Down")

    app.click(JUMP)
    app.hides(JUMP)
    assert app.top() == bottom, "the button did not go to the end"

    # Two seconds on the trackpad while the pointer moves, then typing.
    for tick in range(240):
        app.press(f"\x1b[<{WHEEL_UP};30;12M\x1b[<35;{30 + tick % 9};12M")
        app.look(1 / 120)
    app.press("still here")
    app.until("typing after scrolling", lambda: app.box() == "still here")
    place = app.top()
    app.watch(0.6)
    assert app.top() == place, "the view went on moving after the scrolling stopped"

    app.wheel(WHEEL_UP, 500)
    app.shows("rows 1 300")
    app.wheel(WHEEL_DOWN, 700)
    app.shows("row 1200")
    app.hides(JUMP)
    assert app.box() == "still here"


def streaming(start):
    """While an answer arrives, the reader keeps their place and can type."""
    app = start().ready()
    app.fill(1, 200)
    app.ask("trickle")
    app.shows("row 5010", 8)
    app.wheel(WHEEL_UP, 30)
    app.until("scrolling up", lambda: (app.top() or 9999) <= 200)
    app.watch(0.3)
    place = app.rows()
    app.watch(1.2)
    assert app.rows() == place, f"the text moved while being read: {place[:1]} to {app.rows()[:1]}"

    app.press("what next")
    app.until("typing during an answer", lambda: app.box() == "what next")
    app.press("\r")
    app.shows("↳ what next")
    app.shows("queued · ↑ edit")
    app.press("\x1b[A")
    app.until("up arrow recalls queued prompt", lambda: app.box() == "what next")
    app.hides("↳ what next")
    app.press("\x1b[D" * 4 + "is ")
    app.until("editing recalled prompt mid-line", lambda: app.box() == "what is next")
    app.press("\r")
    app.shows("↳ what is next")
    app.press("x")
    app.until("the box after queueing", lambda: app.box() == "x")
    app.press("\x7f")
    app.press("/rou")
    app.shows("/routing")
    app.press("\t")
    app.until("tab completed during turn", lambda: app.box() == "/routing")
    app.press(CTRL_U)
    app.hides("/routing")

    app.click(JUMP)
    app.hides(JUMP)
    newest = app.rows()[-1]
    app.until("following the answer again", lambda: app.rows() and app.rows()[-1] > newest)
    Endpoint.release.set()
    app.shows("Answer to what is next.", 8)


def queueing(start):
    """A draft typed during a turn completes, scrolls and outlives the turn."""
    app = start(size=(80, 24)).ready()
    app.ask("trickle")
    app.shows("row 5005", 8)
    app.press("/rou")
    app.shows("› /routing")
    app.press("\r")
    app.until("Enter completing", lambda: app.box() == "/routing")
    app.press(CTRL_U + "/mo")
    app.shows("› /model")
    app.press("\x1b[B")
    app.hides("› /model")
    app.press(CTRL_U)

    app.press("start " + "word " * 30 + "end")
    app.shows("word end")
    app.press("\x1b[H" + "re")
    app.until("its start", lambda: app.box().startswith("restart word"))
    app.press(CTRL_U)

    # The first of two starts while the second is taken back to be edited.
    app.press("trickle\r")
    app.shows("↳ trickle")
    app.press("second\r")
    app.shows("↳ second")
    app.press("\x1b[A")
    app.until("taking back", lambda: app.box() == "second")
    asked = len(Endpoint.prompts)
    while len(Endpoint.prompts) == asked:
        Endpoint.release.set()
        Endpoint.release.clear()
        app.look()
    app.shows("Running queued: trickle")
    app.shows("esc pause")
    app.hides("↳ trickle")
    assert app.box() == "second", app.screen.text()
    app.press("\r")
    Endpoint.release.set()
    app.shows("Answer to second.", 8)


def pausing(start):
    """Esc and Ctrl+C stop a turn, and what was typed is kept."""
    app = start().ready()
    for key in (ESC, CTRL_C):
        app.ask("trickle")
        app.shows("row 5010", 8)
        app.press("a thought")
        app.until("typing during an answer", lambda: app.box() == "a thought")
        app.press(key)
        app.shows("‖ Paused", 4)
        app.until("the draft after a pause", lambda: app.box() == "a thought")
        app.press(CTRL_U)
        app.shows("Ask Buildog")
        app.press("/cancel\r")
        app.shows("Pending turn cancelled")


def broken_mouse(start):
    """Pieces of mouse reports are neither typed nor taken for Esc."""
    pieces = "[<65;194;12M[<64;186;31\x1b[<64;143;23M[<64;180;50M"
    app = start().ready()
    assert 1003 not in app.screen.modes, "asks for every movement of the pointer"
    app.press(pieces)
    app.watch(0.2)
    app.press("a[b] text")
    app.until("typing after broken reports", lambda: app.box() == "a[b] text")
    app.press(CTRL_U)
    app.ask("trickle")
    app.shows("row 5010", 8)
    app.press(pieces)
    app.watch(0.5)
    assert "[<" not in app.screen.text(), app.screen.text()
    assert not app.screen.find("Paused"), "a broken report paused the turn"
    Endpoint.release.set()
    app.shows("Trickle ended.", 8)


def panels(start):
    """The sidebar, palette, menus and themes open, close and leave the draft."""
    app = start().ready()
    app.fill(1, 60)
    app.press("draft")
    app.shows(SIDEBAR)
    for toggle in (lambda: app.press(CTRL_B), lambda: app.click("^B")):
        toggle()
        app.hides(SIDEBAR)
        toggle()
        app.shows(SIDEBAR)
    for open_palette in (lambda: app.press(CTRL_K), lambda: app.click("^K")):
        open_palette()
        app.shows(PALETTE)
        app.press("/rou")
        app.shows("/routing")
        app.press(CTRL_U)
        app.press("nothing like it")
        app.shows("No matching commands")
        app.press("\r")
        app.watch(0.2)
        app.shows(PALETTE)
        app.press(CTRL_U)
        app.press("theme")
        app.shows("/theme")
        app.press(ESC)
        app.hides(PALETTE)
    app.press(CTRL_U)
    app.shows("Ask Buildog")

    app.press("/mod")
    app.shows("/model")
    app.press(CTRL_U)
    app.shows("Ask Buildog")
    for command, shown in (("/help", "/compact"), ("/status", "Compaction")):
        app.press(command + "\r")
        app.shows(shown)
        app.press("ok")
        app.until(f"typing after {command}", lambda: app.box() == "ok")
        app.press(CTRL_U)
    for name in ("daylight", "nord", "obsidian"):
        app.press(f"/theme {name}\r")
        app.shows(f"({name})")
        app.shows("Ask Buildog")
        app.shows(SIDEBAR)
    # A dialog over all of it, and back.
    app.press("/settings\r")
    app.shows("Pipeline settings")
    app.press(ESC)
    app.hides("Pipeline settings")
    app.shows(SIDEBAR)
    app.shows("Ask Buildog")
    app.wheel(WHEEL_UP, 5)
    app.shows(JUMP)


def tools(start):
    """Ctrl+O and Ctrl+T answer at once and leave the draft alone."""
    app = start().ready()
    app.ask("edit 20")
    app.shows("Edit answered.", 8)
    app.shows("Ask Buildog")
    app.shows("+1")
    app.press("draft")
    app.until("typing", lambda: app.box() == "draft")
    for key in (CTRL_O, CTRL_O, CTRL_T, CTRL_T):
        app.press(key)
        app.watch(0.2)
        assert app.box() == "draft", app.screen.text()
    app.click("^O")
    app.shows("^O hide")
    app.click("^O")
    app.hides("^O hide")
    assert app.box() == "draft", app.screen.text()


def approving(start, work):
    """An edit waits for an answer: no leaves the file, yes changes it."""
    app = start(args=()).ready()
    target = work / "limit.rs"
    app.ask("edit 20")
    app.shows("Type a letter, then Enter", 8)
    app.shows("limit.rs")
    assert target.read_text() == SOURCE, "edited before it was allowed"
    app.press("n\r")
    app.shows("Edit answered.", 8)
    app.shows("Ask Buildog")
    assert target.read_text() == SOURCE, "edited after a no"

    app.ask("edit 30")
    app.shows("Type a letter, then Enter", 8)
    app.press("q\r")
    app.shows("is not one of the choices")
    app.press("y\r")
    app.until("the edit", lambda: "30" in target.read_text(), 8)
    app.hides("Type a letter, then Enter")
    app.shows("Ask Buildog", 8)
    app.press("after")
    app.until("typing after an approval", lambda: app.box() == "after")


def approving_logged(start, work):
    """Approvals are still asked for with stderr going to a file."""
    app = start(args=(), stderr=work.parent / "debug.log").ready()
    app.ask("edit 20")
    app.shows("Type a letter, then Enter", 8)
    app.press("y\r")
    app.until("the edit", lambda: "20" in (work / "limit.rs").read_text(), 8)


def approving_once(start, work):
    """A single `buildog run` at a terminal asks before it edits."""
    app = start(args=("run", "edit 20"))
    app.shows("Type a letter, then Enter", 20)
    assert (work / "limit.rs").read_text() == SOURCE, "edited before it was allowed"
    app.press("y\r")
    app.until("the edit", lambda: "20" in (work / "limit.rs").read_text(), 8)


def long_approval(start, work):
    """A script longer than the screen can be read to its end before it is allowed."""
    app = start(args=()).ready()
    app.ask("script 120")
    app.shows("Type a letter, then Enter", 8)
    app.shows("echo line 001")
    app.shows("more below")
    app.shows("Deny")
    assert not app.screen.find("the-end")
    app.wheel(WHEEL_DOWN, 4)
    app.hides("echo line 001")
    app.press(PAGE_DOWN * 15)
    app.shows("echo the-end > ran.txt")
    app.shows("more above")
    app.press(PAGE_UP * 15)
    app.shows("echo line 001")
    # A short screen still shows the answers and says that there is more.
    app.terminal.resize(60, 14)
    app.screen.resize(60, 14)
    app.shows("more below")
    app.shows("Deny")
    app.shows("Type a letter, then Enter")
    assert not (work / "ran.txt").exists(), "ran before it was allowed"
    app.press("y\r")
    app.until("the script", lambda: (work / "ran.txt").exists(), 8)


def dialogs(start):
    """Dialogs follow the wheel, take a paste, and leave the chat as it was."""
    app = start().ready()
    for n in range(4):
        app.fill(n * 300 + 1, n * 300 + 300)
    chosen = lambda: re.search(r"› (model-\d\d)", app.screen.text())

    Endpoint.models_wait.clear()
    app.press("/model\r")
    app.shows("Loading models", 4)
    app.press(CTRL_C)
    app.shows("Model unchanged")
    Endpoint.release.set()

    app.press("/model\r")
    app.shows("model-01", 8)
    app.press("\x1b[<65;194;12M\x1b[<65;194;1\x1b[<65;30;12M")
    app.until("the wheel moves the highlight", chosen)
    # Two seconds on the trackpad, then a key.
    for _ in range(240):
        app.wheel(WHEEL_DOWN)
        app.look(1 / 120)
    app.press("/")
    app.shows("type to filter")
    app.press("\x1b[200~model-33\n\x1b[201~")
    app.shows("/model-33")
    app.hides("model-01")
    app.press(ESC)
    app.hides("type to filter")
    app.press("\x1b[200~q\x1b[201~")
    app.watch(0.3)
    app.shows("/ filter")
    app.press(ESC)
    app.hides("/ filter")
    app.shows("row 1200")
    app.shows("Ask Buildog")

    app.ask("delegate 2001 2120")
    app.shows("Delegate answered.", 20)
    app.shows("Ask Buildog")
    app.press("/tasks\r")
    app.shows("Subagent tasks")
    app.press("\r")
    app.shows("esc back")
    app.press("\x1b[F")
    app.shows("row 2120")
    app.wheel(WHEEL_UP, 20)
    app.shows("row 2050")
    app.press(ESC)
    app.hides("esc back")
    app.press(ESC)
    app.shows("Ask Buildog")
    assert 2004 in app.screen.modes, "a paste in the chat would send at its first new line"


def questions(start):
    """Long options are readable, and neither a paste nor the mouse breaks an answer."""
    app = start(size=(100, 24)).ready()
    app.ask("choose 10")
    app.shows("Which one?", 8)
    app.shows("end01")
    app.shows("more below")
    app.press("\x1b[B" * 9)
    app.shows("Option 10")
    app.shows("end10")
    app.press("\x1b[<65;30;12\x1b[<65;30;12M")
    app.watch(0.3)
    app.shows("end10")
    app.press("o\r")
    app.shows("Enter custom answer:")
    app.press("\x1b[200~pasted " + "words " * 20 + "last\x1b[201~")
    app.shows("words last")
    app.press("\r")
    app.shows("Choose answered.", 8)


def compacting(start):
    """Ctrl+C stops a compaction that a message is waiting for."""
    app = start().ready()
    app.fill(1, 400)
    app.fill(401, 800)
    app.press("/compact\r")
    app.shows("Compacting", 8)
    app.ask("hello")
    app.shows("Summarizing context", 8)
    app.press("later")
    app.shows("later")
    app.press(CTRL_C)
    app.shows("Answer to hello.", 8)
    app.until("the typed words", lambda: app.box() == "later", 8)


def resuming(start):
    """A chat left with /exit opens again, scrolls, and goes on."""
    app = start().ready()
    app.fill(1, 200)
    app.leave()
    for mode in (1000, 1006, 1049, 2004):
        app.until(f"mode {mode} is off after leaving", lambda: mode not in app.screen.modes)
    printed = lambda: re.search(rb"resume (\w+)\s", bytes(app.terminal.output))
    app.until("how to resume is printed", printed)
    session = printed().group(1).decode()
    app = start(args=("resume", session, "--auto")).ready()
    app.shows("row 0200")
    bottom = app.top()
    app.wheel(WHEEL_UP, 10)
    moved(app, bottom, -10 * LINES_PER_TICK, "scrolling a resumed chat")
    app.ask("hello")
    app.shows("Answer to hello.", 8)


def resizing(start):
    """The layout fits any window, and the chat is still there afterwards."""
    app = start().ready()
    app.fill(1, 200)
    app.press("draft")
    for size in ((80, 24), (54, 20), (244, 59), (108, 30), (140, 40)):
        app.look()
        app.screen.resize(*size)
        app.terminal.resize(*size)
        app.until(f"the draft at {size}", lambda: app.screen.find("▌ draft"))
        app.shows("row 0200")
        if size[0] >= 120:
            app.shows(SIDEBAR)
        elif size[0] < 108:
            app.hides(SIDEBAR)
    app.wheel(WHEEL_UP, 3)
    app.shows(JUMP)


def slash_commands(start):
    """Slash commands route through TUI output and persist across redraws."""
    app = start().ready()
    checks = [
        ("/schedule", "Schedules"),
        ("/memory status", "Memory"),
        ("/connect", "/connect <preset> [name]"),
        ("/routing reset", "No routing overrides to reset."),
        ("/review lesson check edge cases", "Added to"),
    ]
    for command, expected in checks:
        app.ask(command)
        app.shows(expected, 8)
        # Trigger a redraw via composer typing + sidebar toggle and verify output persists.
        app.press("redraw-check")
        app.until("composer drew", lambda: app.box() == "redraw-check")
        app.press(CTRL_U)
        app.press(CTRL_B)
        app.watch(0.15)
        app.press(CTRL_B)
        app.shows(expected, 4)


def mouse_protocols(start):
    """?1002h sidebar drag-resize, clickable palette/sidebar rows, copy-on-select OSC 52, OSC 8/9;4, and scrollbar scrub."""
    app = start(env={"TERM_PROGRAM": "ghostty", "COLORTERM": "truecolor"}).ready()
    assert 1002 in app.screen.modes, f"expected ?1002h drag tracking: {app.screen.modes}"
    assert 1003 not in app.screen.modes, "must never enable ?1003h all-motion tracking"
    assert 2031 in app.screen.modes, f"expected ?2031h theme sync: {app.screen.modes}"

    # 1. Drag-to-resize Mission Control sidebar divider (`▏`).
    div = app.screen.find("▏")
    assert div, f"no sidebar divider:\n{app.screen.text()}"
    div_x, div_y = div
    app.drag(div_x, div_y + 2, div_x - 10, div_y + 2)
    app.until("sidebar widened via drag", lambda: (app.screen.find("▏") or (999, 0))[0] < div_x)
    wider_x = app.screen.find("▏")[0]
    assert wider_x <= div_x - 6, f"expected divider to move left from {div_x}, got {wider_x}"

    # 2. Clickable Command Palette row.
    app.press(CTRL_K)
    app.shows(PALETTE)
    app.press("se")
    app.shows("› /se")
    app.shows("/settings")
    app.click("/settings")
    app.shows("› /settings")
    app.press(ESC)
    app.hides(PALETTE)

    # 3. Edit a file to populate sidebar Files + inline diff + OSC 8 + OSC 9;4.
    app.ask("edit 25")
    app.shows("Edit answered.", 8)
    app.shows("Ask Buildog")
    raw = bytes(app.terminal.output)
    assert b"\x1b]8;;file://" in raw, "expected OSC 8 file:// hyperlink in raw output"
    assert b"\x1b]9;4;3\x07" in raw and b"\x1b]9;4;0\x07" in raw, "expected OSC 9;4 indeterminate+clear"

    # 4. Copy-on-select mouse drag emits OSC 52 + toast.
    pos = app.screen.find("Edit answered.")
    assert pos, f"missing transcript line:\n{app.screen.text()}"
    app.drag(pos[0], pos[1], pos[0] + 12, pos[1])
    app.shows("Copied ", 4)
    assert b"\x1b]52;c;" in bytes(app.terminal.output), "expected OSC 52 clipboard sequence"

    # 5. Clickable sidebar file row attaches @limit.rs into composer.
    lines = app.screen.lines()
    sidebar_click = None
    for row_idx, line in enumerate(lines):
        sep = line.find("▏")
        if sep >= 0:
            found = line.find("limit.rs", sep)
            if found >= 0:
                sidebar_click = (found + 2, row_idx + 1)
                break
    assert sidebar_click, f"no limit.rs row in sidebar:\n{app.screen.text()}"
    sx, sy = sidebar_click
    app.press(f"\x1b[<0;{sx};{sy}M\x1b[<0;{sx};{sy}m")
    app.until("clicked sidebar file attached @limit.rs", lambda: "@limit.rs" in app.box())
    app.press(CTRL_U)

    # 6. Interactive scrollbar scrubbing jumps toward the top of a long transcript.
    app.fill(1, 300)
    bottom = app.top()
    sb_x = app.screen.find("▏")[0] - 1
    app.press(f"\x1b[<0;{sb_x};4M\x1b[<0;{sb_x};4m")
    app.until("scrollbar click scrolled up", lambda: (app.top() or 9999) < bottom - 20)

    # 7. Clean mode teardown on /exit.
    app.leave()
    for mode in (1000, 1002, 1006, 1049, 2004, 2031):
        app.until(f"mode {mode} off after leaving", lambda m=mode: m not in app.screen.modes)


def approving_diff_protocols(start, work):
    """Clickable approval [y], inline diff expand/collapse, [unified]<->[split] toggle, and DEC 2031 hot-swap."""
    app = start(args=(), env={"TERM_PROGRAM": "ghostty", "COLORTERM": "truecolor"}).ready()
    app.ask("long_edit")
    app.shows("Type a letter, then Enter", 8)
    assert not (work / "big.rs").exists(), "wrote file before approval"
    # Click [y] Allow inside the approval modal instead of typing y + Enter.
    app.click("[y]")
    app.until("file written after clicking [y]", lambda: (work / "big.rs").exists(), 8)
    app.shows("Long_edit answered.", 8)
    app.shows("Ask Buildog")

    # Diff > 16 lines starts truncated with clickable expand footer and [split] on wide terminals.
    app.shows("click to expand")
    app.shows("[split]")
    app.click("click to expand")
    app.shows("collapse diff")
    app.shows("LINE_27")
    app.click("collapse diff")
    app.shows("click to expand")

    # Toggle side-by-side split vs unified diff mode via click and Ctrl+].
    app.click("[split]")
    app.shows("[unified]")
    app.press("\x1d")  # Ctrl+]
    app.shows("[split]")

    # Live DEC 2031 OS light/dark reports swap theme without leaking into composer.
    app.press("\x1b[?997;2n")
    app.watch(0.15)
    app.press("\x1b[?997;1n")
    app.watch(0.15)
    assert "997" not in app.screen.text(), f"DEC 2031 leaked into screen:\n{app.screen.text()}"
    app.shows("Ask Buildog")


SCENARIOS = {f.__name__: f for f in (
    scroll, streaming, queueing, pausing, broken_mouse, panels, tools, approving,
    approving_logged, approving_once, long_approval,
    dialogs, questions, compacting, resuming, resizing, slash_commands,
    mouse_protocols, approving_diff_protocols,
)}


def run(binary, name):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Endpoint)
    server.daemon_threads = True
    apps = []
    with tempfile.TemporaryDirectory(prefix="builder-screen-") as directory:
        root = Path(directory).resolve()
        (root / "home").mkdir()
        (root / "work").mkdir()
        (root / "work/limit.rs").write_text(SOURCE)
        (root / "home/config.toml").write_text(f'''default_profile = "local"
[profiles.local]
base_url = "http://127.0.0.1:{server.server_port}/v1"
model = "screen-test"
context_tokens = 400000
max_output_tokens = 4096
''')

        def start(**options):
            for app in apps:
                app.terminal.close()
            apps[:] = [App(binary, root, server.server_port, **options)]
            return apps[0]

        # The fork comes first; Python threads do not survive one.
        threading.Timer(0.3, server.serve_forever).start()
        scenario = SCENARIOS[name]
        try:
            scenario(start, root / "work") if "approv" in name else scenario(start)
        finally:
            Endpoint.release.set()
            for app in apps:
                app.terminal.close()
            server.shutdown()


def main():
    binary = str(Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/buildog").resolve())
    names = sys.argv[2:] or list(SCENARIOS)
    if len(names) == 1:
        run(binary, names[0])
        return
    # The first start of a new binary can be slow, so nobody is timed on it.
    subprocess.run([binary, "--version"], check=True, stdout=subprocess.DEVNULL)
    failed = []
    for at in range(0, len(names), 3):
        group = [(n, subprocess.Popen([sys.executable, "-W", "ignore", __file__, binary, n],
                                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True))
                 for n in names[at:at + 3]]
        for name, process in group:
            output = process.communicate()[0]
            if process.returncode:
                failed.append(name)
                print(f"FAIL: {name}\n{output}")
            else:
                print(f"PASS: {SCENARIOS[name].__doc__.splitlines()[0]}")
    if failed:
        sys.exit(f"Failed: {', '.join(failed)}")


if __name__ == "__main__":
    main()
