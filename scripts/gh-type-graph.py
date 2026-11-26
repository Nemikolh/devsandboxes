#!/usr/bin/env python3
"""Reduces GitHub's public GraphQL schema to the output type graph the broker's
GraphQL read fence walks (src/broker/github/type-graph.json): every object,
interface and union reachable from `Query` and `Mutation` (through field types,
implementors and members, and, as fragments may name them, the interfaces a
reached object implements and the unions it is a member of), each object's and
interface's fields with their named return types (arguments, lists and
non-null dropped), each interface's and union's possible object types, the fields
that return a list of composites (`lists`) and those that take a required
argument (`required`).

Usage: scripts/gh-type-graph.py <schema.docs.graphql> > src/broker/github/type-graph.json

The schema is GitHub's published SDL, https://docs.github.com/public/fpt/schema.docs.graphql
(from github/docs, CC BY 4.0: https://github.com/github/docs/blob/main/LICENSE).
"""
import json
import re
import sys

SOURCE = "https://docs.github.com/public/fpt/schema.docs.graphql"
LICENSE = "CC BY 4.0, GitHub, Inc. (github/docs); reduced to the output types reachable from Query and Mutation"


def strip(sdl):
    sdl = re.sub(r'"""(?:.|\n)*?"""', " ", sdl)
    sdl = re.sub(r'"(?:\\.|[^"\\\n])*"', '""', sdl)
    sdl = re.sub(r"#[^\n]*", " ", sdl)
    sdl = re.sub(r"@\w+(\s*\([^)]*\))?", " ", sdl)
    return sdl


def blocks(sdl, keyword):
    """name -> (header between the name and `{`, body)."""
    out = {}
    for m in re.finditer(r"\b" + keyword + r"\s+(\w+)([^{]*)\{", sdl):
        depth, i = 1, m.end()
        while depth:
            depth += {"{": 1, "}": -1}.get(sdl[i], 0)
            i += 1
        out[m.group(1)] = (m.group(2), sdl[m.end():i - 1])
    return out


def fields(body):
    """name -> (named return type, is a list, takes a required argument), for `name(args): Type` or `name: Type`."""
    out = {}
    pos = 0
    pat = re.compile(r"\s*(\w+)\s*(\((?:[^()]|\n)*\))?\s*:\s*([\w\[\]!]+)")
    while True:
        m = pat.match(body, pos)
        if not m:
            break
        required = any(
            a.group(2).endswith("!") and not a.group(3)
            for a in re.finditer(r"(\w+)\s*:\s*([\w\[\]!]+)(\s*=)?", m.group(2) or "")
        )
        out[m.group(1)] = (named(m.group(3)), "[" in m.group(3), required)
        pos = m.end()
    if body[pos:].strip():
        raise SystemExit(f"unparsed: {body[pos:pos + 80]!r}")
    return out


def named(t):
    return re.sub(r"[\[\]!]", "", t)


def implements(header):
    m = re.search(r"\bimplements\b(.*)", header, re.S)
    return re.findall(r"\w+", m.group(1)) if m else []


def unions(sdl):
    out = {}
    for m in re.finditer(r"\bunion\s+(\w+)\s*=\s*\|?\s*(\w+(?:\s*\|\s*\w+)*)", sdl):
        out[m.group(1)] = re.findall(r"\w+", m.group(2))
    return out


def main():
    sdl = strip(open(sys.argv[1]).read())
    objects = {n: (implements(h), fields(b)) for n, (h, b) in blocks(sdl, "type").items()}
    interfaces = {n: (implements(h), fields(b)) for n, (h, b) in blocks(sdl, "interface").items()}
    union_members = unions(sdl)

    implementors = {}
    for n, (ifaces, _) in list(objects.items()) + list(interfaces.items()):
        for i in ifaces:
            if i not in interfaces:
                raise SystemExit(f"`{n}` implements unknown interface `{i}`")
            implementors.setdefault(i, []).append(n)

    def possible(name):
        if name in union_members:
            return set(union_members[name])
        out = set()
        for t in implementors.get(name, []):
            out |= possible(t) if t in interfaces else {t}
        return out

    member_of = {}
    for n, members in union_members.items():
        for m in members:
            member_of.setdefault(m, []).append(n)

    reached = set()
    todo = ["Query", "Mutation"]
    while todo:
        t = todo.pop()
        if t in reached:
            continue
        if t in objects:
            reached.add(t)
            todo += [ft for ft, _, _ in objects[t][1].values()]
            todo += objects[t][0] + member_of.get(t, [])
        elif t in interfaces:
            reached.add(t)
            todo += [ft for ft, _, _ in interfaces[t][1].values()]
            todo += interfaces[t][0] + implementors.get(t, [])
        elif t in union_members:
            reached.add(t)
            todo += union_members[t]

    graph = {"objects": {}, "interfaces": {}, "unions": {}, "lists": {}, "required": {}}
    for t in sorted(reached):
        if t in union_members:
            graph["unions"][t] = sorted(possible(t))
            continue
        fs = (objects if t in objects else interfaces)[t][1]
        types = {f: ft for f, (ft, _, _) in fs.items()}
        if t in objects:
            graph["objects"][t] = types
        else:
            graph["interfaces"][t] = {"fields": types, "possible": sorted(possible(t))}
        for key, i in (("lists", 1), ("required", 2)):
            marked = sorted(f for f, v in fs.items() if v[i] and (key == "required" or v[0] in reached))
            if marked:
                graph[key][t] = marked
    json.dump({"source": SOURCE, "license": LICENSE, **graph}, sys.stdout, sort_keys=True, separators=(",", ":"))
    print()


if __name__ == "__main__":
    main()
