"""main.py — Starts Listener gRPC server + Talker gRPC server in same asyncio loop."""

import argparse
import asyncio
import logging
from collections.abc import Sequence

import grpc

from proto import kaguya_pb2_grpc

logger = logging.getLogger(__name__)


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="talker",
        description="Kaguya voice process (Talker + Listener gRPC and audio ingress).",
    )
    parser.add_argument(
        "--startup-config",
        required=True,
        metavar="<path|->",
        help="Path to versioned VoiceStartupConfig JSON, or '-' to read from stdin.",
    )
    return parser.parse_args(list(argv) if argv is not None else None)


def _bind_or_raise(server: grpc.aio.Server, addr: str, name: str) -> int:
    """Bind `server` on `addr` and fail loudly if the bind didn't take.

    `grpc.aio.Server.add_insecure_port()` returns the chosen port on
    success and `0` on failure (address-in-use, permission denied, malformed
    address). Refuse startup when binding fails and include the offending
    address in the error.
    """
    port = server.add_insecure_port(addr)
    if port == 0:
        raise RuntimeError(
            f"Failed to bind {name} gRPC on {addr!r} "
            "(address in use, permission denied, or invalid format)"
        )
    return port


async def main(argv: Sequence[str] | None = None) -> None:
    from binding import InstanceSessionBinding, validate_identifiers
    from config import TalkerConfig, load_startup_config

    args = _parse_args(argv)
    startup = load_startup_config(args.startup_config)
    binding = InstanceSessionBinding(
        *validate_identifiers(startup.scope.instance_id, startup.scope.session_id)
    )
    config = TalkerConfig.from_startup_config(startup)

    # Validate startup config and deployment scope before importing CUDA/TTS
    # dependencies, creating clients, or binding any listeners.
    from server import TalkerServiceServicer
    from voice.listener import Listener, ListenerServiceImpl
    from voice.speaker import Speaker

    logging.basicConfig(
        level=getattr(logging, config.log_level.upper(), logging.INFO),
        format="%(asctime)s [%(name)s] %(levelname)s: %(message)s",
    )
    logger.info("Talker Agent starting (LLM: %s)", config.llm_base_url)

    # Init components
    speaker = Speaker(config)
    talker_servicer = TalkerServiceServicer(config, speaker, binding)
    listener = Listener(config, binding)
    listener_servicer = ListenerServiceImpl(listener.event_queue, binding)

    # ── Talker gRPC server ──
    talker_server = grpc.aio.server()
    kaguya_pb2_grpc.add_TalkerServiceServicer_to_server(talker_servicer, talker_server)
    talker_port = _bind_or_raise(talker_server, config.talker_listen_addr, "Talker")
    await talker_server.start()
    logger.info(
        "Talker gRPC listening on %s (port=%d)", config.talker_listen_addr, talker_port
    )

    # ── Listener gRPC server (Gateway connects to us as client) ──
    listener_server = grpc.aio.server()
    kaguya_pb2_grpc.add_ListenerServiceServicer_to_server(
        listener_servicer, listener_server
    )
    listener_port = _bind_or_raise(
        listener_server, config.listener_grpc_addr, "Listener"
    )
    await listener_server.start()
    logger.info(
        "Listener gRPC listening on %s (port=%d)",
        config.listener_grpc_addr,
        listener_port,
    )

    # ── Start Listener (audio socket + RealtimeSTT) ──
    listener_task = asyncio.create_task(listener.run())

    try:
        await talker_server.wait_for_termination()
    except asyncio.CancelledError:
        pass
    finally:
        listener_task.cancel()
        await asyncio.gather(listener_task, return_exceptions=True)
        await talker_servicer.close()
        await talker_server.stop(grace=2.0)
        await listener_server.stop(grace=2.0)
        logger.info("Talker Agent shut down")


if __name__ == "__main__":
    asyncio.run(main())
