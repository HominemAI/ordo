#!/usr/bin/env python3
"""Read the commands of a runbook from docs/howto-rotating-credentials.md.

    page.py runbooks PAGE
        each runbook's id (its heading, as the page links to it)
    page.py block PAGE ID TEXT [PLACEHOLDER=VALUE]...
        the whole fenced block of runbook ID that holds TEXT
    page.py line PAGE ID TEXT [PLACEHOLDER=VALUE]...
        the one command that holds TEXT: from a fenced block, with the shell
        functions that block defines, or from `code` in a sentence
    page.py left PAGE ID LEDGER SKIP
        the commands in fenced blocks that LEDGER does not list, except one
        that begins with SKIP (empty: none is excepted)

`block` and `line` print shell text, and add what they chose to the file
REHEARSE_LEDGER names. They fail when the page has no such command, when more
than one holds TEXT, and when a placeholder is left without a value, so a
change to the page cannot pass unseen. The page's placeholders are
`<words>`, and `m_...` and `p_...` for an id.
"""
import os
import re
import sys


def slug(heading):
    kept = re.sub(r"[^\w\- ]", "", heading.strip().lower())
    return kept.replace(" ", "-")


def sections(path):
    """{id: (fenced blocks, text outside them)}, in the page's order."""
    out, here, fence = {}, None, None
    with open(path, encoding="utf-8") as f:
        for line in f.read().splitlines():
            if line.startswith("```"):
                if fence is None:
                    fence = []
                else:
                    if here is not None:
                        out[here][0].append("\n".join(fence))
                    fence = None
            elif fence is not None:
                fence.append(line)
            elif line.startswith("## "):
                here = slug(line[3:])
                out[here] = ([], [])
            elif here is not None:
                out[here][1].append(line)
    if fence is not None:
        sys.exit("page.py: a code block is never closed")
    return out


def commands(block):
    """The commands of a block, each with its continued lines. Comments go."""
    out, now = [], []
    for line in block.splitlines():
        if not now and (not line.strip() or line.lstrip().startswith("#")):
            continue
        now.append(line)
        text = "\n".join(now)
        open_function = re.match(r"\w+\(\) \{", text) and line != "}"
        if line.endswith("\\") or line.endswith("|") or open_function or text.count("'") % 2:
            continue
        out.append(text)
        now = []
    if now:
        out.append("\n".join(now))
    return out


def is_function(command):
    return re.match(r"\w+\(\) \{", command) is not None


def fill(text, pairs):
    for pair in pairs:
        name, value = pair.split("=", 1)
        if name not in text:
            sys.exit(f"page.py: the page's command has no `{name}`:\n{text}")
        text = text.replace(name, value)
    for line in text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        left = re.search(r"<[A-Za-z][^<>]*>|\b[mp]_\.\.\.", line)
        if left:
            sys.exit(f"page.py: the page's command needs a value for `{left.group(0)}`:\n{text}")
    return text


def one(found, what, text, runbook):
    if len(found) != 1:
        n = "no" if not found else str(len(found))
        sys.exit(f"page.py: {n} {what} under `{runbook}` holds `{text}`; the page changed, "
                 f"so change scripts/rehearse/rotate.sh with it")
    return found[0]


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    act, page = sys.argv[1], sections(sys.argv[2])
    if act == "runbooks":
        print("\n".join(page))
        return
    runbook = sys.argv[3]
    if runbook not in page:
        sys.exit(f"page.py: the page has no runbook `{runbook}`")
    blocks, prose = page[runbook]
    if act == "left":
        with open(sys.argv[4], encoding="utf-8") as f:
            ran = f.read().split("\0")
        skip = sys.argv[5]
        for c in (c for b in blocks for c in commands(b)):
            if not is_function(c) and c not in ran and not (skip and c.startswith(skip)):
                print(c)
        return
    text, pairs = sys.argv[4], sys.argv[5:]
    if act == "block":
        block = one([b for b in blocks if text in b], "block", text, runbook)
        chosen, shell = commands(block), block
    elif act == "line":
        found = [(c, b) for b in blocks for c in commands(b) if text in c and not is_function(c)]
        if not found:
            spans = re.findall(r"`([^`]+)`", "\n".join(prose))
            found = [(c, "") for c in dict.fromkeys(spans) if text in c]
        command, block = one(found, "command", text, runbook)
        chosen = [command]
        shell = "\n".join([c for c in commands(block) if is_function(c)] + [command])
    else:
        sys.exit(__doc__)
    filled = fill(shell, pairs)
    if os.environ.get("REHEARSE_LEDGER"):
        with open(os.environ["REHEARSE_LEDGER"], "a", encoding="utf-8") as f:
            f.write("".join(c + "\0" for c in chosen))
    print(filled)


if __name__ == "__main__":
    main()
