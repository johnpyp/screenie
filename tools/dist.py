"""Package the native binary and generate release resources for `bazel build //:dist`.

The archive holds one directory with bin/screenie, the man pages in share/man (from
`screenie man`), bash's, zsh's and fish's completions where each looks in share/ (from
`screenie completions`), README.md and LICENSE. mise's github backend strips that
directory and puts bin/ on PATH, and man finds share/man beside it; its packslip backend
reads what's where from the release's packslip (tools/packslip.py). The archive is
reproducible: entries are sorted, owned by root and dated to the commit.
"""

import gzip
import hashlib
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

# Where each shell looks for a package's completions, under share/.
COMPLETIONS = {
    "bash": "bash-completion/completions/screenie",
    "zsh": "zsh/site-functions/_screenie",
    "fish": "fish/vendor_completions.d/screenie.fish",
}


def main(binary: Path, status: Path, archive: Path, *docs: Path) -> None:
    name = archive.name.removesuffix(".tar.gz")
    metadata = dict(line.split(" ", 1) for line in status.read_text().splitlines())
    mtime = int(metadata["STABLE_SCREENIE_EPOCH"])

    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp) / name
        (stage / "bin").mkdir(parents=True)
        shutil.copy2(binary, stage / "bin/screenie")
        subprocess.run([str(binary), "man", str(stage / "share/man")], check=True)
        for shell, path in COMPLETIONS.items():
            script = stage / "share" / path
            script.parent.mkdir(parents=True)
            with script.open("wb") as out:
                subprocess.run([str(binary), "completions", shell], stdout=out, check=True)
        for doc in docs:
            shutil.copy2(doc, stage / doc.name)

        with (
            archive.open("wb") as file,
            gzip.GzipFile(filename="", fileobj=file, mode="wb", mtime=mtime) as gz,
            tarfile.open(fileobj=gz, mode="w", format=tarfile.PAX_FORMAT) as tar,
        ):
            for path in [stage, *sorted(stage.rglob("*"))]:
                add(tar, path, path.relative_to(tmp), mtime)

    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_name(archive.name + ".sha256").write_text(f"{digest}  {archive.name}\n")


def add(tar: tarfile.TarFile, path: Path, name: Path, mtime: int) -> None:
    info = tar.gettarinfo(path, arcname=str(name))
    info.uid = info.gid = 0
    info.uname = info.gname = ""
    info.mtime = mtime
    info.mode = 0o755 if path.is_dir() or os.access(path, os.X_OK) else 0o644
    if path.is_file():
        with path.open("rb") as file:
            tar.addfile(info, file)
    else:
        tar.addfile(info)


if __name__ == "__main__":
    try:
        main(*map(Path, sys.argv[1:]))
    except subprocess.CalledProcessError as e:
        sys.exit(e.returncode)
