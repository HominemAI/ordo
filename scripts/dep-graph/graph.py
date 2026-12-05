#!/usr/bin/env python3
"""File-level static dependency graph of the Ordo Rust workspace.

Static text parsing only (no compiler). See REPORT notes at the bottom of
the output for approximations.
  python3 graph.py <repo> <outdir> [--pub-use-edges]
"""
import json, os, re, sys, glob, collections

REPO = sys.argv[1]
OUT = os.path.abspath(sys.argv[2])
os.makedirs(OUT, exist_ok=True)
PUB_USE_EDGES = '--pub-use-edges' in sys.argv  # conservative variant
NO_IMPL_EDGES = '--no-impl-edges' in sys.argv
TRAIT_EDGES = '--trait-edges' in sys.argv
os.chdir(REPO)

# ---------------------------------------------------------------- lexing
def strip_comments(t):
    out = []; i = 0; n = len(t)
    while i < n:
        c = t[i]
        if t.startswith('//', i):
            j = t.find('\n', i)
            j = n if j < 0 else j
            out.append(' ' * (j - i)); i = j
        elif t.startswith('/*', i):
            d = 1; j = i + 2
            while j < n and d:
                if t.startswith('/*', j): d += 1; j += 2
                elif t.startswith('*/', j): d -= 1; j += 2
                else: j += 1
            out.append(re.sub(r'[^\n]', ' ', t[i:j])); i = j
        elif c == '"' or (c in 'rb' and re.match(r'(br|r|b)?#*"', t[i:i+6]) and (i == 0 or not (t[i-1].isalnum() or t[i-1] == '_'))):
            m = re.match(r'(br|r|b)?(#*)"', t[i:])
            if not m:
                out.append(c); i += 1; continue
            raw = m.group(1) in ('r', 'br'); hashes = m.group(2)
            j = i + m.end()
            if raw:
                end = '"' + hashes
                k = t.find(end, j); k = n if k < 0 else k + len(end)
            else:
                k = j
                while k < n and t[k] != '"':
                    k += 2 if t[k] == '\\' else 1
                k += 1
            out.append(t[i:k]); i = k  # strings kept here, blanked later
        elif c == "'":
            m = re.match(r"'(\\(x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^\\'])'", t[i:])
            if m:
                out.append("' '" + ' ' * (m.end() - 3)); i += m.end()
            else:
                out.append(c); i += 1  # lifetime
        else:
            out.append(c); i += 1
    return ''.join(out)

def blank_strings(t):
    def rep(m):
        s = m.group(0)
        return '"' + re.sub(r'[^\n]', ' ', s[1:-1]) + '"' if len(s) >= 2 else s
    out = []; i = 0; n = len(t)
    while i < n:
        c = t[i]
        m = None
        if c == '"' or (c in 'rb' and (i == 0 or not (t[i-1].isalnum() or t[i-1] == '_'))):
            m = re.match(r'(br|r|b)?(#*)"', t[i:i+12])
        if m and (c == '"' or m.group(1)):
            raw = m.group(1) in ('r', 'br'); hashes = m.group(2)
            j = i + m.end()
            if raw:
                end = '"' + hashes
                k = t.find(end, j); k = n if k < 0 else k + len(end)
            else:
                k = j
                while k < n and t[k] != '"':
                    k += 2 if t[k] == '\\' else 1
                k += 1
            out.append(re.sub(r'[^\n]', ' ', t[i:k])); i = k
        else:
            out.append(c); i += 1
    return ''.join(out)

def match_brace(t, i):
    """t[i] == '{'; return index after the matching '}'."""
    d = 0; n = len(t)
    while i < n:
        if t[i] == '{': d += 1
        elif t[i] == '}':
            d -= 1
            if d == 0: return i + 1
        i += 1
    return n

