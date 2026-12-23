#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-ALv2
"""Read access to the collected container logs for engine-api (docs/admin-ui.md, "Çalışma kaydı").

Listens on /run/engine-app-logs.sock, which systemd opens and hands over with the first connection:
one JSON line in, one JSON document out, each connection in a process of its own. Ends after
IDLE_SECS without one. (A unit per connection cost 1.8 s of CPU each: systemd sets the sandbox up
again, over every mount of the Docker host.) The installed collector (app_logs.py) owns the files; this only reads through it.
Log text is never written to stderr (the journal): a failure is a short code.

  {"action": "days", "app": KEY, "before"?: DAY}
  {"action": "tail", "app": KEY, "day"?: DAY, "container"?: NAME, "before"?: DAY, "count"?: 1..1000,
   "until"?: TIME}   (until: the newest lines older than TIME, of its day or the newest day before it)
  {"action": "read", "app": KEY, "day": DAY, "container"?: NAME, "cursor"?: TEXT, "before"?: DAY}
"""
import collections, datetime, gzip, importlib.util, json, os, signal, socket, subprocess, sys

MODULE = os.environ.get('APP_LOG_MODULE', '/usr/local/lib/deployvera/app_logs.py')
EPOCH = '1970-01-01T00:00:00Z'
REQUEST_BYTES = 4096
REQUEST_SECS, WORK_SECS = 5, 60
AT_ONCE, IDLE_SECS = 4, 300
TAIL_LINES, TAIL_BYTES = 1000, 512 * 1024
BLOCK = 64 * 1024
LINE_BYTES = 256 * 1024  # Docker cuts lines at 16 KiB; anything longer than this is skipped
TEXT_CHARS = 16 * 1024


class Refused(Exception):
    pass


