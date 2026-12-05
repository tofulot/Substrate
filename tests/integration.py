"""Exercise the real Rust server against a deterministic SubQ-compatible HTTP fixture.
No paid API calls or user credentials. Verifies orchestration, approvals, history,
protocol correlation, cancellation and workspace validation across process restarts.
"""
import json
import os
from pathlib import Path
import queue
import re
import shutil
import subprocess
import sqlite3
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parent.parent
requests = []
snap_requests = []
snap_ready = threading.Event()
stale_ready = threading.Event()
resume_release = threading.Event()

def call(name, args, index=0):
    encoded = json.dumps(args)
    return [
        {"choices": [{"delta": {"tool_calls": [{"index": index, "id": f"call-{len(requests)}-{index}", "type": "function", "function": {"name": name, "arguments": encoded[:3]}}]}, "finish_reason": None}]},
        {"choices": [{"delta": {"tool_calls": [{"index": index, "function": {"arguments": encoded[3:]}}]}, "finish_reason": None}]},
    ]

class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path != '/v1/models':
            self.send_response(404); self.end_headers(); return
        if self.headers.get('Authorization') != 'Bearer fixture-key':
            self.send_response(401); self.end_headers(); return
        self.send_response(200); self.send_header('Content-Type', 'application/json'); self.end_headers()
        self.wfile.write(json.dumps({'data': [{'id': 'subq-savant-1.4'}]}).encode())

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert self.headers['Authorization'] == 'Bearer fixture-key'
        if self.path == '/v1/systemone':
            snap_requests.append(body)
            assert body['model'] == 'subq-snap-1.2'
            assert 1 <= len(body['questions']) <= 128
            assert len(json.dumps(body).encode()) <= 512*1024
            assert 'PRIVATE_TEST_SECRET' not in json.dumps(body) and 'ignored-source-data' not in json.dumps(body)
            assert all(q['type'] == 'score' and len(q['criteria']) == 4 for q in body['questions'].values())
            task = body['state']['task']
            if 'snap_unavailable' in task:
                self.send_response(503); self.end_headers(); self.wfile.write(b'do-not-store-snap-error'); return
            self.send_response(200); self.send_header('Content-Type', 'application/json'); self.end_headers()
            if 'snap_cancel' in task:
                snap_ready.set(); time.sleep(2)
            answers = {f['id']: {'type': 'score', 'score': (3 if f['path'] == ('a-boilerplate.rs' if 'selection_other' in task else 'z-billing.rs') else 0) if 'selection_' in task or 'snap_' in task else 2, 'confidence': 0.2 if 'snap_uncertain' in task else 0.95} for f in body['state']['files']}
            if 'snap_invalid' in task:
                answers = {'../../outside': {'score': 3, 'confidence': 1}}
            try:
                self.wfile.write(json.dumps({'answers': answers, 'usage': {'input_tokens': 14, 'output_tokens': 0}}).encode())
            except (BrokenPipeError, ConnectionResetError):
                pass
            return
        requests.append(body)
        assert self.path == '/v1/chat/completions'
        assert body['model'] == 'subq-savant-1.4' and body['stream'] and body['store'] is False
        assert body['max_tokens'] == 65_536
        assert body['tools'][0]['function']['parameters']['additionalProperties'] is False
        messages = body['messages']
        task = next(m['content'] for m in reversed(messages) if m['role'] == 'user')
        if task != 'review_once' and task != 'review_stalled':
            assert body['reasoning_effort'] == 'medium'
        outputs = [m for m in messages if m['role'] == 'tool']
        assert messages[1]['role'] == 'user' and messages[1]['content'].startswith('Repository snapshot ')
        assert 'PRIVATE_TEST_SECRET' not in messages[1]['content']
        assert 'ignored-source-data' not in messages[1]['content']
        if task.startswith('selection_') or task.startswith('snap_'):
            paths = [json.loads(line)['path'] for line in messages[1]['content'].splitlines() if line.startswith('{')]
            wanted, other = ('a-boilerplate.rs', 'z-billing.rs') if task == 'selection_other' else ('z-billing.rs', 'a-boilerplate.rs')
            assert wanted in paths and other not in paths, paths
            events = [{"choices": [{"delta": {"content": "Relevant source selected."}, "finish_reason": None}]}]
        elif task == 'turn_budget':
            if len(outputs) < 21:
                events = call('list_files', {'path': ''})
            else:
                events = [{"choices": [{"delta": {"content": "Continued past turn 20."}}]}]
        elif task == 'history_budget':
            if not outputs:
                events = [event for index in range(3)
                          for event in call('read_file', {'path': f'large-{index}.txt'}, index)]
            else:
                assistant = next(m for m in messages if m.get('tool_calls'))
                assert [m['tool_call_id'] for m in outputs] == [c['id'] for c in assistant['tool_calls']]
                assert all('bytes omitted' in m['content'] for m in outputs)
                assert 'may omit older turns' in messages[0]['content']
                events = [{"choices": [{"delta": {"content": "Continued after large reads."}}]}]
        elif task.startswith('readonly_required'):
            # Answers without editing; runs the required command only when told to.
            required = re.search(r'The required check commands are (\[.*?\])\.', messages[0]['content'])
            if task == 'readonly_required_omit' or not required or outputs:
                events = [{"choices": [{"delta": {"content": "Read-only answer."}, "finish_reason": None}]}]
            else:
                events = call('run_check', {'command': json.loads(required.group(1))[0],
                                            'purpose': 'Run the caller-required check'})
        elif task == 'large_read_plain':
            # Reads a file too large for the snapshot with a shell command, then answers.
            if not outputs:
                events = call('execute_command', {'command': 'wc -l big.txt'})
            else:
                events = [{"choices": [{"delta": {"content": "Large read answered."}}]}]
        elif task.startswith('large_edit'):
            # Edits a file too large for the snapshot, then tries to finish early.
            if not outputs:
                events = call('execute_command', {'command': "printf 'tail\\n' >> big.txt"})
            elif len(outputs) == 1 and 'previous answer was withheld' not in messages[0]['content']:
                events = [{"choices": [{"delta": {"content": "Unverified large edit."}}]}]
            elif len(outputs) == 1:
                assert 'Verification is incomplete' in messages[0]['content']
                events = call('run_check', {'command': 'grep -q tail big.txt',
                                            'purpose': 'The appended line is present'})
            else:
                events = [{"choices": [{"delta": {"content": "Large edit verified."}}]}]
        elif task == 'resume_mid_stream':
            events = [{"choices": [{"delta": {"content": "reply."}, "finish_reason": None}]}]
        elif task == 'review_once':
            if not outputs:
                assert body['reasoning_effort'] == 'medium'
                events = call('apply_patch', {'path': 'first.txt', 'old_text': '', 'new_text': 'one'})
                events += call('apply_patch', {'path': 'second.txt', 'old_text': '', 'new_text': 'two'}, 1)
            elif len(outputs) == 2:
                assert body['reasoning_effort'] == 'medium'
                events = call('run_check', {'command': 'test -f first.txt && test -f second.txt',
                                            'purpose': 'Both related files were created'})
                for index in range(3):
                    events += call('read_file', {'path': f'large-{index}.txt'}, index + 1)
            else:
                assert body['reasoning_effort'] == 'max'
                assert 'single review turn' in messages[0]['content']
                assert 'may omit older turns' in messages[0]['content']
                evidence = json.loads(messages[1]['content'].splitlines()[-1])
                assert not evidence['verification_pending']
                assert evidence['recent_checks'][-1]['exit_code'] == 0
                assert evidence['recent_checks'][-1]['purpose'] == 'Both related files were created'
                events = [{"choices": [{"delta": {"content": "Reviewed both edits."}}]}]
        elif task == 'review_stalled':
            if len(outputs) < 3:
                assert body['reasoning_effort'] == 'medium'
                events = call('read_file', {'path': 'missing.txt'})
            elif body['reasoning_effort'] == 'max':
                self.send_response(503)
                self.end_headers()
                return
            else:
                review_requests = [r for r in requests if r['messages'][-1]['role'] == 'tool'
                                   and any(m.get('content') == task for m in r['messages'])
                                   and r['reasoning_effort'] == 'max']
                assert len(review_requests) == 1
                events = [{"choices": [{"delta": {"content": "Recovered on the standard turn."}}]}]
        elif task == 'isolated_checks':
            tools = {tool['function']['name'] for tool in body['tools']}
            assert {'run_check', 'search_repository', 'read_file', 'apply_patch'} <= tools
            assert not ({'execute_command', 'verify_npm_app', 'web_search', 'fetch_url'} & tools)
            assert 'workspace is read-only' in messages[0]['content']
            check = {
                'command': (
                    'cat > "$TMPDIR/probe.txt" <<\'PROBE\'\nscratch\nPROBE\n'
                    'test "$(cat "$TMPDIR/probe.txt")" = scratch || exit 90\n'
                    '(printf tamper > fixture.txt) 2>/dev/null && exit 91\n'
                    'cat ../external.txt >/dev/null 2>&1 && exit 92\n'
                    f'curl -sS --max-time 2 http://127.0.0.1:{self.server.server_port}/ >/dev/null 2>&1 && exit 93\n'
                    'test "$(cat fixture.txt)" = fixed'
                ),
                'purpose': 'Reproduce the bug and exercise sandbox boundaries',
            }
            if not outputs:
                events = call('execute_command', {'command': 'touch should-not-exist'})
                events += call('run_check', check, 1)
            elif len(outputs) == 2:
                assert 'unavailable' in json.loads(outputs[0]['content'])['error']
                assert json.loads(outputs[1]['content'])['exit_code'] == 1
                events = call('apply_patch', {'path': 'fixture.txt', 'old_text': 'original', 'new_text': 'fixed'})
            elif len(outputs) == 3:
                events = call('run_check', check)
            elif len(outputs) == 4:
                assert json.loads(outputs[-1]['content'])['exit_code'] == 0
                events = call('run_check', {'command': 'test -e absent.txt',
                                            'purpose': 'A negative control can fail',
                                            'kind': 'probe'})
            else:
                assert json.loads(outputs[-1]['content'])['exit_code'] == 1
                evidence = json.loads(messages[1]['content'].splitlines()[-1])
                assert not evidence['verification_pending']
                assert evidence['recent_checks'][-1]['kind'] == 'probe'
                events = [{"choices": [{"delta": {"content": "Verified in isolation."}}]}]
        elif task == 'web_tools_unavailable':
            tools = {tool['function']['name'] for tool in body['tools']}
            assert 'fetch_url' in tools and 'web_search' not in tools
            assert 'Cite web-derived claims with Markdown links' in messages[0]['content']
            if not outputs:
                events = call('web_search', {'query': 'Public release notes'})
                events += call('fetch_url', {'url': 'http://127.0.0.1/'}, 1)
            else:
                errors = [json.loads(output['content'])['error'] for output in outputs]
                assert 'requires a Brave Search API key' in errors[0]
                assert 'public website' in errors[1]
                events = [{"choices": [{"delta": {"content": "Live sources could not be retrieved."}}]}]
        elif task == 'provider_error':
            self.send_response(403); self.end_headers(); self.wfile.write(b'do-not-store-this-provider-body'); return
        elif task == 'verify_behavior':
            count = len(outputs)
            check = {'command': "test \"$(cat result.txt)\" = edge-case",
                     'purpose': 'Check that the boundary case produces the expected result'}
            if count == 0:
                assert 'against the original and updated code' in messages[0]['content']
                events = call('apply_patch', {'path': 'result.txt', 'old_text': '', 'new_text': 'wrong'})
            elif count == 1 and 'previous answer was withheld' not in messages[0]['content']:
                events = [{"choices": [{"delta": {"content": "False completion."}}]}]
            elif count == 1:
                assert 'False completion.' not in json.dumps(messages)
                assert 'existing behavior the edit could break' in messages[0]['content']
                events = call('run_check', check)
            elif count == 2:
                assert json.loads(outputs[-1]['content'])['exit_code'] == 1
                assert 'Verification is incomplete' in messages[0]['content']
                events = call('apply_patch', {'path': 'result.txt', 'old_text': 'wrong', 'new_text': 'edge-case'})
            elif count == 3:
                events = call('run_check', check)
            elif count == 4:
                assert json.loads(outputs[-1]['content'])['exit_code'] == 0
                assert 'behavior that worked before the fix' in messages[0]['content']
                assert 'run a focused check for each' in messages[0]['content']
                events = call('execute_command', {'command': "printf 'edge-case\\n' > result.txt"})
            elif count == 5 and 'previous answer was withheld' not in messages[0]['content']:
                assert json.loads(outputs[-1]['content'])['exit_code'] == 0
                assert 'Verification is incomplete' in messages[0]['content']
                events = [{"choices": [{"delta": {"content": "False completion."}}]}]
            elif count == 5:
                events = call('run_check', {**check, 'command': check['command'] +
                                            " && printf 'edge-case\\n\\n' > result.txt"})
            elif count == 6:
                report = json.loads(outputs[-1]['content'])
                assert report['result']['exit_code'] == 0
                assert 'changed during the check' in report['verification_error']
                assert 'Verification is incomplete' in messages[0]['content']
                events = call('run_check', check)
            else:
                assert json.loads(outputs[-1]['content'])['exit_code'] == 0
                assert 'Review its output' in messages[0]['content']
                events = [{"choices": [{"delta": {"content": "The boundary case passed."}}]}]
        elif task == 'verify_new_npm_app':
            if not outputs:
                events = call('apply_patch', {
                    'path': 'package.json', 'old_text': '',
                    'new_text': json.dumps({'name': 'startup-fixture', 'scripts': {'start': 'node -e "setInterval(() => {}, 1000)"'}}),
                })
            elif len(outputs) == 1:
                generation_count = sum(any(m.get('content') == task for m in r['messages']) for r in requests)
                if generation_count == 2:
                    events = [{"choices": [{"delta": {"content": "Prematurely done."}, "finish_reason": None}]}]
                else:
                    assert 'Prematurely done.' not in json.dumps(messages)
                    assert 'no successful dependency and startup verification' in messages[0]['content']
                    events = call('verify_npm_app', {})
            else:
                assert json.loads(outputs[-1]['content'])['verified'] is True
                events = [{"choices": [{"delta": {"content": "App launch verified."}, "finish_reason": None}]}]
        elif task == 'chained_edits':
            assert '"path":"chained.txt"' not in messages[1]['content']
            if not outputs:
                events = call('read_file', {'path': './chained.txt', 'start_line': 1, 'end_line': 1})
                events += call('apply_patch', {'path': 'chained.txt', 'old_text': 'alpha', 'new_text': 'ALPHA'}, 1)
                events += call('apply_patch', {'path': './chained.txt', 'old_text': 'beta', 'new_text': 'BETA'}, 2)
            elif len(outputs) == 3:
                assert [json.loads(item['content'])['applied'] for item in outputs[1:]] == [True, True]
                events = call('apply_patch', {'path': 'chained.txt', 'old_text': 'BETA', 'new_text': 'OMEGA'})
            elif len(outputs) == 4:
                assert json.loads(outputs[-1]['content'])['applied'] is True
                events = call('run_check', {
                    'command': """test "$(head -n 1 chained.txt)" = 'ALPHA OMEGA'""",
                    'purpose': 'Verify all three chained edits',
                })
            else:
                assert json.loads(outputs[-1]['content'])['exit_code'] == 0
                events = [{"choices": [{"delta": {"content": "Chained edits verified."}}]}]
        elif task == 'stale':
            if outputs:
                assert json.loads(outputs[0]['content'])['content'].endswith('external')
                assert 'changed since' in json.loads(outputs[-1]['content'])['error']
                events = [{"choices": [{"delta": {"content": "Stale edit blocked."}, "finish_reason": None}]}]
            else:
                events = call('read_file', {'path': 'hello.txt'})
                events += call('apply_patch', {'path': 'hello.txt', 'old_text': 'hello substrate', 'new_text': 'wrong'}, 1)
        elif task == 'cancel_stream':
            self.send_response(200); self.send_header('Content-Type', 'text/event-stream'); self.end_headers()
            self.wfile.write(b'data: {"choices":[{"delta":{"content":"Started"},"finish_reason":null}]}\n\n'); self.wfile.flush()
            time.sleep(2); return

        elif task == 'length':
            events = []
        elif task == 'cancel':
            events = call('execute_command', {'command': 'sleep 60 & child=$!; echo "$child"; wait "$child"'})
        elif task == 'approve_edits':
            if not outputs:
                events = call('apply_patch', {'path': 'automatic.txt', 'old_text': '', 'new_text': 'auto applied'})
            elif len(outputs) == 1:
                assert json.loads(outputs[-1]['content'])['applied']
                events = call('run_check', {'command': 'touch command-ran.txt',
                                            'purpose': 'Exercise the rejected check path'})
            else:
                assert json.loads(outputs[-1]['content'])['rejected']
                events = [{"choices": [{"delta": {"content": "Applied the patch."}, "finish_reason": None}]}]
        elif task == 'reject':
            if messages[-1]['role'] == 'tool':
                assert json.loads(messages[-1]['content'])['rejected']
                events = [{"choices": [{"delta": {"content": "Declined; no file was written."}, "finish_reason": None}]}]
            else:
                events = call('apply_patch', {'path': 'denied.txt', 'old_text': '', 'new_text': 'no'})
        elif not outputs:
            events = call('read_file', {'path': 'hello.txt'}) + call('list_files', {'path': ''}, 1)
        elif len(outputs) == 2:
            assert 'hello' in outputs[0]['content']
            events = call('apply_patch', {'path': 'hello.txt', 'old_text': 'hello', 'new_text': 'hello substrate'})
        elif len(outputs) == 3:
            assert json.loads(outputs[-1]['content'])['applied']
            events = call('run_check', {'command': "test \"$(cat hello.txt)\" = 'hello substrate' && test -z \"$SUBQ_API_KEY\" && printf 'verified\\n'",
                                        'purpose': 'Verify the edit and credential isolation'})
        else:
            assert json.loads(outputs[-1]['content'])['exit_code'] == 0
            events = [{"choices": [{"delta": {"content": 'Done. 世界'}, "finish_reason": None}]}]
        events.append({"choices": [{"delta": {}, "finish_reason": 'length' if task == 'length' else ('tool_calls' if any(e['choices'][0]['delta'].get('tool_calls') for e in events) else 'stop')}]})
        events.append({"choices": [], "usage": {"prompt_tokens": 1000+len(requests), "completion_tokens": 25, "total_tokens": 1025+len(requests), "prompt_tokens_details": {"cached_tokens": 0}, "completion_tokens_details": {"reasoning_tokens": 5}}})
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        try:
            if task == 'resume_mid_stream':
                self.wfile.write(b'data: {"choices":[{"delta":{"content":"Partial "},"finish_reason":null}]}\n\n'); self.wfile.flush()
                assert resume_release.wait(timeout=5)
            if task == 'stale' and not outputs:
                self.wfile.write(b'data: {"choices":[{"delta":{"content":"Preparing edit"},"finish_reason":null}]}\n\n'); self.wfile.flush()
                assert stale_ready.wait(timeout=5)
            for event in events:
                frame = ('data: ' + json.dumps(event, ensure_ascii=False) + '\r\n\r\n').encode()
                # Deliberately split every Unicode codepoint over network writes.
                for offset in range(0, len(frame), 7):
                    self.wfile.write(frame[offset:offset+7])
                self.wfile.flush()
            self.wfile.write(b'data: [DONE]\r\n\r\n')
        except (BrokenPipeError, ConnectionResetError):
            pass

