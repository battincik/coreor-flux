"""Run the real daemon in fail-closed mode; no internet traffic is required."""
import json, os, pathlib, re, socket, subprocess, tempfile, time, urllib.request, urllib.error, unittest
class Smoke(unittest.TestCase):
    def test_local_auth_and_vpn_lock(self):
        with tempfile.TemporaryDirectory() as d:
            root=pathlib.Path(d)
            with socket.socket() as sock:
                sock.bind(("127.0.0.1",0)); port=sock.getsockname()[1]
            binary=pathlib.Path("target/debug/fluxd"+(".exe" if os.name=="nt" else "")).resolve()
            with open(root/"log","w+") as log:
                p=subprocess.Popen([str(binary),"--port",str(port),"--data",str(root/"data"),"--downloads",str(root/"downloads")],stdout=log,stderr=log)
                def req(path, body=None, token=None, headers=None):
                    h=dict(headers or {})
                    if token: h["Authorization"]="Bearer "+token
                    if body is not None: h["Content-Type"]="application/json"
                    request=urllib.request.Request(f"http://127.0.0.1:{port}/api"+path,data=None if body is None else json.dumps(body).encode(),headers=h)
                    try:
                        with urllib.request.urlopen(request,timeout=10) as res:
                            b=res.read(); return res.status,json.loads(b) if b else None
                    except urllib.error.HTTPError as e: return e.code,None
                try:
                    for _ in range(100):
                        if p.poll() is not None: self.fail("Daemon terminated")
                        try:
                            if req("/status")[0]==200: break
                        except OSError: pass
                        time.sleep(.1)
                    else: self.fail("Daemon not ready")
                    log.seek(0); code=re.search(r"Local setup code \(one time\): ([a-f0-9]{64})",log.read()).group(1)
                    self.assertEqual(req("/torrents")[0],401)
                    self.assertEqual(req("/status",headers={"Host":"evil.example"})[0],403)
                    self.assertEqual(req("/status",headers={"Origin":"https://evil.example"})[0],403)
                    self.assertEqual(req("/status",headers={"X-Forwarded-For":"192.0.2.1"})[0],403)
                    password="test-password-only-123"
                    self.assertEqual(req("/setup",{"code":"wrong","password":password,"policy":"vpn_required"})[0],401)
                    self.assertEqual(req("/setup",{"code":code,"password":password,"policy":"vpn_required"})[0],200)
                    self.assertTrue(req("/status")[1]["initialized"])
                    self.assertEqual(req("/login",{"password":"wrong"})[0],401)
                    status,body=req("/login",{"password":password}); self.assertEqual(status,200); token=body["token"]
                    self.assertEqual(req("/torrents",token=token)[0],503)
                    self.assertEqual(req("/history",token=token),(200,{"history":[]}))
                    self.assertEqual(req("/settings/speed")[0],401)
                    self.assertEqual(req("/settings/speed",token=token),(200,{"download_kib":0,"upload_kib":0}))
                    self.assertEqual(req("/settings/speed",{"download_kib":63,"upload_kib":0},token)[0],400)
                    self.assertEqual(req("/settings/speed",{"download_kib":1024,"upload_kib":256},token),(200,{"download_kib":1024,"upload_kib":256}))
                    self.assertEqual(req("/settings/speed",token=token),(200,{"download_kib":1024,"upload_kib":256}))
                    self.assertEqual(req("/session/stats",token=token)[0],503)
                    self.assertEqual(req("/settings/queue")[0],401)
                    self.assertEqual(req("/settings/queue",token=token),(200,{"max_downloads":3,"max_seeds":5,"seed_minutes":0,"seed_ratio_milli":0}))
                    self.assertEqual(req("/settings/queue",{"max_downloads":10001,"max_seeds":1},token)[0],400)
                    self.assertEqual(req("/settings/queue",{"max_downloads":2,"max_seeds":4},token),(200,{"max_downloads":2,"max_seeds":4,"seed_minutes":0,"seed_ratio_milli":0}))
                    self.assertEqual(req("/settings/schedule")[0],401)
                    status,schedule=req("/settings/schedule",token=token)
                    self.assertEqual(status,200)
                    self.assertFalse(schedule["enabled"])
                    self.assertEqual(req("/settings/schedule",{**schedule,"weekdays":0},token)[0],400)
                    schedule.update(enabled=True,weekdays=31,start_minute=1320,end_minute=360,limits={"download_kib":1024,"upload_kib":256})
                    self.assertEqual(req("/settings/schedule",schedule,token),(200,schedule))
                    self.assertEqual(req("/torrents/1/queue",{"priority":0},token)[0],503)
                    self.assertEqual(req("/torrents/1/peers",token=token)[0],503)
                    (root/"downloads"/"fixture.bin").write_bytes(b"hello")
                    args={"source":"fixture.bin","trackers":[],"piece_length":16384}
                    self.assertEqual(req("/metainfo/create",args)[0],401)
                    self.assertEqual(req("/metainfo/create",{**args,"source":"../data/flux.sqlite"},token)[0],400)
                    self.assertEqual(req("/metainfo/create",{**args,"trackers":["file:///etc/passwd"]},token)[0],400)
                    status,result=req("/metainfo/create",args,token)
                    self.assertEqual(status,200)
                    import base64
                    self.assertIn(bytes.fromhex("aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"),base64.b64decode(result["metainfo"]))
                    self.assertEqual(req("/logout",{},token)[0],204)
                    self.assertEqual(req("/history",token=token)[0],401)
                finally:
                    p.terminate(); p.wait(timeout=10)
            import sqlite3
            from contextlib import closing
            with closing(sqlite3.connect(root/"data"/"flux.sqlite")) as db:
                stored=db.execute("SELECT value FROM settings WHERE key='speed_limits'").fetchone()
                self.assertEqual(json.loads(stored[0]),{"download_kib":1024,"upload_kib":256})
if __name__=="__main__": unittest.main()
