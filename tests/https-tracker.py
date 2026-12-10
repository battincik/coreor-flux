"""Isolated HTTPS tracker; no public data or network discovery."""
import http.server, ssl, os, sys, struct
port=int(sys.argv[1])
class Tracker(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if not self.path.startswith("/announce?") or "info_hash=" not in self.path:
            self.send_error(404);return
        content=b"d8:intervali60e5:peers6:"+bytes([127,0,0,1])+struct.pack("!H",port)+b"e"
        self.send_response(200);self.send_header("Content-Type","application/x-bittorrent")
        self.send_header("Content-Length",str(len(content)));self.end_headers();self.wfile.write(content)
    def log_message(self,*args):pass
server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Tracker)
context=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(os.environ["FLUX_TEST_TLS_CERT"],os.environ["FLUX_TEST_TLS_KEY"])
server.socket=context.wrap_socket(server.socket,server_side=True)
print(server.server_port,flush=True)
server.serve_forever()
