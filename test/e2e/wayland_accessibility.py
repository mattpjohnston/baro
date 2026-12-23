"""Check the named controls exposed by the profiled Baro process on AT-SPI."""

import argparse
import sys
import time
from collections.abc import Iterator
from typing import NamedTuple

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib


class Control(NamedTuple):
    role: str
    name: str
    focused: bool
    description: str


def controls(node: Atspi.Accessible) -> Iterator[Control]:
    focused = node.get_state_set().contains(Atspi.StateType.FOCUSED)
    yield Control(
        node.get_role_name(),
        node.get_name(),
        focused,
        node.get_description() if focused else "",
    )
    for index in range(node.get_child_count()):
        child = node.get_child_at_index(index)
        if child is not None:
            yield from controls(child)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pid", type=int)
    parser.add_argument("--settings", action="store_true")
    parser.add_argument("--quick-glance", action="store_true")
    parser.add_argument("--focus")
    parser.add_argument("--description")
    parser.add_argument("--version")
    parser.add_argument("--dialog")
    args = parser.parse_args()
    expected = {
        ("heading", "linux-ml"),
        ("list box", "Workloads"),
        ("button", "Sidebar"),
        ("radio button", "Default"),
        ("radio button", "Auto"),
        ("radio button", "linux-ml"),
        ("button", "Investigate peak"),
        ("button", "Compare"),
    }
    dialog = "Daemon settings" if args.settings else args.dialog
    dashboard = expected
    if dialog:
        expected = {("dialog", dialog)}
        if args.settings:
            expected.add(("button", "Cancel  Esc"))

    Atspi.init()
    desktop = Atspi.get_desktop(0)
    deadline = time.monotonic() + 5
    last_error = ""
    actual: list[Control] = []
    while time.monotonic() < deadline:
        for index in range(desktop.get_child_count()):
            try:
                app = desktop.get_child_at_index(index)
                if app is not None and app.get_process_id() == args.pid:
                    actual = list(controls(app))
                    names = {(c.role, c.name) for c in actual}
                    focused = [c for c in actual if c.focused]
                    if dialog and names.intersection(dashboard):
                        continue
                    if args.settings and not all(
                        any(
                            role == "entry" and name.startswith(field)
                            for role, name in names
                        )
                        for field in ("Sampling interval · ", "History capacity · ")
                    ):
                        continue
                    if args.quick_glance:
                        if not any(
                            c.role == "dialog"
                            and c.name.startswith("Quick-Glance · linux-ml · ")
                            for c in actual
                        ):
                            continue
                    elif not expected.issubset(names):
                        continue
                    if not (dialog or args.quick_glance) and any(
                        c.role == "dialog" for c in actual
                    ):
                        continue
                    if args.focus and (
                        len(focused) != 1 or focused[0].name != args.focus
                    ):
                        continue
                    if args.description and not any(
                        args.description in c.description for c in focused
                    ):
                        continue
                    if args.version:
                        versions = [
                            c
                            for c in actual
                            if c.role == "label"
                            and c.name.startswith(f"Version {args.version} · ")
                        ]
                        if len(versions) != 1 or any(
                            args.version in c.description for c in focused
                        ):
                            continue
                    for control in actual:
                        print(*control)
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
