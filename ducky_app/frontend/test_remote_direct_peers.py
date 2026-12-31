"""Two real WebRTC peers meet through this app's direct signaling over loopback.

The viewer offers, ``remote_direct.rtc_connect`` hands the offer to the "page" (an
aiortc answerer standing in for the WebView), the page answers through
``resolve_answer``, and a message crosses the ``rpc`` DataChannel both ways. Runs the
same on Windows, Linux and macOS (aiortc ships manylinux, macosx and win_amd64 wheels).
"""

from __future__ import annotations

import asyncio
import gc
import warnings

import pytest

import frontend.remote_direct as rd

aiortc = pytest.importorskip("aiortc")


async def _gathered(pc) -> None:
    async def done() -> None:
        while pc.iceGatheringState != "complete":
            await asyncio.sleep(0.02)

    await asyncio.wait_for(done(), 30)  # ~5 s on a PC with WSL/Hyper-V/VPN interfaces


async def _close(pc) -> None:
    # aioice's close waits for every UDP socket's connection_lost, which Windows' Proactor
    # loop sometimes never sends: the test then sat out pytest's 300 s timeout after it
    # had passed. Closing is cleanup here, not what's tested.
    try:
        await asyncio.wait_for(pc.close(), 5)
    except asyncio.TimeoutError:
        pass


def _drop_leftovers() -> None:
    """Free here what a close that gave up left open: collected later, Python's "unclosed
    socket" warning fails whichever test runs next."""
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", ResourceWarning)
        gc.collect()


def _plain(desc) -> dict:
    return {"type": desc.type, "sdp": desc.sdp}


def test_viewer_and_page_connect_over_loopback_signaling(monkeypatch) -> None:
    published: list[dict] = []
    monkeypatch.setattr("frontend.ui_web.panel_httpd.publish_panel_events", lambda rows: published.extend(rows))
    monkeypatch.setattr(rd, "ANSWER_WAIT_S", 15.0)

    async def run() -> str:
        viewer = aiortc.RTCPeerConnection()
        page = aiortc.RTCPeerConnection()
        got: asyncio.Future = asyncio.get_running_loop().create_future()
        try:
            channel = viewer.createDataChannel("rpc")
            channel.on("open", lambda: channel.send('{"id":1,"method":"ping"}'))
            channel.on("message", lambda msg: got.done() or got.set_result(msg))

            @page.on("datachannel")
            def _dc(dc) -> None:
                dc.on("message", lambda msg: dc.send(msg.replace("ping", "pong")))

            await viewer.setLocalDescription(await viewer.createOffer())
            await _gathered(viewer)

            async def answer_like_the_page() -> None:
                while not published:
                    await asyncio.sleep(0.02)
                ev = published[0]
                assert ev["type"] == "direct_rtc" and ev["session"] == "peers1"
                await page.setRemoteDescription(aiortc.RTCSessionDescription(**ev["offer"]))
                await page.setLocalDescription(await page.createAnswer())
                await _gathered(page)
                assert rd.resolve_answer("peers1", _plain(page.localDescription), fingerprint="fp")

            page_task = asyncio.create_task(answer_like_the_page())
            out = await asyncio.to_thread(
                rd.rtc_connect,
                {"session": "peers1", "offer": _plain(viewer.localDescription), "protocol": rd.PROTOCOL_VERSION},
            )
            await page_task
            assert out.get("answer", {}).get("type") == "answer", out
            await viewer.setRemoteDescription(aiortc.RTCSessionDescription(**out["answer"]))
            return await asyncio.wait_for(got, 15)
        finally:
            await _close(viewer)
            await _close(page)

    try:
        assert asyncio.run(run()) == '{"id":1,"method":"pong"}'
    finally:
        _drop_leftovers()
