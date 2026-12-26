"""Independent 1 TB spatial and temporal grade plus verified HTTP replay.

First run reference.py, terabyte.py, indexed.py and indexed_http.py.
--oracle only needs the original loop and reference.py output.
Run --test on separately primed copies. Neither test writes a flat TB.
"""
from argparse import ArgumentParser
import itertools
import json
from pathlib import Path
import random
import shutil
import time

import blake3
import numpy as np

from common import hardware, increase, objects, run, save, short
from network import endpoint, receive
from reference import SIZE, FRAME, FRAMES

Y = FRAME//2
TOTAL = SIZE//FRAME
GRADIENT = (5, 17, -8, 12)
TIMELINE = [(0,GRADIENT), (249999,GRADIENT), (250042,(-11,)*4),
            (333331,(31,)*4), (369999,(2,)*4), (410003,(2,)*4), (499999,(37,)*4)]


def parameters(t):
    for (a, av),(b,bv) in itertools.pairwise(TIMELINE):
        if a <= t <= b:
            if av == bv:
                return av, 1
            den = b-a
            nums = tuple((b-t)*x + (t-a)*y for x,y in zip(av,bv))
            if min(nums) == max(nums):
                return ((2*nums[0]+den)//(2*den),)*4, 1
            return nums,den
    raise ValueError(t)


def effect(params):
    (tl,tr,bl,br),d=params
    if tl == tr == bl == br and d == 1:
        return tl
    # Eight corner weights evaluated as one rational expression before
    # rounding. These fixed test dimensions keep all products in int64.
    y,x=np.ogrid[:1000,:1000]
    num=tl*(999-x)*(999-y)+tr*x*(999-y)+bl*(999-x)*y+br*x*y
    den=d*999*999
    return ((2*num+den)//(2*den)).reshape(-1).astype(np.int16)


def frame(data,adjust):
    src=np.frombuffer(data[:Y],np.uint8)
    target=np.clip(src.astype(np.int16)+adjust,0,255).astype(np.uint8)
    return target.tobytes()+data[Y:],int(np.count_nonzero(src!=target))


def reference(folder):
    original=json.loads((folder/"oracle.json").read_text())
    raw=(folder/"loop.yuv").read_bytes()
    assert SIZE==10**12 and TOTAL==500000 and len(raw)==FRAME*FRAMES
    assert blake3.blake3(raw).hexdigest()==original["base"]["period_blake3"]
    source=[raw[i:i+FRAME] for i in range(0,len(raw),FRAME)]
    start=time.monotonic()
    digest=blake3.blake3()
    changed=0
    cursor=0
    runs=[]
    for params, group in itertools.groupby(range(TOTAL), key=parameters):
        n=sum(1 for _ in group)
        k=min(n,FRAMES)
        adjustment=effect(params)
        samples=[frame(source[(cursor+i)%FRAMES],adjustment) for i in range(k)]
        period=b"".join(data for data,_ in samples)
        cycles,tail=divmod(n,k)
        count=cycles*sum(v for _,v in samples)+sum(v for _,v in samples[:tail])
        for _ in range(cycles):
            digest.update(period)
        digest.update(memoryview(period)[:tail*FRAME])
        runs.append(dict(begin=cursor,frames=n,numerators=params[0],denominator=params[1],changed_bytes=count))
        cursor+=n
        changed+=count
        if len(runs)%10==1:
            print(cursor,"frames",cursor*FRAME,"bytes",flush=True)
    assert cursor*FRAME==SIZE and 0<changed<=SIZE//2
    oracle={"source":short("git","rev-parse","HEAD"),"numpy":np.__version__,"blake3":blake3.__version__,
            "base":original["base"]["blake3"],"size":SIZE,"timeline":TIMELINE,"changed_bytes":changed,
            "hash":digest.hexdigest(),"seconds":time.monotonic()-start,"runs":runs,"status":"pass"}
    save(folder/"lighting-reference.json",oracle)


def trial(folder,binary,output):
    oracle=json.loads((folder/"lighting-reference.json").read_text())
    source=json.loads((folder/"indexed.json").read_text())
    receiver=json.loads((folder/"indexed-http.json").read_text())
    assert source["status"] == receiver["status"] == oracle["status"] == "pass"
    assert oracle["base"] == source["build"]["blake3"]
    assert oracle["timeline"]==json.loads(json.dumps(TIMELINE))
    output.mkdir(parents=True)
    sender=output/"sender"
    dest=output/"peer"
    shutil.copytree(folder/"indexed",sender)
    shutil.copytree(folder/"indexed-http/receiver",dest)
    report=output/"lighting.json"
    result={"machine":hardware(binary),"oracle":oracle,"size":SIZE,
            "primes":[source["machine"]["source"],receiver["machine"]["source"]]}
    def unchanged():
        return [(p.stat().st_ino,p.stat().st_mtime_ns,p.stat().st_size,blake3.blake3(p.read_bytes()).hexdigest())
                for p in [sender/"loop.yuv",sender/".dits/index",sender/".dits/HEAD",dest/".dits/index",dest/".dits/HEAD"]]
    try:
        master=(folder/"loop.yuv").read_bytes()
        initial=unchanged()
        before=objects(sender)
        command=["grade","loop.yuv","--from","movie","-b","lighting","--layout","yuv422p",
                 "--width","1000","--height","1000"]
        for at,corners in TIMELINE:
            command.extend(["--key",f"{at}:"+",".join(map(str,corners))])
        result["command"]=command
        save(report,result)
        print("Record and verify spatial and temporal effects",flush=True)
        response,result["grade_seconds"]=run([binary,*command],sender)
        assert oracle["hash"] in response.decode()
        result["new_objects"]=new=increase(before,objects(sender))
        assert new["chunks"]==43+8+24+28+24*len(TIMELINE)+4
        save(report,result)
        print("Independent peer verifies full new version",flush=True)
        with endpoint(binary,output) as (url,meter):
            run([binary,"remote","set-url","origin",url],dest)
            run([binary,"branch","review-spatial","base"],dest)
            flags=["--into","review-spatial","--incremental"]
            before=objects(dest)
            result["transfer"]=stats=receive(binary,dest,meter,"lighting",*flags)
            assert stats["ref_updated"] and stats["copied"]==3 and stats["verified_file_bytes"]==SIZE
            assert new==increase(before,objects(dest)) and stats["bytes"]==new["total"]
            save(report,result)
            result["repeat"]=repeat=receive(binary,dest,meter,"lighting",*flags,"--max-bytes","0")
            assert repeat["bytes"]==repeat["copied"]==0 and not repeat["ref_updated"]
        rng=random.Random(129508)
        probes=set(rng.sample(range(TOTAL),100))
        for t,_ in TIMELINE:
            probes.update(j for j in range(t-2,t+3) if 0<=j<TOTAL)
        probes.update(range(249998,250044))
        result["probes"]=[]
        for t in sorted(probes):
            i=t%FRAMES
            target,_=frame(master[i*FRAME:(i+1)*FRAME],effect(parameters(t)))
            offset,length=(0,FRAME) if (t%13==0 or t in (0,TOTAL-1)) else (rng.randrange(0,Y),7919)
            start=t*FRAME+offset
            actual,duration=run([binary,"cat","loop.yuv","-s","review-spatial",
                                 "--offset",str(start),"--length",str(length)],dest)
            assert actual==target[offset:offset+length]
            result["probes"].append(dict(frame=t,offset=start,length=length,seconds=duration))
        assert initial==unchanged() and not (dest/"loop.yuv").exists()
        result.update(status="pass",working_masters_unchanged=True)
    except Exception as error:
        result.update(status="failed",error=str(error)[:1500])
        raise
    finally:
        save(report,result)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser=ArgumentParser()
    group=parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--oracle",action="store_true")
    group.add_argument("--test",type=Path,metavar="OUTPUT")
    parser.add_argument("directory",type=Path)
    parser.add_argument("--binary",type=Path)
    args=parser.parse_args()
    if args.oracle:
        reference(args.directory.resolve())
    elif not args.binary:
        parser.error("provide a binary for the test")
    else:
        trial(args.directory.resolve(),args.binary.resolve(),args.test.resolve())
