"""A stand-in for a Plex address that sends requests on to another server, for setup-choice.sh.

    python3 redirplex.py PORT OTHER_PORT LOG

PORT answers /identity, and redirects everything else to OTHER_PORT, which writes the X-Plex-Token
of every request it gets to LOG: an installer must never send it one.
"""

import http.server
import sys
import threading

port, other, log = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.server.server_port == other:
            with open(log, "a", encoding="utf-8") as f:
                f.write(f"{self.headers.get('X-Plex-Token')}\n")
        elif self.path != "/identity":
            self.send_response(302)
            self.send_header("Location", f"http://127.0.0.1:{other}{self.path}")
            self.end_headers()
            return
        self.send_response(200)
        self.end_headers()

    def log_message(self, *args):
        pass


threading.Thread(target=http.server.ThreadingHTTPServer(("127.0.0.1", other), Handler).serve_forever, daemon=True).start()
http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
