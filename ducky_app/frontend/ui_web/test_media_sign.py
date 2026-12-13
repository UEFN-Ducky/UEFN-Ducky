"""Python's media links carry the same signature the UI port checks (``server::media_signature``)."""

from __future__ import annotations

from urllib.parse import urlparse

import pytest

from backend.uefn_plugins.plugin_host import events
from frontend.ui_web import conversation_attachments, generated_images, project_media, tool_captures
from frontend.ui_web.media_sign import media_signature, signed_path


def _path(url: str) -> str:
    return urlparse(url).path


@pytest.fixture
def secret(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(events, "local_secret_headers", lambda: {events.SECRET_HEADER: "s3cret"})


@pytest.fixture
def no_secret(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(events, "local_secret_headers", lambda: {})


def test_the_signature_matches_the_servers() -> None:
    # server `the_signature_matches_the_backends`, backend `the_signature_matches_the_servers`.
    assert media_signature("s3cret", "project-media", "art%2Fpic%20one.png") == "27db0706f8d542a4cc232c61565e7ec1"


def _sig(route: str, scope: str) -> str:
    return media_signature("s3cret", route, scope)


def test_each_builder_is_signed_with_a_secret(secret: None) -> None:
    assert signed_path("project-media", "a.png", "a.png") == f"/project-media/~{_sig('project-media', 'a.png')}/a.png"
    assert _path(conversation_attachments.build_chat_attachment_url("c1", "x/shot.png")) == (
        f"/chat-attachments/~{_sig('chat-attachments', 'c1/shot.png')}/c1/shot.png"
    )
    assert _path(generated_images.build_generated_image_url("cat.png")) == (
        f"/generated-images/~{_sig('generated-images', 'cat.png')}/cat.png"
    )
    assert _path(tool_captures.build_tool_capture_url("shot.png")) == f"/tool-captures/~{_sig('tool-captures', 'shot.png')}/shot.png"
    assert _path(project_media.build_project_thumb_url("a b_1")) == (
        f"/project-thumb/~{_sig('project-thumb', 'a%20b_1')}/a%20b_1"
    )
    assert _path(project_media.build_project_media_url("art/pic one.png")) == (
        f"/project-media/~{_sig('project-media', 'art%2Fpic%20one.png')}/art%2Fpic%20one.png"
    )
    urls = project_media.build_model_media_urls("art/mesh.glb")
    base = f"/model-files/~{_sig('model-files', 'art')}/art/"
    assert _path(urls["media_base_url"]) == base
    assert _path(urls["media_url"]) == f"{base}mesh.glb"


def test_each_builder_is_unchanged_without_one(no_secret: None) -> None:
    assert _path(conversation_attachments.build_chat_attachment_url("c1", "shot.png")) == "/chat-attachments/c1/shot.png"
    assert _path(generated_images.build_generated_image_url("cat.png")) == "/generated-images/cat.png"
    assert _path(tool_captures.build_tool_capture_url("shot.png")) == "/tool-captures/shot.png"
    assert _path(project_media.build_project_thumb_url("a b_1")) == "/project-thumb/a%20b_1"
    assert _path(project_media.build_project_media_url("art/pic one.png")) == "/project-media/art%2Fpic%20one.png"
    assert _path(project_media.build_model_media_urls("art/mesh.glb")["media_base_url"]) == "/model-files/art/"