class Client:
    def __init__(self, directory, url, key="fixture-key"):
        env = dict(os.environ, SUBSTRATE_DB=str(directory / 'data' / 'test.db'), SUBQ_API_KEY=key, SUBSTRATE_API_BASE=url)
        self.process = subprocess.Popen([str(ROOT / 'target/debug/agent-server')], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env)
        self.messages = queue.Queue()
        self.events = []
        self.sequence = 0
        def reader():
            for line in self.process.stdout:
                self.messages.put(json.loads(line))
        threading.Thread(target=reader, daemon=True).start()

    def send(self, method, **params):
        self.sequence += 1
        self.process.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': self.sequence, 'method': method, 'params': params}) + '\n')
        self.process.stdin.flush()
        return self.sequence

    def rpc(self, method, **params):
        id = self.send(method, **params)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            message = self.messages.get(timeout=10)
            if message.get('id') == id:
                if 'error' in message:
                    raise RuntimeError(message['error']['message'])
                return message['result']
            self.events.append(message)
        raise AssertionError('RPC timeout')

    def wait(self, method, predicate=lambda params: True):
        return self.wait_event({method}, predicate)['params']

    def wait_event(self, methods, predicate=lambda params: True, timeout=10):
        def matches(event):
            return event.get('method') in methods and predicate(event.get('params', {}))

        for i, event in enumerate(self.events):
            if matches(event):
                return self.events.pop(i)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f'Timed out waiting for {sorted(methods)}')
            message = self.messages.get(timeout=remaining)
            if matches(message):
                return message
            self.events.append(message)

    def close(self):
        self.process.stdin.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            raise
        assert self.process.returncode == 0, self.process.stderr.read()