# ---------------------------------------------------------------- use trees
TOK = re.compile(r'\s*(::|\{|\}|,|\*|(?:r#)?[A-Za-z_$][\w$]*)')
def parse_use(s):
    toks = []
    pos = 0
    while True:
        m = TOK.match(s, pos)
        if not m: break
        toks.append(m.group(1).replace('r#', '')); pos = m.end()
    res = []
    def tree(i, prefix):
        segs = list(prefix)
        if i < len(toks) and toks[i] == '::': i += 1
        while i < len(toks):
            tk = toks[i]
            if tk == '{':
                i += 1
                while i < len(toks) and toks[i] != '}':
                    i = tree(i, segs)
                    if i < len(toks) and toks[i] == ',': i += 1
                return i + 1
            if tk == '*':
                res.append((segs + ['*'], None)); return i + 1
            if tk in (',', '}'):
                return i
            if tk == 'self' and segs and len(segs) == len(prefix):
                res.append((list(segs), segs[-1]))
                i += 1
                if i + 1 < len(toks) and toks[i] == 'as':
                    res[-1] = (list(segs), toks[i+1]); i += 2
                return i
            segs.append(tk); i += 1
            if i < len(toks) and toks[i] == '::':
                i += 1; continue
            alias = segs[-1]
            if i + 1 < len(toks) and toks[i] == 'as':
                alias = toks[i+1]; i += 2
            res.append((segs, alias)); return i
        return i
    tree(0, [])
    return res

# ---------------------------------------------------------------- crates
CRATES = {}  # dir -> info
for cdir in sorted(glob.glob('crates/*/')):
    cdir = cdir.rstrip('/')
    name = os.path.basename(cdir)
    CRATES[name] = {'dir': cdir, 'ident': name.replace('-', '_'), 'bins': {}}
    toml = open(f'{cdir}/Cargo.toml').read()
    for m in re.finditer(r'\[\[bin\]\]\s*\nname\s*=\s*"([^"]+)"\s*\npath\s*=\s*"([^"]+)"', toml):
        CRATES[name]['bins'][m.group(1)] = f'{cdir}/{m.group(2)}'
    if not CRATES[name]['bins'] and os.path.exists(f'{cdir}/src/main.rs'):
        CRATES[name]['bins'][name] = f'{cdir}/src/main.rs'
IDENT2CRATE = {c['ident']: n for n, c in CRATES.items()}

class Mod:
    __slots__ = ('root', 'file', 'path', 'parent', 'children', 'bindings', 'globs',
                 'uses', 'has_items', 'dir', 'kind', 'span', 'crate')
    def __init__(s, root, file, path, parent, dir_, crate):
        s.root = root or s; s.file = file; s.path = path; s.parent = parent
        s.children = {}; s.bindings = collections.defaultdict(list); s.globs = []
        s.uses = []; s.has_items = True; s.dir = dir_; s.span = None; s.crate = crate

TEXT = {}   # file -> stripped text
RAW_NOCOMMENT = {}
INCLUDED = collections.defaultdict(list)  # file -> files it pulls in with include!("...")
INCLUDE_RE = re.compile(r'(?<![\w!])include\s*!\s*\(\s*"([^"]+)"\s*\)')
def with_includes(f, nc, seen):
    """`include!("path")` pastes the file in: its uses and paths count as the includer's."""
    def rep(m):
        inc = os.path.normpath(os.path.join(os.path.dirname(f), m.group(1)))
        if inc in seen or not os.path.isfile(inc):
            return m.group(0)
        INCLUDED[f].append(inc)
        inner = strip_comments(open(inc, encoding='utf-8', errors='replace').read())
        return with_includes(inc, inner, seen | {inc})
    return INCLUDE_RE.sub(rep, nc)
def load(f):
    if f not in TEXT:
        raw = open(f, encoding='utf-8', errors='replace').read()
        nc = with_includes(f, strip_comments(raw), {f})
        RAW_NOCOMMENT[f] = nc
        TEXT[f] = blank_strings(nc)
    return TEXT[f]

FILE_REGIONS = collections.defaultdict(list)  # (rootkey,file) -> [(start,end,mod)]
SKIP_SPANS = collections.defaultdict(list)    # (rootkey,file) -> [(s,e)] use decls / cfg(test)
PUB_USE_SPANS = collections.defaultdict(list)
ITEM_RE = re.compile(r'\b(fn|struct|enum|trait|type|const|static|impl|macro_rules)\b')
CFG_TEST = re.compile(r'#\s*\[\s*cfg\s*\(\s*(test|all\s*\(\s*test[^\]]*)\s*\)\s*\]')

def parse_file_module(mod, rootkey, skip_cfg_test, files_out):
    f = mod.file
    t = load(f)
    nc = RAW_NOCOMMENT[f]
    files_out.append(f)
    parse_region(mod, rootkey, t, nc, 0, len(t), f, skip_cfg_test, files_out)

