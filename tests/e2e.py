#!/usr/bin/env python3
"""Drive rex-tui in a real terminal (tmux) against a private Rex server.

Usage: cargo build && python3 tests/e2e.py [main | moving | closing | failing]
Needs `rex` and `tmux`, and `sshd` for the part about other machines. Your own Rex and tmux servers are not touched.
"""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BINARY = ROOT / "target/debug/rex-tui"
SSHD_PATH = f"{os.environ['PATH']}:/usr/sbin:/sbin"
AGENT = r"""#!/bin/bash
report() { printf '\e]7501;state=%s:app=pi\e\\' "$1"; }
report idle; echo ready
while read -r line; do
  case "$line" in
    work) report working; sleep 1; report idle ;;
    finish) report working; sleep 1; report done ;;
    block) report blocked ;;
  esac
done
"""
# Prints the bytes of each key. Its argument turns keyboard modes on.
KEYS = """#!/bin/bash
stty raw -echo; printf "$1keys:"
while true; do dd bs=64 count=1 2>/dev/null | od -An -tx1 | tr -d '\\n'; done
"""
FZF = "#!/bin/sh\necho 'a file.txt'\n"
NVIM = """#!/bin/sh
echo "nvim in $(basename "$PWD"): $2"; read -r line
"""


class Harness:
    def __init__(self, home: Path):
        self.home = home
        self.runtime = home / "run"
        self.runtime.mkdir(mode=0o700)
        self.tmux = ["tmux", "-S", str(home / "tmux.sock"), "-f", "/dev/null"]
        kept = {k: v for k, v in os.environ.items() if not k.startswith(("REX_", "TMUX", "XDG_", "DBUS_"))}
        self.env = {
            **kept, "HOME": str(home), "USER": "tester", "SHELL": "/bin/bash", "LANG": "C.UTF-8",
            # Without XDG_RUNTIME_DIR, Rex would use /run/user/<uid>: your own server.
            "TMPDIR": str(self.runtime), "XDG_RUNTIME_DIR": str(self.runtime), "TERM": "xterm-256color", "PATH": f"{home}/bin:{kept['PATH']}",
        }

    def run(self, *command: str) -> str:
        done = subprocess.run(command, env=self.env, capture_output=True, text=True, timeout=20)
        if done.returncode:
            raise RuntimeError(f"{command}: {done.stderr}")
        return done.stdout

    def start(self, arguments: str) -> None:
        self.run(*self.tmux, "new-session", "-d", "-x", "120", "-y", "30",
                 f"env -u TMUX TERM=xterm-256color {BINARY} {arguments}; echo EXIT $?; sleep 99")
        for option in (["-g", "status", "off"], ["-s", "escape-time", "0"], ["-g", "prefix", "None"]):
            self.run(*self.tmux, "set-option", *option)

    def end(self) -> None:
        """Stop tmux, and wait, as a client that comes too early would reach the server that is leaving."""
        server = int(self.run(*self.tmux, "display-message", "-p", "#{pid}"))
        self.run(*self.tmux, "kill-server")
        deadline = time.monotonic() + 5
        while Path(f"/proc/{server}").exists() and time.monotonic() < deadline:
            time.sleep(0.02)

    def keys(self, *keys: str) -> None:
        self.run(*self.tmux, "send-keys", *keys)

    def prefix(self, *keys: str) -> None:
        self.keys("C-Space", *keys)

    def mouse(self, *reports: str) -> None:
        for report in reports:
            self.run(*self.tmux, "send-keys", "-l", f"\x1b[{report}")

    def screen(self, *options: str) -> list[str]:
        return self.run(*self.tmux, "capture-pane", "-p", *options).split("\n")

    def expect(self, what: str, pattern: str, line: int | None = None) -> None:
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            lines = self.screen()
            text = "\n".join(lines) if line is None else lines[line]
            if re.search(pattern, text, re.MULTILINE):
                print(f"ok    {what}")
                return
            time.sleep(0.03)
        print(f"FAIL  {what}: no match for {pattern!r}\n" + "\n".join(self.screen()))
        sys.exit(1)

    def close(self, what: str) -> None:
        """Escape from a list or menu. A key sent before it is gone would arrive as Alt and that key."""
        self.keys("Escape")
        self.expect(what, r"\A(?![\s\S]*┌ \w)")

    def status(self, what: str, pattern: str) -> None:
        self.expect(what, pattern, line=29)


