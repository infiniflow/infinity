#!/usr/bin/env python3
"""Unit tests for check_pr_quality.py."""

import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import check_pr_quality as checker

GOOD = """\
## Summary

The reader took the read timestamp from a thread-local, so a statement that
resumed on another worker saw a stale one and dropped the rows it had just
written. It now travels in a task-local scope.

## Tests

- [x] Unit Test
"""


def main():
    failures = []

    def expect(name, body, valid):
        problems = checker.validate_body(body)
        got = not problems
        if got == valid:
            print("ok   %s" % name)
        else:
            failures.append(name)
            print("FAIL %s -> %r" % (name, problems))

    expect("a good description passes", GOOD, True)
    expect("an empty body fails", "", False)
    expect("a body of only comments fails", "<!-- template -->", False)
    expect(
        "a placeholder Summary fails",
        "## Summary\n\n<!-- describe -->\n\n## Tests\n- [x] Unit Test\n",
        False,
    )
    expect("a one-word Summary fails", "## Summary\n\nfix\n", False)

    long_block = "## Summary\n" + ("A real sentence about the change. " * 4) + "\n```\n"
    long_block += "".join("line %d\n" % i for i in range(200)) + "```\n"
    expect("a 200-line code block fails", long_block, False)

    repeated = "## Summary\n" + ("A real sentence about the change. " * 4) + "\n"
    repeated += "this exact sentence is long enough to count as boilerplate\n" * 5
    expect("repeated boilerplate fails", repeated, False)

    oversized = "## Summary\n" + ("A real sentence about the change. " * 4) + "\n"
    oversized += "x" * 9000
    expect("an 9000-char body fails", oversized, False)

    if failures:
        print("\n%d failure(s)" % len(failures))
        return 1
    print("\nall quality checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