def load(path=MODULE):
    spec = importlib.util.spec_from_file_location('app_logs', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def newest_first(stream):
    """Complete lines of a plain file from its end; a line still being written is left out."""
    position = stream.seek(0, os.SEEK_END)
    carry, whole = b'', False  # whole: the newline that ends `carry` was seen
    while position > 0:
        step = min(BLOCK, position)
        position -= step
        stream.seek(position)
        pieces = (stream.read(step) + carry).split(b'\n')
        carry = pieces[0]
        if len(pieces) > 1:
            for piece in reversed(pieces[1:-1] if not whole else pieces[1:]):
                if piece:
                    yield piece
            whole = True
        if len(carry) > LINE_BYTES:
            carry, whole = b'', False
    if carry and whole:
        yield carry


def newest_of_gzip(stream, until):
    """A sealed part cannot be read from its end: streamed once, only the newest lines are held."""
    held, size, dropped = collections.deque(), 0, False
    while True:
        raw = stream.readline(LINE_BYTES)
        if not raw:
            break
        if until and not older(raw, until):
            continue
        held.append(raw)
        size += len(raw)
        while len(held) > TAIL_LINES + 1 or size > TAIL_BYTES + LINE_BYTES:
            size -= len(held.popleft())
            dropped = True
    for raw in reversed(held):
        if raw.endswith(b'\n'):
            yield raw[:-1]
    if dropped:
        yield None


def parsed(container, raw):
    try:
        entry = json.loads(raw)
        return {'container': container, 'time': str(entry['time']), 'stream': entry.get('stream'),
                'text': str(entry['log']).rstrip('\n')[:TEXT_CHARS]}
    except (ValueError, KeyError, TypeError):
        return None


def moment(stamp):
    return stamp[:19], stamp[20:-1].ljust(9, '0')


def when(line):
    return moment(line['time'])


def older(raw, until):
    """Whether a raw line is from before `until`; a broken one is left to `parsed`."""
    line = parsed('', raw)
    return line is None or when(line) < until


def tail(logs, app, day, only, most=TAIL_LINES, until=None):
    """The newest lines of the day over all containers, oldest of them first."""
    kept, cut = [], False  # (line, raw size)
    for container, parts in sorted(logs.parts_of(os.path.join(logs.ROOT, day, app)).items()):
        if only and container != only:
            continue
        count = size = 0
        full = False
        for stamp in reversed(parts):
            with logs.open_part(day, app, container, stamp) as stream:
                lines = newest_of_gzip(stream, until) if isinstance(stream, gzip.GzipFile) else newest_first(stream)
                for raw in lines:
                    if raw is not None and until and not older(raw, until):
                        continue
                    if raw is None or count >= most or size + len(raw) > TAIL_BYTES:
                        full = cut = True
                        break
                    line = parsed(container, raw)
                    if line:
                        kept.append((line, len(raw)))
                        count += 1
                        size += len(raw)
            if full:
                break
        kept.sort(key=lambda item: when(item[0]))
        total, first = 0, len(kept)
        while first > 0 and len(kept) - first < most and total + kept[first - 1][1] <= TAIL_BYTES:
            first -= 1
            total += kept[first][1]
        cut = cut or first > 0
        del kept[:first]
    return [line for line, _ in kept], cut


def answer(logs, body):
    if not isinstance(body, dict):
        raise Refused('bad_request')

    def text(key, pattern, required=False):
        value = body.get(key)
        if value in (None, '') and not required:
            return ''
        if not isinstance(value, str) or not pattern.fullmatch(value):
            raise Refused('bad_request')
        if pattern is logs.DAY:
            datetime.date.fromisoformat(value)
        return value

    action = body.get('action')
    if action not in ('days', 'tail', 'read'):
        raise Refused('bad_request')
    app = text('app', logs.APP, True)
    before = text('before', logs.DAY)
    until = text('until', logs.re.compile(r'\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d{1,9})?Z'))
    count = body.get('count', TAIL_LINES)
    if type(count) is not int or not 1 <= count <= TAIL_LINES:
        raise Refused('bad_request')
    if until:  # `before` leaves the day it names out
        before = (datetime.date.fromisoformat(until[:10]) + datetime.timedelta(days=1)).isoformat()
    out = logs.handle({'action': 'days', 'app': app, 'since': EPOCH, 'before': before})
    if action == 'days':
        return out
    day = text('day', logs.DAY, action == 'read')
    only = text('container', logs.NAME)
    if action == 'tail':
        for candidate in [day] if day else [entry['day'] for entry in out['days']]:
            lines, cut = tail(logs, app, candidate, only, count, until and moment(until))
            if lines:
                return {**out, 'day': candidate, 'lines': lines, 'cut': cut}
        return {**out, 'day': day or None, 'lines': [], 'cut': False}
    cursor = text('cursor', logs.re.compile(logs.NAME.pattern + r':\d{1,6}:\d{1,12}'))
    if only:
        if cursor and cursor.rsplit(':', 2)[0] != only:
            raise Refused('bad_request')
        cursor = cursor or f'{only}:0:0'
    page = logs.handle({'action': 'read', 'app': app, 'day': day, 'since': EPOCH, 'cursor': cursor})
    lines, following = page['lines'], page['cursor']
    if only:  # read() goes on into the next container; stop where this one ends
        lines = [line for line in lines if line['container'] == only]
        if following and following.rsplit(':', 2)[0] != only:
            following = None
    for line in lines:
        line['text'] = line['text'][:TEXT_CHARS]
    return {**out, 'day': day, 'lines': lines, 'cursor': following}


def read_request():
    data = b''
    while b'\n' not in data:
        if len(data) > REQUEST_BYTES:
            raise Refused('bad_request')
        chunk = os.read(0, REQUEST_BYTES)
        if not chunk:
            break
        data += chunk
    line = data.split(b'\n', 1)[0]
    if len(line) > REQUEST_BYTES:
        raise Refused('bad_request')
    return json.loads(line)


def timed_out(*_):
    raise Refused('timeout')


def main():
    os.umask(0o077)
    signal.signal(signal.SIGALRM, timed_out)
    try:
        signal.alarm(REQUEST_SECS)
        body = read_request()
        signal.alarm(WORK_SECS)
        out = answer(load(), body)
    except Refused as error:
        out = {'error': str(error)}
    except (ValueError, RecursionError):
        out = {'error': 'bad_request'}
    except subprocess.SubprocessError:
        out = {'error': 'remote'}
    except BaseException as error:  # a message may carry paths or log text: the type only
        print(f'engine-app-logs: {type(error).__name__} {getattr(error, "errno", "")}', file=sys.stderr)
        out = {'error': 'internal'}
    signal.alarm(10)  # a client that does not read must not keep the process
    signal.signal(signal.SIGALRM, signal.SIG_DFL)
    sys.stdout.buffer.write(json.dumps(out, ensure_ascii=False).encode('utf-8', 'replace'))
    sys.stdout.buffer.flush()


def serve(listener):
    listener.settimeout(IDLE_SECS)
    children = set()
    while True:
        try:
            connection, _ = listener.accept()
        except TimeoutError:
            break
        while children:  # collect the finished ones; wait for one only when all places are taken
            done, _ = os.waitpid(-1, 0 if len(children) >= AT_ONCE else os.WNOHANG)
            if not done:
                break
            children.discard(done)
        child = os.fork()
        if not child:
            try:
                listener.close()
                os.dup2(connection.fileno(), 0)
                os.dup2(connection.fileno(), 1)
                connection.close()
                main()
            finally:
                os._exit(0)
        connection.close()
        children.add(child)
    for child in children:
        os.waitpid(child, 0)


if __name__ == '__main__':
    if os.environ.get('LISTEN_PID') == str(os.getpid()):
        serve(socket.socket(fileno=3))
    else:
        main()
