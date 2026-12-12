"""Run the installed binary and verify the layout consumed by mise and Packslip."""

import hashlib
import platform
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path


def verify(version: str, repository: str, archive: Path, checksum: Path) -> None:
    prefix = f"screenie-{version}-{platform.machine()}-unknown-linux-gnu"
    assert archive.name == f"{prefix}.tar.gz"
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    assert checksum.read_text() == f"{digest}  {archive.name}\n"

    with tempfile.TemporaryDirectory() as tmp, tarfile.open(archive) as tar:
        assert len({member.mtime for member in tar}) == 1
        tar.extractall(tmp, filter="data")
        root = Path(tmp) / prefix
        for doc in ["README.md", "LICENSE"]:
            assert (root / doc).stat().st_size
        binary = root / "bin/screenie"
        actual = subprocess.check_output([binary, "--version"], text=True)
        assert actual.startswith(f"screenie {version} ("), actual
        share = root / "share"
        assert repository in (share / "man/man1/screenie.1").read_text()
        assert (share / "man/man5/screenie.5").stat().st_size
        for shell, path in {
            "bash": "bash-completion/completions/screenie",
            "fish": "fish/vendor_completions.d/screenie.fish",
            "zsh": "zsh/site-functions/_screenie",
        }.items():
            expected = subprocess.check_output([binary, "completions", shell])
            assert expected and (share / path).read_bytes() == expected


if __name__ == "__main__":
    verify(sys.argv[1], sys.argv[2], *sorted(map(Path, sys.argv[3:])))
