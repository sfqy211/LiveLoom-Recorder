"""Stage verified Linux audio assets. Only the build machine needs network access."""
import argparse
import gzip
import hashlib
import json
import shutil
import subprocess
import tarfile
from pathlib import Path

AUDIO = Path(__file__).resolve().parent / "audio"
SHERPA = "https://github.com/k2-fsa/sherpa-onnx/releases/download"
FFMPEG = "https://github.com/eugeneware/ffmpeg-static/releases/download/b6.1.1"
FFMPEG_HASH = {
    "x86_64": ("x64", "bfe8a8fc511530457b528c48d77b5737527b504a3797a9bc4866aeca69c2dffa"),
    "aarch64": ("arm64", "754a678672298bc68156adff58aa7385a592c2b30b1d0ae8750c45c915c4bac0"),
}
LICENSE_HASH = "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903"


def valid(path, digest):
    if not path.is_file():
        return False
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest() == digest


def download(url, path, digest):
    if valid(path, digest):
        return path
    partial = path.with_suffix(path.suffix + ".partial")
    subprocess.run(["curl", "-fsSL", "--retry", "3", "--max-time", "600", "-o", partial, url], check=True)
    if not valid(partial, digest):
        raise ValueError(f"Checksum mismatch: {url}")
    partial.replace(path)
    return path


def inflate(src, dest):
    with gzip.open(src, "rb") as stream, dest.open("wb") as output:
        shutil.copyfileobj(stream, output)


def stage_model(model, root, cache):
    key = model["key"]
    name = model["name"]
    archive = download(f"{SHERPA}/{model['group']}/{name}.tar.bz2",
                       cache / f"recorder-{key}.tar.bz2", model["sha256"])
    folder = root / "models" / key
    folder.mkdir(parents=True, exist_ok=True)
    files = {"model.int8.onnx"}
    if key == "zh":
        files.update(["tokens.txt", "bbpe.model"])
        (folder / "model.meta.json").write_text('{"kind":"ctc"}')
    else:
        files.add("class_labels_indices.csv")
        inflate(AUDIO / f"{key}-forest.json.gz", folder / "forest.json")
    with tarfile.open(archive, "r|bz2") as tar:
        for member in tar:
            path = Path(member.name)
            if path.parent != Path(name) or path.name not in files or not member.isfile():
                continue
            with tar.extractfile(member) as src, (folder / path.name).open("wb") as dest:
                shutil.copyfileobj(src, dest)
            files.remove(path.name)
            if not files:
                break
    if files:
        raise ValueError(f"Missing files in {name}: {files}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("destination", type=Path)
    parser.add_argument("--arch", choices=FFMPEG_HASH, required=True)
    parser.add_argument("--cache", type=Path, default=Path("target/audio-downloads"))
    args = parser.parse_args()
    args.cache.mkdir(parents=True, exist_ok=True)
    root = args.destination
    for model in json.loads((AUDIO / "models.json").read_text()):
        stage_model(model, root, args.cache)
    for notice in ["Audio-Notice.txt", "Apache-2.0.txt"]:
        shutil.copyfile(AUDIO / notice, root / notice)
    platform, digest = FFMPEG_HASH[args.arch]
    name = f"ffmpeg-linux-{platform}.gz"
    binary = root / "ffmpeg/bin/ffmpeg"
    binary.parent.mkdir(parents=True, exist_ok=True)
    inflate(download(f"{FFMPEG}/{name}", args.cache / name, digest), binary)
    binary.chmod(0o755)
    license_name = f"linux-{platform}.LICENSE"
    license_file = download(f"{FFMPEG}/{license_name}", args.cache / license_name, LICENSE_HASH)
    shutil.copyfile(license_file, root / "ffmpeg/LICENSE")


if __name__ == "__main__":
    main()
