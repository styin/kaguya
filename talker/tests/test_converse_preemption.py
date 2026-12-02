"""Converse preemption and opaque generation_id contract tests."""

from __future__ import annotations

import asyncio
import uuid

import grpc
import pytest

from config import TalkerConfig
from proto import kaguya_pb2, kaguya_pb2_grpc
from server import TalkerServiceServicer


class _RecordingSpeaker:
    def __init__(self) -> None:
        self.events: list[tuple[str, str]] = []
        self.stop_calls = 0
        self.reset_calls = 0

    def speak(self, text: str) -> None:
        self.events.append(("speak", text))

    def stop(self) -> tuple[str, str]:
        self.stop_calls += 1
        self.events.append(("stop", ""))
        return ("", "")

    def reset(self) -> None:
        self.reset_calls += 1
        self.events.append(("reset", ""))


async def _start_talker(servicer: TalkerServiceServicer):
    server = grpc.aio.server()
    kaguya_pb2_grpc.add_TalkerServiceServicer_to_server(servicer, server)
    port = server.add_insecure_port("127.0.0.1:0")
    await server.start()
    return server, port


def _start_msg(session, generation_id: str) -> kaguya_pb2.TalkerInput:
    return kaguya_pb2.TalkerInput(
        start=kaguya_pb2.GenerationStart(
            session=session,
            generation_id=generation_id,
            prompt_context=kaguya_pb2.PromptContext(),
            user_input=kaguya_pb2.UserInput(text="Hello"),
        )
    )


async def _single_start(session, generation_id: str):
    yield _start_msg(session, generation_id)


@pytest.mark.asyncio
async def test_new_converse_preempts_active_generation_and_stops_old_speech(
    binding, session_ref
):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]
    gen1_spoke = asyncio.Event()

    async def completion(prompt, cancel):
        if not gen1_spoke.is_set():
            yield "gen1 first sentence. "
            gen1_spoke.set()
            await cancel.wait()
            yield "gen1 should never speak after preempt. "
            return
        yield "gen2 clean answer. "

    servicer._llm.stream_completion = completion  # type: ignore[method-assign]
    server, port = await _start_talker(servicer)
    try:
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            stub = kaguya_pb2_grpc.TalkerServiceStub(channel)
            call1 = stub.Converse(_single_start(session_ref, "gen-1"), timeout=3)
            await asyncio.wait_for(gen1_spoke.wait(), 2)

            outputs1: list[kaguya_pb2.TalkerOutput] = []

            async def drain1():
                async for out in call1:
                    outputs1.append(out)

            drain1_task = asyncio.create_task(drain1())
            outputs2 = [
                out
                async for out in stub.Converse(
                    _single_start(session_ref, "gen-2"), timeout=3
                )
            ]
            await asyncio.wait_for(drain1_task, 2)

            assert outputs1[-1].HasField("response_complete")
            assert outputs1[-1].response_complete.was_interrupted
            assert all(out.generation_id == "gen-1" for out in outputs1)

            assert outputs2[-1].HasField("response_complete")
            assert not outputs2[-1].response_complete.was_interrupted
            assert any(
                out.HasField("sentence") and out.sentence.text == "gen2 clean answer."
                for out in outputs2
            )

            # First reset is for gen-1; second reset begins gen-2 after preemption stops gen-1.
            reset_indices = [
                i for i, (kind, _) in enumerate(speaker.events) if kind == "reset"
            ]
            assert len(reset_indices) == 2
            after_second_reset = speaker.events[reset_indices[1] :]
            spoken_after_reset = [
                text for kind, text in after_second_reset if kind == "speak"
            ]
            assert spoken_after_reset == ["gen2 clean answer."]
    finally:
        await servicer.close()
        await server.stop(grace=0.5)


