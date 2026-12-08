#!/usr/bin/env python3
"""Compare two coordinator_backup.json files (open-coordinator-backup v1).

Meant for checking `z2m-rs --backup` against the backup Zigbee2MQTT wrote for
the same adapter:

    python3 tools/backup-diff.py zigbee2mqtt/coordinator_backup.json z2m-rs-backup.json

Values are normalised before comparing (hex case, PAN ID zero padding, device
order), metadata is ignored, and frame counters only have to be monotonic: the
adapter keeps counting between the two backups, so the second file may hold
higher counters (pass the older file first). Keys are never printed, only
whether they match.

Exit status: 0 when the backups describe the same network, 1 when they differ,
2 on unreadable input.
"""

import json
import sys

SECRET = ("key", "tclk_seed")


def hexnorm(value):
    if value is None:
        return None
    return str(value).lower().removeprefix("0x")


def intnorm(value):
    """PAN ID and network addresses are hex strings, possibly unpadded."""
    if value is None:
        return None
    return f"0x{int(str(value), 16):04x}"


def load(path):
    try:
        with open(path, encoding="utf-8") as f:
            doc = json.load(f)
    except (OSError, ValueError) as e:
        sys.exit(f"{path}: {e}")
    fmt = doc.get("metadata", {}).get("format")
    if fmt != "zigpy/open-coordinator-backup":
        print(f"warning: {path}: format is {fmt!r}", file=sys.stderr)
    return doc


class Report:
    def __init__(self):
        self.problems = 0
        self.notes = 0

    def same(self, name, a, b):
        if a == b:
            print(f"  ok      {name}" + ("" if name.endswith(SECRET) else f" = {a}"))
            return True
        self.problems += 1
        if name.endswith(SECRET):
            print(f"  DIFFER  {name} (values hidden)")
        else:
            print(f"  DIFFER  {name}: {a} != {b}")
        return False

    def counter(self, name, old, new):
        if old is None or new is None:
            self.same(name, old, new)
        elif new < old:
            self.problems += 1
            print(f"  DIFFER  {name}: went down {old} -> {new}")
        elif new == old:
            print(f"  ok      {name} = {old}")
        else:
            self.notes += 1
            print(f"  note    {name}: {old} -> {new} (+{new - old})")


def network(r, a, b):
    print("network")
    r.same("coordinator_ieee", hexnorm(a.get("coordinator_ieee")), hexnorm(b.get("coordinator_ieee")))
    r.same("pan_id", intnorm(a.get("pan_id")), intnorm(b.get("pan_id")))
    r.same("extended_pan_id", hexnorm(a.get("extended_pan_id")), hexnorm(b.get("extended_pan_id")))
    for field in ("channel", "channel_mask", "nwk_update_id", "security_level"):
        r.same(field, a.get(field), b.get(field))
    ka, kb = a.get("network_key", {}), b.get("network_key", {})
    r.same("network_key.key", hexnorm(ka.get("key")), hexnorm(kb.get("key")))
    r.same("network_key.sequence_number", ka.get("sequence_number"), kb.get("sequence_number"))
    r.counter("network_key.frame_counter", ka.get("frame_counter"), kb.get("frame_counter"))
    za = a.get("stack_specific", {}).get("zstack", {})
    zb = b.get("stack_specific", {}).get("zstack", {})
    r.same("stack_specific.zstack.tclk_seed", hexnorm(za.get("tclk_seed")), hexnorm(zb.get("tclk_seed")))


def devices(r, a, b):
    da = {hexnorm(d.get("ieee_address")): d for d in a.get("devices", [])}
    db = {hexnorm(d.get("ieee_address")): d for d in b.get("devices", [])}
    print(f"devices ({len(da)} vs {len(db)})")
    for ieee in sorted(da.keys() | db.keys()):
        if ieee not in db or ieee not in da:
            r.problems += 1
            print(f"  MISSING {ieee}: only in the {'first' if ieee in da else 'second'} file")
            continue
        x, y = da[ieee], db[ieee]
        r.same(f"{ieee}.nwk_address", intnorm(x.get("nwk_address")), intnorm(y.get("nwk_address")))
        r.same(f"{ieee}.is_child", x.get("is_child"), y.get("is_child"))
        lx, ly = x.get("link_key"), y.get("link_key")
        if lx is None or ly is None:
            r.same(f"{ieee}.link_key present", lx is not None, ly is not None)
            continue
        r.same(f"{ieee}.link_key.key", hexnorm(lx.get("key")), hexnorm(ly.get("key")))
        r.counter(f"{ieee}.link_key.rx_counter", lx.get("rx_counter"), ly.get("rx_counter"))
        r.counter(f"{ieee}.link_key.tx_counter", lx.get("tx_counter"), ly.get("tx_counter"))


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    a, b = load(sys.argv[1]), load(sys.argv[2])
    for doc, path in ((a, sys.argv[1]), (b, sys.argv[2])):
        meta = doc.get("metadata", {})
        print(f"{path}: source {meta.get('source')}, date {meta.get('internal', {}).get('date')}")
    r = Report()
    network(r, a, b)
    devices(r, a, b)
    print()
    if r.problems:
        print(f"{r.problems} difference(s), {r.notes} counter change(s)")
        return 1
    print(f"same network; {r.notes} counter change(s)")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except SystemExit as e:
        if isinstance(e.code, str):
            print(e.code, file=sys.stderr)
            sys.exit(2)
        raise
