#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
"""Extracts elk_nir_optimize's pass loop for the ELK benchmark.

The benchmark compiles the extracted loop with its own OPT macro, which
makes the same NIR_PASS call as ELK's and times it: the list of passes stays
elk_nir.c's, with nothing in the benchmark that could drift from it.
"""
import sys
from pathlib import Path

START = "   bool progress;"
END = "   } while (progress && iterations < max_iterations);"


def extract(source: Path) -> str:
    lines = source.read_text().splitlines()
    starts = [index for index, line in enumerate(lines) if line.rstrip() == START]
    ends = [index for index, line in enumerate(lines) if line.rstrip() == END]
    if len(starts) != 1 or len(ends) != 1:
        raise SystemExit(
            f"{source}: expected one pass loop, found {len(starts)} starts "
            f"and {len(ends)} ends"
        )
    if ends[0] < starts[0]:
        raise SystemExit(f"{source}: the pass loop ends before it starts")
    body = lines[starts[0] : ends[0] + 1]
    # The pass loop's per-pass timing table is ELK's own; the benchmark's
    # TIMED_OPT records into its own report and defines no such table.
    body = [
        line
        for line in body
        if not line.startswith("   struct elk_nir_pass_time pass_times")
        and not line.startswith("   unsigned pass_time_count = 0;")
    ]
    depth = 0
    for line in body:
        depth += line.count("{") - line.count("}")
    if depth:
        raise SystemExit(f"{source}: unbalanced braces in the pass loop: {depth}")
    return "\n".join(body) + "\n"


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit(f"usage: {sys.argv[0]} ELK_NIR_C OUTPUT")
    source, output = Path(sys.argv[1]), Path(sys.argv[2])
    output.write_text(
        f"/* Generated from {source} by {Path(__file__).name}; do not edit. */\n"
        + extract(source)
    )


if __name__ == "__main__":
    main()
