"""Rebuild the tiny Android ARMv7 constructor-carrier fixtures.

Require an NDK with an API 24 ARMv7 clang driver, for example:
    python3 tools/build_armv7_initialiser_fixtures.py --ndk ~/Android/ndk/android-ndk-r27d

Use --output-dir /tmp/... to compare a rebuild without replacing the
checked-in artifacts. These fixtures are for structural tests, not Android
execution.
"""

from __future__ import annotations

import argparse
import os
import platform
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "tests/fixtures/armv7_initialiser.c"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--ndk",
        type=Path,
        default=os.environ.get("ANDROID_NDK_ROOT")
        or os.environ.get("ANDROID_NDK")
        or os.environ.get("NDK_ROOT"),
        help="Android NDK root (or set ANDROID_NDK_ROOT)",
    )
    parser.add_argument(
        "--output-dir", type=Path, default=ROOT / "tests/fixtures"
    )
    args = parser.parse_args()
    if not args.ndk:
        parser.error("--ndk or ANDROID_NDK_ROOT is required")

    host = {"Linux": "linux-x86_64", "Darwin": "darwin-x86_64"}.get(
        platform.system()
    )
    if host is None:
        parser.error(f"unsupported fixture-build host: {platform.system()}")
    clang = (
        args.ndk
        / "toolchains/llvm/prebuilt"
        / host
        / "bin/armv7a-linux-androideabi24-clang"
    )
    if not clang.is_file():
        parser.error(f"API 24 ARMv7 clang not found: {clang}")

    args.output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="mcforge-armv7-initialisers-") as directory:
        # Keep STT_FILE stable so repeated builds are byte-identical.
        source = Path(directory) / "initialiser.c"
        shutil.copyfile(SOURCE, source)
        for mode in ("arm", "thumb"):
            for with_constructors in (True, False):
                kind = "init" if with_constructors else "no-init"
                output = args.output_dir / f"elf-armv7-android-{mode}-{kind}.so"
                command = [
                    str(clang),
                    "-O1",
                    f"-m{mode}",
                    "-fPIC",
                    "-shared",
                    "-Wl,--build-id=none",
                    "-o",
                    str(output),
                ]
                if not with_constructors:
                    command.append("-DOMIT_CONSTRUCTORS")
                command.append(str(source))
                subprocess.run(command, check=True)
                print(output)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
