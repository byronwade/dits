"""Independent order and three-way merge oracle for a 1 TB source.

Exhaustively enumerate saturating additions on the 8-bit domain, and separately
test all pairs of overlapping and disjoint *intervals* on actual test footage.
No Dits implementation, digest cache or rendered result is consulted.
"""
import argparse
from itertools import combinations
import json
from pathlib import Path
import time

import blake3
import numpy as np

from common import save
from history_reference import mutate
from index_reference import edits
from reference import FRAME, REPEAT, SIZE


def enumerate_domain():
    # For +a and -b, a,b>0, both orders agree iff b<=x<=255-a.
    # Same-sign saturating additions always commute. Include zero offsets.
    x = np.arange(256,dtype=np.int16).reshape(1,-1)
    y = np.arange(-255,256,dtype=np.int16).reshape(-1,1)
    totals = {"values":0,"agree":0,"order_sensitive":0,"same_sign_conflicts":0,
              "universally_commuting_pairs":0,"different_on_all_inputs":0}
    for delta in range(-255,256):
        lr = np.clip(np.clip(x+delta,0,255)+y,0,255)
        rl = np.clip(np.clip(x+y,0,255)+delta,0,255)
        agreement = lr==rl
        # Keep multiplication in 32 bits for the sign test.
        same = delta*y.astype(np.int32)>=0
        predicted = same | ((x>=-np.minimum(delta,y)) & (x<=255-np.maximum(delta,y)))
        assert np.array_equal(agreement,predicted)
        totals["values"] += int(agreement.size)
        totals["agree"] += int(np.count_nonzero(agreement))
        totals["order_sensitive"] += int(np.count_nonzero(~agreement))
        totals["same_sign_conflicts"] += int(np.count_nonzero(same & ~agreement))
        totals["universally_commuting_pairs"] += int(np.all(agreement,axis=1).sum())
        totals["different_on_all_inputs"] += int((~np.any(agreement,axis=1)).sum())
    return totals


def generate(directory):
    start = time.monotonic()
    raw=(directory/"loop.yuv").read_bytes()
    assert len(raw)*REPEAT==SIZE
    cases=list(edits())
    # Additional strongly overlapping grades, with and without clipping.
    for delta in [9,-6,240,-201]:
        for start_frame in [2,15]:
            cases.append({"begin":SIZE-start_frame*FRAME,"length":FRAME,
                          "active":FRAME//2,"layout":"yuv422p","delta":delta})
    result={"size":SIZE,"python_blake3":blake3.__version__,"numpy":np.__version__,
            "shared_prefix":SIZE-len(raw),"operations":cases,"pairs":[],
            "saturating_8bit":enumerate_domain()}
    print("Exhaustive finite-domain check",result["saturating_8bit"],flush=True)
    prefix=blake3.blake3()
    for i in range(REPEAT-1):
        prefix.update(raw)
        if i%6250==0:
            print(i*len(raw),"bytes in common prefix",flush=True)
    def digest(tail):
        return prefix.copy().update(tail).hexdigest()
    result["base"]=digest(raw)
    assert result["base"]==json.loads((directory/"oracle.json").read_bytes())["base"]["blake3"]
    for spec in cases:
        changed=bytearray(raw)
        positions=mutate(changed,spec)
        assert positions
        spec.update(blake3=digest(changed),different_bytes=positions)
    # Reread an externally supplied list of IDs only after generating the
    # independent digests for every target.
    recorded=json.loads((directory/"index-reference.json").read_bytes())["edits"]
    assert [r["blake3"] for r in recorded]==[s["blake3"] for s in cases[:len(recorded)]]
    a=np.frombuffer(raw,np.uint8)
    for i,j in combinations(range(len(cases)),2):
        left,right=cases[i],cases[j]
        lr,rl=bytearray(raw),bytearray(raw)
        mutate(lr,left)
        mutate(rl,right)
        # Just the overlap and two active intervals can ever differ. Build
        # one reference byte array for the entire suffix before hashing.
        lo=min(left["begin"],right["begin"])-result["shared_prefix"]
        hi=max(s["begin"]+s["active"] for s in (left,right))-result["shared_prefix"]
        window=slice(lo,hi)
        b=a[window]
        l=np.frombuffer(lr,np.uint8)[window].copy()
        r=np.frombuffer(rl,np.uint8)[window].copy()
        mutate(lr,right)
        mutate(rl,left)
        ab=np.frombuffer(lr,np.uint8)[window]
        ba=np.frombuffer(rl,np.uint8)[window]
        shared=(l!=b)&(r!=b)
        choice=np.where(l==b,r,l)
        diff=ab!=ba
        disagree=diff | (shared & (l!=r)) | (ab!=choice)
        def first(mask):
            return int(result["shared_prefix"]+lo+np.argmax(mask)) if mask.any() else None
        row={"left":i,"right":j,"order_conflicts":int(diff.sum()),
             "three_way_conflicts":int(disagree.sum()),"shared_units":int(shared.sum()),
             "left_units":int((l!=b).sum()),"right_units":int((r!=b).sum()),
             "first_order_conflict":first(diff),"first_three_way_conflict":first(disagree),
             "left_then_right":digest(lr),"right_then_left":digest(rl)}
        assert (row["left_then_right"]==row["right_then_left"]) == (not diff.any())
        result["pairs"].append(row)
        if len(result["pairs"])%50==0:
            print(len(result["pairs"]),"merge pairs",flush=True)
    result.update(seconds=time.monotonic()-start,status="pass")
    save(directory/"combine-reference.json",result)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser=argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    generate(parser.parse_args().directory.resolve())
