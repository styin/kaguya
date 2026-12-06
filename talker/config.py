import sys
from pathlib import Path
from typing import Literal, TextIO

from pydantic import BaseModel, ConfigDict, Field, field_validator


class StartupScope(BaseModel):
    model_config = ConfigDict(extra="forbid")

    instance_id: str
    session_id: str


class VoiceBindConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    talker_grpc: str
    listener_grpc: str
    listener_audio_host: str
    listener_audio_port: int = Field(ge=1, le=65535)

    @field_validator("talker_grpc", "listener_grpc", "listener_audio_host")
    @classmethod
    def _require_non_empty(cls, value: str) -> str:
        if not value.strip():
            raise ValueError("bind value must not be empty")
        return value


class VoiceStartupConfig(BaseModel):
    model_config = ConfigDict(extra="forbid")

    schema_version: Literal[1]
    scope: StartupScope
    bind: VoiceBindConfig
    llm_base_url: str
    disable_dotenv: bool = True

    @field_validator("llm_base_url")
    @classmethod
    def _validate_llm_base_url(cls, value: str) -> str:
        trimmed = value.strip()
        if (
            not trimmed
            or any(ch.isspace() for ch in trimmed)
            or not trimmed.startswith(("http://", "https://"))
        ):
            raise ValueError("llm_base_url must be a non-empty http:// or https:// URL")
        return trimmed.rstrip("/")

    @field_validator("disable_dotenv")
    @classmethod
    def _require_disabled_dotenv(cls, value: bool) -> bool:
        if not value:
            raise ValueError("disable_dotenv must be true")
        return value


def load_startup_config(
    source: str, stdin_stream: TextIO | None = None
) -> VoiceStartupConfig:
    """Load and validate VoiceStartupConfig from a JSON file path or '-' (stdin)."""
    if not source.strip():
        raise ValueError("--startup-config requires a file path or '-'")
    if source == "-":
        if stdin_stream is not None:
            raw = stdin_stream.read()
        else:
            raw = sys.stdin.buffer.read().decode("utf-8")
    else:
        raw = Path(source).read_text(encoding="utf-8")
    return VoiceStartupConfig.model_validate_json(raw)


class TalkerConfig(BaseModel):
    """Typed Talker/Listener runtime settings.

    Does not read `.env` or `KAGUYA_*` environment variables; managed and
    direct service launches construct this from [`VoiceStartupConfig`], while
    unit tests may construct `TalkerConfig()` directly in memory.
    """

    model_config = ConfigDict(extra="forbid")

    # Fixed service scope supplied by the launcher.
    instance_id: str | None = None
    session_id: str | None = None

    # Listener / STT implementation defaults.
    whisper_model: str = "distil-large-v3"
    whisper_compute_type: str = "int8"
    whisper_language: str = "en"

    # Endpointing implementation defaults.
    silence_threshold_ms: int = 800
    syntax_silence_threshold_ms: int = 300
    silence_tick_interval_ms: int = 50

    # Inference / LLM implementation defaults.
    llm_base_url: str = "http://localhost:1234"
    llm_max_tokens: int = 256
    llm_timeout: float = 30.0
    llm_max_retries: int = 3
    llm_retry_delay: float = 1.0
    max_response_sentences: int = 4

    # Speaker / TTS implementation defaults.
    kokoro_voice: str = "af_heart"

    # Runtime bind settings injected via VoiceStartupConfig.
    talker_listen_addr: str = "0.0.0.0:50053"
    listener_grpc_addr: str = "0.0.0.0:50055"
    listener_audio_addr: str = "0.0.0.0"
    listener_audio_port: int = 50056

    # Wire format for audio frames on the listener audio socket.
    audio_input_codec: str = "pcm"  # "pcm" | "opus"
    log_level: str = "INFO"

    @classmethod
    def from_startup_config(cls, startup: VoiceStartupConfig) -> "TalkerConfig":
        return cls(
            instance_id=startup.scope.instance_id,
            session_id=startup.scope.session_id,
            llm_base_url=startup.llm_base_url,
            talker_listen_addr=startup.bind.talker_grpc,
            listener_grpc_addr=startup.bind.listener_grpc,
            listener_audio_addr=startup.bind.listener_audio_host,
            listener_audio_port=startup.bind.listener_audio_port,
        )