def scenario(t: Harness) -> None:
    project = t.home / "project"
    project.mkdir()
    t.run("rex", "server", "start")

    t.start("new work")
    t.status("status line shows session, window, pane and user", r"^ work:0\.1 .* tester ")
    t.keys("cd ~/project", "Enter")
    t.status("tab follows the shell's directory", r" 0 . project ")

    t.prefix("|")
    t.status("prefix | splits", r"^ work:0\.2 ")
    t.keys("pwd", "Enter")
    t.expect("a split starts in the same directory", r"│/.*/project$")
    t.prefix("-")
    t.expect("borders join", r"├─+$")
    # No wait: keys typed right after a split must reach the new pane.
    t.keys("C-M-Left", "echo left-$((40+2))", "Enter")
    t.expect("C-M-Left focuses left, and typing follows", r"^left-42 +│")

    t.prefix("H")
    t.expect("prefix H moves the border by five", r"^.{54,55}│", line=0)
    t.mouse("<0;56;5M", "<32;41;5M", "<0;41;5m")
    t.expect("dragging moves the border", r"^.{40}│", line=0)
    t.prefix("z")
    t.expect("prefix z zooms", r"^[^│]*$", line=0)
    t.status("the status line says so", r"^ work:0\.\d Z ")
    t.prefix("z")

    t.keys("clear; seq 1 100", "Enter")
    t.expect("output scrolls", r"^100 ")
    t.prefix("[")
    t.keys("/", "15", "Enter", "?", "42", "Enter")
    t.expect("copy mode searches", r"^42 ")
    t.keys("v", "l", "y")
    t.prefix("]")
    t.expect("v, y and prefix ] copy and paste", r"\$ 42 +│")
    t.keys("C-c")

    # Neovim scrolls one of two windows this way, relying on Rex's terminfo.
    t.keys("clear; printf 'one|1\\ntwo|2\\nend|3\\n\\033[?69h\\033[5;9s\\033[1;3r\\033[S\\033[r\\033[?69l\\033[5H'", "Enter")
    t.expect("scrolling between margins leaves the text beside them", r"^one\|2 .*\ntwo\|3 .*\nend\| ")

    t.keys("clear; printf '\\033[4:3m\\033[58:2::255:80:80mcurly\\033[0m\\n'", "Enter")
    t.expect("text with an undercurl shows", r"^curly ")
    line = next(line for line in t.screen("-e") if "curly" in line)
    assert "4:3" in line and re.search(r"58[:;]2[:;]+255[:;]80[:;]80", line), repr(line)
    print("ok    its kind and colour are kept")
    t.keys("clear; printf '⚠️|\\n👨‍💻|\\n\\033[2;5Hx\\n'", "Enter")
    t.expect("text after an emoji is in Rex's column", r"^⚠\ufe0f? ?\|.*\n👨\S*\| x")
    # Newer versions of tmux, like Kitty, erase an emoji when half of it is.
    t.keys("clear; echo hello; sleep 0.3; printf '\\033[1;1H⚠️|\\n'", "Enter")
    t.expect("an emoji can replace other text", r"^⚠\ufe0f? ?\|lo ")
    # A program that draws its own cursor hides the real one, but input methods need its place.
    t.keys("clear; printf '\\033[?25l\\033[15;1Hbottom\\033[5;10H'; sleep 1; printf '\\033[?25h\\033[16;1H'", "Enter")
    t.expect("a program hides the cursor", r"^bottom ")
    position = t.run(*t.tmux, "display-message", "-p", "#{cursor_x},#{cursor_y} #{cursor_flag}")
    assert position.strip() == "9,4 0", position
    print("ok    and the outer cursor follows it")
    # The list's left border is in column 6, the second half of a character.
    t.keys("clear; printf 'x中文字体边界\\n%.0s' 1 2 3 4 5 6; echo", "Enter")
    t.expect("wide text shows", r"^x中文字体边界 ")
    t.prefix("s")
    t.expect("a list's border replaces half a character", r"^x中文 │")
    t.keys("新建测试会话一二三四五六七八九十甲乙丙丁")
    t.expect("wide text that is cut ends with an ellipsis", r"New session \"新建\S*… ?│")
    t.close("escape closes the list")
    # Terminals with the Kitty keyboard protocol report C-[ and the like as keys of their own.
    t.prefix("s")
    t.expect("the session list opens", r"┌ Sessions ")
    t.mouse("91;5u")
    t.expect("C-[ closes it like Escape", r"\A(?![\s\S]*┌ \w)")
    t.prefix("r")
    t.status("a prompt opens", r"^\(rename-window\)")
    t.mouse("91;5u")
    t.status("C-[ closes that too", r"^ work:")
    t.prefix("C")
    t.status("a session for keys opens", r"^ (?!work)\S+:0\.1 ")
    t.keys("clear; keys '\\033[>1u'", "Enter")
    t.expect("a program with the Kitty keyboard protocol reads keys", r"^keys:")
    for key in ("91;5u", "105;5u"):
        t.mouse(key)
        time.sleep(0.1)
    t.expect("C-[ and C-i reach it as pressed", r"^keys: 1b 5b 39 31 3b 35 75 1b 5b 31 30 35 3b 35 75")
    t.prefix("x")
    t.status("back to the first session", r"^ work:0\.")
    # tmux does not show images, but the text around one must be in place.
    t.keys("clear; printf 'a\\033_Ga=T,f=24,s=1,v=1,c=3,r=2,q=2;AAAA\\033\\\\b\\n'", "Enter")
    t.expect("an image moves the text after it", r"^a +│.*\n    b +│")

    t.prefix("c")
    t.status("prefix c opens a window", r"^ work:1\.1 ")
    t.prefix("Enter")
    t.expect("prefix Enter splits a wide pane side by side", r"^ *│", line=20)
    t.prefix("|")
    t.expect("a third pane makes the last one narrow", r"│.*│", line=20)
    t.prefix("z")
    t.status("and it is zoomed", r"^ work:1\.\d Z ")
    t.prefix("Enter")
    t.expect("prefix Enter goes by the size without the zoom, and splits it top and bottom", r"│.*├─+$")
    t.prefix("e")
    t.keys("y")
    t.expect("one pane is left", r"^[^│]*$", line=3)
    t.prefix("r")
    t.keys("C-u", "logs", "Enter")
    t.status("prefix r renames it", r" 1 . logs ")
    t.keys("M-S-Left")
    t.status("M-S-Left moves it", r" 0 . logs .* 1 . project ")
    t.keys("M-1")
    t.status("M-1 selects a window", r"^ work:1\.")
    t.prefix("e")
    t.status("prefix e asks first", r"^kill all other panes\? \(y/n\)")
    t.keys("y")
    t.expect("y kills the other panes", r"^[^│]*$", line=3)

    t.prefix("F")
    t.expect("prefix F opens the chosen file", r"│nvim in project: a file\.txt")
    t.keys("Enter")
    t.expect("and closes with the editor", r"\A(?!.*nvim in)[\s\S]*\Z")

    t.prefix("i")
    t.expect("prefix i starts Pi, without its directory too", r"│ready ")
    t.keys("C-M-d")
    t.expect("C-M-d closes the popup", r"^[^│]*$", line=3)
    t.run("rex", "kill", "agent-pi-alyn")

    for directory in ("project/.git", "project/src", "other/project/.git"):
        (t.home / directory).mkdir(parents=True)
    t.prefix("A")
    t.expect("prefix A shows the launch menu", r"┌ Launch agent ┐")
    t.close("escape closes it")
    t.keys("M-A")
    t.expect("M-A shows it too", r"┌ Launch agent ┐")
    t.keys("1")
    t.expect("the agent opens in a popup", r"│ready ")
    t.expect("the popup has its own status line", r"│ agent-project:0\.1 .* 0 . pi-1 ", line=26)
    t.keys("work", "Enter")
    t.keys("C-M-d")
    t.status("a working agent shows in the status line", r"agents 1[🌑-🌘]")
    t.status("finished work shows as done until seen", r"agents 1✓")
    t.keys("M-a")
    t.expect("the picker lists and previews it", r"● done +pi-1 .*│")
    t.keys("Enter")
    t.expect("opening it", r"│ agent-project:0\.1 ")
    t.keys("block", "Enter")
    t.expect("a blocked agent shows in the status line", r"agents 1●")
    t.prefix("a")
    t.keys("C-r")
    t.status("bulk kill spares a blocked agent", r"No idle or finished agent")
    t.keys("C-x")
    t.expect("ctrl-x kills it", r"0/0")
    t.expect("an empty list says what to do", r"No agents running\. M-A launches one\.")
    t.keys("M-A")
    t.expect("and M-A does it there too", r"┌ Launch agent ┐")
    t.close("escape closes the menu")

    def sessions() -> list[str]:
        return [session["label"] for session in json.loads(t.run("rex", "ls", "--json"))["sessions"]]

    def wait_for_sessions(what: str, expected: list[str]) -> None:
        deadline = time.monotonic() + 5
        while sessions() != expected:
            assert time.monotonic() < deadline, f"{what}: {sessions()}"
            time.sleep(0.05)
        print(f"ok    {what}")

    def launch() -> None:
        t.keys("M-A")
        t.expect("the launch menu opens", r"┌ Launch agent ┐")
        t.keys("1")

    wait_for_sessions("the agents' session ends with its last agent", ["work"])
    t.run("rex", "new", "agent-pi-9", "--", "sleep", "1")
    wait_for_sessions("also when it isn't shown", ["work"])
    launch()
    t.expect("an agent opens", r"│ agent-project:0\.1 .* 0 . pi-1 ", line=26)
    t.keys("C-M-d")
    t.expect("the popup closes", r"^[^│]*$", line=12)
    t.keys("cd src", "Enter")
    t.status("a shell goes deeper into the repository", r" . src ")
    launch()
    t.expect("its agents share a session", r"│ agent-project:1\.1 .* 0 . pi-1 .* 1 . pi-2 ", line=26)
    t.keys("work", "Enter")
    t.expect("the new one works", r"│working|│work ")
    t.keys("C-M-d")
    t.expect("the popup closes", r"^[^│]*$", line=12)
    t.keys("cd ~/other/project", "Enter")
    t.expect("a shell goes to another repository", r"other/project")
    launch()
    t.expect("which gets its own session", r"│ agent-other/project:0\.1 .* 0 . pi-1 ", line=26)
    wait_for_sessions("also when it has the same name", ["work", "agent-project", "agent-other/project"])
    t.keys("M-a")
    t.expect("the picker names the repositories", r"pi-1 +other/project ")
    t.keys("pi-2", "Enter")
    t.expect("and goes from one to the other", r"│ agent-project:1\.1 ", line=26)
    t.keys("echo", "Enter")
    t.keys("M-a")
    t.expect("the picker opens", r"┌ Agent sessions ")
    t.keys("pi-2", "C-x")
    t.expect("killing the shown agent", r"0/2")
    t.close("the picker closes")
    t.expect("and so did the popup", r"^[^│]*$", line=12)
    launch()
    t.expect("a further agent joins its repository", r"│ agent-other/project:1\.1 .* pi-2 ", line=26)
    t.keys("C-M-d")
    t.expect("the popup closes", r"^[^│]*$", line=12)
    t.prefix("s")
    t.expect("the session list opens", r"work \(attached\) +\d window[\s\S]*agent-other/project +2 windows ")
    t.keys("agent-other", "C-x")
    t.status("it asks before killing several agents", r"^kill-session agent-other/project \(2 windows\)\? \(y/n\)")
    t.keys("n")
    t.close("the session list closes")
    t.keys("M-a")
    t.expect("no keeps them", r"3/3")
    t.close("the picker closes")
    t.prefix("s")
    t.expect("the session list opens again", r"agent-other/project +2 windows ")
    t.keys("agent-other", "C-x")
    t.status("it asks again", r"^kill-session agent-other/project \(2 windows\)\? \(y/n\)")
    t.keys("y")
    wait_for_sessions("yes kills them, and only them", ["work", "agent-project"])
    t.close("the session list closes")
    t.run("rex", "kill", "agent-project")
    t.keys("cd ~/project; clear", "Enter")
    t.expect("back to the first repository", r"\A\S*\$ *\n\n")

    t.keys("C-Space")
    t.expect("the prefix shows its keys", r"0…9 ➜ Switch to window +.*\n[\s\S]*^ C-Space +esc close  \? all keys")
    t.status("above the status line", r"^ work:1\.1 ")
    t.keys("Escape")
    t.expect("escape closes them", r"\A(?![\s\S]*➜)")
    t.keys("C-Space")
    t.expect("they show again", r"z ➜ Zoom pane")
    t.keys("z")
    t.status("a key works while they show", r"^ work:1\.1 Z ")
    t.expect("and closes them", r"\A(?![\s\S]*➜)")
    t.prefix("z")
    t.status("a quick key works too", r"^ work:1\.1 (?!Z)")

    t.prefix("M")
    t.expect("prefix M starts layout mode", r"^ LAYOUT +esc leave  \? all keys  hjkl focus  HJKL resize ", line=28)
    t.keys("|")
    t.status("its keys need no prefix", r"^ work:1\.2 ")
    t.expect("a split shows", r"^.{59,60}│", line=0)
    t.keys("H", "H")
    t.expect("one key after the other", r"^.{49,55}│", line=0)
    t.keys("-")
    t.status("another split", r"^ work:1\.3 ")
    t.keys("h")
    t.status("h goes left", r"^ work:1\.1 ")
    t.keys("q", "a", "Space", "z")
    t.status("other keys do nothing, and z zooms", r"^ work:1\.1 Z ")
    t.expect("nothing was typed", r"\$ *$", line=0)
    t.keys("z", "?")
    t.expect("? lists the keys", r"┌ Rex keybindings ")
    t.close("escape closes the list")
    t.expect("but not the mode", r"^ LAYOUT ", line=28)
    t.keys("l")
    t.status("l goes right", r"^ work:1\.[23] ")
    t.keys("x")
    t.expect("x kills a pane", r"\A(?![\s\S]*├)")
    t.keys("Escape")
    t.expect("escape leaves the mode", r"\A(?![\s\S]* LAYOUT )")
    t.keys("echo typed", "Enter")
    t.expect("and typing reaches the pane again", r"(^|│)typed ")
    t.prefix("M")
    t.expect("the mode starts again", r"^ LAYOUT ", line=28)
    t.prefix("r")
    t.status("something to type in opens", r"^\(rename-window\)")
    t.close("and closes")
    t.expect("which ended the mode", r"\A(?![\s\S]* LAYOUT )")
    t.prefix("M")
    t.expect("the mode starts once more", r"^ LAYOUT ", line=28)
    t.mouse("<0;3;29M", "<0;3;29m")
    t.expect("a click on its line leaves it", r"\A(?![\s\S]* LAYOUT )")
    t.prefix("e")
    t.status("the other pane can go", r"^kill all other panes")
    t.keys("y")
    t.expect("one pane is left", r"^[^│]*$", line=3)

    t.keys("clear; cat -v", "Enter")
    t.expect("a program waits for keys", r"\A(?!.*cat)")
    t.prefix("C-Space", "Enter")
    t.expect("the prefix twice sends it to the program", r"^\^@")
    t.keys("C-c")

    t.prefix("?")
    t.expect("prefix ? lists the keys by subject", r"^ +│ Panes +│")
    t.keys("/", "zoom", "Enter")
    t.expect("and searches them", r"│ Panes +│\n.*C-Space z +Zoom pane")
    t.keys("Escape")
    t.expect("escape ends the search", r"│ / search ")
    t.close("and then closes the list")


    t.mouse("<0;3;30M", "<0;3;30m")
    t.expect("clicking the session name lists sessions", r"┌ Sessions ")
    t.expect("the list has the current session", r"▌ work \(attached\)")
    t.mouse("<0;1;5M", "<0;1;5m")
    t.expect("clicking beside the list closes it", r"^[^┌]*$", line=1)
    t.mouse("<0;14;30M", "<0;14;30m")
    t.expect("clicking the user name lists servers", r"┌ Rex servers ")
    t.mouse("<0;1;5M", "<0;1;5m")
    menu = ("<2;3;30M", "<2;3;30m")
    t.mouse(*menu)
    t.expect("right-clicking the session name opens a menu", r"│ Rename session +\(R\) │", line=26)
    t.mouse("<0;60;5M", "<0;60;5m")
    t.expect("clicking beside the menu closes it", r"^[^└]*$", line=28)
    t.mouse(*menu, "<0;6;27M", "<0;6;27m")
    t.status("its second row renames", r"^\(rename-session\) work")
    t.keys("C-u", "job", "Enter")
    t.status("the session has its new name", r"^ job:1\.1 ")
    t.mouse(*menu)
    t.keys("r", "C-u", "work", "Enter")
    t.status("a letter chooses a row", r"^ work:1\.1 ")
    t.mouse(*menu, "<0;6;26M", "<0;6;26m")
    t.status("its first row creates a session", r"^ (?!work)\S+:0\.1 ")
    t.mouse(*menu)
    t.keys("Up", "Enter")
    t.status("its last row asks before killing", r"^kill-session \S+\? \(y/n\)")
    t.keys("y")
    t.status("and kills the session", r"^ work:1\.1 ")

    t.prefix("C")
    t.status("prefix C creates a session", r"^ (?!work)\S+:0\.1 ")
    t.prefix("s")
    t.expect("the session list counts windows", r"work +2 windows")
    t.keys("work")
    t.expect("and previews a session that is not on screen", r"│ ~/project ")
    t.close("the session list closes")
    t.keys("exit", "Enter")
    t.status("a session ends with its last pane", r"^ work:1\.1 ")

    t.keys("cd ~/project/src", "Enter")
    t.status("the shell goes to another directory", r" . src ")
    t.prefix("s")
    t.expect("the session list opens", r"┌ Sessions ")
    t.keys("my notes")
    t.expect("a name that no session has offers a new one", r"0/1[\s\S]*▌ New session \"my notes\"[\s\S]*enter create")
    t.keys("Enter")
    t.status("enter creates it, in the same directory", r"^ my notes:0\.1 .* 0 . src ")
    t.prefix("s")
    t.expect("the session list opens", r"┌ Sessions ")
    t.keys("WOR", "Enter")
    t.status("a name that matches goes to that session", r"^ work:1\.1 ")
    wait_for_sessions("and creates none", ["work", "my notes"])
    launch()
    t.expect("an agent's popup opens", r"│ agent-project:0\.1 ", line=26)
    t.prefix("s")
    t.expect("the session list opens over it", r"┌ Sessions ")
    t.keys("more")
    t.expect("and offers a new session too", r"New session \"more\"")
    t.mouse("<0;12;5M", "<0;12;5m")
    t.status("which a click creates, in place of the popup", r"^ more:0\.1 ")
    t.expect("the popup is gone", r"^[^│]*$", line=12)
    for label in ("more", "my notes", "agent-project"):
        t.run("rex", "kill", label)
    t.status("back to the first session", r"^ work:1\.1 ")
    t.keys("cd ~/project; clear", "Enter")

    t.run("rex", "server", "stop")
    t.status("a lost server is reported", r"connection lost")
    t.run("rex", "server", "start")
    t.status("and the session comes back", r"^ work:1\.1 ")
    t.keys("echo again-$((1+1))", "Enter")
    t.expect("and takes input", r"^again-2")

    t.keys("clear; pi", "Enter")
    t.expect("an agent starts", r"^ready")
    t.keys("finish", "Enter")
    t.status("it works", r"agents 1[🌑-🌘]")
    t.status("work that ends in view is no news", r"^(?!.*agents \d)")
    t.prefix("c")
    t.status("another window opens", r"^ work:2\.1 ")
    time.sleep(1.5)
    t.status("where it is still no news", r"^(?!.*agents \d)")
    t.keys("exit", "Enter")
    t.status("back to the agent", r"^ work:1\.1 ")
    t.keys("finish", "Enter")
    t.status("it works again", r"agents 1[🌑-🌘]")
    t.keys("M-a")
    t.expect("its work ends below a list", r"● done ")
    t.close("the list closes")
    t.status("and then it is seen", r"^(?!.*agents \d)")
    t.keys("finish", "Enter")
    t.status("it works below a popup", r"agents 1[🌑-🌘]")
    t.keys("M-A")
    t.expect("the launch menu opens", r"┌ Launch agent ┐")
    t.keys("1")
    t.expect("the popup says that it is done", r"agents 1✓", line=26)
    t.keys("C-c")
    t.expect("the popup closes", r"^[^│]*$", line=12)
    t.status("and so does the status line, for a moment", r"agents 1✓")
    t.status("and then it is seen", r"^(?!.*agents \d)")
    t.keys("finish", "Enter")
    t.status("it works once more", r"agents 1[🌑-🌘]")
    t.mouse("O")
    t.status("its work ends while another application is in front", r"agents 1✓")
    time.sleep(1.5)
    t.status("which stays", r"agents 1✓")
    t.mouse("I")
    time.sleep(0.5)
    t.status("also for a moment after coming back", r"agents 1✓")
    t.status("and then it is seen", r"^(?!.*agents \d)")
    t.keys("work", "Enter")
    t.status("and works", r"agents 1[🌑-🌘]")
    t.run("rex", "server", "stop")
    t.status("the server is lost again", r"connection lost")
    t.run("rex", "server", "start", "--restore=false")
    t.status("a server without sessions gets a new one", r"^ (?!work)\S+:0\.1 ")
    t.status("and the old agents are gone", r"^(?!.*agents \d)")
    t.keys("echo new-$((1+1))", "Enter")
    t.expect("and it takes input", r"^new-2")
    t.prefix("R")
    t.keys("C-u", "work", "Enter")
    t.status("it can be renamed", r"^ work:0\.1 ")

    t.keys("C-M-d")
    t.expect("C-M-d detaches", r"detached \(from session work\)")
    wait_for_sessions("which leaves the session", ["work"])
    t.end()

    # Earlier versions gave each agent a session, or put them all in one.
    old = [("agent-pi-1", "project"), ("agent-pi-2", "project/src"), ("agents", "other/project")]
    for label, directory in old:
        t.run("rex", "new", label, "--cwd", str(t.home / directory), "--window", "pi-1", "--", "pi")
    t.start("attach work")
    t.status("agents of earlier versions move", r"^Moved 3 agents into sessions by repository")
    wait_for_sessions("to their repository", ["work", "agent-project", "agent-other/project"])
    t.keys("M-a")
    t.expect("and keep their names", r"3/3[\s\S]*pi-2 +project ")
    t.close("the picker closes")
    t.keys("C-M-d")
    t.expect("and rex-tui detaches", r"detached \(from session work\)")


