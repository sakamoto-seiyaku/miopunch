"""Resolve the exact libtest name of a lab worker."""

import subprocess


def resolve_test(binary, name, *, ignored=False):
    command = [str(binary), "--list"]
    if ignored:
        command.append("--ignored")
    listing = subprocess.run(command, check=True, stdout=subprocess.PIPE, text=True).stdout
    matches = [
        test
        for line in listing.splitlines()
        if (test := line.removesuffix(": test")) != line and test.rsplit("::", 1)[-1] == name
    ]
    if not matches:
        raise RuntimeError(f"{binary} does not list the lab test {name!r}")
    if len(matches) > 1:
        raise RuntimeError(f"{binary} lists multiple lab tests named {name!r}: {', '.join(matches)}")
    return matches[0]
