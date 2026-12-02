"""Records a real terminal session: runs a command in a pty of a fixed size,
types input like a person, and saves every output chunk with its time."""
import fcntl, json, os, pty, re, select, struct, sys, termios, time

def record(argv, cols, rows, steps, out, env=None, limit=600):
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(sys.stdout.fileno(), termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        os.execvpe(argv[0], argv, {**os.environ, **(env or {}), "TERM": "xterm-256color"})
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    t0 = time.monotonic(); chunks = []; seen = b""
    # A character split across two reads must not become two replacement
    # characters: decode incrementally, as a terminal does.
    import codecs; dec = codecs.getincrementaldecoder("utf-8")("replace")
    def pump(wait):
        nonlocal seen
        end = time.monotonic() + wait
        while True:
            left = end - time.monotonic()
            if left <= 0: return True
            r, _, _ = select.select([fd], [], [], min(left, 0.05))
            if r:
                try: data = os.read(fd, 65536)
                except OSError: return False
                if not data: return False
                text = dec.decode(data)
                if text: chunks.append([time.monotonic() - t0, text])
                seen += data
    for kind, arg in steps:
        if kind == "wait": pump(arg)
        elif kind == "expect":           # wait until the output since now matches
            mark = len(seen); deadline = time.monotonic() + limit
            while not re.search(arg.encode(), seen[mark:]) and time.monotonic() < deadline:
                if not pump(0.1): break
            if time.monotonic() >= deadline: print("timed out waiting for", arg, file=sys.stderr)
        elif kind == "type":             # one key at a time, like a person
            for ch in arg:
                os.write(fd, ch.encode()); pump(0.035)
        elif kind == "key":
            os.write(fd, arg.encode()); pump(0.05)
    pump(1.0)
    try: os.kill(pid, 9)
    except ProcessLookupError: pass
    json.dump({"cols": cols, "rows": rows, "chunks": chunks}, open(out, "w"))
    print(f"recorded {len(chunks)} chunks over {chunks[-1][0]:.1f}s -> {out}")

if __name__ == "__main__":
    cfg = json.load(open(sys.argv[1]))
    record(cfg["argv"], cfg["cols"], cfg["rows"], cfg["steps"], cfg["out"], cfg.get("env"))