def parse_region(mod, rootkey, t, nc, start, end, f, skip_cfg_test, files_out):
    key = (rootkey, f)
    FILE_REGIONS[key].append((start, end, mod))
    i = start
    pat = re.compile(r'#\s*\[|\b(pub(?:\s*\([^)]*\))?\s+)?(mod|use)\b')
    pending_path = None; pending_cfgtest = False
    while True:
        m = pat.search(t, i, end)
        if not m: break
        if m.group(0).startswith('#'):
            # attribute
            j = m.end(); d = 1
            while j < end and d:
                if t[j] == '[': d += 1
                elif t[j] == ']': d -= 1
                j += 1
            attr = nc[m.start():j]
            pm = re.match(r'#\s*\[\s*path\s*=\s*"([^"]+)"', attr)
            if pm: pending_path = pm.group(1)
            if CFG_TEST.match(t[m.start():j]): pending_cfgtest = True
            # #[cfg(test)] fn/impl ... : skip the item body if skipping
            if pending_cfgtest and skip_cfg_test:
                nxt = re.match(r'\s*(?:#\s*\[[^\]]*\]\s*)*(pub(?:\s*\([^)]*\))?\s+)?(async\s+)?(fn|impl|struct|enum|const|static)\b', t[j:end])
                if nxt:
                    b = t.find('{', j); sc = t.find(';', j)
                    if nxt.group(3) in ('const', 'static') or (sc >= 0 and (b < 0 or sc < b) and nxt.group(3) != 'fn' and nxt.group(3) != 'impl'):
                        e2 = sc + 1
                    else:
                        e2 = match_brace(t, b) if b >= 0 else end
                    SKIP_SPANS[key].append((m.start(), e2)); i = e2; pending_cfgtest = False; continue
            i = j; continue
        # ensure token boundary (not part of ident like `remod`)
        if m.start() > 0 and (t[m.start()-1].isalnum() or t[m.start()-1] == '_'):
            i = m.end(); continue
        is_pub = bool(m.group(1))
        kw = m.group(2)
        if kw == 'mod':
            mm = re.compile(r'\s+(?:r#)?([A-Za-z_]\w*)\s*([;{])').match(t, m.end())
            if not mm:
                i = m.end(); continue
            name, term = mm.group(1), mm.group(2)
            if pending_cfgtest and skip_cfg_test:
                e2 = match_brace(t, mm.end() - 1) if term == '{' else mm.end()
                SKIP_SPANS[key].append((m.start(), e2)); i = e2
                pending_cfgtest = False; pending_path = None; continue
            if term == '{':
                bstart = mm.end() - 1
                bend = match_brace(t, bstart)
                child = Mod(mod.root, f, mod.path + [name], mod, os.path.join(mod.dir, name), mod.crate)
                body = t[bstart+1:bend-1]
                child.has_items = bool(ITEM_RE.search(body))
                mod.children[name] = child
                parse_region(child, rootkey, t, nc, bstart + 1, bend - 1, f, skip_cfg_test, files_out)
                i = bend
            else:
                if pending_path:
                    cand = [os.path.normpath(os.path.join(os.path.dirname(f) if mod.file == f and mod.dir == file_dir(f) else mod.dir, pending_path))]
                    cand.append(os.path.normpath(os.path.join(os.path.dirname(f), pending_path)))
                else:
                    cand = [os.path.join(mod.dir, name + '.rs'), os.path.join(mod.dir, name, 'mod.rs')]
                cf = next((c for c in cand if os.path.exists(c)), None)
                if cf:
                    child = Mod(mod.root, cf, mod.path + [name], mod, file_dir(cf), mod.crate)
                    mod.children[name] = child
                    parse_file_module(child, rootkey, skip_cfg_test, files_out)
                else:
                    UNRESOLVED_MODS.append((f, name))
                i = mm.end()
            pending_path = None; pending_cfgtest = False
        else:  # use
            sc = t.find(';', m.end(), end)
            if sc < 0: break
            body = t[m.end():sc]
            if pending_cfgtest and skip_cfg_test:
                SKIP_SPANS[key].append((m.start(), sc + 1)); i = sc + 1; pending_cfgtest = False; continue
            SKIP_SPANS[key].append((m.start(), sc + 1))
            if is_pub: PUB_USE_SPANS[key].append((m.start(), sc + 1))
            for segs, alias in parse_use(body):
                if not segs: continue
                if segs[-1] == '*':
                    mod.globs.append((segs[:-1], is_pub))
                else:
                    mod.bindings[alias].append(segs)
                mod.uses.append((segs, alias, is_pub))
            i = sc + 1; pending_cfgtest = False; pending_path = None

