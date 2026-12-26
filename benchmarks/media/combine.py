"""Cross-check every pair in combine_reference on real Dits branches.

The receiver already owns both edits before each combination. Count the
additional bytes, validate each merge and refusal, and fully replay a final
accepted 1 TB merge without using its index. Neither working file may change.
"""
import argparse
from collections import Counter
import json
from pathlib import Path
import shutil
import subprocess
import time

from common import hardware, increase, objects, run, save
from history_reference import mutate
from network import endpoint, receive
from reference import SIZE


def trial(inputs, output, binary, limit):
    oracle=json.loads((inputs/"combine-reference.json").read_text())
    sender=output/"sender"
    peer=output/"peer"
    output.mkdir(parents=True)
    shutil.copytree(inputs/"indexed",sender)
    shutil.copytree(inputs/"indexed-http/receiver",peer)
    initial=json.loads((inputs/"indexed-http.json").read_text())
    assert oracle["status"]==initial["status"]=="pass"
    report=output/"combine.json"
    result={"machine":hardware(binary),"size":SIZE,"cases":[],"parents":[],"oracle":oracle,
            "source":initial["source"]["source"],"receiver":initial["machine"]["source"]}
    stats=Counter()
    try:
        raw=(sender/"loop.yuv").read_bytes()
        assert len(raw)==SIZE-oracle["shared_prefix"]
        with endpoint(binary,output) as (url,meter):
            run([binary,"remote","set-url","origin",url],peer)
            # All 21 independent edits from indexed_http already exist in
            # both repositories. Create and transfer the eight stress cases.
            for i,spec in enumerate(oracle["operations"]):
                if i<len(initial["edits"]):
                    continue
                branch=f"local-{i}"
                response,duration=run([binary,"edit","loop.yuv","--indexed","--from","movie",
                    "-b",branch,"--brightness",str(spec["delta"]),"--layout",spec["layout"],
                    "--width","1000","--height","1000","--within",f'{spec["begin"]}:{spec["length"]}'],sender)
                assert spec["blake3"] in response.decode()
                dest=f"review-{i}"
                run([binary,"branch",dest,"base"],peer)
                parent=receive(binary,peer,meter,branch,"--into",dest,"--indexed")
                assert parent["indexed_files"]==1 and parent["verified_file_bytes"]==0
                result["parents"].append(dict(i=i,record_seconds=duration,transfer=parent))
            before=objects(peer)
            original=objects(sender)
            records=oracle["pairs"][:limit] if limit else oracle["pairs"]
            last=None
            for n,spec in enumerate(records):
                i,j=spec["left"],spec["right"]
                branch=f"join-{i}-{j}"
                command=[binary,"combine","loop.yuv","--left",f"local-{i}","--right",f"local-{j}",
                         "--indexed","--json"]
                row={"n":n,"left":i,"right":j}
                result["cases"].append(row)
                decision,elapsed=run([*command,"--dry-run"],sender)
                dry=json.loads(decision)
                assert dry["accepted"]==(spec["three_way_conflicts"]==0) and dry["commit"] is None
                for key,value in dry["comparison"].items():
                    if key!="examined_bytes":
                        assert value==spec[key],(n,key,value,spec[key])
                explicit=not dry["accepted"]
                if explicit:
                    command.append("--commute")
                t=time.monotonic()
                process=subprocess.run([*command,"-b",branch],cwd=sender,capture_output=True,timeout=180)
                info=json.loads(process.stdout)
                row.update(dry_seconds=elapsed,combine_seconds=round(time.monotonic()-t,6),report=info)
                assert info["comparison"]==dry["comparison"]
                if spec["order_conflicts"]:
                    assert process.returncode!=0 and not info["accepted"]
                    assert not (sender/f".dits/refs/heads/{branch}").exists()
                    assert info["commit"] is None
                    outcome="refused"
                else:
                    assert process.returncode==0 and info["accepted"]
                    assert info["blake3"]==spec["left_then_right"]==spec["right_then_left"]
                    assert info["recipe_bytes"]==95
                    run([binary,"branch",branch,"base"],peer)
                    flags=["--indexed","--into",branch]
                    update=receive(binary,peer,meter,branch,*flags,"--max-bytes","8192")
                    repeat=receive(binary,peer,meter,branch,*flags,"--max-bytes","0")
                    row.update(transfer=update,repeat=repeat)
                    assert update["head"]==info["commit"]
                    assert update["copied"]==3 and update["chunk_bytes"]==95
                    assert update["verified_file_bytes"]==0 and update["indexed_files"]==3
                    assert repeat["bytes"]==repeat["indexed_read_bytes"]==0
                    tail=bytearray(raw)
                    for k in (i,j):
                        mutate(tail,oracle["operations"][k])
                    for k in (i,j):
                        at=oracle["operations"][k]["begin"]
                        offset=at-oracle["shared_prefix"]
                        data,_=run([binary,"cat","loop.yuv","-s",branch,"--offset",str(at),
                                   "--length","4096"],peer)
                        assert data==tail[offset:offset+4096]
                    outcome="commute" if explicit else "three_way"
                    last=(branch,info["blake3"])
                row.update(outcome=outcome,status="pass")
                stats[outcome]+=1
                if n%16==0:
                    print(n+1,dict(stats),flush=True)
                    save(report,result)
            result.update(counts=dict(stats),new_objects=increase(before,objects(peer)))
            assert result["new_objects"]==increase(original,objects(sender))
            assert result["new_objects"]["total"]==sum(r["transfer"]["bytes"] for r in result["cases"] if "transfer" in r)
            assert (sender/"loop.yuv").read_bytes()==raw and not (peer/"loop.yuv").exists()
            assert last
            save(report,result)
            if not limit:
                print("Full unindexed final replay",flush=True)
                data,elapsed=run([binary,"cat","loop.yuv","-s",last[0],"--verify-only"],peer)
                assert data.decode().split()==[last[1],str(SIZE)]
                result.update(final_replay={"branch":last[0],"blake3":last[1],"seconds":elapsed})
        result.update(status="pass")
    except Exception as error:
        result.update(status="failed",error=f"{type(error).__name__} {error}")
        raise
    finally:
        save(report,result)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser=argparse.ArgumentParser()
    parser.add_argument("inputs",type=Path)
    parser.add_argument("output",type=Path)
    parser.add_argument("--binary",type=Path,required=True)
    parser.add_argument("--limit",type=int,default=0)
    args=parser.parse_args()
    trial(args.inputs.resolve(),args.output.resolve(),args.binary.resolve(),args.limit)
