import asyncio

import pytest

from config import TalkerConfig
from inference.llm_client import LLMClient, _is_loopback_url


@pytest.mark.parametrize(
    "url",
    [
        "http://127.0.0.1:1234",
        "http://localhost:1234",
        "http://[::1]:1234",
        "localhost:1234",
    ],
)
def test_loopback_url_detection(url: str) -> None:
    assert _is_loopback_url(url)


@pytest.mark.parametrize("url", ["http://192.0.2.1:1234", "http://model.example:1234"])
def test_remote_url_detection(url: str) -> None:
    assert not _is_loopback_url(url)


@pytest.mark.asyncio
async def test_loopback_llm_bypasses_proxy_and_remote_llm_uses_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    direct_requests: list[str] = []
    proxied_requests: list[str] = []

    async def respond(
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        requests: list[str],
    ) -> None:
        request_line = (await reader.readline()).decode("ascii").rstrip("\r\n")
        headers: dict[str, str] = {}
        while (line := await reader.readline()) != b"\r\n":
            name, value = line.decode("ascii").split(":", 1)
            headers[name.casefold()] = value.strip()
        content_length = int(headers.get("content-length", "0"))
        if content_length:
            await reader.readexactly(content_length)
        requests.append(request_line)
        writer.write(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        await writer.drain()
        writer.close()
        await writer.wait_closed()

    async def respond_direct(
        reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        await respond(reader, writer, direct_requests)

    async def respond_proxy(
        reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        await respond(reader, writer, proxied_requests)

    direct_server = await asyncio.start_server(respond_direct, "127.0.0.1", 0)
    proxy_server = await asyncio.start_server(respond_proxy, "127.0.0.1", 0)
    direct_port = direct_server.sockets[0].getsockname()[1]
    proxy_port = proxy_server.sockets[0].getsockname()[1]
    proxy_url = f"http://127.0.0.1:{proxy_port}"

    for name in (
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ):
        monkeypatch.setenv(name, proxy_url)
    monkeypatch.setenv("NO_PROXY", "")
    monkeypatch.setenv("no_proxy", "")

    local_client = LLMClient(
        TalkerConfig(
            llm_base_url=f"http://127.0.0.1:{direct_port}",
            llm_max_retries=1,
            llm_timeout=2,
        )
    )
    remote_client = LLMClient(
        TalkerConfig(
            llm_base_url="http://remote.invalid:1234",
            llm_max_retries=1,
            llm_timeout=2,
        )
    )
    try:
        await local_client.prefill("local")
        await remote_client.prefill("remote")
    finally:
        await local_client.close()
        await remote_client.close()
        direct_server.close()
        proxy_server.close()
        await direct_server.wait_closed()
        await proxy_server.wait_closed()

    assert direct_requests == ["POST /v1/completions HTTP/1.1"]
    assert proxied_requests == [
        "POST http://remote.invalid:1234/v1/completions HTTP/1.1"
    ]
