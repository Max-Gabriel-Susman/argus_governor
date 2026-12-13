#!/usr/bin/env python3
"""Checks the repo's Markdown: every relative link reaches a file that's
there and, with a #fragment, a heading in it, the way GitHub makes heading
anchors; no em dash; and no AI tool named in the docs.

    python3 scripts/docs-check.py

Links to http(s), mailto and absolute paths aren't followed. A heading's
anchor is its text in lower case, with everything but letters, digits,
spaces, hyphens and underscores dropped and spaces made hyphens; a heading
that repeats takes -1, -2 and on, as GitHub numbers them."""

import os
import re
import subprocess
import sys

LINK = re.compile(r'(?<!!)\[[^\]]*\]\(([^)\s]+)(?:\s+"[^"]*")?\)')
HEADING = re.compile(r'^(#{1,6})\s+(.*?)\s*#*\s*$')
FENCE = re.compile(r'^\s*(```|~~~)')
TOOLS = re.compile(r'\b(ChatGPT|Copilot|Claude|Gemini|OpenAI|Anthropic|LLM)\b')


def files():
    out = subprocess.run(['git', 'ls-files', '-z', '--cached', '--others', '--exclude-standard', '*.md'],
                         check=True, capture_output=True, text=True).stdout
    return sorted(p for p in out.split('\0') if p and os.path.exists(p))


def lines_outside_code(text):
    fenced = False
    for n, line in enumerate(text.split('\n'), 1):
        if FENCE.match(line):
            fenced = not fenced
            continue
        if not fenced:
            yield n, line


def anchors(path, cache={}):
    if path not in cache:
        seen = {}
        found = set()
        with open(path, encoding='utf-8') as f:
            for _, line in lines_outside_code(f.read()):
                m = HEADING.match(line)
                if not m:
                    continue
                text = re.sub(r'`([^`]*)`', r'\1', m.group(2))
                text = re.sub(r'\[([^\]]*)\]\([^)]*\)', r'\1', text)
                slug = re.sub(r'[^\w\- ]', '', text.lower()).replace(' ', '-')
                n = seen.get(slug, 0)
                seen[slug] = n + 1
                found.add(slug if n == 0 else f'{slug}-{n}')
        cache[path] = found
    return cache[path]


def main():
    problems = []
    checked = 0
    for path in files():
        with open(path, encoding='utf-8') as f:
            text = f.read()
        for n, line in lines_outside_code(text):
            if '—' in line:
                problems.append(f'{path}:{n}: an em dash')
            if TOOLS.search(line):
                problems.append(f'{path}:{n}: names an AI tool: {TOOLS.search(line).group(0)}')
            for m in LINK.finditer(re.sub(r'`[^`]*`', '', line)):
                target = m.group(1)
                if re.match(r'^[a-z][a-z0-9+.-]*:', target) or target.startswith('/'):
                    continue
                file, _, fragment = target.partition('#')
                to = os.path.normpath(os.path.join(os.path.dirname(path), file)) if file else path
                checked += 1
                if not os.path.exists(to):
                    problems.append(f'{path}:{n}: {target}: no {to}')
                elif fragment and to.endswith('.md') and fragment not in anchors(to):
                    problems.append(f'{path}:{n}: {target}: no heading for #{fragment} in {to}')
    for p in problems:
        print(f'docs-check: {p}', file=sys.stderr)
    if problems:
        print(f'docs-check: FAIL, {len(problems)} problems', file=sys.stderr)
        return 1
    print(f'docs-check: {checked} relative links reach their files and headings, no em dash, no AI tool named: PASS')
    return 0


if __name__ == '__main__':
    os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..'))
    sys.exit(main())
