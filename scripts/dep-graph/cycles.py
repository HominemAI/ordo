#!/usr/bin/env python3
"""The dependency cycles among crates/ordo-host/src files, and the single
arrows whose removal shrinks the largest one most (greedy).

  python3 scripts/dep-graph/graph.py . /tmp/dep-graph
  python3 scripts/dep-graph/cycles.py /tmp/dep-graph/graph.json

  python3 scripts/dep-graph/cycles.py /tmp/dep-graph/graph.json --max 4

Prints "largest cycle N" first. Measured 2026-12-04: 67 before the cuts
of docs/plan-host-split.md item 14, 4 after.

--max N: the ratchet (scripts/dep-graph/check.sh). Exits 1, naming the
cycle's files, when the largest cycle is larger than N.
"""
import json,sys
sys.setrecursionlimit(10000)
args=sys.argv[1:]
MAX=None
if '--max' in args:
    i=args.index('--max')
    MAX=int(args[i+1]); del args[i:i+2]
g=json.load(open(args[0]))
E={a:set(b) for a,b in g['edges'].items()}
H='crates/ordo-host/src/'
nodes=[n for n in g['per_file'] if n.startswith(H)]
def sccs(nodes,E):
    idx={};low={};st=[];on=set();out=[];c=[0]
    def dfs(v):
        idx[v]=low[v]=c[0];c[0]+=1;st.append(v);on.add(v)
        for w in E.get(v,()):
            if w not in ns: continue
            if w not in idx: dfs(w);low[v]=min(low[v],low[w])
            elif w in on: low[v]=min(low[v],idx[w])
        if low[v]==idx[v]:
            comp=[]
            while True:
                w=st.pop();on.discard(w);comp.append(w)
                if w==v:break
            out.append(comp)
    ns=set(nodes)
    for v in nodes:
        if v not in idx: dfs(v)
    return out
def big(E):
    return max(sccs(nodes,E),key=len)
b=big(E); print('host files',len(nodes),'largest cycle',len(b))
if MAX is not None and len(b)>MAX:
    for f in sorted(b): print('  '+f)
    print(f'the largest dependency cycle in ordo-host is {len(b)} files, over the limit of {MAX}: '
          'a feature file names a wiring or router file; move what it needs to a leaf '
          '(docs/plan-host-split.md, item 14)')
    sys.exit(1)
bs=set(b)
inner=[(a,w) for a in b for w in E.get(a,()) if w in bs]
print('edges inside',len(inner))
# node-level: removing all OUT edges of a node (making it a leaf) or all IN edges
cuts=[]
E2={a:set(v) for a,v in E.items()}
for step in range(25):
    cur=big(E2); cs=set(cur)
    if len(cur)<=8: break
    best=None
    ins=[(a,w) for a in cur for w in E2.get(a,()) if w in cs]
    for (a,w) in ins:
        E2[a].discard(w)
        n=len(big(E2))
        E2[a].add(w)
        if best is None or n<best[0]: best=(n,a,w)
    n,a,w=best
    E2[a].discard(w); cuts.append((a,w,n))
    print(f'cut {step+1:2d}: {a[len(H):]:38s} -> {w[len(H):]:34s} cycle now {n}')
pass
