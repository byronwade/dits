"""Fetch and verify the public research inputs, outside the repository.

The Stanford download is opt-in and for noncommercial research. No specimen,
image or recording is distributed with the results. See public-inputs.json.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import shutil
from tempfile import TemporaryDirectory
import zipfile

MANIFEST=Path(__file__).with_name("public-inputs.json")
INPUTS=json.loads(MANIFEST.read_text())


def checked(folder,name):
    spec=INPUTS[name]
    path=folder/name
    if path.stat().st_size!=spec["size"]:
        raise ValueError(f"wrong length for {name}")
    data=path.read_bytes()
    if hashlib.sha256(data).hexdigest()!=spec["sha256"]:
        raise ValueError(f"wrong digest for {name}")
    return data


def verify_file(folder, name):
    spec=INPUTS[name]
    path=folder/name
    with path.open("rb") as stream:
        if path.stat().st_size != spec["size"] or hashlib.file_digest(stream, "sha256").hexdigest() != spec["sha256"]:
            raise ValueError(f"wrong length or digest for {name}")


def fetch_clip(folder, name, spec):
    # Some hosts and proxies only support short ranges. Validate each size
    # and check the complete published input hash before installing.
    with TemporaryDirectory(dir=folder) as tmp:
        root=Path(tmp)
        with (root/name).open("xb") as output:
            for start in range(0,spec["size"],41_475_000):
                stop=min(start+41_475_000, spec["size"])
                piece=root/"partial"
                subprocess.run(["curl","-fsSL","--proto","=https","--retry","2","--max-time","240",
                                "--max-filesize",str(stop-start),"--range",f"{start}-{stop-1}",
                                "-o",str(piece),spec["url"]],check=True)
                if piece.stat().st_size!=stop-start:
                    raise ValueError("wrong range size")
                with piece.open("rb") as stream:
                    shutil.copyfileobj(stream,output)
        verify_file(root,name)
        (folder/name).hardlink_to(root/name)


def fetch(folder,wheel,research,full):
    folder.mkdir(parents=True,exist_ok=True)
    for name,spec in INPUTS.items():
        if name=="bunny.tar.gz" and not research:
            continue
        target=folder/name
        if spec.get("whole_clip"):
            if full:
                if not target.exists():
                    fetch_clip(folder,name,spec)
                verify_file(folder,name)
                print(name,"verified")
            continue
        if not target.exists():
            if "wheel_member" in spec:
                if wheel is None:
                    raise ValueError("Provide the scikit-image 0.26.0 wheel with --wheel")
                with zipfile.ZipFile(wheel) as archive:
                    member=archive.getinfo(spec["wheel_member"])
                    if member.file_size!=spec["size"]:
                        raise ValueError(f"unexpected wheel resource size for {name}")
                    data=archive.read(member)
            else:
                with TemporaryDirectory(dir=folder) as tmp:
                    args=["curl","-fsSL","--proto","=https","--max-time","150","--max-filesize",str(spec["size"])]
                    if spec.get("prefix"):
                        args.extend(["--range",f'0-{spec["size"]-1}'])
                    subprocess.run([*args,"-o",str(Path(tmp)/name),spec["url"]],check=True)
                    data=checked(Path(tmp),name)
            if hashlib.sha256(data).hexdigest()!=spec["sha256"]:
                raise ValueError(f"unexpected file for {name}")
            with target.open("xb") as stream:
                stream.write(data)
        checked(folder,name)
        print(name,"verified")


if __name__=="__main__":
    parser=argparse.ArgumentParser()
    parser.add_argument("directory",type=Path)
    parser.add_argument("--wheel",type=Path)
    parser.add_argument("--stanford-research",action="store_true",help="include Stanford Bunny for noncommercial research")
    parser.add_argument("--full",action="store_true",help="also fetch the full FourPeople recording")
    args=parser.parse_args()
    fetch(args.directory.resolve(),args.wheel,args.stanford_research,args.full)
