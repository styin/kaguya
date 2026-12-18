"""Talker startup config, bind validation, and scope-before-import tests."""

import io
import json
from unittest.mock import MagicMock

import pytest
from pydantic import ValidationError


def _startup_payload(
    instance_id: str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    session_id: str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
    schema_version: int = 1,
    llm_base_url: str = "http://localhost:1234",
) -> dict:
    return {
        "schema_version": schema_version,
        "scope": {
            "instance_id": instance_id,
            "session_id": session_id,
        },
        "bind": {
            "talker_grpc": "0.0.0.0:50053",
            "listener_grpc": "0.0.0.0:50055",
            "listener_audio_host": "0.0.0.0",
            "listener_audio_port": 50056,
        },
        "llm_base_url": llm_base_url,
        "disable_dotenv": True,
    }


def test_bind_or_raise_returns_port_on_success():
    """Successful bind: returns the port that gRPC actually bound."""
    from main import _bind_or_raise

    server = MagicMock()
    server.add_insecure_port = MagicMock(return_value=50053)

    port = _bind_or_raise(server, "0.0.0.0:50053", "Talker")
    assert port == 50053
    server.add_insecure_port.assert_called_once_with("0.0.0.0:50053")


def test_bind_or_raise_raises_on_zero_return():
    """Bind failure (port=0): raise RuntimeError with the address in the
    message so logs immediately point at the misconfiguration."""
    from main import _bind_or_raise

    server = MagicMock()
    server.add_insecure_port = MagicMock(return_value=0)

    with pytest.raises(RuntimeError, match=r"0\.0\.0\.0:50055"):
        _bind_or_raise(server, "0.0.0.0:50055", "Listener")


def test_bind_or_raise_error_includes_service_name():
    """The error message must name which service failed (Talker vs.
    Listener) so the operator can find it in code without grepping ports."""
    from main import _bind_or_raise

    server = MagicMock()
    server.add_insecure_port = MagicMock(return_value=0)

    with pytest.raises(RuntimeError, match=r"Listener"):
        _bind_or_raise(server, "127.0.0.1:50055", "Listener")


@pytest.mark.asyncio
async def test_main_requires_startup_config_flag():
    import main

    with pytest.raises(SystemExit):
        await main.main([])


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("instance_id", "session_id"),
    [
        ("", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
        ("invalid", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
        (
            "00000000-0000-0000-0000-000000000000",
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        ),
        (
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        ),
        (
            "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA",
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        ),
    ],
)
async def test_main_rejects_invalid_scope_before_voice_imports(
    monkeypatch, tmp_path, instance_id, session_id
):
    import builtins

    import main

    cfg_path = tmp_path / "startup.json"
    cfg_path.write_text(
        json.dumps(_startup_payload(instance_id=instance_id, session_id=session_id)),
        encoding="utf-8",
    )

    original_import = builtins.__import__
    imported_voice = []

    def guarded_import(name, *args, **kwargs):
        if name in {"server", "voice.listener", "voice.speaker"}:
            imported_voice.append(name)
            raise AssertionError("voice dependency imported before scope validation")
        return original_import(name, *args, **kwargs)

    monkeypatch.setattr(builtins, "__import__", guarded_import)
    with pytest.raises(
        ValueError,
        match="instance_id and session_id must be canonical, non-nil, distinct UUIDs",
    ):
        await main.main(["--startup-config", str(cfg_path)])
    assert imported_voice == []


def test_startup_config_ignores_dotenv_and_env_vars_and_accepts_stdin_and_file(
    monkeypatch, tmp_path
):
    from config import TalkerConfig, load_startup_config

    monkeypatch.chdir(tmp_path)
    (tmp_path / ".env").write_text(
        "KAGUYA_LLM_BASE_URL=http://poison-dotenv:9999\n"
        "KAGUYA_INSTANCE_ID=cccccccc-cccc-4ccc-8ccc-cccccccccccc\n",
        encoding="utf-8",
    )
    monkeypatch.setenv("KAGUYA_LLM_BASE_URL", "http://poison-env:9999")
    monkeypatch.setenv("KAGUYA_INSTANCE_ID", "dddddddd-dddd-4ddd-8ddd-dddddddddddd")

    # In-memory default TalkerConfig ignores .env and KAGUYA_* env vars.
    default_cfg = TalkerConfig()
    assert default_cfg.llm_base_url == "http://localhost:1234"
    assert default_cfg.instance_id is None

    payload = _startup_payload(llm_base_url="http://127.0.0.1:4321/")
    startup_file = tmp_path / "startup.json"
    startup_file.write_text(json.dumps(payload), encoding="utf-8")

    from_file = TalkerConfig.from_startup_config(load_startup_config(str(startup_file)))
    from_stdin = TalkerConfig.from_startup_config(
        load_startup_config("-", stdin_stream=io.StringIO(json.dumps(payload)))
    )
    assert from_file == from_stdin
    assert from_file.llm_base_url == "http://127.0.0.1:4321"
    assert from_file.instance_id == "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
    assert from_file.listener_audio_port == 50056

    bad_version = _startup_payload(schema_version=2)
    with pytest.raises(ValidationError):
        load_startup_config("-", stdin_stream=io.StringIO(json.dumps(bad_version)))

    bad_extra = _startup_payload()
    bad_extra["unknown"] = True
    with pytest.raises(ValidationError):
        load_startup_config("-", stdin_stream=io.StringIO(json.dumps(bad_extra)))


def test_load_startup_config_reads_utf8_bytes_from_sys_stdin_buffer(monkeypatch):
    import sys

    from config import load_startup_config

    payload = _startup_payload(llm_base_url="http://127.0.0.1:4321/模型")
    utf8_bytes = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    # Wrap the UTF-8 buffer with an ASCII TextIOWrapper to simulate a narrow
    # Windows host codepage where sys.stdin.read() would fail on UTF-8 bytes.
    fake_stdin = io.TextIOWrapper(io.BytesIO(utf8_bytes), encoding="ascii")
    monkeypatch.setattr(sys, "stdin", fake_stdin)

    loaded = load_startup_config("-")
    assert loaded.llm_base_url == "http://127.0.0.1:4321/模型"
