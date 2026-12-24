# SPDX-License-Identifier: FSL-1.1-ALv2
"""A stand-in for the engine's management API, for tests/cutover.sh only (not a model of the engine).

Real: nothing of the engine. It answers the five calls engine-cutover makes (GET /v1/status,
GET /v1/workloads, GET /v1/workloads/{id}, GET /v1/workloads/{id}/releases, PATCH /v1/workloads/{id}),
checks the bearer token, refuses a host that another workload holds (409) like the real API, and
plays the controller and the edge in one move: a few seconds after a PATCH it loads a Caddy
configuration through Caddy's admin API with one route per workload that has replicas > 0 and a host.

    python3 cutover-fake-api.py <port> <token> <caddy admin url> <upstream dial> <control dir>

Control files in <control dir>: `unhealthy` makes /v1/status answer 503; `app-broken` makes the
routes point at an address nobody listens on; `delay` holds the number of seconds before the edge
serves a workload that a PATCH started (default 2); a PATCH that stops one is followed at once;
`redirect` holds "<host> <target>": the edge answers that host itself with a 308, as for www_redirect.
"""
import json
import os
import sys
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, token, admin, upstream, control = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5]
lock = threading.Lock()


def flag(name):
    return os.path.exists(os.path.join(control, name))


def delay():
    try:
        return float(open(os.path.join(control, "delay")).read())
    except OSError:
        return 2.0


def workload(wid, **extra):
    base = {"id": wid, "image": "", "replicas": 0, "node_id": None, "port": 8000, "hosts": [],
            "spec": {"health": {"path": "/"}}, "source": None, "generation": 1,
            "observed_generation": 1, "current_release": None}
    base.update(extra)
    return base


WORKLOADS = {
    "web": workload("web", image="gate/web:1", current_release=3),
    "trans": workload("trans", image="gate/web:1", current_release=3, spec={"client_ip_mode": "transparent"}),
    "noimg": workload("noimg"),
    "other": workload("other", image="gate/web:1", replicas=1, hosts=["taken.example.com"], current_release=3),
}
RELEASES = {
    "web": [{"id": 3, "kind": "normal", "status": "live", "image": "gate/web:1"}],
    "trans": [{"id": 3, "kind": "normal", "status": "live", "image": "gate/web:1"}],
    "noimg": [{"id": 1, "kind": "normal", "status": "failed", "image": None}],
    "other": [{"id": 3, "kind": "normal", "status": "live", "image": "gate/web:1"}],
}


def load_edge():
    dial = "gate-cutover-dead:8000" if flag("app-broken") else upstream
    try:
        source, target = open(os.path.join(control, "redirect")).read().split()
    except OSError:
        source = target = None
    redirect = {"handler": "static_response", "status_code": 308,
                "headers": {"Location": ["{http.request.scheme}://%s{http.request.uri}" % target]}}
    routes = [
        {"match": [{"host": [h]}], "terminal": True,
         "handle": [redirect if h == source else {"handler": "reverse_proxy", "upstreams": [{"dial": dial}]}]}
        for w in WORKLOADS.values() if w["replicas"] > 0 for h in w["hosts"]
    ]
    doc = {"admin": {"listen": ":2019"}, "apps": {"http": {"servers": {"engine": {
        "listen": [":8088"], "automatic_https": {"disable": True}, "routes": routes}}}}}
    request = urllib.request.Request(admin + "/load", json.dumps(doc).encode(), {"Content-Type": "application/json"})
    urllib.request.urlopen(request, timeout=10).read()


latest = [0]


def edge_later(number, wait):
    time.sleep(wait)
    with lock:
        if number == latest[0]:  # a later PATCH has its own, later load
            load_edge()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def authorized(self):
        if self.headers.get("Authorization") == "Bearer " + token:
            return True
        self.reply(401, {"error": "unauthorized"})
        return False

    def do_GET(self):
        if not self.authorized():
            return
        path = self.path.split("?")[0]
        parts = path.strip("/").split("/")
        if path == "/v1/status":
            healthy = not flag("unhealthy")
            return self.reply(200 if healthy else 503, {"healthy": healthy, "checks": {}})
        if path == "/v1/workloads":
            return self.reply(200, list(WORKLOADS.values()))
        if len(parts) >= 3 and parts[2] in WORKLOADS:
            if len(parts) == 3:
                return self.reply(200, WORKLOADS[parts[2]])
            if parts[3] == "releases":
                return self.reply(200, RELEASES[parts[2]])
        self.reply(404, {"error": "not found"})

    def do_PATCH(self):
        if not self.authorized():
            return
        parts = self.path.strip("/").split("/")
        if len(parts) != 3 or parts[2] not in WORKLOADS:
            return self.reply(404, {"error": "not found"})
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        with lock:
            mine = WORKLOADS[parts[2]]
            for h in body.get("hosts", []):
                if any(h in w["hosts"] for k, w in WORKLOADS.items() if k != parts[2]):
                    return self.reply(409, {"error": "host %s is already used by another workload" % h})
            for key in ("hosts", "replicas", "port"):
                if key in body:
                    mine[key] = body[key]
            mine["generation"] += 1
            latest[0] += 1
            number = latest[0]
            # Starting takes `delay` seconds; taking a route away is immediate.
            wait = delay() if mine["replicas"] > 0 and mine["hosts"] else 0
        threading.Thread(target=edge_later, args=(number, wait), daemon=True).start()
        self.reply(200, mine)


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