def start_sshd(t: Harness) -> tuple[subprocess.Popen, int]:
    """Serve ssh on localhost, with a second home that has its own Rex server."""
    remote = t.home / "remote"
    (remote / "run time").mkdir(parents=True, mode=0o700)
    for key in ("host_key", "user_key"):
        t.run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(t.home / key))
    path = f"{t.home}/bin:{os.environ['PATH']}"
    public = (t.home / "user_key.pub").read_text()
    environment = {"HOME": remote, "PATH": path, "XDG_RUNTIME_DIR": remote / "run time"}
    options = ",".join(f'environment="{name}={value}"' for name, value in environment.items())
    (t.home / "authorized").write_text(f"{options} {public}")
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    options = {
        "ListenAddress": "127.0.0.1", "HostKey": t.home / "host_key", "PidFile": "none",
        "AuthorizedKeysFile": t.home / "authorized", "StrictModes": "no",
        "PermitUserEnvironment": "yes", "PasswordAuthentication": "no",
    }
    command = [shutil.which("sshd", path=SSHD_PATH), "-D", "-e", "-f", "/dev/null", "-p", str(port)]
    for name, value in options.items():
        command += ["-o", f"{name}={value}"]
    sshd = subprocess.Popen(command, stderr=subprocess.DEVNULL)
    # ssh finds its configuration through the account, not HOME.
    (t.home / "ssh_config").write_text(
        f"IdentityFile {t.home}/user_key\nIdentitiesOnly yes\n"
        "StrictHostKeyChecking no\nUserKnownHostsFile /dev/null\nLogLevel ERROR\n")
    (t.home / "bin/ssh").write_text(
        f'#!/bin/sh\n[ ! -e {t.home}/slow ] || sleep 1\nexec {shutil.which("ssh")} -F {t.home}/ssh_config "$@"\n')
    (t.home / "bin/ssh").chmod(0o755)
    return sshd, port


