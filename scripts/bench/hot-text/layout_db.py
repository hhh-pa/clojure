#!/usr/bin/env python3
"""Generate `rust/aot-layout.dat` (#277): what each generic training
program executes and how large each function is, for the per-program
text order of AOT links.

usage: layout_db.py [--sizes BINARY] OUT.dat SOURCE.clj=PROFILE.cg...

An AOT binary's peak RSS is the 64 KiB text windows it touches. The
runtime's functions a program runs total a few hundred KB, but a fixed
link order scatters them over most of the hot section, so a small
program touches 30 windows for 350 KB of code; laid out by what it
runs, it touches 14. With this table the compiler orders a program's
text at build time (`layout.rs` in clj-aot): the program's tokens give
every training program a signed weight, a function's score is the
weighted number of training programs that run it, and the functions
with a positive score come first, the highest score per byte ahead.
`--sizes BINARY` is a symbols-kept binary linked against the same
runtime (`nm -S` reads each function's bytes from it); a function
missing there, or no binary, sizes 0.

Each profile is read whole. `hot_text.executed` only attributes a
profile's first records to the program: an AOT binary carries no debug
information for most of its code, and once callgrind files one function
under an unknown object the rest of the file names no object. Here the
symbol itself decides: every named function with self cost belongs to
the static binary.

Training set: the same generic programs as regen-aot.sh (the shared
hot-text workloads, the AOT workloads and the i259 corpus), never the
interpreter-only workloads or the benchmark snippets and their inputs.

The file holds one `G` line per distinct function glob, then one `P`
record per training program:

    G <glob> <bytes>
    P <name>
    T <token> ...
    F <glob index> ...

Globs are `hot_text.glob` forms (crate hashes wildcarded), so the table
survives unrelated edits; a renamed function falls back to the default
order.
"""
import argparse
import collections
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import hot_text  # noqa: E402

TOKEN_CHARS = set("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_*!?<>=+-/.'")


def tokens(source):
    """The head symbols of the source's lists: the token that follows
    each `(` (the same rule as `layout::tokens` in clj-aot). Comments run
    to the end of their line outside strings; a backslash quotes the next
    character outside strings."""
    out, tok = set(), None
    i, n, in_string = 0, len(source), False
    while i < n:
        c = source[i]
        if not in_string and tok not in (None, '') and c not in TOKEN_CHARS:
            out.add(tok)
            tok = None
        if in_string:
            if c == '\\' and i + 1 < n:
                i += 1
            elif c == '"':
                in_string = False
        elif c == '"':
            tok = None
            in_string = True
        elif c == ';':
            while i < n and source[i] != '\n':
                i += 1
            continue
        elif c == '\\':
            if tok == '':
                tok = None
            i += 1
        elif c == '(':
            tok = ''
        elif tok == '':  # right after `(`: whitespace may come first
            if not c.isspace():
                tok = c if c in TOKEN_CHARS else None
        elif tok is not None:
            if c in TOKEN_CHARS:
                tok += c
            else:
                out.add(tok)
                tok = None
        i += 1
    if tok:
        out.add(tok)
    return out


def executed(path):
    """Every named function of a callgrind output with self cost, in
    order of first appearance."""
    names, cur, skip, order = {}, None, False, []

    def resolve(spec):
        m = re.match(r'\((\d+)\)\s*(.*)$', spec)
        if not m:
            return spec
        if m.group(2):
            names[m.group(1)] = m.group(2)
        return names.get(m.group(1), '')

    with open(path, errors='replace') as f:
        for line in f:
            line = line.rstrip('\n')
            if line.startswith('fn='):
                cur = resolve(line[3:])
            elif line.startswith('cfn='):
                resolve(line[4:])
            elif line.startswith('calls='):
                skip = True
            elif line[:1].isdigit() or line[:1] in '+-*':
                if skip:
                    skip = False
                elif cur and cur not in order:
                    order.append(cur)
    return order


def sizes(binary):
    """Bytes of code per glob in a symbols-kept binary, from `nm -S`."""
    out = collections.Counter()
    if binary:
        nm = subprocess.run(['nm', '-S', '--defined-only', binary],
                            capture_output=True, text=True, errors='replace').stdout
        for line in nm.splitlines():
            q = line.split(None, 3)
            if len(q) == 4 and q[2] in 'tTwW' and q[1] != '0':
                out[hot_text.glob(q[3])] += int(q[1], 16)
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    ap.add_argument('--sizes', help='a symbols-kept binary linked against the profiled runtime')
    ap.add_argument('out')
    ap.add_argument('pairs', nargs='+', metavar='SOURCE.clj=PROFILE.cg')
    args = ap.parse_args()
    bytes_of = sizes(args.sizes)
    globs, index, records = [], {}, []
    for pair in args.pairs:
        src, cg = pair.split('=', 1)
        if not os.path.exists(cg):
            continue
        runs, seen = [], set()
        for name in executed(cg):
            if not re.fullmatch(r'[A-Za-z0-9_.$]+', name) or name.startswith('0x'):
                continue
            g = hot_text.glob(name)
            if g not in index:
                index[g] = len(globs)
                globs.append(g)
            if g not in seen:
                seen.add(g)
                runs.append(index[g])
        toks = sorted(tokens(open(src, errors='replace').read()))
        records.append((os.path.basename(src)[:-4], toks, runs))
    with open(args.out, 'w') as f:
        f.write('/* Generated by scripts/bench/hot-text/layout_db.py: %d functions from '
                '%d generic training programs. Do not edit. */\n' % (len(globs), len(records)))
        for g in globs:
            f.write('G %s %d\n' % (g, bytes_of[g]))
        for name, toks, runs in records:
            f.write('P %s\nT %s\nF %s\n' % (name, ' '.join(toks), ' '.join(map(str, runs))))
    print('%d functions, %d training programs -> %s' % (len(globs), len(records), args.out))


if __name__ == '__main__':
    main()