def file_dir(f):
    b = os.path.basename(f)
    if b in ('mod.rs', 'lib.rs', 'main.rs'): return os.path.dirname(f)
    return os.path.join(os.path.dirname(f), b[:-3])

UNRESOLVED_MODS = []
ROOTS = {}   # rootkey -> (Mod, crate, kind, files)
def build_root(rootkey, crate, kind, f, skip_cfg_test):
    d = os.path.dirname(f)
    if kind in ('test', 'bin') and os.path.basename(f) not in ('main.rs', 'lib.rs'):
        d = os.path.dirname(f)  # tests/x.rs: children in tests/
    root = Mod(None, f, [], None, d, crate)
    files = []
    parse_file_module(root, rootkey, skip_cfg_test, files)
    ROOTS[rootkey] = (root, crate, kind, files)
    return root

LIBROOT = {}
for cname, c in CRATES.items():
    lib = f"{c['dir']}/src/lib.rs"
    if os.path.exists(lib):
        LIBROOT[c['ident']] = build_root(('lib', cname), cname, 'lib', lib, True)
    for bname, bpath in c['bins'].items():
        if os.path.exists(bpath):
            build_root(('bin', cname, bname), cname, 'bin', bpath, True)
# test programs
PROGRAMS = []
for cname, c in CRATES.items():
    td = f"{c['dir']}/tests"
    if not os.path.isdir(td): continue
    for e in sorted(os.listdir(td)):
        p = os.path.join(td, e)
        if e.endswith('.rs') and os.path.isfile(p):
            prog = e[:-3]; f = p
        elif os.path.isdir(p) and os.path.exists(os.path.join(p, 'main.rs')):
            prog = e; f = os.path.join(p, 'main.rs')
        else:
            continue
        build_root(('test', cname, prog), cname, 'test', f, False)
        PROGRAMS.append((cname, prog))

# ---------------------------------------------------------------- resolution
DEF_CACHE = {}
def defines(f, name):
    k = (f, name)
    if k not in DEF_CACHE:
        t = TEXT[f]
        DEF_CACHE[k] = bool(re.search(r'\b(fn|struct|enum|trait|type|const|static|mod|union)\s+(?:r#)?' + re.escape(name) + r'\b', t)
                            or re.search(r'macro_rules!\s*' + re.escape(name) + r'\b', t)
                            or re.search(r'\buse\b[^;]*\b' + re.escape(name) + r'\b[^;]*;', t)
                            or re.search(r'\b' + re.escape(name) + r'\s*[,}]', t) and False)
    return DEF_CACHE[k]

LK = {}
def lookup(mod, name, first=False, seen=None):
    k = (id(mod), name, first)
    if k in LK: return LK[k]
    LK[k] = [mod.file]  # cycle guard
    res = []
    if name in mod.children:
        res = [mod.children[name]]
    elif name in mod.bindings:
        for segs in mod.bindings[name]:
            res += resolve_objs(mod, segs)
    elif first and name in IDENT2CRATE and name in LIBROOT:
        res = [LIBROOT[name]]
    else:
        hits = []; fallbacks = []
        for gsegs, _ in mod.globs:
            for g in resolve_objs(mod, gsegs):
                if isinstance(g, Mod):
                    r = lookup(g, name)
                    for x in r:
                        if isinstance(x, Mod) or x != g.file or defines(g.file, name):
                            hits.append(x)
                        else:
                            fallbacks.append(x)
                else:
                    fallbacks.append(g)
        if mod.has_items and (defines(mod.file, name) or not hits):
            hits.append(mod.file)
        res = hits or fallbacks or [mod.file]
    # dedupe
    out = []; ids = set()
    for x in res:
        kk = id(x) if isinstance(x, Mod) else x
        if kk not in ids: ids.add(kk); out.append(x)
    LK[k] = out
    return out

