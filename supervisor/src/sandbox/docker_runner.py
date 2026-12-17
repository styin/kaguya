"""Embedded in docker exec. One JSON line is data; subsequent EOF means cancel."""

import json
import os
import select
import signal
import socket
import subprocess
import sys
import tempfile
from pathlib import Path


def main():
    interpreter, filename, timeout = sys.argv[1:]
    frame = sys.stdin.buffer.readline()
    if not frame.endswith(b"\n"):
        return 125
    code, stdin = json.loads(frame)
    script = Path(filename)
    return run(interpreter, script, code, stdin, float(timeout))


def run(interpreter, script, code, stdin, timeout):
    # SIGCHLD also wakes select if the interpreter exits before select starts.
    reader, writer = socket.socketpair()
    writer.setblocking(False)
    signal.set_wakeup_fd(writer.fileno())
    signal.signal(signal.SIGCHLD, lambda *_: None)
    try:
        with tempfile.TemporaryFile() as data:
            data.write((stdin or "").encode())
            data.seek(0)
            with script.open("x", encoding="utf-8") as source:
                source.write(code)
            if select.select([sys.stdin], [], [], 0)[0]:
                return 125
            child = subprocess.Popen([interpreter, str(script)], stdin=data, start_new_session=True)
            ready = select.select([sys.stdin, reader], [], [], timeout)[0]
            if child.poll() is not None:
                return child.returncode
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.wait()
            return 125 if sys.stdin in ready else 124
    finally:
        signal.set_wakeup_fd(-1)
        reader.close()
        writer.close()
        script.unlink(missing_ok=True)


sys.exit(main())
