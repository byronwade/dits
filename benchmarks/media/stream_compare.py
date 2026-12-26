"""Paired Linux I/O comparison for dense streaming restore.

Build one dense testsrc2 video and one compatible brightness recipe. Alternate
builds on the exact same inode. Verify every frame after every apply and undo.
Linux /proc/self/io includes waited-for child I/O. rchar/wchar include
all read and write calls, including CLI metadata and this process's counter
read. read_bytes/write_bytes reflect the storage layer and cache state.
"""
import argparse
from pathlib import Path
import re
import resource
import shutil
from tempfile import TemporaryDirectory

import blake3

from common import hardware, run, save
from dense import create, W, H, FRAME, NAME, LIFT


def io_counts():
    return {k:int(n) for k,n in (line.split(": ") for line in Path("/proc/self/io").read_text().splitlines())}


def verify(path, oracle, column):
    whole=blake3.blake3()
    with path.open("rb") as media:
        for pair in oracle["frame_blake3"]:
            data=media.read(FRAME)
            assert blake3.blake3(data).hexdigest()==pair[column]
            whole.update(data)
        assert not media.read(1)
    assert whole.hexdigest()==oracle[["source","target"][column]]
    return whole.hexdigest()


def test(args):
    output=args.directory.resolve()
    output.mkdir(parents=True)
    report=output/"stream-compare.json"
    programs={k:getattr(args,k).resolve() for k in ["original","candidate"]}
    info={"builds":{k:hardware(v) for k,v in programs.items()},"original_source":args.original_source,
          "python_blake3":blake3.__version__,"results":[],"rounds":args.rounds,
          "width":W,"height":H,"size":args.frames*FRAME,"delta":LIFT}
    save(report,info)
    with TemporaryDirectory(dir=output) as directory:
        repo=Path(directory)
        assert shutil.disk_usage(repo).free>info["size"]*3
        binary=programs["original"]
        run([binary,"init"],repo)
        media=repo/NAME
        oracle=info["oracle"]=create(media,args.frames)
        initial=media.stat()
        assert initial.st_blocks*512>=info["size"]==initial.st_size
        run([binary,"add",NAME],repo)
        run([binary,"commit","-m","test master"],repo)
        response,_=run([binary,"edit",NAME,"--layout","yuv422p","--width",str(W),"--height",str(H),
                        "--brightness",str(LIFT),"-b","bright"],repo)
        assert oracle["target"] in response.decode()
        index=(repo/".dits/index").read_bytes()
        master=(repo/".dits/refs/heads/main").read_bytes()
        for turn in range(args.rounds):
            order=list(programs)
            if turn%2:
                order.reverse()
            for name in order:
                for old,new,column in [("main","bright",1),("bright","main",0)]:
                    argv=[programs[name],"restore","--in-place","--stream","--basis",old,"--source",new,NAME]
                    before=io_counts()
                    usage=resource.getrusage(resource.RUSAGE_CHILDREN)
                    response,duration=run(argv,repo)
                    final=resource.getrusage(resource.RUSAGE_CHILDREN)
                    after=io_counts()
                    stats={"turn":turn,"build":name,"direction":"apply" if column else "undo","seconds":duration,
                           "user_seconds":final.ru_utime-usage.ru_utime,"system_seconds":final.ru_stime-usage.ru_stime,
                           "io":{k:after[k]-before[k] for k in before},
                           "media_bytes":int(re.search(rb"(\d+) bytes written",response)[1]),
                           "journal_bytes":int(re.search(rb"(\d+)-byte recovery journal",response)[1])}
                    info["results"].append(stats)
                    save(report,info)
                    actual=media.stat()
                    assert (actual.st_ino,actual.st_dev,actual.st_size)==(initial.st_ino,initial.st_dev,initial.st_size)
                    assert (repo/".dits/index").read_bytes()==index
                    assert (repo/".dits/refs/heads/main").read_bytes()==master
                    assert stats["media_bytes"]==oracle["different_bytes"]
                    stats.update(file_blake3=verify(media,oracle,column),status="pass")
                    save(report,info)
                    print(turn,name,new,stats["io"]["rchar"],stats["seconds"],flush=True)
        info["status"]="pass"
        save(report,info)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("Enable Python assertions")
    parser=argparse.ArgumentParser()
    parser.add_argument("directory",type=Path)
    parser.add_argument("--original",type=Path,required=True)
    parser.add_argument("--original-source",required=True)
    parser.add_argument("--candidate",type=Path,required=True)
    parser.add_argument("--frames",type=int,default=128)
    parser.add_argument("--rounds",type=int,default=2)
    args=parser.parse_args()
    if args.rounds<1 or args.frames<1:
        parser.error("positive frames and rounds required")
    test(args)