def remote_scenario(t: Harness, port: int) -> None:
    user = t.run("id", "-un").strip()
    address = f"ssh://{user}@127.0.0.1:{port}"
    t.end()
    t.start(f"new far {address}")
    t.status("ssh:// starts and shows the other server", rf"^ far:0\.1 .* {user}@\S+ ")
    t.keys("echo $HOME", "Enter")
    t.expect("its programs run there", r"/remote$")

    t.run("pkill", "-f", f"ssh .*-N .*{re.escape(address)}")
    t.status("a broken tunnel is reported", r"connection lost")
    t.status("and is opened again", r"^ far:0\.1 ")
    t.keys("echo back-$((40+2))", "Enter")
    t.expect("and takes input", r"^back-42")

    t.prefix("S")
    t.expect("prefix S lists servers", r"this machine")
    t.keys("this", "Enter")
    t.status("choosing this machine switches to it", r"^ work:0\.1 .* tester ")
    t.prefix("S")
    t.expect("the picker opens again", r"┌ Rex servers ")
    t.keys("ssh://127.0.0.1:1", "Enter")
    t.status("a failed connection says why", r"refused")
    t.keys("echo here-$((40+2))", "Enter")
    t.expect("and leaves the current server usable", r"^here-42")
    t.prefix("S")
    t.expect("the picker opens again", r"┌ Rex servers ")
    t.keys(f"build {address}", "Enter")
    t.status("a typed address is saved and connected", r"^ far:0\.1 ")
    hosts = json.loads(t.run("rex", "hosts", "--json"))["hosts"]
    assert [host["host"]["endpoints"] for host in hosts] == [[address]], hosts

    # This machine again, with a server that can't be reached among the hosts.
    t.run("rex", "hosts", "add", "gone", "ssh://127.0.0.1:1")
    t.prefix("Space")
    t.expect("the prefix and space list the sessions of every server, and say which are missing",
             r"┌ All sessions [\s\S]*far \(attached\) +build [\s\S]*▌ work +this machine [\s\S]*gone: .*refused")
    t.status("it leaves the status line in view", r"^ far:0\.1 ")
    t.keys("Enter")
    t.status("enter at once goes to the session before, on its server", r"^ work:0\.1 .* tester ")
    t.prefix("Space")
    t.expect("the server that was left is listed too", r"work \(attached\) +this machine [\s\S]*▌ far +build ")
    t.expect("with a preview of its session", r"│ build: ~[\s\S]*back-42")
    t.close("escape closes the list")
    far = {**t.env, "HOME": str(t.home / "remote"), "XDG_RUNTIME_DIR": str(t.home / "remote/run time")}
    subprocess.run(["rex", "new", "spare"], env=far, check=True, capture_output=True)
    t.prefix("Space")
    t.expect("the list opens again", r"spare +build ")
    t.keys("build spare")
    t.expect("a server's name filters too", r"1/\d[\s\S]*▌ spare +build ")
    t.keys("C-x")
    t.status("killing there asks first", r"^kill-session spare on build\? \(y/n\)")
    t.keys("y")
    t.expect("and then does it", r"0/\d[\s\S]*No matches")
    t.close("the list closes")
    t.run("pkill", "-f", f"ssh .*-N .*{re.escape(address)}")
    t.prefix("Space")
    t.expect("after a broken tunnel the list opens", r"┌ All sessions ")
    t.keys("far", "Enter")
    t.status("and its session still can be reached", r"^ far:0\.1 ")

    # Connecting takes longer than reading the hosts here, so the new name comes first.
    (t.home / "slow").touch()
    t.run("rex", "hosts", "edit", "gone", "--label", "lost")
    t.prefix("Space")
    t.expect("a host gets its new name while it is being reached", r"lost: connecting")
    t.expect("and what comes of it still shows", r"lost: .*refused")
    (t.home / "slow").unlink()
    t.close("the list closes")

    t.keys("C-M-d")
    t.expect("C-M-d detaches", r"detached \(from session far\)")
    assert not list(t.runtime.glob("rex-tui-*")), "a tunnel was left behind"
    t.end()
    t.start("-S build")
    t.status("a saved name connects", r"^ far:0\.1 ")
    t.keys("clear; echo only-$((1+1))-far", "Enter")
    t.expect("its screen has its own text", r"^only-2-far")
    t.prefix("Space")
    deadline = time.monotonic() + 1.5
    moved = False
    while time.monotonic() < deadline:
        screen = "\n".join(t.screen())
        if re.search(r"▌ (?!far)\S", screen):
            moved = True
            assert not re.search(r"│ *only-2-far", screen), f"the preview is of another session\n{screen}"
    assert moved, "the selection did not move"
    print("ok    the preview changes together with the selection")


