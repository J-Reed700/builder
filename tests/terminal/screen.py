"""What a terminal would show after the output of the full-screen interface."""
import codecs
import re
import unicodedata

SEQUENCE = re.compile(
    r"\x1b(?:\[(?P<args>[0-9;:?<>=]*)(?P<intermediate>[ -/]*)(?P<final>[@-~])"
    r"|\][^\x07\x1b]*(?:\x07|\x1b\\)|[()][A-Z0-9]|[=>78cM])"
)


def cells(char):
    if unicodedata.combining(char) or unicodedata.category(char) in ("Cf", "Me", "Mn"):
        return 0
    return 2 if unicodedata.east_asian_width(char) in "WF" else 1


class Screen:
    """The part of a terminal that the interface uses: absolute moves, erasing,
    and private modes. Any other cursor movement is an error, so that this never
    quietly shows something a real terminal would not."""

    def __init__(self, columns, rows):
        self.modes = set()
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.pending = ""
        self.resize(columns, rows)

    def resize(self, columns, rows):
        self.columns, self.height = columns, rows
        self.grid = [[" "] * columns for _ in range(rows)]
        self.x = self.y = 0

    def feed(self, data):
        text = self.pending + self.decoder.decode(data)
        self.pending = ""
        # Like a terminal, show a synchronized update only once it is complete.
        begun = text.rfind("\x1b[?2026h")
        if begun >= 0 and "\x1b[?2026l" not in text[begun:]:
            held = text[begun:]
            text = text[:begun]
        else:
            held = ""
        at = 0
        while at < len(text):
            char = text[at]
            if char == "\x1b":
                found = SEQUENCE.match(text, at)
                if not found:
                    assert len(text) - at < 4096, f"unknown sequence {text[at:at + 20]!r}"
                    self.pending = text[at:] + held
                    return
                if found["final"]:
                    self.control(found["args"], found["final"])
                at = found.end()
                continue
            at += 1
            if char == "\r":
                self.x = 0
            elif char == "\n":
                self.y = min(self.y + 1, self.height - 1)
            elif char >= " ":
                self.put(char)
        self.pending = held

    def put(self, char):
        width = cells(char)
        if width == 0 or self.x + width > self.columns:
            return
        self.grid[self.y][self.x] = char
        if width == 2:
            self.grid[self.y][self.x + 1] = ""
        self.x += width

    def control(self, args, final):
        numbers = [int(n) if n.isdigit() else 0 for n in args.split(";")]
        if final == "H":
            row, column = (numbers + [1])[:2] if args else (1, 1)
            self.y = min(max(row, 1), self.height) - 1
            self.x = min(max(column, 1), self.columns) - 1
        elif final == "K":
            assert numbers[0] == 0, f"unsupported erase {args!r}"
            self.grid[self.y][self.x:] = [" "] * (self.columns - self.x)
        elif final == "J":
            top = 0 if numbers[0] == 2 else self.y + 1
            assert numbers[0] in (0, 2), f"unsupported erase {args!r}"
            if numbers[0] == 0:
                self.grid[self.y][self.x:] = [" "] * (self.columns - self.x)
            for row in range(top, self.height):
                self.grid[row] = [" "] * self.columns
        elif final in "hl" and args.startswith("?"):
            for mode in args[1:].split(";"):
                (self.modes.add if final == "h" else self.modes.discard)(int(mode))
        else:
            assert final not in "ABCDEFGLMPSTXd@fr", f"unsupported control {args}{final}"

    def lines(self):
        return ["".join(row).rstrip() for row in self.grid]

    def text(self):
        return "\n".join(self.lines())

    def find(self, text):
        """The 1-based column and row of `text`, or None."""
        for y, row in enumerate(self.grid):
            line = "".join(row)
            at = line.find(text)
            if at >= 0:
                return sum(cells(c) for c in line[:at]) + 1, y + 1
        return None