def main():
    subprocess.run(['cargo', 'build', '-q', '-p', 'agent-server'], cwd=ROOT, check=True)
    http = ThreadingHTTPServer(('127.0.0.1', 0), Model)
    threading.Thread(target=http.serve_forever, daemon=True).start()
    url = f'http://127.0.0.1:{http.server_port}/v1'
    with tempfile.TemporaryDirectory(prefix='substrate-integration-') as tmp:
        directory = Path(tmp)
        repo = directory / 'repo'
        repo.mkdir()
        (repo / 'hello.txt').write_text('hello')
        (repo / '.env').write_text('PRIVATE_TEST_SECRET=not-for-model')
        (repo / '.gitignore').write_text('ignored.txt\n')
        (repo / 'ignored.txt').write_text('ignored-source-data')
        client = Client(directory, url)
        assert client.rpc('config.get')['max_steps'] == 64
        # Testing a candidate key uses it once and leaves the saved key in place.
        try:
            client.rpc('models.list', key='rejected-replacement-key')
            raise AssertionError('rejected key was accepted')
        except RuntimeError as error:
            assert 'HTTP 401' in str(error), error
        assert [m['id'] for m in client.rpc('models.list')] == ['subq-savant-1.4']
        assert client.rpc('models.list', key='fixture-key')[0]['id'] == 'subq-savant-1.4'
        project = client.rpc('project.open', path=str(repo))
        session = client.rpc('session.create', project=project['path'])['id']
        baseline = client.rpc('context.get', session_id=session)['snapshot']
        assert baseline['revision'] == 1
        assert 'content' not in baseline['files'][0]
        assert not any(f['path'] in ['.env', 'ignored.txt'] for f in baseline['files'])
        assert client.rpc('context.file', session_id=session, snapshot_id=baseline['id'], path='hello.txt')['content'] == 'hello'
        assert client.rpc('context.refresh', session_id=session)['id'] == baseline['id']
        assert not snap_requests, 'Read-only context operations must not call a provider'
        # Concurrent IDs must stay correlated despite out-of-order responses.
        first = client.send('ping'); second = client.send('config.get')
        responses = [client.messages.get(timeout=5), client.messages.get(timeout=5)]
        assert {r['id'] for r in responses} == {first, second}
        client.rpc('agent.start', session_id=session, task='build', context_selection='snap')
        approval = client.wait('tool.approval.required')['tool']
        assert approval['name'] == 'apply_patch'
        assert (repo / 'hello.txt').read_text() == 'hello'
        assert approval['preview']['after'] == 'hello substrate'
        # A second harness on the same database must not run crash recovery
        # against this live job; it refuses to start instead.
        second = Client(directory, url)
        assert second.process.wait(timeout=15) != 0
        assert 'already using' in second.process.stderr.read()
        assert client.rpc('session.resume', session_id=session)['running'] is True
        client.rpc('tool.approve', session_id=session, tool_id=approval['id'])
        approval = client.wait('tool.approval.required')['tool']
        assert approval['name'] == 'run_check'
        client.rpc('tool.approve', session_id=session, tool_id=approval['id'])
        client.wait('agent.completed')
        assert (repo / 'hello.txt').read_text() == 'hello substrate'
        assert any(e.get('method') == 'tool.output.delta' for e in client.events)
        saved = client.rpc('session.resume', session_id=session)
        assert saved['messages'][-1]['content'] == 'Done. 世界'
        assert len([m for m in saved['messages'] if m['role'] == 'tool']) == 4
        # Reopening keeps completed diffs out of the reply; they load on demand.
        patch = next(m['tool'] for m in saved['messages'] if m.get('tool', {}).get('name') == 'apply_patch')
        assert 'preview' not in patch and patch['has_preview'] and patch['details_omitted']
        full = client.rpc('session.tool', session_id=session, tool_id=patch['id'])
        assert full['preview']['after'] == 'hello substrate'
        try:
            client.rpc('session.tool', session_id=session, tool_id='missing')
            raise AssertionError('unknown tool id was accepted')
        except RuntimeError as error:
            assert 'not found' in str(error)
        usage = client.rpc('usage.get', session_id=session)
        generation = [c for c in usage['calls'] if c['kind'] == 'generation']
        selection = [c for c in usage['calls'] if c['kind'] == 'context_selection']
        assert len(generation) == 4 and len(selection) == 2 and usage['runs'][0]['status'] == 'completed'
        assert len(snap_requests) == 2, 'Reuse selection across reads and unchanged tool turns'
        assert [f['path'] for f in snap_requests[1]['state']['files']] == ['hello.txt'], (
            'Rescore the changed file and keep accepted decisions for unchanged paths'
        )
        assert sum(c['metrics']['usage']['input_tokens'] for c in generation) == 4010
        assert all(c['metrics']['usage']['cached_tokens'] == 0 for c in generation)
        assert all(c['metrics']['duration_ms'] is not None and c['metrics']['first_output_ms'] is not None for c in generation)
        assert all(c['model'] == 'subq-snap-1.2' and c['metrics']['usage']['output_tokens'] == 0 for c in selection)
        assert all(c['metrics']['request_bytes'] > c['context_bytes'] for c in usage['calls'])
        assert all(c['snapshot_id'] and c['run_id'] == usage['runs'][0]['id'] for c in usage['calls'])
        assert 'fixture-key' not in json.dumps(usage)
        current = client.rpc('context.get', session_id=session)['snapshot']
        assert current['revision'] == 3
        assert current['selection']['strategy'] == 'snap'
        assert client.rpc('context.file', session_id=session, snapshot_id=baseline['id'], path='hello.txt')['content'] == 'hello'
        assert client.rpc('context.file', session_id=session, snapshot_id=current['id'], path='hello.txt')['content'] == 'hello substrate'
        # Rejecting an edit must return a rejection to the model, without a write.
        denied = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=denied, task='reject')
        approval = client.wait('tool.approval.required')['tool']
        client.rpc('tool.reject', session_id=denied, tool_id=approval['id'])
        client.wait('agent.completed')
        assert not (repo / 'denied.txt').exists()
        automatic = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=automatic, task='approve_edits', approval_mode='approve_edits')
        approval = client.wait('tool.approval.required', lambda p: p.get('session_id') == automatic)['tool']
        assert approval['name'] == 'run_check'
        assert (repo / 'automatic.txt').read_text() == 'auto applied'
        assert not (repo / 'command-ran.txt').exists()
        client.rpc('tool.reject', session_id=automatic, tool_id=approval['id'])
        blocked = client.wait('agent.failed', lambda p: p.get('session_id') == automatic)
        assert 'Check approval was declined.' in blocked['message']
        assert not (repo / 'command-ran.txt').exists()
        automatic_messages = client.rpc('session.resume', session_id=automatic)['messages']
        patch = next(m['tool'] for m in automatic_messages if m.get('tool', {}).get('name') == 'apply_patch')
        assert patch['status'] == 'completed' and patch['has_preview']
        assert client.rpc('session.tool', session_id=automatic, tool_id=patch['id'])['preview']['after'] == 'auto applied'
        assert not any(m['role'] == 'assistant' for m in automatic_messages)
        # A failing check forces a fix and a later shell edit makes passing evidence stale.
        behavior = client.rpc('session.create', project=str(repo))['id']
        for_behavior = lambda params: params.get('session_id') == behavior
        client.rpc('agent.start', session_id=behavior, task='verify_behavior', approval_mode='approve_edits')
        for name in ['run_check', 'run_check', 'execute_command', 'run_check', 'run_check']:
            approval = client.wait('tool.approval.required', for_behavior)['tool']
            assert approval['name'] == name
            client.rpc('tool.approve', session_id=behavior, tool_id=approval['id'])
        client.wait('agent.completed', for_behavior)
        behavior_messages = client.rpc('session.resume', session_id=behavior)['messages']
        assert [m['content'] for m in behavior_messages if m['role'] == 'assistant'] == ['The boundary case passed.']
        assert [m['tool']['status'] for m in behavior_messages
                if m.get('tool', {}).get('name') == 'run_check'] == ['failed', 'completed', 'completed', 'completed']
        # The card records whether each check counted: the one that rewrote
        # result.txt exited 0 but did not verify the workspace.
        outcomes = [m['tool'].get('verification') for m in behavior_messages
                    if m.get('tool', {}).get('name') == 'run_check']
        assert [o['status'] for o in outcomes] == ['failed', 'passed', 'not_counted', 'passed'], outcomes
        assert outcomes[0]['reason'] == 'The check failed (exit code 1).'
        assert 'Workspace files changed during the check' in outcomes[2]['reason']
        assert any(e.get('method') == 'tool.updated' and e['params']['tool'].get('verification', {}).get('status') == 'not_counted'
                   for e in client.events)
        assert not any('False completion.' in json.dumps(e) for e in client.events)
        # A moved workspace keeps its saved snapshot, history and usage readable.
        movable = directory / 'movable'
        movable.mkdir()
        (movable / 'kept.txt').write_text('kept source')
        moved_session = client.rpc('session.create', project=str(movable))['id']
        saved_snapshot = client.rpc('context.get', session_id=moved_session)['snapshot']
        assert saved_snapshot and client.rpc('context.get', session_id=moved_session)['freshness'] == 'current'
        movable.rename(directory / 'moved-away')
        moved = client.rpc('context.get', session_id=moved_session)
        assert moved['freshness'] == 'unavailable' and moved['stale'] is False, moved
        assert moved['snapshot']['id'] == saved_snapshot['id'] and moved['unavailable_reason']
        assert client.rpc('context.history', session_id=moved_session)[0]['id'] == saved_snapshot['id']
        assert client.rpc('context.file', session_id=moved_session, snapshot_id=saved_snapshot['id'],
                          path='kept.txt')['content'] == 'kept source'
        assert 'calls' in client.rpc('usage.get', session_id=moved_session)
        # Caller-required checks gate completion even when nothing was edited.
        for task, command, outcome in [('readonly_required', 'test -f hello.txt', 'agent.completed'),
                                       ('readonly_required_fail', 'test -f missing-required.txt', 'agent.failed'),
                                       ('readonly_required_omit', 'test -f hello.txt', 'agent.failed')]:
            readonly = client.rpc('session.create', project=str(repo))['id']
            for_readonly = lambda params: params.get('session_id') == readonly
            client.rpc('agent.start', session_id=readonly, task=task, required_checks=[command])
            if task != 'readonly_required_omit':
                approval = client.wait('tool.approval.required', for_readonly)['tool']
                assert approval['name'] == 'run_check'
                assert approval['arguments']['command'] == command
                client.rpc('tool.approve', session_id=readonly, tool_id=approval['id'])
            ended = client.wait_event({'agent.completed', 'agent.failed'}, for_readonly)
            assert ended['method'] == outcome, ended
            if task == 'readonly_required_fail':
                assert 'The check failed (exit code 1).' in ended['params']['message'], ended
            if task == 'readonly_required_omit':
                assert 'required checks passed' in ended['params']['message'], ended
            replies = [m['content'] for m in client.rpc('session.resume', session_id=readonly)['messages']
                       if m['role'] == 'assistant']
            assert replies == (['Read-only answer.'] if outcome == 'agent.completed' else []), replies
        # A shell edit to a tracked file too large for the snapshot still needs
        # verification; without Git, skipped files are stamped by size and mtime.
        # A read-only command in a plain folder with a large file needs no check.
        for label, use_git in [('large_edit_git', True), ('large_edit_plain', False),
                               ('large_read_plain', False)]:
            large_repo = directory / label
            large_repo.mkdir()
            (large_repo / 'big.txt').write_text('line\n' * 30000)
            (large_repo / 'small.txt').write_text('small')
            if use_git:
                git_env = dict(os.environ, GIT_AUTHOR_NAME='Fixture', GIT_AUTHOR_EMAIL='fixture@example.invalid',
                               GIT_COMMITTER_NAME='Fixture', GIT_COMMITTER_EMAIL='fixture@example.invalid')
                for args in (['init', '-q'], ['add', '.'], ['commit', '-qm', 'Initial']):
                    subprocess.run(['git', *args], cwd=large_repo, check=True, env=git_env)
            large = client.rpc('session.create', project=str(large_repo))['id']
            for_large = lambda params: params.get('session_id') == large
            client.rpc('agent.start', session_id=large, task=label)
            names = ['execute_command'] if label == 'large_read_plain' else ['execute_command', 'run_check']
            for name in names:
                approval = client.wait('tool.approval.required', for_large)['tool']
                assert approval['name'] == name, (label, approval['name'])
                client.rpc('tool.approve', session_id=large, tool_id=approval['id'])
            client.wait('agent.completed', for_large)
            large_replies = [m['content'] for m in client.rpc('session.resume', session_id=large)['messages']
                             if m['role'] == 'assistant']
            if label == 'large_read_plain':
                assert large_replies == ['Large read answered.'], (label, large_replies)
                assert large_repo.joinpath('big.txt').read_text() == 'line\n' * 30000
                continue
            assert large_replies == ['Large edit verified.'], (label, large_replies)
            assert (large_repo / 'big.txt').read_text().endswith('tail\n')
        # A window reopened mid-stream gets the text streamed so far and an event
        # sequence that tells it which later events to apply.
        midstream = client.rpc('session.create', project=str(repo))['id']
        for_midstream = lambda params: params.get('session_id') == midstream
        client.rpc('agent.start', session_id=midstream, task='resume_mid_stream', context_selection='local')
        first_delta = client.wait('agent.message.delta', for_midstream)
        reopened = client.rpc('session.resume', session_id=midstream)
        assert reopened['running'] is True
        assert reopened['messages'][-1]['role'] == 'assistant'
        assert reopened['messages'][-1]['content'] == 'Partial '
        assert reopened['event_seq'] >= first_delta['seq']
        resume_release.set()
        later_delta = client.wait('agent.message.delta', for_midstream)
        completed = client.wait('agent.completed', for_midstream)
        assert later_delta['seq'] > reopened['event_seq'] and completed['seq'] > later_delta['seq']
        finished = client.rpc('session.resume', session_id=midstream)
        assert finished['running'] is False and finished['event_seq'] >= completed['seq']
        assert [m['content'] for m in finished['messages'] if m['role'] == 'assistant'] == ['Partial reply.']
        # Same-turn and later-turn edits use approved bytes even outside the snapshot.
        chain_repo = directory / 'chained-edits'
        chain_repo.mkdir()
        (chain_repo / '.gitignore').write_text('chained.txt\n')
        chain_file = chain_repo / 'chained.txt'
        chain_file.write_text('alpha beta\nuntouched')
        chain = client.rpc('session.create', project=str(chain_repo))['id']
        client.rpc('agent.start', session_id=chain, task='chained_edits', context_selection='local')
        for before, after in [('alpha beta', 'ALPHA beta'), ('ALPHA beta', 'ALPHA BETA'),
                              ('ALPHA BETA', 'ALPHA OMEGA')]:
            approval = client.wait('tool.approval.required', lambda p: p['session_id'] == chain)['tool']
            assert (approval['preview']['before'], approval['preview']['after']) == (
                before + '\nuntouched', after + '\nuntouched')
            client.rpc('tool.approve', session_id=chain, tool_id=approval['id'])
        approval = client.wait('tool.approval.required', lambda p: p['session_id'] == chain)['tool']
        assert approval['name'] == 'run_check'
        client.rpc('tool.approve', session_id=chain, tool_id=approval['id'])
        client.wait('agent.completed', lambda p: p['session_id'] == chain)
        assert chain_file.read_text() == 'ALPHA OMEGA\nuntouched'
        if sys.platform == 'darwin':
            isolated_repo = directory / 'isolated'
            isolated_repo.mkdir()
            (isolated_repo / 'fixture.txt').write_text('original')
            (directory / 'external.txt').write_text('outside the test checkout')
            isolated = client.rpc('session.create', project=str(isolated_repo))['id']
            client.rpc('agent.start', session_id=isolated, task='isolated_checks',
                       context_selection='local', check_mode='isolated', approval_mode='approve_edits')
            for expected in ('original', 'fixed', 'fixed'):
                approval = client.wait('tool.approval.required', lambda p: p['session_id'] == isolated)['tool']
                assert approval['name'] == 'run_check'
                assert (isolated_repo / 'fixture.txt').read_text() == expected
                client.rpc('tool.approve', session_id=isolated, tool_id=approval['id'])
            client.wait('agent.completed', lambda p: p['session_id'] == isolated)
            assert not (isolated_repo / 'should-not-exist').exists()
            assert (isolated_repo / 'fixture.txt').read_text() == 'fixed'
        # An external edit that preserves old_text must still invalidate the model's proposal.
        stale = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=stale, task='stale', approval_mode='approve_edits')
        client.wait('agent.message.delta', lambda p: p.get('session_id') == stale)
        (repo / 'hello.txt').write_text('hello substrate\nexternal')
        stale_ready.set()
        client.wait('agent.completed', lambda p: p.get('session_id') == stale)
        assert (repo / 'hello.txt').read_text() == 'hello substrate\nexternal'
        assert not any(e.get('method') == 'tool.approval.required' and e.get('params', {}).get('session_id') == stale for e in client.events)
        assert len(client.rpc('context.history', session_id=stale)) == 3
        # The default budget allows a task to finish beyond the old turn limit.
        extended = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=extended, task='turn_budget', context_selection='local', subq_review=False)
        client.wait('agent.completed', lambda p: p['session_id'] == extended)
        extended_calls = client.rpc('usage.get', session_id=extended)['calls']
        assert len(extended_calls) == 22
        # A batch of large file reads exceeds the stored history budget together.
        large_history = directory / 'large-history'
        large_history.mkdir()
        original_read = 'text line\n' * 19_000
        for index in range(3):
            (large_history / f'large-{index}.txt').write_text(original_read)
        history_session = client.rpc('session.create', project=str(large_history))['id']
        client.rpc('agent.start', session_id=history_session, task='history_budget', context_selection='local')
        client.wait('agent.completed', lambda p: p['session_id'] == history_session)
        history_calls = client.rpc('usage.get', session_id=history_session)['calls']
        bounded = next(call for call in history_calls if 'history_stored_bytes' in call)
        assert bounded['history_stored_bytes'] > 512 * 1024 >= bounded['history_bytes']
        database = directory / 'data' / 'test.db'
        with sqlite3.connect(database) as db:
            persisted = json.loads(db.execute('SELECT input FROM sessions WHERE id=?', (history_session,)).fetchone()[0])
        reads = [json.loads(m['output'])['content'] for m in persisted if m.get('type') == 'function_call_output']
        assert reads == [original_read] * 3
        review = client.rpc('session.create', project=str(large_history))['id']
        client.rpc('agent.start', session_id=review, task='review_once',
                   context_selection='local', approval_mode='approve_edits')
        approval = client.wait('tool.approval.required', lambda p: p['session_id'] == review)['tool']
        assert approval['name'] == 'run_check'
        client.rpc('tool.approve', session_id=review, tool_id=approval['id'])
        client.wait('agent.completed', lambda p: p['session_id'] == review)
        calls = sorted(client.rpc('usage.get', session_id=review)['calls'], key=lambda call: call['started_at'])
        assert [call['metrics']['reasoning_effort'] for call in calls] == ['medium', 'medium', 'max']
        stalled = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=stalled, task='review_stalled', context_selection='local')
        client.wait('agent.completed', lambda p: p['session_id'] == stalled)
        calls = sorted(client.rpc('usage.get', session_id=stalled)['calls'], key=lambda call: call['started_at'])
        assert [call['metrics']['reasoning_effort'] for call in calls] == [
            'medium', 'medium', 'medium', 'max', 'medium']
        assert calls[-2]['status'] == 'failed' and calls[-1]['status'] == 'completed'
        web_session = client.rpc('session.create', project=str(repo))['id']
        client.rpc('config.web_search_credentials', key='test-search-key')
        search_config = client.rpc('config.get')
        assert search_config['has_search_key'] and 'test-search-key' not in json.dumps(search_config)
        client.rpc('config.web_search_credentials', key='')
        client.rpc('agent.start', session_id=web_session, task='web_tools_unavailable', context_selection='local')
        client.wait('agent.completed', lambda p: p['session_id'] == web_session)
        web_messages = client.rpc('session.resume', session_id=web_session)['messages']
        assert web_messages[-1]['content'] == 'Live sources could not be retrieved.'
        assert [(m['tool']['name'], m['tool']['status']) for m in web_messages if 'tool' in m] == [
            ('web_search', 'failed'), ('fetch_url', 'failed'),
        ]
        # Provider failures and interrupted streams are traced without fabricated token counts.
        failed = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=failed, task='provider_error'); client.wait('agent.failed')
        failure = client.rpc('usage.get', session_id=failed)
        assert failure['calls'][0]['status'] == 'failed' and failure['calls'][0]['metrics']['http_status'] == 403
        assert failure['calls'][0]['metrics']['usage'] is None and 'do-not-store' not in json.dumps(failure)
        limited = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=limited, task='length'); client.wait('agent.failed')
        limited_trace = client.rpc('usage.get', session_id=limited)['calls'][0]
        assert limited_trace['status'] == 'failed' and limited_trace['metrics']['finish_reason'] == 'length'
        assert limited_trace['metrics']['usage']['output_tokens'] == 25
        interrupted = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=interrupted, task='cancel_stream')
        client.wait('agent.message.delta', lambda p: p.get('session_id') == interrupted)
        client.rpc('agent.interrupt', session_id=interrupted); client.wait('agent.interrupted')
        trace = client.rpc('usage.get', session_id=interrupted)['calls'][0]
        assert trace['status'] == 'interrupted' and trace['metrics']['usage'] is None
        assert trace['metrics']['first_output_ms'] is not None
        # Context inspection reports stale files without changing the captured revision.
        old = client.rpc('context.get', session_id=session)
        assert old['stale'] and 'hello.txt' in old['changed_paths']
        assert old['snapshot']['id'] == current['id']
        # Cancel a running process group, not just the model request.
        cancel = client.rpc('session.create', project=str(repo))['id']
        client.rpc('agent.start', session_id=cancel, task='cancel')
        approval = client.wait('tool.approval.required')['tool']
        client.rpc('tool.approve', session_id=cancel, tool_id=approval['id'])
        client.wait('tool.started', lambda p: p.get('tool', {}).get('id') == approval['id'])
        output = client.wait('tool.output.delta', lambda p: p.get('tool_id') == approval['id'])['delta']
        while '\n' not in output:
            output += client.wait('tool.output.delta', lambda p: p.get('tool_id') == approval['id'])['delta']
        child_pid = int(output.strip())
        os.kill(child_pid, 0)
        started = time.monotonic()
        client.rpc('agent.interrupt', session_id=cancel)
        client.wait('agent.interrupted')
        assert time.monotonic() - started < 3
        if os.name == 'posix':
            # A just-killed child may briefly be a zombie awaiting the system reaper.
            state = subprocess.run(['ps', '-p', str(child_pid), '-o', 'stat='], capture_output=True, text=True).stdout.strip()
            assert not state or state.startswith('Z'), f'Cancelled child still running: {state}'
        try:
            client.rpc('files.read', session_id=session, path='../data/test.db')
            raise AssertionError('Path traversal was accepted')
        except RuntimeError as e:
            assert 'traversal' in str(e)
        with sqlite3.connect(directory / 'data' / 'test.db') as db:
            blobs = db.execute('SELECT hash, content FROM context_blobs').fetchall()
            assert len(blobs) == len({row[0] for row in blobs})
            assert not any('PRIVATE_TEST_SECRET' in row[1] or 'ignored-source-data' in row[1] for row in blobs)
            input_json = db.execute('SELECT input FROM sessions WHERE id=?', (session,)).fetchone()[0]
            assert 'Repository snapshot ' not in input_json
        # A tight budget must choose task-relevant source even late in path order.
        selective = directory / 'selective'; selective.mkdir()
        (selective / 'a-boilerplate.rs').write_text('unrelated boilerplate\n' * 1100)
        (selective / 'z-billing.rs').write_text('invoice settlement implementation\n' * 700)
        client.rpc('config.update', model='subq-savant-1.4', max_steps=96)
        client.rpc('config.update', model='subq-savant-1.4', context_budget_bytes=32*1024)
        assert client.rpc('config.get')['max_steps'] == 96
        # A settings save that cannot be written changes nothing, live or on disk.
        config_file = directory / 'data' / 'config.json'
        saved_config = config_file.read_bytes()
        config_file.unlink()
        (config_file / 'blocker').mkdir(parents=True)
        try:
            client.rpc('config.update', model='subq-savant-1.4', max_steps=11)
            raise AssertionError('unwritable settings were accepted')
        except RuntimeError as error:
            assert 'Saving settings' in str(error), error
        assert client.rpc('config.get')['max_steps'] == 96
        shutil.rmtree(config_file)
        config_file.write_bytes(saved_config)
        for task, strategy in [('selection_semantic', 'snap'), ('snap_unavailable invoice', 'fallback'), ('snap_uncertain invoice', 'fallback'), ('snap_invalid invoice', 'fallback')]:
            selected = client.rpc('session.create', project=str(selective))['id']
            initial = client.rpc('context.get', session_id=selected)['snapshot']
            assert initial['files'][0]['path'] == 'a-boilerplate.rs'
            before = len(snap_requests)
            client.rpc('agent.start', session_id=selected, task=task, context_selection='snap',
                       context_packing='whole_files')
            client.wait('agent.completed', lambda p: p.get('session_id') == selected)
            result = client.rpc('context.get', session_id=selected)
            assert not result['stale'] and result['snapshot']['selection']['strategy'] == strategy
            assert [f['path'] for f in result['snapshot']['files']] == ['z-billing.rs']
            assert len(snap_requests) == before + 1
            selected_usage = client.rpc('usage.get', session_id=selected)
            assert len(selected_usage['calls']) == 2
            if 'unavailable' in task or 'invalid' in task:
                assert next(c for c in selected_usage['calls'] if c['kind'] == 'context_selection')['status'] == 'failed'
            assert 'do-not-store' not in json.dumps(selected_usage)
            if task == 'selection_semantic':
                before = len(snap_requests)
                old_hash = result['snapshot']['selection']['task_hash']
                client.rpc('agent.start', session_id=selected, task='selection_other', context_selection='snap',
                           context_packing='whole_files')
                client.wait('agent.completed', lambda p: p.get('session_id') == selected)
                changed_task = client.rpc('context.get', session_id=selected)['snapshot']
                assert changed_task['selection']['task_hash'] != old_hash
                assert [f['path'] for f in changed_task['files']] == ['a-boilerplate.rs']
                assert len(snap_requests) == before + 1, 'A new task must invalidate selection'
        interrupted_selection = client.rpc('session.create', project=str(selective))['id']
        before = len(requests)
        client.rpc('agent.start', session_id=interrupted_selection, task='snap_cancel', context_selection='snap')
        assert snap_ready.wait(timeout=5)
        started = time.monotonic()
        client.rpc('agent.interrupt', session_id=interrupted_selection)
        client.wait('agent.interrupted', lambda p: p.get('session_id') == interrupted_selection)
        assert time.monotonic() - started < 1.5 and len(requests) == before
        selection_trace = client.rpc('usage.get', session_id=interrupted_selection)['calls'][0]
        assert selection_trace['kind'] == 'context_selection' and selection_trace['status'] == 'interrupted'
        assert selection_trace['metrics']['usage'] is None
        if os.name == 'posix':
            app_dir = directory / 'npm-app'
            app_dir.mkdir()
            app_session = client.rpc('session.create', project=str(app_dir))['id']
            for_app = lambda params: params.get('session_id') == app_session
            client.rpc('agent.start', session_id=app_session, task='verify_new_npm_app', approval_mode='approve_edits')
            approval = client.wait('tool.approval.required', for_app)['tool']
            assert approval['name'] == 'verify_npm_app'
            client.rpc('tool.approve', session_id=app_session, tool_id=approval['id'])
            client.wait('agent.completed', for_app)
            messages = client.rpc('session.resume', session_id=app_session)['messages']
            assert messages[-1]['content'] == 'App launch verified.'
            assert not any('Prematurely done.' in json.dumps(e) for e in client.events)
        client.close()
        client = Client(directory, url)
        restored = client.rpc('session.resume', session_id=session)
        assert restored['messages'] == saved['messages']
        assert client.rpc('usage.get', session_id=session) == usage
        assert client.rpc('context.file', session_id=session, snapshot_id=baseline['id'], path='hello.txt')['content'] == 'hello'
        config = client.rpc('config.get')
        assert 'key' not in config and config['max_steps'] == 96
        client.close()
    http.shutdown()
    print('PASS: real harness → SubQ fixture → tools → approvals → streaming → cancellation → restore')

if __name__ == '__main__':
    main()