def moving_scenario(t: Harness) -> None:
    """Agents go to other panes, windows and sessions, and back."""
    for directory in ("web/.git", "web/src", "api/.git"):
        (t.home / directory).mkdir(parents=True)
    t.run("rex", "server", "start")
    t.run("rex", "new", "other", "--cwd", str(t.home / "api"))

    def sessions() -> dict[str, str]:
        listed = json.loads(t.run("rex", "ls", "--json"))["sessions"]
        return {session["label"]: session["session_id"] for session in listed}

    def expect_sessions(what: str, *expected: str) -> None:
        deadline = time.monotonic() + 5
        while sorted(sessions()) != sorted(expected):
            assert time.monotonic() < deadline, f"{what}: {sorted(sessions())}"
            time.sleep(0.05)
        print(f"ok    {what}")

    def agents() -> list[str]:
        """The process IDs of the agents: none may end or start because of a move."""
        found = subprocess.run(["pgrep", "-f", f"{t.home}/bin/pi$"], capture_output=True, text=True)
        return sorted(found.stdout.split())

    def launch() -> None:
        t.keys("M-A")
        t.expect("the launch menu opens", r"┌ Launch agent ┐")
        t.keys("1")

    def pick(name: str) -> None:
        t.keys("M-a")
        t.expect("the picker opens", r"┌ Agent sessions ")
        t.keys(name)
        t.expect(f"and finds {name}", r" 1/\d")

    t.start("new work")
    t.status("a session opens", r"^ work:0\.1 ")
    t.keys("cd ~/web", "Enter")
    t.status("in a repository", r" . web ")
    t.keys("clear; nvim x file", "Enter")
    t.expect("with an editor", r"^nvim in web: file")
    launch()
    t.expect("an agent opens in the popup", r"│ agent-web:0\.1 .* 0 . pi-1 ", line=26)
    t.keys("remember me", "Enter")
    t.expect("and has some output", r"│remember me")
    t.keys("C-M-a")
    t.expect("C-M-a goes back to the editor", r"\Anvim in web: file *\n[^│]*\Z")
    t.keys("C-M-a")
    t.expect("and again to the agent", r"│remember me")
    first = agents()
    assert len(first) == 1, first

    # Into the current window.
    t.keys("C-M-a")
    t.expect("the popup closes", r"^[^│]*$", line=12)
    pick("pi-1")
    t.keys("M-Right")
    t.expect("M-Right in the picker puts the agent right of the editor", r"^nvim in web: file +│ready")
    t.expect("with its history", r"│remember me")
    expect_sessions("its own session ends with it", "work", "other")
    t.status("and the focus", r"^ work:0\.2 ")
    t.keys("finish", "Enter")
    t.status("it works there", r"^ work:0\.2 .*agents 1[🌑-🌘]")
    t.status("its work ends in view", r"^(?!.*agents \d)")
    t.keys("C-M-a")
    t.status("C-M-a goes to the editor beside it", r"^ work:0\.1 ")
    t.keys("C-M-a")
    t.status("and to the agent", r"^ work:0\.2 ")
    t.keys("M-a")
    t.expect("the picker says where it belongs, and where it is", r"● idle +pi-1 +web +↗ work:0 [\s\S]*")
    t.expect("above the preview too", r"│ ~/web in work:0 ")
    t.close("the picker closes")
    t.prefix("m")
    t.expect("prefix m has a menu for it", r"┌ pi-1 · web [\s\S]*Above the last pane +\(k\) │[\s\S]*Back to its session +\(b\) │")
    t.keys("k")
    t.expect("k puts it above the editor", r"\Aready[\s\S]*^─+$[\s\S]*^nvim in web: file")

    # A second agent of the repository, which must not get the same name.
    launch()
    t.expect("another agent gets another name", r"│ agent-web:0\.1 .* 0 . pi-2 ", line=26)
    t.expect("and runs", r"│ready +│")
    t.prefix("m")
    t.expect("the menu opens over the popup", r"┌ pi-2 · web ")
    t.keys("l")
    t.expect("two agents and an editor share a window", r"\Aready +│ready[\s\S]*^─+┴─+$[\s\S]*^nvim in web: file")
    t.status("in one session", r"^ work:0\.2 ")
    both = agents()
    assert len(both) == 2 and first[0] in both, both

    # Away from it.
    t.prefix("m")
    t.expect("the menu opens", r"┌ pi-2 · web ")
    t.keys("w")
    t.status("w gives it a window here", r"^ work:1\.1 .* 0 . web .* 1 . pi-2 ")
    t.expect("of its own", r"\Aready *\n[^│─]*\Z")
    t.prefix("m")
    t.expect("the menu opens", r"┌ pi-2 · web ")
    t.keys("s")
    t.expect("s lists the other windows and sessions",
             r"┌ Move agent to [\s\S]*other:0 api +1 pane[\s\S]*other +new window[\s\S]*work:0 \S+ +2 panes")
    t.keys("other:0", "Enter")
    t.status("it goes beside the shell there", r"^Moved pi-2 to other")
    t.status("and this session is left as it was", r"^ work:0\.[12] .* 0 . web (?!.* 1 )")
    t.expect("with its panes", r"\Aready[\s\S]*^─+$[\s\S]*^nvim in web: file")

    # To an agent in another session, and back to the same layout.
    t.keys("C-M-Down")
    t.status("the editor has the focus", r"^ work:0\.2 ")
    t.prefix("z")
    t.expect("and is zoomed", r"\Anvim in web: file")
    pick("pi-2")
    t.expect("the picker finds the agent in the other session", r"pi-2 +web +↗ other:0 ")
    t.keys("Enter")
    t.status("enter goes there", r"^ other:0\.2 ")
    t.keys("C-M-a")
    t.status("C-M-a goes back", r"^ work:0\.2 Z ")
    t.expect("with the zoom it had", r"\Anvim in web: file")
    t.prefix("z")

    # Names.
    pick("pi-2")
    t.keys("C-o")
    t.expect("C-o in the picker has the menu too", r"┌ pi-2 · web ")
    t.keys("r")
    t.status("r renames it", r"^\(rename-agent\) pi-2")
    t.keys("C-u", "reviewer", "Enter")
    pick("reviewer")
    t.keys("C-b")
    t.status("C-b in the picker sends it back", r"^Moved reviewer to agent-web")
    expect_sessions("to a session for its repository", "work", "other", "agent-web")
    pick("reviewer")
    t.expect("where it is at home", r"reviewer +web +\d+\w [\s\S]*")
    t.keys("Enter")
    t.expect("with its name", r"│ agent-web:0\.1 .* 0 . reviewer ", line=26)
    t.prefix("b")
    t.status("it can't go back twice", r"reviewer is already in agent-web")
    t.keys("C-M-d")
    t.expect("the popup closes", r"^[^│]*$", line=3)

    # The client ends, the agents stay where they are.
    t.keys("C-M-d")
    t.expect("rex-tui detaches", r"detached \(from session work\)")
    t.end()
    t.start("attach work")
    t.expect("a new one shows the agent in its place", r"\Aready[\s\S]*^─+$[\s\S]*^nvim in web: file")
    t.keys("M-a")
    t.expect("and knows where the agents belong", r"2/2[\s\S]*pi-1 +web +↗ work:0 ")
    t.close("the picker closes")

    # Killing one leaves the others.
    t.keys("C-M-Up")
    t.status("the agent has the focus", r"^ work:0\.1 ")
    t.prefix("b")
    t.status("prefix b sends it back", r"^Moved pi-1 to agent-web")
    t.expect("the editor has the window to itself", r"\Anvim in web: file *\n[^│─]*\Z")
    assert agents() == both, (agents(), both)
    print("ok    no agent was started again")
    pick("pi-1")
    t.keys("M-Left")
    t.expect("it comes back on the left", r"^ready +│nvim in web: file")
    t.expect("with its history", r"^remember me +│")
    pick("pi-1")
    t.keys("C-x")
    t.expect("C-x ends it", r"0/1")
    t.close("the picker closes")
    t.expect("and only it", r"\Anvim in web: file *\n[^│─]*\Z")
    t.prefix("U")
    t.expect("prefix U brings it back", r"^ready +│nvim in web: file")
    pick("pi-1")
    t.expect("with its name", r"pi-1 +web ")
    t.keys("C-x")
    t.expect("C-x ends it again", r"0/1")
    t.close("the picker closes")

    # An agent that was started by hand, alone in a session.
    t.run("rex", "new", "solo", "--cwd", str(t.home / "api"), "--", "bash", "-ic", "pi; bash")
    t.keys("M-a")
    t.expect("the picker has an agent in an ordinary session", r" pi +api +↗ solo:0 ")
    t.keys("solo", "Enter")
    t.status("and goes there", r"^ solo:0\.1 ")
    t.keys("mine", "Enter")
    t.expect("it takes input", r"^mine")
    t.prefix("b")
    t.status("it goes to its repository", r"^Moved pi to agent-api")
    t.status("a shell keeps its session", r"^ solo:0\.1 .* 0 . api ")
    expect_sessions("which has a session now", "work", "other", "solo", "agent-web", "agent-api")
    pick("api")
    t.expect("and it has a number", r"pi-1 +api ")
    t.keys("Enter")
    t.expect("it opens in the popup", r"│ agent-api:0\.1 ", line=26)
    t.expect("it kept running", r"│mine")
    t.keys("C-M-d")
    t.expect("the popup closes", r"^[^│]*$", line=12)

    t.status("the shell's session is back", r"^ solo:0\.1 ")

    # Pi has a session of its own, and only one.
    t.prefix("i")
    t.expect("Pi opens", r"│ agent-pi-alyn:0\.1 ", line=27)
    t.expect("and runs", r"│ready")
    t.prefix("m")
    t.expect("the menu opens", r"┌ pi-alyn · ")
    t.keys("l")
    t.status("Pi comes here", r"^ solo:0\.2 ")
    expect_sessions("and its session ends", "work", "other", "solo", "agent-web", "agent-api")
    t.keys("C-M-a")
    t.status("the shell has the focus", r"^ solo:0\.1 ")
    t.prefix("i")
    t.status("prefix i goes to Pi where it is", r"^ solo:0\.2 ")
    t.prefix("b")
    t.status("prefix b sends it back", r"^Moved pi-alyn to agent-pi-alyn")
    t.status("out of this window", r"^ solo:0\.1 ")

    # A move that fails changes nothing.
    for _ in range(63):
        t.run("rex", "api", "call", "session.new_split", json.dumps({
            "session_id": sessions()["solo"], "direction": "vertical", "side": "before",
            "layout": {"block": {"flavor": "com.superlogical.terminal.shell", "options": {"command": ["sleep", "99"]}}},
        }))
    pick("reviewer")
    t.keys("M-Right")
    t.status("a full window takes no agent, and says so", r"^reviewer stays where it was: that window has no room for more panes")
    pick("reviewer")
    t.expect("the agent is still at home", r"reviewer +web +\d+\w ")
    t.close("the picker closes")
    t.prefix("s")
    t.expect("the session list opens", r"┌ Sessions ")
    t.keys("solo", "C-x")
    t.expect("and ends the full session", r"0/\d")