def resolve_objs(ctx, segs):
    if not segs: return [ctx]
    s0 = segs[0]; rest = segs[1:]
    if s0 in ('crate', '$crate'):
        cur = [ctx.root]
    elif s0 == 'self':
        cur = [ctx]
    elif s0 == 'super':
        p = ctx.parent or ctx
        cur = [p]
        while rest and rest[0] == 'super':
            p = p.parent or p; cur = [p]; rest = rest[1:]
    elif s0 == '':
        cur = [LIBROOT[segs[1]]] if len(segs) > 1 and segs[1] in LIBROOT else []
        rest = segs[2:]
    else:
        cur = lookup(ctx, s0, first=True)
    for s in rest:
        nxt = []
        for c in cur:
            if isinstance(c, Mod): nxt += lookup(c, s)
            else: nxt.append(c)
        cur = nxt
    return cur

def files_of(objs):
    return {o.file if isinstance(o, Mod) else o for o in objs}

def known_first(ctx, s0):
    if s0 in ('crate', 'self', 'super', '$crate'): return True
    if s0 in LIBROOT: return True
    m = ctx
    return s0 in m.children or s0 in m.bindings

PATH_RE = re.compile(r'(?<![\w:$.])(\$?crate|self|super|(?:r#)?[A-Za-z_]\w*)((?:\s*::\s*(?:r#)?[A-Za-z_]\w*)+)')
IMPL_RE = re.compile(r'\bimpl\b\s*(?:<[^{;]*?>)?\s*(?:dyn\s+)?([A-Za-z_][\w:]*)(?:\s*<[^{;]*?>)?(?:\s+for\s+&?\s*(?:mut\s+)?([A-Za-z_][\w:]*))?')

def region_mod(key, pos):
    best = None
    for s, e, m in FILE_REGIONS[key]:
        if s <= pos < e and (best is None or s >= best[0]):
            best = (s, e, m)
    return best[2] if best else None

def in_spans(spans, pos):
    for s, e in spans:
        if s <= pos < e: return True
    return False

EDGES = collections.defaultdict(set)     # src file -> files (source graph)
PROG_OUT = collections.defaultdict(set)  # program -> src files
IMPL_EDGES = collections.defaultdict(set)
EDGE_KIND = collections.Counter()

def edges_for_root(rootkey):
    root, crate, kind, files = ROOTS[rootkey]
    out = collections.defaultdict(set)
    for f in files:
        key = (rootkey, f)
        t = TEXT[f]
        skips = SKIP_SPANS[key]
        cfgskips = [sp for sp in skips if not any(sp == (a, b) for a, b in [])]
        regions = FILE_REGIONS[key]
        # use declarations, per module region
        for s, e, m in regions:
            if m.file != f: continue
            for segs, alias, is_pub in m.uses:
                if is_pub and not PUB_USE_EDGES:
                    # alias only, unless the file's own code names it
                    if segs[-1] == '*':
                        if not m.has_items: continue
                    else:
                        occ = 0
                        for mm in re.finditer(r'\b' + re.escape(alias) + r'\b', t):
                            if not in_spans(PUB_USE_SPANS[key], mm.start()): occ += 1
                        if occ == 0: continue
                target_segs = segs[:-1] if segs[-1] == '*' else segs
                for tf in files_of(resolve_objs(m, target_segs)):
                    out[f].add(tf); EDGE_KIND['use'] += 1
        # inline paths
        for mm in PATH_RE.finditer(t):
            pos = mm.start()
            if in_spans(skips, pos): continue
            m = region_mod(key, pos)
            if m is None: continue
            segs = [mm.group(1).replace('r#', '')] + [x.strip().replace('r#', '') for x in mm.group(2).split('::')[1:]]
            if segs[0] in ('Self',): continue
            if not known_first(m, segs[0]): continue
            # `use` already handled; skip `mod` names
            for tf in files_of(resolve_objs(m, segs)):
                out[f].add(tf); EDGE_KIND['inline'] += 1
        # impl blocks: the type's/trait's file reaches this file
        if not NO_IMPL_EDGES:
            for mm in IMPL_RE.finditer(t):
                pos = mm.start()
                if in_spans(skips, pos): continue
                # `impl Trait` in an argument or return type is not an impl
                # block: an inherent block is followed by `{` or `where`.
                if not mm.group(2) and not re.match(r'\s*(\{|where\b)', t[mm.end():]): continue
                m = region_mod(key, pos)
                if m is None: continue
                def res(g):
                    if not g: return set()
                    segs = [x for x in g.split('::') if x]
                    if not segs: return set()
                    if len(segs) == 1 and re.search(r'\b(struct|enum|union|type)\s+' + re.escape(segs[0]) + r'\b', TEXT[f]): return {f}
                    if not known_first(m, segs[0]) and not m.globs: return set()
                    return files_of(resolve_objs(m, segs))
                fcrate = f.split('/')[1]
                ty = res(mm.group(2) or mm.group(1))
                tr = res(mm.group(1)) if mm.group(2) else set()
                local_ty = {x for x in ty if x.split('/')[1] == fcrate}
                targets = set(local_ty)
                if TRAIT_EDGES:
                    targets |= ty | tr
                elif mm.group(2) and not local_ty:
                    # a local trait on a foreign type: reached through the trait
                    targets |= {x for x in tr if x.split('/')[1] == fcrate}
                for tf in targets:
                    if tf != f:
                        IMPL_EDGES[tf].add(f); EDGE_KIND['impl'] += 1
        # binaries spawned
        for mm in re.finditer(r'CARGO_BIN_EXE_([\w-]+)', RAW_NOCOMMENT[f]):
            for cn, c in CRATES.items():
                if mm.group(1) in c['bins']:
                    out[f].add(c['bins'][mm.group(1)]); EDGE_KIND['bin'] += 1
    return out

