import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

root = Path(__file__).resolve().parents[2]
sleep = shutil.which("sleep")
if not sleep:
    sys.exit("The profiler check requires sleep")

(root / "target").mkdir(exist_ok=True)
with tempfile.TemporaryDirectory(
    prefix="mesa build ", dir=root / "target"
) as directory:
    binary = shutil.copy(sleep, directory)
    result = subprocess.run(
        [
            sys.executable,
            root / "scripts/profile-gui-mem",
            "--bin",
            binary,
            "--runs",
            "1",
            "--warmup",
            "0.2",
            "--",
            "10",
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=15,
    )
if result.returncode:
    sys.exit(result.stderr)
summary = json.loads(result.stdout)
if summary["binary_rss_mb"]["median"] <= 0:
    sys.exit("The profiler missed the executable in a Mesa build directory")
if summary["gpu_driver_rss_mb"]["median"] != 0:
    sys.exit("The profiler counted sleep in a Mesa build directory as a GPU driver")