def closing_scenario(t: Harness) -> None:
    """Every way to close an agent ends that agent, and nothing beside it."""
    (t.home / "web/.git").mkdir(parents=True)
    t.run("rex", "server", "start")

    def panes() -> dict[str, str]:
        """The session of each pane that is in a window."""
        found = {}
        for session in json.loads(t.run("rex", "ls", "--json"))["sessions"]:
            view = json.loads(t.run("rex", "api", "call", "-s", session["session_id"], "session.view"))
            for window in view.get("windows") or []:
                for layer in window["layers"]:
                    for block in layer["blocks"]:
                        found[block["block_id"]] = session["label"]
        return found

    def programs() -> set[str]:
        names = "|".join(("pi", "nvim", "keys"))
        found = subprocess.run(["pgrep", "-f", f"{t.home}/bin/({names})( |$)"], capture_output=True, text=True)
        return set(found.stdout.split())

    def expect_closed(what: str, before: dict[str, str]) -> None:
        """One pane closed, and the others are as they were. Rex ends its program a minute later, for undo."""
        deadline = time.monotonic() + 5
        while len(panes()) >= len(before):
            assert time.monotonic() < deadline, f"{what}: nothing closed\n" + "\n".join(t.screen())
            time.sleep(0.03)
        time.sleep(0.3)
        after = panes()
        assert len(after) == len(before) - 1 and after.items() <= before.items(), f"{what}: {before} {after}"
        print(f"ok    {what}")

    def launch(name: str) -> None:
        t.keys("M-A")
        t.expect("the launch menu opens", r"┌ Launch agent ┐")
        t.keys("1")
        t.expect(f"{name} opens", rf"│ agent-web:\d\.1 .* {name} ", line=26)
        t.expect("and runs", r"│ready +│")

    def pick(name: str) -> None:
        t.keys("M-a")
        t.expect("the picker opens", r"┌ Agent sessions ")
        t.keys(name)
        t.expect(f"and finds {name}", r" 1/\d")

    t.start("new work")
    t.status("a session opens", r"^ work:0\.1 ")
    t.keys("cd ~/web; clear; nvim x file", "Enter")
    t.expect("with an editor", r"^nvim in web: file")
    for count, name in enumerate(("pi-1", "pi-2", "pi-3", "pi-4"), 2):
        launch(name)
        t.prefix("m")
        t.expect("the menu opens", rf"┌ {name} · web ")
        t.keys("l" if count % 2 else "j")
        t.expect("the popup closes", r"^(?!.*│ agent-web)", line=26)
        t.status("the agent joins the window", rf"^ work:0\.{count} |^ work:0\.\d ")
    before = panes()
    assert list(before.values()) == ["work"] * 5, before
    started = programs()

    pick("pi-1")
    t.keys("C-x")
    expect_closed("C-x in the picker closes one agent among five panes", before)
    t.close("the picker closes")
    before = panes()
    pick("pi-2")
    t.keys("C-o")
    t.expect("the menu opens", r"┌ pi-2 · web ")
    t.keys("x")
    expect_closed("the menu closes one", before)
    before = panes()
    pick("pi-3")
    t.keys("C-r")
    t.status("C-r asks", r"^kill 1 matched agent\? \(y/n\)")
    t.keys("y")
    expect_closed("C-r closes only the agents that match", before)
    t.close("the picker closes")
    before = panes()
    pick("pi-4")
    t.keys("Enter")
    t.status("the last agent has the focus", r"^ work:0\.2 ")
    t.prefix("x")
    expect_closed("prefix x closes the focused one", before)
    assert programs() == started, "a program ended"
    t.prefix("U")
    t.expect("prefix U brings it back", r"^ready")
    t.prefix("x")
    t.expect("the editor is left", r"\Anvim in web: file *\n[^│─]*\Z")

    # One that runs in a shell ends without the shell.
    t.prefix("|")
    t.status("a shell opens beside the editor", r"^ work:0\.2 ")
    t.keys("pi", "Enter")
    t.expect("and runs an agent", r"│ready")
    before, hand_started = panes(), programs()
    pick("work:0")
    t.keys("C-x")
    deadline = time.monotonic() + 5
    while len(programs()) >= len(hand_started):
        assert time.monotonic() < deadline, "C-x did not end it"
        time.sleep(0.03)
    assert panes() == before
    print("ok    C-x ends it")
    t.close("the picker closes")
    t.keys("echo shell-$((40+2))", "Enter")
    t.expect("and its shell is still there", r"│shell-42")
    t.keys("exit", "Enter")
    t.expect("the editor is left again", r"\Anvim in web: file *\n[^│─]*\Z")

    # In its own session, sharing a window there.
    launch("pi-1")
    t.prefix("|")
    t.expect("an agent's window is split", r"│ agent-web:0\.2 ", line=26)
    t.keys("keys", "Enter")
    t.expect("for another program", r"│keys:")
    before = panes()
    assert sorted(before.values()) == ["agent-web", "agent-web", "work"], before
    t.prefix("h")
    t.expect("the agent has the focus", r"│ agent-web:0\.1 ", line=26)
    t.prefix("X")
    t.expect("prefix X asks", r"^kill-\S+ pi-1\? \(y/n\)")
    t.keys("y")
    expect_closed("prefix X closes the agent and not the pane beside it", before)
    t.expect("which stays in the popup", r"│ agent-web:0\.1 ", line=26)
    t.expect("and still runs", r"│keys:")