for rk in ROOTS:
    o = edges_for_root(rk)
    root, crate, kind, files = ROOTS[rk]
    if kind == 'test':
        for f, ts in o.items():
            PROG_OUT[rk] |= {x for x in ts if '/src/' in x}
    else:
        for f, ts in o.items():
            EDGES[f] |= {x for x in ts if x != f and '/src/' in x}
for a, bs in IMPL_EDGES.items():
    if '/src/' in a:
        EDGES[a] |= {b for b in bs if '/src/' in b and b != a}

SRC = sorted(glob.glob('crates/*/src/**/*.rs', recursive=True))
SRCSET = set(SRC)

# closure
CL = {}
def closure(starts):
    seen = set(); st = list(starts)
    while st:
        x = st.pop()
        if x in seen: continue
        seen.add(x); st.extend(EDGES.get(x, ()))
    return seen

# boots the host
def prog_text(rk):
    return '\n'.join(RAW_NOCOMMENT[f] for f in ROOTS[rk][3])
BOOT_RE = re.compile(r'CARGO_BIN_EXE_ordo-host|runtime::assemble|runtime::\{[^}]*\bassemble\b|runtime::serve\b|runtime::\{[^}]*\bserve\b')
timings = json.load(open('.config/ci-host-timings.json'))['seconds']
SECS = collections.defaultdict(float); NTESTS = collections.Counter()
for k, v in timings.items():
    bid = k.split(' ')[0]
    SECS[bid] += v; NTESTS[bid] += 1
TOTAL_SECS = sum(SECS.values())

# Reads source or docs from disk: compiled in (include_str!, include_bytes!)
# or read at test time under the crate or the workspace. Its reach misses
# what it reads; reported only, selection does not use it.
READS_RE = re.compile(r'\binclude_(?:str|bytes)\s*!')
READ_CALL_RE = re.compile(r'\bread_dir\b|\bread_to_string\b|\bfs::read\b')
ROOT_RE = re.compile(r'CARGO_MANIFEST_DIR|\bworkspace(?:_root|_dir)?\b|\brepo(?:_root|_dir)\b')
def reads_files(txt):
    return bool(READS_RE.search(txt) or (READ_CALL_RE.search(txt) and ROOT_RE.search(txt)))

progs = {}
for rk in ROOTS:
    root, crate, kind, files = ROOTS[rk]
    if kind != 'test': continue
    name = f'{crate}::{rk[2]}'
    reach = closure(PROG_OUT[rk])
    txt = prog_text(rk)
    boots = bool(BOOT_RE.search(txt))
    progs[name] = {'crate': crate, 'files': files, 'reach': reach, 'boots': boots,
                   'reads_files': reads_files(txt),
                   'includes': sorted({i for f in files for i in INCLUDED.get(f, ())}),
                   'secs': SECS.get(name, 0.0), 'tests': NTESTS.get(name, 0)}
