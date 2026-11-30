#!/usr/bin/env python3
"""Unit tests for check_pr_ai_assistance.py.

Exercises `validate_rendered` against GitHub-flavoured HTML, so the Markdown
source form does not matter: only what a reviewer would *see* does.
"""

import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import check_pr_ai_assistance as checker

GOOD = """
<h2>AI assistance</h2>
<ul>
<li>AI usage: An AI agent drafted the patch; I rewrote the error paths.</li>
<li>Responsible human: <a href="https://github.com/octocat">@octocat</a></li>
<li><input type="checkbox" checked disabled> The responsible human has read every line of this diff and can explain each change</li>
</ul>
"""


def main():
    failures = []

    def expect(name, html, valid):
        problems, _ = checker.validate_rendered(html)
        if (not problems) == valid:
            print("ok   %s" % name)
        else:
            failures.append(name)
            print("FAIL %s -> %r" % (name, problems))

    expect("a complete declaration passes", GOOD, True)

    expect("no section fails", "<h2>Summary</h2><p>text</p>", False)

    expect("a section without a list fails", "<h2>AI assistance</h2><p>none</p>", False)

    expect(
        "two items fails",
        GOOD.replace(
            "<li>AI usage: An AI agent drafted the patch; I rewrote the error paths.</li>",
            "",
        ),
        False,
    )

    expect(
        "two sections fails",
        GOOD + "<h2>AI assistance</h2><ul><li>a</li><li>b</li><li>c</li></ul>",
        False,
    )

    expect(
        "an unfilled AI usage fails",
        GOOD.replace(
            "AI usage: An AI agent drafted the patch; I rewrote the error paths.",
            "AI usage:",
        ),
        False,
    )

    expect("a bare name without @ fails", GOOD.replace("@octocat", "octocat"), False)

    expect(
        "an unchecked box fails", GOOD.replace("checked disabled", "disabled"), False
    )

    expect(
        "reworded attestation fails",
        GOOD.replace(
            "read every line of this diff and can explain each change", "looked at it"
        ),
        False,
    )

    expect(
        "an HTML comment cannot hide the real body",
        "<!-- <h2>AI assistance</h2> -->\n" + GOOD,
        True,
    )

    expect(
        "a non-h2 heading does not count",
        GOOD.replace("<h2>AI assistance</h2>", "<h3>AI assistance</h3>"),
        False,
    )

    if failures:
        print("\n%d failure(s)" % len(failures))
        return 1
    print("\nall AI assistance checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
