#!/usr/bin/env python3
"""Validate the `## AI assistance` section of a PR (PR Assistant `ai_assistance` job).

The section is not a formality: it names the human who owns the diff. This
script checks the **rendered** body, not the Markdown source, so HTML comments,
bold text, `<details>`, or a differently-spelled checkbox cannot pass. It
requires:

  * exactly one visible `## AI assistance` heading;
  * immediately after it, a `<ul>` with exactly three `<li>` items;
  * item 1: `AI usage: <something>` (or exactly `None`);
  * item 2: `Responsible human: @<login>`, where the account exists, is a
    `User` (not a bot or organisation), and - for a human-authored PR - is the
    PR author;
  * item 3: the attestation text, verbatim, with its checkbox checked.

Reads the payload from `GITHUB_EVENT_PATH`, writes `ai` = valid/invalid and
`problems` to `GITHUB_OUTPUT`, and exits non-zero when the section is
incomplete. Stdlib only.
"""

import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
import uuid
from dataclasses import dataclass, field
from datetime import datetime
from html.parser import HTMLParser

REQUIRED_ATTESTATION = (
    "The responsible human has read every line of this diff and can explain each change"
)

# The section became required on this date; PRs opened before it are grandfathered
# so the gate can be rolled out without a flag day on open PRs.
ENFORCED_FROM = datetime.fromisoformat("2026-12-02T00:00:00+00:00")

VOID_ELEMENTS = {
    "area",
    "base",
    "br",
    "col",
    "embed",
    "hr",
    "img",
    "input",
    "link",
    "meta",
    "param",
    "source",
    "track",
    "wbr",
}


@dataclass
class Element:
    tag: str
    attrs: dict = field(default_factory=dict)
    children: list = field(default_factory=list)


