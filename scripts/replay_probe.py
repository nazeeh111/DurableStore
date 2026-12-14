#!/usr/bin/env python3
"""Measure complete CLI reads of independently encoded disposable v1 logs."""

import argparse
import hashlib
import json
import os
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path
from statistics import median


def fixture(directory, count, size):
    def checked(data):
        return data + struct.pack("<I", zlib.crc32(data))

    (directory / "LOCK").touch()
    log = directory / "data.wal"
    with log.open("wb") as output:
        output.write(checked(struct.pack("<8sI", b"DSTOR001", 1)))
        for i in range(count):
            # The requested key comes first, so a correct reader still has to
            # check every unrelated later row before returning the result.
            value = b"ok" if i == 0 else bytes([i % 251]) * size
            data = struct.pack(">Q", i) + value
            header = struct.pack(
                "<4sB3xQIII", b"DSR1", 0, i + 1, 8, len(value), zlib.crc32(data)
            )
            output.write(checked(header))
            output.write(data)
    return log


def sample(binary, directory, command, count):
    args = [binary, directory, command]
    if command != "health":
        args.append("00" * 8)
    with tempfile.TemporaryFile() as out:
        start = time.perf_counter()
        with subprocess.Popen(args, stdout=out) as proc:
            _, status, usage = os.wait4(proc.pid, 0)
            elapsed = time.perf_counter() - start
            proc.returncode = os.waitstatus_to_exitcode(status)
        if proc.returncode:
            raise subprocess.CalledProcessError(proc.returncode, args)
        out.seek(0)
        result = json.load(out)
    if command == "health":
        valid = result["status"] == "good" and result["records"] == count
    else:
        valid = result["found"] and result["value_hex"] == "6f6b"
        if command == "peek":
            valid &= (
                result["last_record"],
                result["records"],
                result["tail_bytes"],
            ) == (1, count, 0)
    if not valid:
        raise ValueError(f"Unexpected {command} result")
    rss = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    return round(elapsed * 1000, 3), rss


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument(
        "--baseline", type=Path, help="Earlier CLI supporting get and health"
    )
    args = parser.parse_args()
    programs = {"current": args.binary.resolve(strict=True)}
    if args.baseline:
        programs["baseline"] = args.baseline.resolve(strict=True)
    cases = [(name, cmd) for name in programs for cmd in ["get", "health"]]
    cases.append(("current", "peek"))
    for count, size in [(100_000, 32), (4096, 16_384)]:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            log = fixture(directory, count, size)
            digest = hashlib.sha256(log.read_bytes()).hexdigest()
            results = {f"{name} {cmd}": [] for name, cmd in cases}
            for trial in range(6):
                for name, cmd in cases if trial % 2 == 0 else reversed(cases):
                    reading = sample(programs[name], directory, cmd, count)
                    if trial:  # Exclude one warm-up per case.
                        results[f"{name} {cmd}"].append(reading)
            if hashlib.sha256(log.read_bytes()).hexdigest() != digest:
                raise ValueError("A read modified the test log")
            print(
                json.dumps(
                    {
                        "records": count,
                        "log_bytes": log.stat().st_size,
                        "sha256": digest,
                        "median_ms_rss_bytes": {
                            k: list(map(median, zip(*v))) for k, v in results.items()
                        },
                        "samples_ms_rss_bytes": results,
                    }
                ),
                flush=True,
            )


if __name__ == "__main__":
    main()
