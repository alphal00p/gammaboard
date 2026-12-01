"""Provider-owned test entry point: SDK/NumPy and artifact lifecycle stay here."""

import json
import os
from pathlib import Path
import signal
import sys

from demo_sampler import UniformSampler
from gammaboard_process import run_sampler

event_path = None


def record(event):
    if event_path is not None:
        with event_path.open("a") as stream:
            stream.write(json.dumps({"event": event, "pid": os.getpid()}) + "\n")


class SmokeSampler(UniformSampler):
    def __init__(self, *, events, **kwargs):
        global event_path
        event_path = Path(events)
        super().__init__(**kwargs)
        record("initialized")

    def generate(self, max_samples):
        record("generate")
        return super().generate(max_samples)

    def checkpoint_committed(self, *, snapshot):
        record("checkpoint_committed")


def terminate(*_):
    sys.exit(0)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    try:
        run_sampler(SmokeSampler)
    finally:
        record("exited")
