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

    # The declaration has to name a real account that owns the change: a name
    # that resolves to nothing, to a bot, or to somebody other than the author
    # is not an owner.
    def human(name, account, author, author_type="User"):
        original = checker.api

        def fake(method, path, payload=None):
            if method == "GET" and path.startswith("/users/"):
                if account is None:
                    raise RuntimeError("HTTP Error 404: Not Found")
                return account
            return original(method, path, payload)

        checker.api = fake
        try:
            return checker.check_responsible_human(
                name, {"user": {"login": author, "type": author_type}}
            )
        finally:
            checker.api = original

    cases = [
        ("the author passes", human("octocat", {"type": "User"}, "octocat"), None),
        (
            "an unknown account fails",
            human("ghost", None, "octocat"),
            "does not resolve",
        ),
        (
            "a bot is not a human",
            human("dependabot", {"type": "Bot"}, "dependabot", "Bot"),
            "not a user account",
        ),
        (
            "another account fails",
            human("someone", {"type": "User"}, "octocat"),
            "not the pull request's author",
        ),
        (
            "a bot-authored PR may name a human",
            human("octocat", {"type": "User"}, "infinity-bot", "Bot"),
            None,
        ),
    ]
    for name, problem, expected in cases:
        ok = (problem is None and expected is None) or (
            problem is not None and expected in problem
        )
        if ok:
            print("ok   %s" % name)
        else:
            failures.append(name)
            print("FAIL %s -> %r (expected %r)" % (name, problem, expected))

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
