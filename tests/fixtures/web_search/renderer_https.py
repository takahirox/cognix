"""Two loopback HTTPS origins for the optional isolated-renderer regression."""
import http.server
import json
import pathlib
import ssl
import sys
import threading
import time
import urllib.parse

directory = pathlib.Path(sys.argv[1])
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(directory / "cert.pem", directory / "key.pem")


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        name = self.server.name
        with (directory / f"{name}.log").open("a") as log:
            print(self.path, self.connection.version(), self.headers["User-Agent"],
                  "proxy-creds" if "Proxy-Authorization" in self.headers else "-", file=log)
        path = urllib.parse.urlsplit(self.path).path
        content_type = "text/html; charset=utf-8"
        status = 200
        location = None
        if path == "/search":
            body = f"""<!doctype html><body><script src="/allowed.js"></script>
            <script src="{denied_url}/direct.js"></script>
            <script src="/redirect.js"></script>
            <script src="/same-redirect.js"></script>"""
        elif path == "/allowed.js":
            content_type = "text/javascript"
            body = """document.body.insertAdjacentHTML('beforeend',
            '<div id="search"><div class="g"><a href="https://docs.example.invalid/guide"><h3>Widget guide</h3></a></div></div>');
            """
        elif path == "/redirect.js":
            status, location, body = 302, f"{denied_url}/redirect-target.js", ""
        elif path == "/same-redirect.js":
            status, location, body = 302, "/same-target.js", ""
        elif path == "/same-target.js":
            content_type = "text/javascript"
            body = "document.body.setAttribute('data-fixture', 'redirected');"
        elif path == "/navigation-redirect":
            status, location, body = 302, f"{denied_url}/redirect-target", ""
        elif path == "/challenge":
            body = '<title>Verifying your request</title><script src="/verification-script"></script>'
        elif path == "/large-dom":
            body = "<body><script>document.body.textContent = 'a'.repeat(4300000)</script>"
        elif path == "/slow":
            time.sleep(3)
            body = '<script src="/after-expiry"></script>'
        elif path == "/restricted":
            body = '<script src="/throttle.js"></script>'
        elif path == "/throttle.js":
            status, body = 429, "Too Many Requests"
        elif path == "/budget":
            body = "".join(f'<script src="/file-{index}.js"></script>' for index in range(32))
        else:
            content_type, body = "text/javascript", ""
        payload = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        if location:
            self.send_header("Location", location)
        try:
            self.end_headers()
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError, ssl.SSLEOFError):
            pass

    def log_message(self, *_args):
        pass


class Server(http.server.ThreadingHTTPServer):
    def get_request(self):
        connection, address = super().get_request()
        with (directory / f"{self.name}.connections").open("a") as log:
            print(address[0], file=log)
        connection.settimeout(2)
        try:
            return context.wrap_socket(connection, server_side=True), address
        except OSError:
            connection.close()
            raise


def start(name):
    server = Server(("127.0.0.1", 0), Handler)
    server.name = name
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"https://127.0.0.1:{server.server_port}"


denied_url = start("denied")
allowed_url = start("allowed")
print(json.dumps({"allowed": allowed_url, "denied": denied_url}), flush=True)
threading.Event().wait()