# unit-test binaries (lib/bin ids without ::program) are counted with the crate: treat
# a crate's own unit tests as selected when any file of that crate changes.
unit_ids = {bid for bid in SECS if '::' not in bid}

nedges = sum(len(v) for v in EDGES.values())
summary = {
    'src_nodes': len(SRC), 'test_programs': len(progs),
    'program_files': sum(len(p['files']) for p in progs.values()),
    'src_edges': nedges, 'program_edges': sum(len(v) for v in PROG_OUT.values()),
    'edge_kinds': dict(EDGE_KIND), 'unresolved_mod_decls': UNRESOLVED_MODS[:20],
    'total_secs': TOTAL_SECS,
}
host = {k: v for k, v in progs.items() if v['crate'] == 'ordo-host'}
hb = {k: v for k, v in host.items() if v['boots']}
summary['host_programs'] = len(host)
summary['host_boot_programs'] = sorted(hb)
summary['host_tests'] = sum(v['tests'] for v in host.values())
summary['host_boot_tests'] = sum(v['tests'] for v in hb.values())
summary['host_secs'] = sum(v['secs'] for v in host.values())
summary['host_boot_secs'] = sum(v['secs'] for v in hb.values())
summary['all_boot_programs'] = sorted(k for k, v in progs.items() if v['boots'])
summary['all_boot_secs'] = sum(v['secs'] for v in progs.values() if v['boots'])
summary['reads_files_programs'] = sorted(k for k, v in progs.items() if v['reads_files'])
summary['empty_reach_programs'] = sorted(k for k, v in progs.items() if not v['reach'])
nb = sorted((len(v['reach']) / len(SRC), k) for k, v in host.items() if not v['boots'])
summary['host_nonboot_reach'] = {
    'n': len(nb), 'min': nb[0], 'median': nb[len(nb)//2], 'max': nb[-1],
    'lt25': sum(1 for r, _ in nb if r < .25), '25to50': sum(1 for r, _ in nb if .25 <= r <= .5),
    'gt50': sum(1 for r, _ in nb if r > .5)}

# per file selection
def selected(f):
    sel = set(); secs = 0.0
    for k, v in progs.items():
        if v['boots'] or f in v['reach']:
            sel.add(k)
    crate = f.split('/')[1]
    secs = sum(progs[k]['secs'] for k in sel) + SECS.get(crate, 0.0)  # own unit tests
    return sel, secs
per_file = {}
for f in SRC:
    sel, secs = selected(f)
    per_file[f] = (len(sel), secs)
boot_secs = summary['all_boot_secs']

# hubs: files reached by the most non-boot programs' seconds
hub = []
for f in SRC:
    n = sum(1 for v in progs.values() if not v['boots'] and f in v['reach'])
    s = sum(v['secs'] for v in progs.values() if not v['boots'] and f in v['reach'])
    hub.append((s, n, f))
hub.sort(reverse=True)

# reverse edges count (fan-in) for explanation
fanin = collections.Counter()
for a, bs in EDGES.items():
    for b in bs: fanin[b] += 1
for pk, bs in PROG_OUT.items():
    for b in bs: fanin[b] += 1

json.dump({'summary': summary,
           'per_file': per_file,
           'hubs': [(s, n, f, fanin[f], len(EDGES.get(f, ()))) for s, n, f in hub[:30]],
           'programs': {k: {'crate': v['crate'], 'boots': v['boots'], 'reads_files': v['reads_files'],
                            'includes': v['includes'], 'secs': v['secs'], 'tests': v['tests'],
                            'reach_n': len(v['reach']), 'reach_share': len(v['reach']) / len(SRC)}
                        for k, v in progs.items()},
           'reach': {k: sorted(v['reach']) for k, v in progs.items()},
           'edges': {k: sorted(v) for k, v in EDGES.items()},
           'prog_out': {f'{k[1]}::{k[2]}': sorted(v) for k, v in PROG_OUT.items()},
           }, open(os.path.join(OUT, 'graph' + ('-pubuse' if PUB_USE_EDGES else '') + ('-noimpl' if NO_IMPL_EDGES else '') + ('-trait' if TRAIT_EDGES else '') + '.json'), 'w'), indent=1)
print(json.dumps(summary, indent=1, default=str))
