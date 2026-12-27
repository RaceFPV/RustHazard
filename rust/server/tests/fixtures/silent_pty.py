#!/usr/bin/env python3
"""A serial port that opens but never answers: a pty with no node behind it.

Writes the slave path to --port-file and sleeps without reading or writing the
master side, so a node probe on the port only reads timeouts (the device is
not a node, or is silent).
"""

import argparse
import os
import time
import tty


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port-file", required=True)
    parser.add_argument("--hold", type=float, default=120.0)
    args = parser.parse_args()
    master, slave = os.openpty()
    tty.setraw(master)
    tty.setraw(slave)
    path = os.ttyname(slave)
    tmp = args.port_file + ".tmp"
    with open(tmp, "w", encoding="utf-8") as handle:
        handle.write(path)
    os.replace(tmp, args.port_file)
    time.sleep(args.hold)


if __name__ == "__main__":
    main()