class Proxy:
    """Stands between rex-tui and Rex, and makes chosen requests fail."""

    def __init__(self, path: Path, server: str):
        self.server = server
        self.plan: list[tuple[str, int]] = []
        self.drop = False
        self.listener = socket.socket(socket.AF_UNIX)
        self.listener.bind(str(path))
        self.listener.listen()
        threading.Thread(target=self.accept, daemon=True).start()

    def fail(self, *plan: tuple[str, int], drop: bool = False) -> None:
        """Answer requests with errors, or cut the connection instead. The plan has the methods, one after the
        other, and how many calls of each to let through first."""
        assert not self.plan, f"still planned: {self.plan}"
        self.plan, self.drop = list(plan), drop

    def accept(self) -> None:
        while True:
            client, _ = self.listener.accept()
            threading.Thread(target=self.serve, args=(client,), daemon=True).start()

    def serve(self, client: socket.socket) -> None:
        server = socket.socket(socket.AF_UNIX)
        server.connect(self.server)
        request = client.recv(65536)
        server.sendall(request)
        if b"/api/control" not in request.split(b"\r\n")[0]:
            threading.Thread(target=self.copy, args=(server, client), daemon=True).start()
            self.copy(client, server)
            return
        lock = threading.Lock()
        reply = b""
        while b"\r\n\r\n" not in reply:
            reply += server.recv(1)
        client.sendall(reply)
        threading.Thread(target=self.frames, args=(server, client, lock, None), daemon=True).start()
        self.frames(client, server, threading.Lock(), (client, lock))

    @staticmethod
    def copy(source: socket.socket, sink: socket.socket) -> None:
        try:
            while data := source.recv(65536):
                sink.sendall(data)
            sink.shutdown(socket.SHUT_WR)
        except OSError:
            pass

    def frames(self, source, sink, lock, answer) -> None:
        """Pass WebSocket frames on. Those from the client are checked for the chosen request."""
        stream = source.makefile("rb")
        try:
            while head := stream.read(2):
                length, extra = head[1] & 127, b""
                if length >= 126:
                    extra = stream.read(2 if length == 126 else 8)
                    length = int.from_bytes(extra, "big")
                mask = stream.read(4) if head[1] & 128 else b""
                body = stream.read(length)
                if answer and mask and self.plan:
                    plain = bytes(byte ^ mask[i % 4] for i, byte in enumerate(body))
                    if plain.startswith(b"{") and (error := self.judge(json.loads(plain))):
                        if self.drop:
                            for end in (source, sink):
                                end.shutdown(socket.SHUT_RDWR)
                            return
                        client, client_lock = answer
                        with client_lock:
                            client.sendall(bytes([0x81, 126]) + len(error).to_bytes(2, "big") + error)
                        continue
                with lock:
                    sink.sendall(head + extra + mask + body)
        except (OSError, ValueError):
            pass
        for end in (source, sink):
            try:
                end.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def judge(self, request: dict) -> bytes | None:
        method, skip = self.plan[0]
        if request.get("method") != method:
            return None
        if skip:
            self.plan[0] = (method, skip - 1)
            return None
        self.plan.pop(0)
        error = {"code": "conflict", "message": "the test says no to block block:1", "status": 409}
        # Long enough for a length of two bytes.
        return json.dumps({"type": "response", "id": request["id"], "error": error, "padding": " " * 130}).encode()


