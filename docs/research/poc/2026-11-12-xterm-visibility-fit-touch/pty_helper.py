"""stub gateway が子プロセスを本物の PTY で動かすための中継。

argv: <cols> <rows> <cmd...>
stdin  : フレーム列。1 byte の種別 + 4 byte の長さ (BE) + 本体
         種別 0 = 子への入力 bytes / 種別 1 = resize ("<cols>,<rows>")
stdout : PTY master から読んだ bytes をそのまま流す
"""
import fcntl
import os
import pty
import select
import struct
import sys
import termios


def set_size(fd: int, cols: int, rows: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def main() -> None:
    cols, rows = int(sys.argv[1]), int(sys.argv[2])
    cmd = sys.argv[3:]
    pid, master = pty.fork()
    if pid == 0:
        set_size(0, cols, rows)
        os.environ["TERM"] = "xterm-256color"
        os.environ.pop("TMUX", None)
        os.execvp(cmd[0], cmd)
    set_size(master, cols, rows)
    stdin = sys.stdin.buffer.fileno()
    stdout = sys.stdout.buffer.fileno()
    buf = b""
    while True:
        try:
            r, _, _ = select.select([master, stdin], [], [])
        except InterruptedError:
            continue
        if master in r:
            try:
                data = os.read(master, 65536)
            except OSError:
                break
            if not data:
                break
            os.write(stdout, data)
        if stdin in r:
            chunk = os.read(stdin, 65536)
            if not chunk:
                break
            buf += chunk
            while len(buf) >= 5:
                kind = buf[0]
                (length,) = struct.unpack(">I", buf[1:5])
                if len(buf) < 5 + length:
                    break
                body = buf[5 : 5 + length]
                buf = buf[5 + length :]
                if kind == 0:
                    os.write(master, body)
                elif kind == 1:
                    c, r_ = body.decode().split(",")
                    set_size(master, int(c), int(r_))
    try:
        os.kill(pid, 9)
    except ProcessLookupError:
        pass


if __name__ == "__main__":
    main()