class TreeBuilder(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.root = Element("root")
        self.stack = [self.root]

    def handle_starttag(self, tag, attrs):
        node = Element(tag.lower(), {k.lower(): v for k, v in attrs})
        self.stack[-1].children.append(node)
        if node.tag not in VOID_ELEMENTS:
            self.stack.append(node)

    def handle_startendtag(self, tag, attrs):
        self.stack[-1].children.append(
            Element(tag.lower(), {k.lower(): v for k, v in attrs})
        )

    def handle_endtag(self, tag):
        tag = tag.lower()
        for index in range(len(self.stack) - 1, 0, -1):
            if self.stack[index].tag == tag:
                self.stack = self.stack[:index]
                return

    def handle_data(self, data):
        self.stack[-1].children.append(data)


def normalize(text):
    return " ".join(text.split())


def text_of(node):
    parts = []
    for child in node.children:
        parts.append(child if isinstance(child, str) else text_of(child))
    return normalize("".join(parts))


def elements(node, tag):
    return [c for c in node.children if isinstance(c, Element) and c.tag == tag]


def next_element(root, start):
    for child in root.children[start:]:
        if isinstance(child, str):
            if child.strip():
                return None
            continue
        return child
    return None


def validate_rendered(html):
    builder = TreeBuilder()
    builder.feed(html)
    builder.close()
    root = builder.root

    headings = [
        (i, c)
        for i, c in enumerate(root.children)
        if isinstance(c, Element)
        and c.tag == "h2"
        and text_of(c).casefold() == "ai assistance"
    ]
    if not headings:
        return ["the visible `## AI assistance` section is missing"], None
    if len(headings) > 1:
        return [
            "the PR must contain exactly one visible `## AI assistance` section"
        ], None

    index, _ = headings[0]
    listing = next_element(root, index + 1)
    if listing is None or listing.tag != "ul":
        return [
            "the `## AI assistance` heading must be followed by the required three-item list"
        ], None

    items = elements(listing, "li")
    if len(items) != 3:
        return ["the `## AI assistance` list must contain exactly three items"], None

    problems = []
    usage = re.fullmatch(r"AI usage:\s*(.+)", text_of(items[0]), re.IGNORECASE)
    if not usage or not usage.group(1).strip():
        problems.append("`AI usage:` is not filled in (write `None` if no AI was used)")

    human = re.fullmatch(
        r"Responsible human:\s*@([A-Za-z0-9-]+)", text_of(items[1]), re.IGNORECASE
    )
    if not human:
        problems.append(
            "`Responsible human:` must name a real GitHub user, e.g. `@octocat`"
        )

    boxes = [
        d
        for d in items[2].children
        if isinstance(d, Element)
        and d.tag == "input"
        and (d.attrs.get("type") or "").casefold() == "checkbox"
    ]
    checked = len(boxes) == 1 and "checked" in boxes[0].attrs
    if text_of(items[2]) != REQUIRED_ATTESTATION or not checked:
        problems.append(
            'the checkbox "%s" is not checked exactly as written' % REQUIRED_ATTESTATION
        )

    return problems, (human.group(1) if human else None)


def check_responsible_human(username, pull_request):
    """Return a problem string when `username` cannot own this pull request."""
    try:
        account = api("GET", "/users/" + username)
    except Exception as error:  # 404, network failure - both mean "not usable"
        return "`Responsible human: @%s` does not resolve to a GitHub account (%s)" % (
            username,
            error,
        )
    if not isinstance(account, dict) or account.get("type") != "User":
        kind = (
            "an account"
            if not isinstance(account, dict)
            else "a %s" % account.get("type")
        )
        return "`Responsible human: @%s` is not a user account (%s)" % (username, kind)
    author = pull_request.get("user") or {}
    author_login = (author.get("login") or "").lower()
    author_type = author.get("type") or "User"
    # A bot or an organization opens the PR on someone's behalf, so the
    # declaration names the human behind it; a PR opened by a person must name
    # that person.
    if author_type == "User" and author_login and author_login != username.lower():
        return "`Responsible human: @%s` is not the pull request's author (@%s)" % (
            username,
            author.get("login"),
        )
    return None


def api(method, path, payload=None):
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "infinity-pr-assistant",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    token = os.environ.get("GITHUB_TOKEN")
    if token:
        headers["Authorization"] = "Bearer " + token
    data = json.dumps(payload).encode() if payload is not None else None
    request = urllib.request.Request(
        "https://api.github.com" + path, data=data, headers=headers, method=method
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        body = response.read().decode()
        if response.headers.get_content_type() == "application/json":
            return json.loads(body) if body else None
        return body


def write_output(name, value):
    path = os.environ.get("GITHUB_OUTPUT")
    if not path:
        return
    delimiter = "ghadelimiter_%s" % uuid.uuid4().hex
    with open(path, "a", encoding="utf-8") as output:
        output.write("%s<<%s\n%s\n%s\n" % (name, delimiter, value, delimiter))


def workflow_error(message):
    escaped = message.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
    print("::error::%s" % escaped)


def main():
    event_path = os.environ.get("GITHUB_EVENT_PATH")
    if not event_path:
        raise RuntimeError("GITHUB_EVENT_PATH is not set")
    with open(event_path, encoding="utf-8") as event_file:
        event = json.load(event_file)

    pull_request = event["pull_request"]
    if pull_request.get("draft"):
        print("draft PR; skipping the AI assistance check")
        write_output("ai", "valid")
        return 0

    created = pull_request.get("created_at")
    if created:
        opened = datetime.fromisoformat(created)
        if opened < ENFORCED_FROM:
            print("PR opened before the policy took effect; skipping")
            write_output("ai", "valid")
            return 0

    body = pull_request.get("body") or ""
    context = (event.get("repository") or {}).get("full_name")
    rendered = api(
        "POST", "/markdown", {"text": body, "mode": "gfm", "context": context}
    )

    problems, username = validate_rendered(rendered)
    # A declaration that is syntactically valid can still name an account that
    # does not exist, or a bot, or somebody who has nothing to do with the pull
    # request. The section's point is that a specific human owns the change, so
    # the name has to resolve to a `User` and - unless the PR itself was opened
    # by a bot or an organization account - match the author.
    if username:
        problem = check_responsible_human(username, pull_request)
        if problem:
            problems.append(problem)
    write_output("ai", "invalid" if problems else "valid")
    if problems:
        write_output("problems", "\n".join("- " + p for p in problems))
        workflow_error("AI assistance section incomplete: " + "; ".join(problems))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
