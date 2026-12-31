"""Smoke: the plugin host's methods the team screens call keep their arguments and result keys.

The full list of public methods and their parameters is api_contract.json
(test_api_contract.py).
"""

from __future__ import annotations

from backend.uefn_plugins.plugin_host import panel_methods as api

# Team screens (title-bar menu, Team window, live invite) call these through the bridge.
# name -> exact argument names, in order. Rename or reorder one and sync breaks silently.
_TEAM_SCREEN_API = {
    'live_overview': [],
    'plugin_team_overview': ['space', 'etag'],
    'plugin_scope_choices': [],
    'plugin_scope_set_all': ['scope_id'],
    'plugin_scope_set': ['plugin_id', 'scope_id', 'options'],
    'plugin_scope_status': ['plugin_id'],
    'plugin_scope_sync': ['plugin_id', 'force'],
    'plugin_scope_pull': ['plugin_id', 'kind', 'key'],
    'plugin_scope_history': ['plugin_id', 'request'],
}


def test_team_screen_api_signatures() -> None:
    import inspect

    for name, args in _TEAM_SCREEN_API.items():
        fn = api.METHODS.get(name)
        assert callable(fn), f'{name} is gone (team screens call it)'
        got = list(inspect.signature(fn).parameters)
        assert got == args, f'{name} args changed: {got} != {args}'


def test_team_screen_api_result_keys(monkeypatch) -> None:
    """Top-level keys the screens read; failures keep their fallback shape."""
    from backend.uefn_plugins import live, spaces

    def boom(*_a, **_k):
        raise RuntimeError('x')

    # live_overview: passes the engine's dict through; on error falls back to an empty menu.
    overview = {'ok': True, 'on': True, 'teams': [{'account': 'a', 'space': 's', 'groups': [
        {'room': 'r', 'members': [{'device': 'd', 'name': 'n', 'me': True}]}]}]}
    monkeypatch.setattr(live, 'overview', lambda: overview)
    assert api.live_overview() is overview
    member = api.live_overview()['teams'][0]['groups'][0]['members'][0]
    assert {'device', 'name', 'me'} <= set(member)
    monkeypatch.setattr(live, 'overview', boom)
    assert {'ok', 'on', 'teams', 'error'} <= set(api.live_overview())

    monkeypatch.setattr(spaces, 'scope_choices', boom)
    assert {'ok', 'choices', 'error'} <= set(api.plugin_scope_choices())

    monkeypatch.setattr(spaces, 'team_overview', boom)
    assert {'ok', 'current', 'label', 'plugins', 'error'} <= set(api.plugin_team_overview('s'))

    monkeypatch.setattr(spaces, 'scope_status', boom)
    assert {'ok', 'visible', 'error'} <= set(api.plugin_scope_status('p'))


def test_team_overview_same_etag_gets_a_tiny_reply(monkeypatch) -> None:
    import json

    from backend.uefn_plugins import spaces

    overview = {'ok': True, 'current': 's', 'label': 'Team', 'plugins': [{'pluginId': f'p{i}', 'pad': 'x' * 1700} for i in range(100)]}
    monkeypatch.setattr(spaces, 'team_overview', lambda space='': overview)

    first = api.plugin_team_overview('')
    assert first['plugins'] == overview['plugins'] and first['etag']
    again = api.plugin_team_overview('', first['etag'])
    assert again == {'ok': True, 'unchanged': True, 'etag': first['etag']}
    assert len(json.dumps(again)) < 100

    overview['plugins'][0]['pad'] = 'changed'
    changed = api.plugin_team_overview('', first['etag'])
    assert 'unchanged' not in changed and changed['etag'] != first['etag']