@pytest.mark.asyncio
async def test_invalid_new_converse_does_not_preempt_active_generation(
    binding, session_ref, session_ref_factory
):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]
    gen1_started = asyncio.Event()
    release_gen1 = asyncio.Event()

    async def completion(prompt, cancel):
        gen1_started.set()
        await release_gen1.wait()
        yield "gen1 finished cleanly. "

    servicer._llm.stream_completion = completion  # type: ignore[method-assign]
    server, port = await _start_talker(servicer)
    try:
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            stub = kaguya_pb2_grpc.TalkerServiceStub(channel)
            call1 = stub.Converse(_single_start(session_ref, "gen-1"), timeout=3)
            await asyncio.wait_for(gen1_started.wait(), 2)

            wrong_scope = session_ref_factory(session_id=str(uuid.uuid4()))
            invalid_starts = [
                (
                    kaguya_pb2.GenerationStart(
                        session=wrong_scope,
                        generation_id="gen-bad-scope",
                        prompt_context=kaguya_pb2.PromptContext(),
                        user_input=kaguya_pb2.UserInput(text="Hi"),
                    ),
                    grpc.StatusCode.FAILED_PRECONDITION,
                ),
                (
                    kaguya_pb2.GenerationStart(
                        session=session_ref,
                        generation_id="",
                        prompt_context=kaguya_pb2.PromptContext(),
                        user_input=kaguya_pb2.UserInput(text="Hi"),
                    ),
                    grpc.StatusCode.INVALID_ARGUMENT,
                ),
                (
                    kaguya_pb2.GenerationStart(
                        session=session_ref,
                        generation_id="gen-missing-trigger",
                        prompt_context=kaguya_pb2.PromptContext(),
                    ),
                    grpc.StatusCode.INVALID_ARGUMENT,
                ),
            ]
            for bad_start, expected_code in invalid_starts:

                async def bad_inputs(bad_start=bad_start):
                    yield kaguya_pb2.TalkerInput(start=bad_start)

                with pytest.raises(grpc.aio.AioRpcError) as err:
                    await stub.Converse(bad_inputs(), timeout=2).read()
                assert err.value.code() == expected_code

            assert speaker.stop_calls == 0
            assert speaker.reset_calls == 1

            release_gen1.set()
            outputs1 = [out async for out in call1]
            assert outputs1[-1].HasField("response_complete")
            assert not outputs1[-1].response_complete.was_interrupted
            assert any(
                out.HasField("sentence")
                and out.sentence.text == "gen1 finished cleanly."
                for out in outputs1
            )
    finally:
        await servicer.close()
        await server.stop(grace=0.5)


@pytest.mark.asyncio
async def test_preemption_works_when_prior_completion_ignores_cancel_event(
    binding, session_ref
):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]
    gen1_entered = asyncio.Event()
    forever = asyncio.Event()
    calls = 0

    async def completion(prompt, cancel):
        nonlocal calls
        calls += 1
        if calls == 1:
            gen1_entered.set()
            # Intentionally ignore `cancel` to exercise task cancellation during preemption.
            await forever.wait()
            yield "unreachable"
            return
        yield "gen2 ok. "

    servicer._llm.stream_completion = completion  # type: ignore[method-assign]
    server, port = await _start_talker(servicer)
    try:
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            stub = kaguya_pb2_grpc.TalkerServiceStub(channel)
            call1 = stub.Converse(_single_start(session_ref, "gen-1"), timeout=3)
            await asyncio.wait_for(gen1_entered.wait(), 2)

            outputs1: list[kaguya_pb2.TalkerOutput] = []

            async def drain1():
                async for out in call1:
                    outputs1.append(out)

            drain1_task = asyncio.create_task(drain1())
            outputs2 = [
                out
                async for out in stub.Converse(
                    _single_start(session_ref, "gen-2"), timeout=3
                )
            ]
            await asyncio.wait_for(drain1_task, 2)

            assert outputs1[-1].HasField("response_complete")
            assert outputs1[-1].response_complete.was_interrupted
            assert outputs2[-1].HasField("response_complete")
            assert not outputs2[-1].response_complete.was_interrupted
    finally:
        await servicer.close()
        await server.stop(grace=0.5)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "generation_id",
    [
        "gen_0193a5c2-7e1b-7000-8000-000000000001",
        "opaque/id:42",
        "x",
    ],
)
async def test_opaque_non_empty_generation_id_accepted_without_format_validation(
    binding, session_ref, generation_id
):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]

    async def completion(prompt, cancel):
        yield "Ok. "

    servicer._llm.stream_completion = completion  # type: ignore[method-assign]
    server, port = await _start_talker(servicer)
    try:
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            stub = kaguya_pb2_grpc.TalkerServiceStub(channel)
            outputs = [
                out
                async for out in stub.Converse(
                    _single_start(session_ref, generation_id), timeout=2
                )
            ]
            assert len(outputs) >= 2
            assert all(out.generation_id == generation_id for out in outputs)
    finally:
        await servicer.close()
        await server.stop(grace=0.5)


@pytest.mark.asyncio
@pytest.mark.parametrize("bad_generation_id", ["", "   "])
async def test_empty_or_whitespace_generation_id_rejected(
    binding, session_ref, bad_generation_id
):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]
    server, port = await _start_talker(servicer)
    try:
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            stub = kaguya_pb2_grpc.TalkerServiceStub(channel)
            with pytest.raises(grpc.aio.AioRpcError) as err:
                await stub.Converse(
                    _single_start(session_ref, bad_generation_id), timeout=2
                ).read()
            assert err.value.code() == grpc.StatusCode.INVALID_ARGUMENT
            assert speaker.reset_calls == 0
            assert speaker.stop_calls == 0
    finally:
        await servicer.close()
        await server.stop(grace=0.5)


