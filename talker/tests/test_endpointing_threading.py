"""Tests for endpointing.py thread safety and lifecycle correctness.

Exercises the race conditions between the recorder thread (on_partial)
and the event loop thread (on_silence_tick) that share Endpointer state.
See REF-007 for background on the threading model.
"""

import threading
import time

from config import TalkerConfig
from voice.endpointing import Endpointer


def _make_endpointer(**overrides) -> Endpointer:
    return Endpointer(TalkerConfig(**overrides))


# ──────────────────────────────────────────
# Concurrent partial updates and silence ticks emit once
# ──────────────────────────────────────────


def test_concurrent_emit_only_produces_one_result():
    """Two threads race into _evaluate simultaneously. Only one should emit."""
    ep = _make_endpointer()
    ep.on_speech_start()
    ep._buffer = "Hello there."
    ep.on_vad_stop()
    # Push silence past the unconditional threshold so _evaluate always emits.
    ep._vad_stop_ts = time.monotonic() - 1.0

    results: list[str | None] = [None, None]
    barrier = threading.Barrier(2)

    def race(index: int, method):
        barrier.wait()  # both threads start at the same instant
        results[index] = method()

    t1 = threading.Thread(
        target=race, args=(0, lambda: ep.on_silence_tick(ep.utterance_epoch))
    )
    t2 = threading.Thread(target=race, args=(1, lambda: ep.on_partial("Hello there.")))
    t1.start()
    t2.start()
    t1.join(timeout=2)
    t2.join(timeout=2)

    # Exactly one should have emitted "Hello there.", the other should be None.
    non_none = [r for r in results if r is not None]
    assert len(non_none) == 1, (
        f"Expected exactly 1 emit, got {len(non_none)}: {results}"
    )
    assert non_none[0] == "Hello there."


def test_concurrent_emit_stress():
    """Run the race 50 times to catch intermittent failures."""
    for _ in range(50):
        ep = _make_endpointer()
        ep.on_speech_start()
        ep._buffer = "Done."
        ep.on_vad_stop()
        ep._vad_stop_ts = time.monotonic() - 1.0

        results: list[str | None] = [None, None]
        barrier = threading.Barrier(2)

        def race(index: int, method, *, barrier=barrier, results=results):
            barrier.wait()
            results[index] = method()

        t1 = threading.Thread(
            target=race,
            args=(
                0,
                lambda detector=ep: detector.on_silence_tick(detector.utterance_epoch),
            ),
        )
        t2 = threading.Thread(
            target=race,
            args=(1, lambda ep=ep: ep.on_partial("Done.")),
        )
        t1.start()
        t2.start()
        t1.join(timeout=2)
        t2.join(timeout=2)

        non_none = [r for r in results if r is not None]
        assert len(non_none) == 1


# ──────────────────────────────────────────
# Stale tick loop: utterance_epoch prevents old loops from emitting
# ──────────────────────────────────────────


def test_utterance_epoch_increments_on_speech_start():
    ep = _make_endpointer()
    assert ep.utterance_epoch == 0
    ep.on_speech_start()
    assert ep.utterance_epoch == 1
    ep.on_speech_start()
    assert ep.utterance_epoch == 2


def test_stale_tick_loop_exits_on_utterance_epoch_mismatch():
    """An old tick cannot emit a new utterance, even if its silence is sufficient."""
    ep = _make_endpointer()

    # Utterance 1
    ep.on_speech_start()
    utterance_epoch_at_vad_stop = ep.utterance_epoch  # 1
    ep._buffer = "Hello."
    ep.on_vad_stop()

    # Utterance 2 starts before tick fires
    ep.on_speech_start()  # utterance_epoch → 2

    # The old loop can race with speech start after its external epoch check.
    # The endpointer must validate the epoch inside the same lock as emission.
    ep._vad_stop_ts = time.monotonic() - 1.0
    ep._buffer = "New text."
    assert ep.on_silence_tick(utterance_epoch_at_vad_stop) is None
    assert not ep.has_emitted
    assert ep.on_silence_tick(ep.utterance_epoch) == "New text."


def test_rapid_vad_cycling_no_stale_state():
    """Rapid vad_start → vad_stop → vad_start cycling. No stale emissions."""
    ep = _make_endpointer()

    # Cycle 1: start, partial, stop
    ep.on_speech_start()
    ep.on_partial("First")
    ep.on_vad_stop()

    # Cycle 2: immediately start again before any tick fires
    ep.on_speech_start()
    assert ep._buffer == ""
    assert ep._vad_stop_ts is None
    assert ep._emitted is False
    assert ep.has_emitted is False

    # Cycle 2: new partial
    ep.on_partial("Second utterance.")
    assert ep._buffer == "Second utterance."

    # Cycle 2: vad stop + enough silence
    ep.on_vad_stop()
    ep._vad_stop_ts = time.monotonic() - 0.4  # in ambiguous zone
    result = ep.on_partial("Second utterance.")
    assert result == "Second utterance."

    # Should not emit again
    assert ep.on_silence_tick(ep.utterance_epoch) is None


# ──────────────────────────────────────────
# has_emitted guard: post-emit calls are no-ops
# ──────────────────────────────────────────


def test_on_partial_after_emit_is_noop():
    ep = _make_endpointer()
    ep.on_speech_start()
    ep._buffer = "Done."
    ep.on_vad_stop()
    ep._vad_stop_ts = time.monotonic() - 1.0

    # First call emits
    result1 = ep.on_silence_tick(ep.utterance_epoch)
    assert result1 == "Done."
    assert ep.has_emitted is True

    # Subsequent calls are no-ops
    assert ep.on_partial("Updated text.") is None
    assert ep.on_silence_tick(ep.utterance_epoch) is None

    # Buffer should NOT have been updated (check is before assignment)
    assert ep._buffer == "Done."


def test_on_silence_tick_after_emit_is_noop():
    ep = _make_endpointer()
    ep.on_speech_start()
    ep.on_vad_stop()
    ep._vad_stop_ts = time.monotonic() - 0.4

    # Emit via on_partial
    result = ep.on_partial("Complete sentence.")
    assert result == "Complete sentence."

    # Tick should be no-op
    assert ep.on_silence_tick(ep.utterance_epoch) is None
