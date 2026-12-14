"""claude code (Ink) のような normal buffer の TUI を模す。

起動時に履歴として 120 行を書き、その下に端末幅いっぱいの枠付きの入力欄を描く。
SIGWINCH を受けると、Ink の log-update と同じく「前回自分が書いた行数」だけ
カーソルを上げて消してから描き直す (= 端末側で折り返された分は消し残る)。
"""
import os
import shutil
import signal
import sys
import time

prev_lines = 0


def draw() -> None:
    global prev_lines
    cols, _ = shutil.get_terminal_size()
    out = []
    if prev_lines:
        out.append("\x1b[2K\x1b[1A" * (prev_lines - 1) + "\x1b[2K\r")
    w = max(cols, 4)
    box = [
        "╭" + "─" * (w - 2) + "╮",
        ("│ > prompt " + f"{cols}x{shutil.get_terminal_size()[1]}").ljust(w - 1)[: w - 1] + "│",
        "╰" + "─" * (w - 2) + "╯",
        "  ? for shortcuts",
    ]
    out.append("\r\n".join(box))
    prev_lines = len(box)
    sys.stdout.write("".join(out))
    sys.stdout.flush()


def on_winch(_sig, _frm) -> None:
    draw()


for i in range(1, 121):
    sys.stdout.write(f"● history {i:3d} ─ ▀▄█ あいう 日本語 " + "x" * ((i * 7) % 50) + "\r\n")
signal.signal(signal.SIGWINCH, on_winch)
draw()
while True:
    time.sleep(3600)