@pytest.mark.asyncio
async def test_client_cancel_stops_speaker_when_still_active(binding, session_ref):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]

    async def blocked(prompt, cancel):
        await asyncio.Event().wait()
        if False:
            yield ""

    servicer._llm.stream_completion = blocked  # type: ignore[method-assign]
    server, port = await _start_talker(servicer)
    try:
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            call = kaguya_pb2_grpc.TalkerServiceStub(channel).Converse(
                _single_start(session_ref, "gen-cancel")
            )
            first = await asyncio.wait_for(call.read(), 2)
            assert first.HasField("response_started")
            assert servicer._active_converse is not None

            call.cancel()
            for _ in range(100):
                if servicer._active_converse is None:
                    break
                await asyncio.sleep(0.01)

            assert servicer._active_converse is None
            assert speaker.stop_calls >= 1
    finally:
        await servicer.close()
        await server.stop(grace=0.5)


@pytest.mark.asyncio
async def test_mid_stream_invalid_input_stops_speaker_and_clears_active(
    binding, session_ref
):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]
    sent_first = asyncio.Event()

    async def slow_stream(prompt, cancel):
        yield "Playing now. "
        sent_first.set()
        await cancel.wait()

    servicer._llm.stream_completion = slow_stream  # type: ignore[method-assign]
    server, port = await _start_talker(servicer)
    try:
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            stub = kaguya_pb2_grpc.TalkerServiceStub(channel)

            async def duplicate_start():
                yield kaguya_pb2.TalkerInput(
                    start=kaguya_pb2.GenerationStart(
                        session=session_ref,
                        generation_id="gen-bad-second",
                        prompt_context=kaguya_pb2.PromptContext(),
                        user_input=kaguya_pb2.UserInput(text="hi"),
                    )
                )
                await asyncio.wait_for(sent_first.wait(), 2)
                yield kaguya_pb2.TalkerInput(
                    start=kaguya_pb2.GenerationStart(
                        session=session_ref,
                        generation_id="gen-dup",
                        prompt_context=kaguya_pb2.PromptContext(),
                        user_input=kaguya_pb2.UserInput(text="dup"),
                    )
                )

            with pytest.raises(grpc.aio.AioRpcError) as err:
                async for _ in stub.Converse(duplicate_start(), timeout=3):
                    pass
            assert err.value.code() == grpc.StatusCode.INVALID_ARGUMENT
            assert servicer._active_converse is None
            assert speaker.stop_calls == 1
    finally:
        await servicer.close()
        await server.stop(grace=0.5)


@pytest.mark.asyncio
async def test_converse_after_close_rejects_unavailable(binding, session_ref):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]
    server, port = await _start_talker(servicer)
    try:
        await servicer.close()
        async with grpc.aio.insecure_channel(f"127.0.0.1:{port}") as channel:
            stub = kaguya_pb2_grpc.TalkerServiceStub(channel)
            with pytest.raises(grpc.aio.AioRpcError) as err:
                await stub.Converse(
                    _single_start(session_ref, "gen-after-close")
                ).read()
            assert err.value.code() == grpc.StatusCode.UNAVAILABLE
            assert speaker.reset_calls == 0
    finally:
        await server.stop(grace=0.5)


@pytest.mark.asyncio
async def test_converse_cancel_during_send_initial_metadata_cleans_up_state(
    binding, session_ref
):
    speaker = _RecordingSpeaker()
    servicer = TalkerServiceServicer(TalkerConfig(), speaker, binding)  # type: ignore[arg-type]

    async def slow_completion(prompt, cancel):
        yield "should not leak after cancel. "
        await cancel.wait()

    servicer._llm.stream_completion = slow_completion  # type: ignore[method-assign]

    class _CancelOnMetadataContext:
        async def send_initial_metadata(self, metadata) -> None:
            await asyncio.sleep(0)
            raise asyncio.CancelledError("cancelled during send_initial_metadata")

        async def abort(self, code, details) -> None:
            raise AssertionError(f"unexpected abort({code}, {details})")

    async def req_iter():
        yield _start_msg(session_ref, "gen-cancel-meta")
        await asyncio.sleep(5)

    try:
        gen = servicer.Converse(req_iter(), _CancelOnMetadataContext())  # type: ignore[arg-type]
        outputs = [out async for out in gen]
        assert outputs == []
        assert servicer._active_converse is None
        assert speaker.stop_calls == 1
    finally:
        await servicer.close()
