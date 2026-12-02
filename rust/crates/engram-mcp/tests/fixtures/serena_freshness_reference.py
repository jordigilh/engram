#!/usr/bin/env python3
"""Reference outcomes from the Python Serena freshness state machine (#287).

The Rust integration test `serena_freshness_parity.rs` runs this script and
compares the same admission/settle/abort scenarios against
`serena_freshness::WorkspaceRuntime`. This is the differential oracle for the
port; it uses only the stdlib module and never starts Serena.
"""
from __future__ import annotations

import asyncio
import fcntl
import json
import os
import pathlib
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[5]
sys.path.insert(0, str(ROOT / "src"))

from engram.pipeline import serena_workspaces as ws  # noqa: E402


def probe(head="a", lock=False, error=None):
    return ws.ProbeResult(
        head=head,
        fingerprint=f"{head}|ref:refs/heads/main",
        lock_held=lock,
        error=error,
    )


def runtime(probes=None, *, restart=None, barrier_path=None, barrier_timeout=5.0):
    calls = {"restart": 0}
    sequence = list(probes or [])

    def probe_fn(_workspace):
        if sequence:
            return sequence.pop(0)
        return probe()

    async def activate(_workspace):
        return None

    async def restart_lsp(_workspace):
        calls["restart"] += 1
        if restart:
            await restart()

    rt = ws.WorkspaceRuntime(
        "/tmp/ws",
        activate,
        restart_lsp,
        probe=probe_fn,
        settle_s=0,
        queue_timeout_s=0.1,
        barrier_path=barrier_path,
        barrier_timeout_s=barrier_timeout,
    )
    return rt, calls


async def invalidate_dedup():
    rt, _ = runtime()
    first = await rt.invalidate("m1")
    epoch = rt.state.epoch
    duplicate = await rt.invalidate("m1")
    other, _ = runtime()
    await other.invalidate("m1")
    return {
        "first": first,
        "duplicate": duplicate,
        "epoch": epoch,
        "other_epoch": other.state.epoch,
    }


async def read_after_invalidation():
    rt, calls = runtime()

    async def forward():
        return "ok"

    await rt.serve("find_symbol", forward)
    await rt.invalidate("m1")
    epoch = rt.state.epoch
    await rt.serve("find_symbol", forward)
    return {"restarts": calls["restart"], "epoch": epoch, "state": rt.state.state}


async def read_mid_epoch():
    rt, _ = runtime()

    async def forward():
        await rt.invalidate("m-during")
        return "stale"

    try:
        await rt.serve("find_symbol", forward)
    except ws.WorkspaceBusy as busy:
        return {"kind": busy.kind, "retryable": busy.retryable}
    return {"kind": "none", "retryable": False}


async def write_mid_epoch():
    rt, _ = runtime()

    async def forward():
        await rt.invalidate("m-during")
        return "maybe-applied"

    try:
        await rt.serve("rename_symbol", forward)
    except ws.WorkspaceBusy as busy:
        return {"kind": busy.kind, "retryable": busy.retryable}
    return {"kind": "none", "retryable": False}


async def activation_failure():
    async def boom():
        raise RuntimeError("restart unavailable")

    rt, _ = runtime(restart=boom)

    async def forward():  # pragma: no cover - must not run
        raise AssertionError("forward must not run")

    try:
        await rt.serve("find_symbol", forward)
    except ws.WorkspaceBusy as busy:
        return {"kind": busy.kind, "state": rt.state.state}
    return {"kind": "none", "state": rt.state.state}


async def lock_held():
    rt, _ = runtime()
    # A held lock must persist across the admission and settle probes; a
    # one-shot sequence would let _ensure_ready observe a clean probe.
    rt.probe = lambda _workspace: probe(lock=True)

    async def forward():  # pragma: no cover - must not run
        raise AssertionError("forward must not run")

    try:
        await rt.serve("find_symbol", forward)
    except ws.WorkspaceBusy as busy:
        return {"kind": busy.kind}
    return {"kind": "none"}


async def queue_wait():
    rt, _ = runtime()

    async def scenario():
        async with rt._gate:  # noqa: SLF001 - contract-level test seam
            return await rt.serve("find_symbol", lambda: None)

    try:
        await scenario()
    except ws.WorkspaceBusy as busy:
        return {"kind": busy.kind, "retry_after_ms": busy.retry_after_ms}
    return {"kind": "none"}


async def barrier_busy():
    with tempfile.TemporaryDirectory() as directory:
        lock = pathlib.Path(directory) / "barrier.lock"
        rt, _ = runtime(barrier_path=str(lock), barrier_timeout=0.1)

        async def forward():
            return "ok"

        await rt.serve("find_symbol", forward)
        fd = os.open(lock, os.O_CREAT | os.O_RDWR, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)

            async def blocked():  # pragma: no cover - must not run
                raise AssertionError("forward must not run")

            try:
                await rt.serve("rename_symbol", blocked)
            except ws.WorkspaceBusy as busy:
                return {"kind": busy.kind, "workspace": busy.workspace}
            return {"kind": "none"}
        finally:
            os.close(fd)


async def tombstone():
    rt, _ = runtime()
    event = {
        "version": 1,
        "workspace": "/tmp/ws",
        "mutation_id": "m1",
        "transaction_id": "t1",
        "phase": "ref_committed",
    }
    first = await rt.apply_event(event)
    epoch = rt.state.epoch
    second = await rt.apply_event(event)
    return {
        "first_applied": first["applied"],
        "second_applied": second["applied"],
        "reason": second.get("reason"),
        "epoch": epoch,
    }


async def recover_stranded():
    rt, _ = runtime()
    for mutation, transaction in (("m1", "t1"), ("m2", "t2")):
        await rt.apply_event(
            {
                "version": 1,
                "workspace": "/tmp/ws",
                "mutation_id": mutation,
                "transaction_id": transaction,
                "phase": "begin",
            }
        )
    cleared = await rt.recover(None, force=False)
    replay = await rt.apply_event(
        {
            "version": 1,
            "workspace": "/tmp/ws",
            "mutation_id": "m1",
            "transaction_id": "t1",
            "phase": "begin",
        }
    )
    return {
        "cleared": cleared,
        "epoch": rt.state.epoch,
        "state": rt.state.state,
        "replay_applied": replay["applied"],
        "reason": replay.get("reason"),
    }


async def recover_locked():
    rt, _ = runtime()
    rt.probe = lambda _workspace: probe(lock=True)
    try:
        await rt.recover(None, force=False)
    except ws.WorkspaceBusy as busy:
        return {"kind": busy.kind, "state": rt.state.state}
    return {"kind": "none", "state": rt.state.state}


async def main():
    scenarios = {
        "invalidate_dedup": invalidate_dedup,
        "recover_stranded": recover_stranded,
        "recover_locked": recover_locked,
        "read_after_invalidation": read_after_invalidation,
        "read_mid_epoch": read_mid_epoch,
        "write_mid_epoch": write_mid_epoch,
        "activation_failure": activation_failure,
        "lock_held": lock_held,
        "queue_wait": queue_wait,
        "barrier_busy": barrier_busy,
        "tombstone": tombstone,
    }
    results = {}
    for name, scenario in scenarios.items():
        results[name] = await scenario()
    print(json.dumps(results, sort_keys=True))


if __name__ == "__main__":
    asyncio.run(main())
