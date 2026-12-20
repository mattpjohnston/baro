"""Check the named controls exposed by the profiled Baro process on AT-SPI."""

import argparse
import sys
import time
from collections.abc import Iterator

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib


def controls(node: Atspi.Accessible) -> Iterator[tuple[str, str]]:
    yield node.get_role_name(), node.get_name()
    for index in range(node.get_child_count()):
        child = node.get_child_at_index(index)
        if child is not None:
            yield from controls(child)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=int)
    parser.add_argument("--settings", action="store_true")
    args = parser.parse_args()
    expected = {
        ("button", "Sidebar"),
        ("radio button", "Default"),
        ("radio button", "Auto"),
        ("radio button", "linux-ml"),
        ("button", "Investigate peak"),
        ("button", "Compare"),
    }
    dialog = ("dialog", "Daemon settings")
    if args.settings:
        expected = {dialog, ("button", "Cancel  Esc")}

    Atspi.init()
    desktop = Atspi.get_desktop(0)
    deadline = time.monotonic() + 5
    last_error = ""
    actual: list[tuple[str, str]] = []
    while time.monotonic() < deadline:
        for index in range(desktop.get_child_count()):
            try:
                app = desktop.get_child_at_index(index)
                if app is not None and app.get_process_id() == args.pid:
                    actual = list(controls(app))
                    if (
                        expected.issubset(actual)
                        and (dialog in actual) == args.settings
                    ):
                        for role, name in actual:
                            print(role, name)
                        return 0
            except GLib.Error as error:
                last_error = str(error)
        while GLib.MainContext.default().iteration(False):
            pass
        time.sleep(0.1)
    print(
        f"Unexpected controls on PID {args.pid}: {actual} {last_error}",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
