"""The plugin API takes no new private (``_``) names: each one is an app internal that a rename
would break for every Store plugin using it."""

from __future__ import annotations

from backend import plugin_api

# Already exported before this rule: deprecated, kept so existing plugins keep loading.
DEPRECATED_PRIVATE = {
    "_PricingRow", "_cache_provider_models", "_cache_put", "_float_from_record", "_int_from_record",
    "_merge_prices", "_parse_price_cell", "_per_million_from_token_rate", "_QUOTA_RE", "_gateway",
    "_calling_mode", "_access_mode", "_asking_first", "_conversation", "_profile_spawn_kwargs",
    "_reveal_graph", "_navigate", "_resolve_ask_user_conv_id", "_notify_uefn_plugins_changed", "_run",
    "_USER_AGENT", "_collect_payload", "_load_blob", "_store_collect", "_read_uninstall_entry",
    "_save_panel_settings",
}


def test_no_new_private_name_joins_the_plugin_api() -> None:
    private = {name for name in plugin_api.__all__ if name.startswith("_")}
    added = private - DEPRECATED_PRIVATE
    assert not added, f"new private names in backend.plugin_api (give them a public name): {sorted(added)}"


def test_the_deprecated_list_only_shrinks() -> None:
    gone = DEPRECATED_PRIVATE - set(plugin_api.__all__)
    assert not gone, f"drop these from DEPRECATED_PRIVATE too: {sorted(gone)}"
