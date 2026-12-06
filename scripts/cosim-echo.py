#!/usr/bin/env python3
"""A test co-simulator for `--cosim` (docs/cosim.md): it answers each frame a board sends with
the same frame on the same bus 0.5 ms later, with the ID's top bit (0x400) flipped so the guest
can tell an echo from its own frame. One session, then it exits.

    python3 scripts/cosim-echo.py [--port 7600]
"""
import argparse, json, socket, sys

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=7600)
    ap.add_argument("--latency-ns", type=int, default=500_000)
    a = ap.parse_args()
    with socket.create_server(("127.0.0.1", a.port)) as srv:
        print(f"cosim-echo: listening on 127.0.0.1:{a.port}", file=sys.stderr, flush=True)
        conn, _ = srv.accept()
        with conn, conn.makefile("r") as rd, conn.makefile("w") as wr:
            steps = frames = 0
            for line in rd:
                m = json.loads(line)
                if m["op"] == "hello":
                    reply = {"v": 1, "op": "hello", "period_ns": m.get("period_ns", 1_000_000)}
                elif m["op"] == "step":
                    steps += 1
                    echo = []
                    for f in m["out"]:
                        frames += 1
                        e = dict(f, id=f["id"] ^ 0x400 if not f.get("ext") else f["id"] ^ (1 << 28))
                        e["t"] = max(m["t"], f["t"] + a.latency_ns)
                        echo.append(e)
                    reply = {"op": "done", "t": m["t"], "in": echo}
                else:
                    break
                wr.write(json.dumps(reply, separators=(",", ":")) + "\n")
                wr.flush()
            print(f"cosim-echo: {steps} steps, {frames} frames echoed", file=sys.stderr)

if __name__ == "__main__":
    main()
