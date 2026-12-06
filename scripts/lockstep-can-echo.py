#!/usr/bin/env python3
"""A test node for `--lockstep` (docs/lockstep.md): it declares the ports it is given as CAN
ports and answers every frame that comes in on one with the same frame on the same port 0.5 ms
later, with the ID's top bit (0x400; 1 << 28 for an extended ID) flipped so the guest can tell an
echo from its own frame. Spawned by the kernel on a pipe (stdin/stdout), or connecting with
`--lockstep tcp:HOST:PORT`. No dependencies.

    python3 scripts/lockstep-can-echo.py [--lockstep ADDR] [--latency-ns N] PORT...
"""
import argparse, json, socket, sys


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("ports", nargs="+")
    ap.add_argument("--lockstep")
    ap.add_argument("--latency-ns", type=int, default=500_000)
    a = ap.parse_args()
    if a.lockstep:
        host, port = a.lockstep.removeprefix("tcp:").rsplit(":", 1)
        f = socket.create_connection((host, int(port))).makefile("rw")
        rd = wr = f
    else:
        rd, wr = sys.stdin, sys.stdout
    t_prev, queue, echoed = 0, [], 0
    for line in rd:
        m = json.loads(line)
        if m["type"] == "hello":
            t_prev = m.get("t", 0)
            done = {"type": "done", "t": t_prev, "wake": None, "out": [],
                    "ports": [{"name": p, "kind": "can"} for p in a.ports], "signals": {"in": [], "out": []}}
        elif m["type"] == "step":
            t = m["t"]
            for ev in m["in"]:
                if ev["type"] == "frame":
                    e = {k: v for k, v in ev.items() if k != "t"}
                    e["can_id"] = ev["can_id"] ^ ((1 << 28) if ev.get("ext") else 0x400)
                    queue.append((ev["t"] + a.latency_ns, e))
            out = [dict(e, t=max(et, t_prev)) for et, e in queue if et <= t]
            queue = [(et, e) for et, e in queue if et > t]
            echoed += len(out)
            # woken for the next echo due; otherwise only when a frame comes in
            done = {"type": "done", "t": t, "wake": min((et for et, _ in queue), default=None), "out": out}
            t_prev = t
        else:
            print(f"lockstep-can-echo: {echoed} frames echoed", file=sys.stderr)
            return
        wr.write(json.dumps(done, separators=(",", ":")) + "\n")
        wr.flush()


if __name__ == "__main__":
    main()