def failing_scenario(t: Harness) -> None:
    """Whatever step of a move fails, everything is where it was."""
    for directory in ("web/.git", "api/.git"):
        (t.home / directory).mkdir(parents=True)
    server = re.search(r"unix://(\S+)", t.run("rex", "server", "start")).group(1)
    proxy = Proxy(t.home / "proxy.sock", server)
    t.run("rex", "new", "other", "--cwd", str(t.home / "api"))
    t.run("rex", "new", "work", "--cwd", str(t.home / "web"))

    def call(method: str, *arguments: str) -> dict:
        return json.loads(t.run("rex", "api", "call", method, *arguments))

    def picture() -> dict:
        """Everything that a person sees of the sessions, and whether programs wait out of sight."""
        sessions = {}
        for session in json.loads(t.run("rex", "ls", "--json"))["sessions"]:
            here = ("-s", session["session_id"])
            try:
                view = json.loads(t.run("rex", "api", "call", *here, "session.view"))
                blocks = json.loads(t.run("rex", "api", "call", *here, "session.list_blocks"))["blocks"]
            except RuntimeError:
                continue  # It ended meanwhile.
            windows = [{key: window.get(key) for key in (
                "window_id", "label", "focused_block_id", "zoomed_block_id", "tiled_zoomed_block_id")}
                | {"layout": window["layers"][0]["layout"]} for window in view.get("windows") or []]
            sessions[session["label"]] = {
                "active": view.get("active_window_id"), "windows": windows,
                "blocks": sorted((block["block_id"], block["label"], block["placement"]) for block in blocks),
            }
        return sessions

    def agents() -> list[str]:
        found = subprocess.run(["pgrep", "-f", f"{t.home}/bin/pi$"], capture_output=True, text=True)
        return sorted(found.stdout.split())

    def expect_picture(what: str, expected: dict) -> None:
        deadline = time.monotonic() + 5
        while (now := picture()) != expected:
            assert time.monotonic() < deadline, f"{what}:\n{json.dumps(expected, indent=1)}\n{json.dumps(now, indent=1)}"
            time.sleep(0.1)
        print(f"ok    {what}")

    def pick(name: str) -> None:
        t.keys("M-a")
        t.expect("the picker opens", r"┌ Agent sessions ")
        t.keys(name)
        t.expect(f"and finds {name}", rf"> {name} [\s\S]*▌ ● \w+ +{name} ")

    def send_elsewhere() -> None:
        t.prefix("m")
        t.expect("the menu opens", r"┌ pi-1 · web ")
        t.keys("s")
        t.expect("the other windows are listed", r"┌ Move agent to [\s\S]*other:0 ")
        t.keys("other:0")
        t.expect("one is chosen", r"> other:0 [\s\S]*▌ other:0 ")
        t.keys("Enter")

    t.start(f"-S unix://{t.home}/proxy.sock attach work")
    t.status("rex-tui runs through the proxy", r"^ work:0\.1 .* web ")
    t.keys("M-A")
    t.expect("the launch menu opens", r"┌ Launch agent ┐")
    t.keys("1")
    t.expect("an agent opens", r"│ agent-web:0\.1 .* pi-1 ", line=26)
    t.expect("and runs", r"│ready")
    t.keys("C-M-d")
    t.expect("the popup closes", r"^[^│]*$", line=12)
    running = agents()
    at_home = picture()

    # From its own session, whose only window it has.
    for what, method, skip in [
        ("no place beside the pane", "session.new_split", 0),
        ("nothing to keep its session open", "session.new_window", 0),
        ("no way to the other session", "session.transfer_window", 0),
        ("no way into the window", "session.swap_blocks", 0),
    ]:
        pick("pi-1")
        proxy.fail((method, skip))
        t.keys("M-Right")
        t.status(f"{what}: it says so", r"^pi-1 stays where it was: the test says no to block *$")
        expect_picture("and all is as before", at_home)

    # An error stays while typing goes on.
    pick("pi-1")
    proxy.fail(("session.new_split", 0))
    t.keys("M-Right")
    t.status("the error shows", r"^pi-1 stays where it was")
    t.keys("echo typed")
    t.expect("typing goes on", r"echo typed")
    t.status("and the error is still there", r"^pi-1 stays where it was")
    t.keys("C-c")

    # From a window that it shares, zoomed.
    pick("pi-1")
    t.keys("M-Right")
    t.status("it goes beside the shell", r"^ work:0\.2 ")
    t.prefix("z")
    t.status("and is zoomed", r"^ work:0\.2 Z ")
    time.sleep(0.3)
    shared = picture()
    for what, method, skip in [
        ("no place in the other window", "session.new_split", 0),
        ("no window for the way", "session.new_window", 0),
        ("no way out of the layout", "session.swap_blocks", 0),
        ("no way to the other session", "session.transfer_window", 0),
        ("no way into the other window", "session.swap_blocks", 1),
    ]:
        proxy.fail((method, skip))
        send_elsewhere()
        t.status(f"{what}: it says so", r"^pi-1 stays where it was: the test says no to block *$")
        expect_picture("and all is as before, also focus and zoom", shared)
        time.sleep(0.1)
    for what, method in [("no session to go back to", "session.create"), ("no way back", "session.transfer_window")]:
        proxy.fail((method, 0))
        t.prefix("b")
        t.status(f"{what}: it says so", r"^pi-1 stays where it was")
        expect_picture("and all is as before", shared)

    # When the way back fails as well, it says where the agent ended up.
    proxy.fail(("session.swap_blocks", 1), ("session.transfer_window", 0))
    send_elsewhere()
    t.status("the way in and the way back fail", r"^pi-1 is in other:1 now: the test says no")
    assert agents() == running
    pick("pi-1")
    t.keys("M-Right")
    t.status("it can be fetched", r"^ work:0\.2 ")
    t.prefix("z")
    t.status("and is zoomed again", r"^ work:0\.2 Z ")
    time.sleep(0.3)
    shared = picture()

    # The connection is lost.
    for method, skip in [("session.swap_blocks", 0), ("session.transfer_window", 0)]:
        proxy.fail((method, skip), drop=True)
        t.prefix("b")
        t.status(f"the connection is lost at {method}", r"connection lost|^The connection was lost while pi-1 was moving")
        t.status("then it says where the agent is", r"^The connection was lost while pi-1 was moving\. It is in work:0")
        now = picture()
        labels = [label for session in now.values() for _, label, _ in session["blocks"]]
        assert not any("stand-in" in label for label in labels), json.dumps(now, indent=1)
        assert list(now) == list(shared), now
        assert now["work"]["windows"][0]["layout"] == shared["work"]["windows"][0]["layout"], now
        print("ok    and nothing is left behind")
        # The message stays for a while, whatever is typed.
        time.sleep(3)
        t.keys("Escape")
        t.status("the message can be cleared", r"^ work:0\.2 ")
    assert agents() == running
    print("ok    the agent ran all the time")
    t.prefix("b")
    t.status("and can still go home", r"^Moved pi-1 to agent-web")


def main() -> None:
    for program in ("rex", "tmux"):
        if not shutil.which(program):
            sys.exit(f"{program} is required")
    chosen = sys.argv[1] if len(sys.argv) > 1 else None
    if chosen not in (None, "main", "moving", "closing", "failing"):
        sys.exit(__doc__)
    for name in ("main", "moving", "closing", "failing"):
        if chosen in (None, name):
            run_scenario(name)
    print("all passed")


def run_scenario(chosen: str) -> None:
    with tempfile.TemporaryDirectory(prefix="rex-tui-") as directory:
        home = Path(directory)
        (home / "bin").mkdir()
        for name, script in {"pi": AGENT, "fzf": FZF, "keys": KEYS, "nvim": NVIM}.items():
            (home / "bin" / name).write_text(script)
            (home / "bin" / name).chmod(0o755)
        # A login shell's startup files can reset PATH.
        (home / ".bash_profile").write_text(f"PATH={home}/bin:$PATH\nPS1='$ '\n")
        t = Harness(home)
        sshd = None
        try:
            if chosen == "moving":
                moving_scenario(t)
                return
            if chosen == "failing":
                failing_scenario(t)
                return
            if chosen == "closing":
                closing_scenario(t)
                return
            scenario(t)
            if shutil.which("sshd", path=SSHD_PATH):
                sshd, port = start_sshd(t)
                remote_scenario(t, port)
            else:
                print("skip  other machines: no sshd")
        finally:
            if sshd:
                sshd.kill()
                remote = home / "remote"
                far = {**t.env, "HOME": str(remote), "XDG_RUNTIME_DIR": str(remote / "run time")}
                subprocess.run(["rex", "server", "stop"], env=far, capture_output=True)
            subprocess.run([*t.tmux, "kill-server"], env=t.env, capture_output=True)
            subprocess.run(["rex", "server", "stop"], env=t.env, capture_output=True)


if __name__ == "__main__":
    main()
