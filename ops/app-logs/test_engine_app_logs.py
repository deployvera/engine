#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-ALv2
"""APP_LOG_MODULE=/path/to/app_logs.py python3 ops/app-logs/test_engine_app_logs.py

The reader against a temporary data directory, through a socket pair as systemd hands it over."""
import gzip, json, os, socket, subprocess, sys, tempfile, unittest

HERE = os.path.dirname(os.path.abspath(__file__))
MODULE = os.environ.get('APP_LOG_MODULE', '/usr/local/lib/deployvera/app_logs.py')
APP = 'aaaaaaaaaaaaaaaaaaaa1111'
OLD, NEW = APP + '-100', APP + '-200'


def line(second, text, stream='stdout'):
    return json.dumps({'log': text + '\n', 'stream': stream,
                       'time': f'2026-12-02T10:{second // 60:02}:{second % 60:02}.5Z'}) + '\n'


class Reader(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.root = os.path.join(self.dir.name, 'data')
        self.put('2026-12-01', OLD, '.jsonl', line(1, 'yesterday'))
        self.put('2026-12-02', OLD, '.20261203T012000000000Z.jsonl.gz',
                 ''.join(line(n, f'old {n}') for n in range(1500)))
        self.put('2026-12-02', OLD, '.20261203T012000000000Z.meta.json', json.dumps({'container': OLD}))
        self.put('2026-12-02', NEW, '.jsonl',
                 ''.join(line(n, f'new {n} ğ', 'stderr') for n in range(1500, 1503)) + '{"log":"half')
        for day, names in (('2026-12-01', [OLD]), ('2026-12-02', [OLD, NEW])):
            for name in names:
                self.put(day, name, '.meta.json', json.dumps({'container': name, 'first': day, 'last': day}))

    def tearDown(self):
        self.dir.cleanup()

    def put(self, day, container, suffix, text):
        directory = os.path.join(self.root, day, APP)
        os.makedirs(directory, exist_ok=True)
        opener = gzip.open if suffix.endswith('.gz') else open
        with opener(os.path.join(directory, container + suffix), 'wt', encoding='utf-8') as stream:
            stream.write(text)

    def ask(self, request):
        here, there = socket.socketpair()
        env = {**os.environ, 'APP_LOG_DIR': self.root, 'APP_LOG_MODULE': MODULE,
               'APP_LOG_CACHE_DIR': os.path.join(self.dir.name, 'cache'), 'APP_LOG_RCLONE': 'false'}
        process = subprocess.Popen([sys.executable, '-I', os.path.join(HERE, 'engine_app_logs.py')],
                                   stdin=there, stdout=there, stderr=subprocess.PIPE, env=env)
        there.close()
        here.sendall(request if isinstance(request, bytes) else json.dumps(request).encode() + b'\n')
        answer = b''.join(iter(lambda: here.recv(65536), b''))
        here.close()
        errors = process.communicate(timeout=30)[1]
        self.assertNotIn(b'old ', errors)
        return json.loads(answer)

    def test_days_and_the_newest_lines(self):
        days = self.ask({'action': 'days', 'app': APP})['days']
        self.assertEqual([d['day'] for d in days], ['2026-12-02', '2026-12-01'])
        out = self.ask({'action': 'tail', 'app': APP})
        self.assertEqual((out['day'], len(out['lines']), out['cut']), ('2026-12-02', 1000, True))
        texts = [entry['text'] for entry in out['lines']]
        self.assertEqual((texts[0], texts[-4], texts[-1]), ('old 503', 'old 1499', 'new 1502 ğ'))
        self.assertEqual(out['lines'][-1]['stream'], 'stderr')
        one = self.ask({'action': 'tail', 'app': APP, 'container': NEW})
        self.assertEqual((len(one['lines']), one['cut']), (3, False))
        first = self.ask({'action': 'tail', 'app': APP, 'day': '2026-12-01'})
        self.assertEqual([entry['text'] for entry in first['lines']], ['yesterday'])

    def test_scrolling_back_goes_on_into_the_day_before_without_a_gap(self):
        self.put('2026-12-01', OLD, '.jsonl', line(1, 'yesterday').replace('2026-12-02T', '2026-12-01T'))
        texts, until = [], None
        for _ in range(12):
            ask = {'action': 'tail', 'app': APP, 'count': 200, **({'until': until} if until else {})}
            lines = self.ask(ask)['lines']
            if not lines:
                break
            texts[:0] = [entry['text'] for entry in lines]
            until = lines[0]['time']
        else:
            self.fail('no end')
        self.assertEqual(texts, ['yesterday', *(f'old {n}' for n in range(1500)),
                                 *(f'new {n} ğ' for n in range(1500, 1503))])

    def test_the_byte_cap_and_backwards_reading_across_blocks(self):
        self.put('2026-12-03', NEW, '.jsonl', ''.join(line(n, f'{n:04} ' + 'x' * 2000) for n in range(600)))
        self.put('2026-12-03', NEW, '.meta.json', json.dumps({'container': NEW}))
        out = self.ask({'action': 'tail', 'app': APP, 'day': '2026-12-03'})
        numbers = [int(entry['text'][:4]) for entry in out['lines']]
        self.assertTrue(200 < len(numbers) < 300 and out['cut'])
        self.assertEqual(numbers, list(range(600 - len(numbers), 600)))

    def test_forward_pages_and_the_container_filter(self):
        first = self.ask({'action': 'read', 'app': APP, 'day': '2026-12-02', 'container': OLD})
        self.assertEqual((len(first['lines']), first['lines'][0]['text']), (500, 'old 0'))
        second = self.ask({'action': 'read', 'app': APP, 'day': '2026-12-02', 'container': OLD,
                           'cursor': first['cursor']})
        third = self.ask({'action': 'read', 'app': APP, 'day': '2026-12-02', 'container': OLD,
                          'cursor': second['cursor']})
        self.assertEqual((third['lines'][-1]['text'], third['cursor']), ('old 1499', None))
        only = self.ask({'action': 'read', 'app': APP, 'day': '2026-12-02', 'container': NEW})
        self.assertEqual((len(only['lines']), only['cursor']), (3, None))

    def test_bad_requests_are_a_code(self):
        for request in (b'not json\n', b'[]\n', b'x' * 9000, {'action': 'rm', 'app': APP},
                        {'action': 'tail', 'app': '../../etc'}, {'action': 'tail', 'app': APP, 'day': '..'},
                        {'action': 'read', 'app': APP}, {'action': 'tail', 'app': APP, 'count': 0},
                        {'action': 'tail', 'app': APP, 'count': 5000}, {'action': 'tail', 'app': APP, 'until': '2026-12-02'},
                        {'action': 'tail', 'app': APP, 'container': 'a/b'}):
            self.assertEqual(self.ask(request), {'error': 'bad_request'}, request)

    def test_one_process_serves_connection_after_connection(self):
        path = os.path.join(self.dir.name, 's')
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(path)
            listener.listen()
            start = 'exec 3<&0 0</dev/null; LISTEN_PID=$$ exec "$0" -I "$1"'
            process = subprocess.Popen(['bash', '-c', start, sys.executable, os.path.join(HERE, 'engine_app_logs.py')],
                                       stdin=listener, env={**os.environ, 'APP_LOG_DIR': self.root, 'APP_LOG_MODULE': MODULE})
        silent = socket.socket(socket.AF_UNIX)  # holds a place without asking
        silent.connect(path)
        try:
            for request in [{'action': 'days', 'app': APP}, {'action': 'rm', 'app': APP}] * 4:
                with socket.socket(socket.AF_UNIX) as client:
                    client.settimeout(20)
                    client.connect(path)
                    client.sendall(json.dumps(request).encode() + b'\n')
                    answer = json.loads(b''.join(iter(lambda: client.recv(65536), b'')))
                self.assertEqual('days' in answer, request['action'] == 'days')
            self.assertIsNone(process.poll())
        finally:
            silent.close()
            process.kill()
            process.wait()


if __name__ == '__main__':
    unittest.main()
