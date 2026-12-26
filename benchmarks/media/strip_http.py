"""Measure transfers of the composited stream to a fresh independent peer."""
import argparse
import json
from pathlib import Path
import random

import blake3

from common import hardware, increase, objects, run, save
from network import endpoint, receive
from strip_movie import FRAME, LUT, content, panels


def trial(folder, binary):
    source = json.loads((folder/"strip-movie.json").read_text())
    assert source["status"]=="pass"
    result = {"source":source["machine"],"machine":hardware(binary),"checks":{},
              "bytes":source["bytes"],"frames":source["frames"]}
    peer = folder/"receiver"
    peer.mkdir()
    report = folder/"strip-http.json"
    try:
        raw = panels()
        assert source["source_panel_blake3"] == [[blake3.blake3(buf).hexdigest() for buf in group] for group in raw]
        run([binary,"init"],peer)
        with endpoint(binary, folder) as (url,meter):
            run([binary,"remote","add","origin",url],peer)
            prev = objects(peer)
            for rev,key in [("source","base_objects"),("grade","grade_objects")]:
                flags = ["--into","review"]
                if rev == "grade":
                    flags.append("--incremental")
                print("Receiving",rev,flush=True)
                plan = receive(binary,peer,meter,rev,*flags,"--dry-run")
                row = {"plan":plan}
                result["checks"][rev]=row
                save(report,result)
                assert objects(peer)==prev
                assert plan["bytes"]==source[key]["total"]
                stats = receive(binary,peer,meter,rev,*flags,"--max-bytes",str(plan["bytes"]))
                repeat = receive(binary,peer,meter,rev,"--into","review","--incremental","--max-bytes","0")
                after = objects(peer)
                row.update(transfer=stats,repeat=repeat,new_objects=increase(prev,after))
                save(report,result)
                assert stats["bytes"]==plan["bytes"]==row["new_objects"]["total"]
                assert row["new_objects"]==source[key]
                assert stats["verified_file_bytes"]==source["bytes"]
                assert stats["ref_updated"] and not repeat["ref_updated"]
                assert repeat["bytes"]==repeat["copied"]==repeat["verified_file_bytes"]==0
                if rev=="grade":
                    assert stats["trusted_base"]==result["checks"]["source"]["transfer"]["head"]
                    assert stats["copied"]==3
                assert not (peer/"split.gray").exists()
                prev=after
                rng=random.Random(81247)
                row["frames"]=[]
                for n in [0,1,source["frames"]-1,*[rng.randrange(source["frames"]) for _ in range(13)]]:
                    out,elapsed=run([binary,"cat","split.gray","-s","review","--offset",str(n*FRAME),
                                     "--length",str(FRAME)],peer)
                    ref = content(raw,n)
                    if rev=="grade":
                        ref=ref.translate(LUT)
                    assert out==ref
                    row["frames"].append({"n":n,"seconds":elapsed,"blake3":blake3.blake3(out).hexdigest()})
                print("Verified",rev,stats["bytes"],"object bytes,",stats["http_bytes"],"HTTP bytes",flush=True)
                save(report,result)
        result["flat_file_materialized"]=False
        result["status"]="pass"
    except Exception as err:
        result.update(status="failed",error=f"{type(err).__name__} {err}")
        raise
    finally:
        save(report,result)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser=argparse.ArgumentParser()
    parser.add_argument("directory",type=Path)
    parser.add_argument("--binary",type=Path,required=True)
    args=parser.parse_args()
    trial(args.directory.resolve(),args.binary.resolve())
