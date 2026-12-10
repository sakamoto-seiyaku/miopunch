#!/usr/bin/env python3
"""Run the in-container Ergo IRCd side-channel cold-start upgrade positive lab."""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

from libtest_worker import resolve_test


TEST = "ready_irc_precedes_a_raw_mqtt_sender_whose_subscription_is_pending"
DEFAULT_IRCD = Path("/ircd-bin/ergo")
DEFAULT_CONFIG = Path("/repo/tests/fixtures/irc/ergo.yaml")
IRC_HOST = "127.0.0.1"
IRC_PORT = 6667


def wait_for_ircd(server, ircd_log, deadline):
    while True:
        if server.poll() is not None:
            raise RuntimeError(f"owned Ergo IRCd exited early ({server.returncode}); read {ircd_log}")
        try:
            with socket.create_connection((IRC_HOST, IRC_PORT), timeout=1):
                return
        except OSError:
            if time.monotonic() >= deadline:
                raise RuntimeError(f"owned Ergo IRCd did not listen on {IRC_HOST}:{IRC_PORT}; read {ircd_log}") from None
            time.sleep(0.1)


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("worker", type=Path, help="compiled management_it test executable")
    parser.add_argument("output", type=Path, help="evidence output directory")
    parser.add_argument("--config", type=Path, default=DEFAULT_CONFIG,
                        help="Ergo configuration file (default: /repo/tests/fixtures/irc/ergo.yaml)")
    parser.add_argument("--ircd", type=Path, default=DEFAULT_IRCD,
                        help="Ergo IRCd executable (default: /ircd-bin/ergo)")
    parser.add_argument("--timeout", type=int, default=60,
                        help="worker test timeout in seconds (default: 60)")
    args = parser.parse_args()

    worker = args.worker.resolve(strict=True)
    config = args.config.resolve(strict=True)
    ircd = args.ircd.resolve(strict=True)
    if not os.access(ircd, os.X_OK):
        raise RuntimeError(f"Ergo IRCd binary is not executable: {ircd}")
    if args.timeout < 1:
        parser.error("--timeout must be positive")

    test_name = resolve_test(worker, TEST, ignored=True)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    ircd_log = output / "ircd.log"
    worker_log = output / "worker.log"
    address = f"{IRC_HOST}:{IRC_PORT}"
    started = time.monotonic()

    with tempfile.TemporaryDirectory(prefix="miopunch-irc-lab-") as runtime:
        with ircd_log.open("w") as server_stream:
            server = subprocess.Popen(
                [str(ircd), "run", "--conf", str(config)],
                cwd=runtime,
                stdout=server_stream,
                stderr=subprocess.STDOUT,
            )
            try:
                wait_for_ircd(server, ircd_log, time.monotonic() + 15)
                environment = dict(os.environ, MIOPUNCH_IRC_SERVER=address)
                with worker_log.open("w") as worker_stream:
                    result = subprocess.run(
                        [str(worker), "--exact", test_name, "--ignored", "--nocapture"],
                        env=environment,
                        stdout=worker_stream,
                        stderr=subprocess.STDOUT,
                        timeout=args.timeout,
                    )
            finally:
                stop(server)

    log_text = worker_log.read_text(errors="replace")
    passed = (
        result.returncode == 0
        and "MIO149 raw MQTT pending;" in log_text
        and "test result: ok." in log_text
    )
    receipt = {
        "case": "irc-bootstrap",
        "test": test_name,
        "server": address,
        "config": str(config),
        "exit": result.returncode,
        "passed": passed,
        "seconds": round(time.monotonic() - started, 3),
    }
    (output / "result.json").write_text(json.dumps(receipt, indent=2) + "\n")
    if not passed:
        print(f"FAIL Ergo IRCd side-channel cold-start upgrade (exit={result.returncode}); see {worker_log}",
              file=sys.stderr)
        raise SystemExit(result.returncode or 1)
    print(f"PASS Ergo IRCd side-channel cold-start upgrade ({test_name})", flush=True)


if __name__ == "__main__":
    main()
