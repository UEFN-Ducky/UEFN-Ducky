"""Stop, and which chats run. Ducky-Backend sends."""

from __future__ import annotations

import frontend.ui_web.panel_api as _pa


def cancel_agent(self, conv_id: str = "") -> bool:
    if conv_id:
        from frontend.ui_web import ui_rpc

        ui_rpc.drop_for_conv(conv_id)  # Stop ends its open question cards too
    _pa.cancel_agent(conv_id or None)
    return True


def list_running_agents(self) -> list[str]:
    return list(_pa.list_running_agents())
