"""The window broker is mandatory for calls from external tool processes."""
import io
import json
from dataclasses import asdict, is_dataclass
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from backend.agent import a2a_broker, a2a_client
from frontend.ui_web.agent_turns.testing import patch_turns


def broker_call(operation, args=None, kwargs=None):
    """The window's agent_broker_call (Rust serves it): one a2a_broker operation."""
    try:
        value = getattr(a2a_broker, operation)(*(args or []), **(kwargs or {}))
        if is_dataclass(value):
            value = asdict(value)
        elif isinstance(value, list):
            value = [asdict(item) if is_dataclass(item) else item for item in value]
        return {'ok': True, 'value': value}
    except (ValueError, TypeError) as exc:
        return {'ok': False, 'error': str(exc)}


@pytest.fixture
def window(monkeypatch):
    patch_turns(monkeypatch, 'get_panel_push', lambda: None)
    calls = []
    def urlopen(request, timeout):
        assert request.full_url.endswith('/__panel_api/agent_broker_call')
        args = json.loads(request.data)['args']
        calls.append(args)
        return io.BytesIO(json.dumps({'ok': True, 'result': broker_call(**args)}).encode())
    monkeypatch.setattr('urllib.request.urlopen', urlopen)
    return SimpleNamespace(calls=calls)


@pytest.mark.parametrize('name,args,kwargs,result', [
    ('read_inbox', ('chat',), {}, [{'body':'report'}]),
    ('send_notice', (), {'sender_conv_id':'a','receiver_conv_id':'b','body':'notice'}, None),
    ('open_thread', ('a','b'), {'deliver_result':True}, 'rid'),
    ('close_thread', ('rid',), {}, None),
    ('open_threads_for_receiver', ('b',), {}, []),
    ('stats', (), {}, {'queued':{'b':2}}),
    ('on_agent_stopped', ('b','done'), {}, None),
    ('on_agent_cancelled_by_user', ('b',), {}, None),
    ('acknowledge_reports', ('a','b'), {}, None),
])
def test_every_broker_operation_reaches_window(window, monkeypatch, name, args, kwargs, result):
    fn = Mock(return_value=result)
    monkeypatch.setattr(a2a_broker, name, fn)
    assert getattr(a2a_client, name)(*args, **kwargs) == result
    fn.assert_called_once_with(*args, **kwargs)
    assert window.calls[0]['operation'] == name


def test_window_unavailable_never_queues_locally(monkeypatch):
    patch_turns(monkeypatch, 'get_panel_push', lambda: None)
    monkeypatch.setattr('urllib.request.urlopen', Mock(side_effect=OSError('offline')))
    local = Mock()
    monkeypatch.setattr(a2a_broker, 'send', local)
    with pytest.raises(RuntimeError, match='not queued locally'):
        a2a_client.send(sender_conv_id='a', receiver_conv_id='b', body='work', expect_reply=False)
    local.assert_not_called()


def test_embedded_agent_calls_window_broker_directly(monkeypatch):
    patch_turns(monkeypatch, 'get_panel_push', lambda: lambda e: None)
    local = Mock(return_value={'queued_for':'b'})
    monkeypatch.setattr(a2a_broker, 'send', local)
    http = Mock(side_effect=AssertionError('unexpected HTTP'))
    monkeypatch.setattr('urllib.request.urlopen', http)
    assert a2a_client.send(body='hello') == {'queued_for':'b'}
    local.assert_called_once_with(body='hello')


def test_remote_validation_error_is_returned(window, monkeypatch):
    monkeypatch.setattr(a2a_broker, 'send', Mock(side_effect=ValueError('response_id is not open')))
    with pytest.raises(RuntimeError, match='response_id is not open'):
        a2a_client.send(body='hello')


@pytest.mark.parametrize('started', ['queued', 'run1', ''])
def test_direct_chat_message_acknowledges_only_when_accepted(monkeypatch, started):
    from backend.tools.panel import ducky_panel
    from backend.workspace import identity
    monkeypatch.setattr(ducky_panel, '_project_root', lambda: '')
    monkeypatch.setattr(ducky_panel, 'load_conversation', lambda *a, **kw: SimpleNamespace(folder_id=''))
    monkeypatch.setattr(identity, 'resolve_context', lambda: SimpleNamespace(conv_id='coord'))
    patch_turns(monkeypatch, 'run_message', lambda *a, **kw: started)
    ack = Mock()
    monkeypatch.setattr(a2a_client, 'acknowledge_reports', ack)
    ducky_panel.ducky_send_chat_message('member', 'next task', wait_for_reply=False)
    if started:
        ack.assert_called_once_with('coord', 'member')
    else:
        ack.assert_not_called()


@pytest.mark.parametrize('kwargs,expects', [
    ({}, True),  # a new message asks for a reply
    ({'response_id': 'rid1'}, False),  # an answer: no "not both" error to retry around
    ({'expect_reply': False}, False),
    ({'response_id': 'rid1', 'expect_reply': True}, True),  # explicit conflict still reaches the broker
])
def test_agent_send_infers_a_reply_from_response_id(monkeypatch, kwargs, expects):
    from backend.tools.panel import ducky_panel

    sent = []
    monkeypatch.setattr(ducky_panel, 'load_conversation', lambda cid, project_root=None: SimpleNamespace(folder_id=''))
    monkeypatch.setattr(ducky_panel, '_project_root', lambda: '')
    monkeypatch.setattr(a2a_client, 'send', lambda **kw: sent.append(kw) or {'response_id': ''})
    ducky_panel.ducky_agent_send(to='coord', message='done', sender='member', **kwargs)
    assert sent[0]['expect_reply'] is expects
    assert sent[0]['response_id'] == kwargs.get('response_id', '')


def test_a_message_to_an_agent_waiting_on_you_is_your_answer(monkeypatch):
    # Oct 11 2026: builders answered the lead without the response_id. Each answer opened
    # a new request back and the lead's stayed open: ack, notice, ack, all afternoon.
    from backend.tools.panel import ducky_panel

    sent = []
    monkeypatch.setattr(ducky_panel, 'load_conversation', lambda cid, project_root=None: SimpleNamespace(folder_id=''))
    monkeypatch.setattr(ducky_panel, '_project_root', lambda: '')
    monkeypatch.setattr(a2a_client, 'send', lambda **kw: sent.append(kw) or {'response_id': ''})
    monkeypatch.setattr(a2a_client, 'open_threads_for_receiver', lambda cid: [
        {'response_id': 'other', 'sender_conv_id': 'someone', 'receiver_conv_id': 'member'},
        {'response_id': 'rid9', 'sender_conv_id': 'coord', 'receiver_conv_id': 'member'},
    ])
    ducky_panel.ducky_agent_send(to='coord', message='done', sender='member')
    assert (sent[0]['response_id'], sent[0]['expect_reply']) == ('rid9', False)
    # Asking it something new on purpose still opens a request.
    ducky_panel.ducky_agent_send(to='coord', message='which file?', sender='member', expect_reply=True)
    assert (sent[1]['response_id'], sent[1]['expect_reply']) == ('', True)
