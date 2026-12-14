"""Run the real daemon in fail-closed mode; no internet traffic is required."""
import json, os, pathlib, re, socket, subprocess, tempfile, time, urllib.request, urllib.error, unittest
class Smoke(unittest.TestCase):
    def test_local_auth_and_vpn_lock(self):
        with tempfile.TemporaryDirectory() as d:
            root=pathlib.Path(d)
            with socket.socket() as sock:
                sock.bind(("127.0.0.1",0)); port=sock.getsockname()[1]
            binary=pathlib.Path(os.environ.get("FLUX_BINARY","target/debug/fluxd"+(".exe" if os.name=="nt" else ""))).resolve()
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
                    except urllib.error.HTTPError as e:
                        with e:return e.code,None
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
                    self.assertEqual(req("/me",token=token)[1]["role"],"admin")
                    status,created=req("/users",{"username":"alice","password":"another-password-123","role":"operator"},token)
                    self.assertEqual(status,200);uid=created["id"]
                    self.assertEqual(req("/users",token=token)[1]["users"][1]["username"],"alice")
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
                    sessions=req("/sessions",token=token)[1]["sessions"]
                    self.assertEqual(len(sessions),1);self.assertTrue(sessions[0]["current"])
                    self.assertEqual(req("/users/"+str(uid)+"/disable",{},token)[0],204)
                    self.assertEqual(req("/sessions/revoke",{"id":sessions[0]["id"]},token)[0],204)
                    self.assertEqual(req("/history",token=token)[0],401)
                finally:
                    p.terminate(); p.wait(timeout=10)
            import sqlite3
            from contextlib import closing
            with closing(sqlite3.connect(root/"data"/"flux.sqlite")) as db:
                stored=db.execute("SELECT value FROM settings WHERE key='speed_limits'").fetchone()
                self.assertEqual(json.loads(stored[0]),{"download_kib":1024,"upload_kib":256})
    def test_direct_queue_catalog_and_restart(self):
        with tempfile.TemporaryDirectory() as d:
            root=pathlib.Path(d)
            with socket.socket() as sock:
                sock.bind(("127.0.0.1",0)); port=sock.getsockname()[1]
            binary=pathlib.Path(os.environ.get("FLUX_BINARY","target/debug/fluxd"+(".exe" if os.name=="nt" else ""))).resolve()
            cmd=[str(binary),"--port",str(port),"--data",str(root/"data"),"--downloads",str(root/"downloads"),"--disable-dht","--disable-trackers"]
            password="test-password-only-123"
            def req(path, body=None, token=None):
                h={}
                if token: h["Authorization"]="Bearer "+token
                if body is not None: h["Content-Type"]="application/json"
                request=urllib.request.Request(f"http://127.0.0.1:{port}/api"+path,data=None if body is None else json.dumps(body).encode(),headers=h)
                try:
                    with urllib.request.urlopen(request,timeout=15) as res:
                        b=res.read();return res.status,json.loads(b) if b else None
                except urllib.error.HTTPError as e:
                    with e:return e.code,None
            def ready(p):
                for _ in range(150):
                    if p.poll() is not None:self.fail("Daemon terminated")
                    try:
                        if req("/status")[0]==200:return
                    except OSError:pass
                    time.sleep(.1)
                self.fail("Daemon not ready")
            def until(token,predicate):
                for _ in range(150):
                    status,result=req("/torrents",token=token)
                    self.assertEqual(status,200)
                    for row in result["torrents"]:
                        if predicate(row):return row
                    time.sleep(.1)
                self.fail("Expected torrent state not reached")
            with open(root/"direct.log","w+") as log:
                p=subprocess.Popen(cmd,stdout=log,stderr=log)
                try:
                    ready(p);log.seek(0);code=re.search(r"Local setup code \(one time\): ([a-f0-9]{64})",log.read()).group(1)
                    self.assertEqual(req("/setup",{"code":code,"password":password,"policy":"direct"})[0],200)
                    status,result=req("/login",{"password":password});self.assertEqual(status,200);token=result["token"]
                    (root/"downloads"/"fixture.bin").write_bytes(b"hello")
                    status,meta=req("/metainfo/create",{"source":"fixture.bin","trackers":[],"piece_length":16384},token);self.assertEqual(status,200)
                    status,added=req("/torrents",{"magnet":None,"metainfo":meta["metainfo"],"folder":"queue-test","paused":True,"limits":{"download_kib":1024,"upload_kib":256}},token);self.assertEqual(status,200)
                    tid=added["id"];path=f"/torrents/{tid}"
                    until(token,lambda t:t["hash"]==meta["hash"] and t["paused"] and t["stats"]["state"]=="paused")
                    self.assertEqual(req(path+"/labels",{"category":"ISO","tags":["linux","linux"]},token)[0],204)
                    self.assertEqual(req(path+"/files",{"ids":[0]},token)[0],204)
                    self.assertEqual(req(path+"/queue",{"priority":8},token)[0],204)
                    until(token,lambda t:t["id"]==tid and not t["paused"] and t["queue"] and t["queue"]["priority"]==8)
                    self.assertEqual(req(path+"/pause",{"paused":True},token)[0],204)
                    until(token,lambda t:t["id"]==tid and t["paused"] and t["queue"] is None)
                    self.assertEqual(req("/settings/speed",{"download_kib":2048,"upload_kib":512},token)[0],200)
                    self.assertEqual(req("/session/stats",token=token)[0],200)
                    for url in ("http://example.org/file.torrent","https://127.0.0.1/file.torrent","https://[::1]/file.torrent"):
                        self.assertEqual(req("/torrents",{"url":url,"folder":"","paused":True},token)[0],400)
                    if req("/status")[1]["engine"]=="libtorrent":
                        status,perf=req("/settings/performance",token=token);self.assertEqual(status,200)
                        self.assertEqual(req("/settings/performance",{**perf,"disk_queue_mib":0},token)[0],400)
                        perf["disk_queue_mib"]=32
                        self.assertEqual(req("/settings/performance",perf,token),(200,perf))
                        for fmt in ("v2","hybrid"):
                            (root/"downloads"/f"{fmt}.bin").write_bytes(("fixture-"+fmt).encode())
                            status,result=req("/metainfo/create",{"source":f"{fmt}.bin","trackers":[],"piece_length":16384,"format":fmt,"private":True},token)
                            self.assertEqual(status,200)
                            self.assertEqual(len(result["hash"]),64 if fmt=="v2" else 40)
                            status,added2=req("/torrents",{"magnet":None,"metainfo":result["metainfo"],"folder":f"native-{fmt}","paused":True},token)
                            self.assertEqual(status,200)
                            ident=added2["id"]
                            until(token,lambda t:t["id"]==ident and t["paused"])
                            self.assertEqual(req(f"/torrents/{ident}/native",{"limits":{"download_kib":512,"upload_kib":128}},token)[0],204)
                            status,detail=req(f"/torrents/{ident}",token=token)
                            self.assertEqual(status,200);self.assertEqual(len(detail["files"]),1)
                            self.assertEqual(req(f"/torrents/{ident}/native",{"priorities":[7]},token)[0],204)
                            self.assertEqual(req(f"/torrents/{ident}/native",{"priorities":[8]},token)[0],400)
                            self.assertEqual(req(f"/torrents/{ident}/forget",{"keep_history":False},token)[0],204)
                    self.assertEqual(req("/files/list",token=token)[0],200)
                    request=urllib.request.Request(f"http://127.0.0.1:{port}/api/files/content?path=fixture.bin",headers={"Authorization":"Bearer "+token,"Range":"bytes=1-3"})
                    with urllib.request.urlopen(request,timeout=10) as response:
                        self.assertEqual(response.status,206);self.assertEqual(response.read(),b"ell");self.assertEqual(response.headers["Content-Range"],"bytes 1-3/5");self.assertIn("filename*=UTF-8''fixture.bin",response.headers["Content-Disposition"])
                    self.assertEqual(req("/files/list?path=../data",token=token)[0],400)
                    status,created=req("/users",{"username":"operator1","password":"operator-password-123","role":"operator"},token);self.assertEqual(status,200);uid=created["id"]
                    status,result=req("/login",{"username":"operator1","password":"operator-password-123"});self.assertEqual(status,200);operator=result["token"]
                    self.assertEqual(req("/torrents",token=operator),(200,{"torrents":[]}))
                    self.assertEqual(req(path,token=operator)[0],404)
                    self.assertEqual(req(path+"/pause",{"paused":False},operator)[0],404)
                    self.assertEqual(req("/users",token=operator)[0],403)
                    self.assertEqual(req("/settings/speed",token=operator)[0],403)
                    self.assertEqual(req("/files/list",token=operator)[1]["entries"],[])
                    self.assertEqual(req("/files/mkdir",{"path":"own"},operator)[0],204)
                    self.assertTrue((root/"downloads"/f"user-{uid}"/"own").is_dir())
                    self.assertEqual(req("/files/mutate",{"action":"rename","path":"own","new_name":"renamed"},operator)[0],204)
                    self.assertEqual(req("/files/mkdir",{"path":"destination"},operator)[0],204)
                    self.assertEqual(req("/files/mutate",{"action":"move","path":"renamed","new_name":"../escape"},operator)[0],400)
                    self.assertEqual(req("/files/mutate",{"action":"move","path":"renamed","new_name":"destination"},operator)[0],400)
                    self.assertEqual(req("/files/mutate",{"action":"move","path":"renamed","new_name":"destination/renamed"},operator)[0],204)
                    self.assertTrue((root/"downloads"/f"user-{uid}"/"destination"/"renamed").is_dir())
                    self.assertEqual(req("/files/mutate",{"action":"delete","path":"destination/renamed"},operator)[0],204)
                    self.assertEqual(req("/files/mutate",{"action":"delete","path":"destination"},operator)[0],204)
                    self.assertEqual(req("/files/mutate",{"action":"delete","path":"../fixture.bin"},operator)[0],400)
                    self.assertEqual(req("/files/mutate",{"action":"delete","path":"queue-test"},token)[0],409)
                    account_root=root/"downloads"/f"user-{uid}"
                    (account_root/"movie.mp4").write_bytes(b"fixture")
                    self.assertEqual(req("/files/mutate",{"action":"copy","path":"movie.mp4","new_name":"copy.mp4"},operator)[0],204)
                    self.assertEqual((account_root/"copy.mp4").read_bytes(),b"fixture")
                    self.assertEqual(req("/files/usage",token=operator),(200,{"path":"","bytes":14,"files":2,"folders":0,"truncated":False}))
                    self.assertEqual(req("/files/usage?path=../",token=operator)[0],400)
                    status,library=req("/media/library",token=operator)
                    self.assertEqual(status,200)
                    self.assertEqual([v["path"] for v in library["items"]],["copy.mp4","movie.mp4"])
                    self.assertTrue(all(v["kind"]=="video" and v["size"]==7 for v in library["items"]))
                    self.assertFalse(library["truncated"])
                    self.assertEqual(req("/media/library?path=../",token=operator)[0],400)
                    self.assertEqual(req("/files/mutate",{"action":"copy","path":"movie.mp4","new_name":"copy.mp4"},operator)[0],400)
                    self.assertEqual(req("/files/mutate",{"action":"copy","path":"movie.mp4","new_name":"../escape.mp4"},operator)[0],400)
                    status,batch=req("/files/batch",{"operations":[{"action":"copy","path":"movie.mp4","new_name":"batch.mp4"},{"action":"copy","path":"movie.mp4","new_name":"copy.mp4"},{"action":"copy","path":"movie.mp4","new_name":"../escape.mp4"}]},operator)
                    self.assertEqual(status,200)
                    self.assertEqual([v["status"] for v in batch["results"]],[204,400,400])
                    self.assertEqual((account_root/"batch.mp4").read_bytes(),b"fixture")
                    self.assertEqual(req("/files/batch",{"operations":[]},operator)[0],400)
                    self.assertEqual(req("/files/mkdir",{"path":"source-dir"},operator)[0],204)
                    (account_root/"source-dir"/"nested").mkdir()
                    (account_root/"source-dir"/"nested"/"test.bin").write_bytes(b"nested fixture")
                    self.assertEqual(req("/files/mutate",{"action":"copy","path":"source-dir","new_name":"target-dir"},operator)[0],204)
                    self.assertEqual((account_root/"target-dir"/"nested"/"test.bin").read_bytes(),b"nested fixture")
                    self.assertEqual(req("/files/mutate",{"action":"copy","path":"source-dir","new_name":"source-dir/inside"},operator)[0],400)
                    self.assertEqual(req("/files/mutate",{"action":"copy","path":"source-dir","new_name":"target-dir"},operator)[0],400)
                    self.assertEqual(req("/files/mutate",{"action":"delete","path":"batch.mp4"},operator)[0],204)
                    self.assertEqual(req("/files/mutate",{"action":"delete","path":"copy.mp4"},operator)[0],204)
                    self.assertEqual(req("/media/position",{"path":"movie.mp4","seconds":12},operator)[0],204)
                    self.assertEqual(req("/media/position?path=movie.mp4",token=operator),(200,{"seconds":12}))
                    self.assertEqual(req("/media/position?path=movie.mp4",token=token),(200,{"seconds":0}))
                    self.assertEqual(req("/media/recent",token=operator)[1]["items"][0]["path"],"movie.mp4")
                    self.assertEqual(req("/media/recent",token=token),(200,{"items":[]}))
                    self.assertEqual(req("/media/position",{"path":"movie.mp4","seconds":0},operator)[0],204)
                    self.assertEqual(req("/media/recent",token=operator),(200,{"items":[]}))
                    status,result=req("/keys",{"label":"monitor","days":1,"remote":False,"password":"operator-password-123"},operator);self.assertEqual(status,200);key=result["key"]
                    self.assertEqual(req("/torrents",token=key),(200,{"torrents":[]}))
                    self.assertEqual(req("/torrents",{"magnet":"magnet:?xt=urn:btih:0000000000000000000000000000000000000000","folder":"","paused":True},key)[0],403)
                    self.assertEqual(req("/keys",token=key)[0],403)
                    kid=req("/keys",token=operator)[1]["keys"][0]["id"]
                    self.assertEqual(req("/keys/"+str(kid)+"/revoke",{},operator)[0],204)
                    self.assertEqual(req("/torrents",token=key)[0],401)
                    self.assertEqual(req("/files/list?path=../",token=operator)[0],400)
                    self.assertEqual(req("/users/"+str(uid)+"/disable",{},token)[0],204)
                    self.assertEqual(req("/me",token=operator)[0],401)
                    self.assertEqual(req("/users/"+str(uid)+"/update",{"role":"viewer","enabled":True,"password":password},token)[0],204)
                    status,result=req("/login",{"username":"operator1","password":"operator-password-123"});self.assertEqual(status,200);self.assertEqual(result["user"]["role"],"viewer")
                    self.assertEqual(req("/files/mkdir",{"path":"blocked"},result["token"])[0],403)
                    self.assertEqual(req("/users/"+str(uid)+"/update",{"role":"operator","enabled":True,"password":password,"new_password":"recovered-password-123","reset_mfa":True},token)[0],204)
                    self.assertEqual(req("/me",token=result["token"])[0],401)
                    # Allow periodic persistence to finish before simulating process restart.
                    time.sleep(2)
                finally:
                    p.terminate();p.wait(timeout=10)
                p=subprocess.Popen(cmd,stdout=log,stderr=log)
                try:
                    ready(p)
                    status,result=req("/login",{"password":password});self.assertEqual(status,200);token=result["token"]
                    row=until(token,lambda t:t["hash"]==meta["hash"] and t["paused"] and t["stats"]["state"]=="paused")
                    self.assertEqual(row["labels"],{"category":"ISO","tags":["linux"]})
                    self.assertEqual(req("/settings/speed",token=token),(200,{"download_kib":2048,"upload_kib":512}))
                    self.assertEqual(req(f"/torrents/{row['id']}/forget",{"keep_history":True},token)[0],204)
                    self.assertEqual(req("/torrents",token=token),(200,{"torrents":[]}))
                    status,result=req("/history",token=token);self.assertEqual(status,200);self.assertEqual(len(result["history"]),1)
                    self.assertEqual(result["history"][0]["hash"],meta["hash"])
                    self.assertEqual(req("/history/settings",token=token),(200,{"enabled":True,"days":0}))
                    self.assertEqual(req("/history?query="+meta["hash"],token=token)[1]["history"][0]["hash"],meta["hash"])
                    self.assertEqual(req("/history?event=completed",token=token),(200,{"history":[]}))
                    self.assertEqual(req("/history/settings",{"enabled":False,"days":0},token),(200,{"enabled":False,"days":0}))
                    self.assertEqual(req("/history/settings",{"enabled":True,"days":3651},token)[0],400)
                    self.assertEqual((root/"downloads"/"fixture.bin").read_bytes(),b"hello")
                    self.assertEqual(req("/history/clear",{},token)[0],204)
                    self.assertEqual(req("/history",token=token),(200,{"history":[]}))
                finally:
                    p.terminate();p.wait(timeout=10)
    def test_mfa_remote_origin_and_websocket(self):
        import base64, hashlib, hmac, struct
        with tempfile.TemporaryDirectory() as d:
            root=pathlib.Path(d)
            with socket.socket() as sock:
                sock.bind(("127.0.0.1",0));port=sock.getsockname()[1]
            binary=pathlib.Path(os.environ.get("FLUX_BINARY","target/debug/fluxd"+(".exe" if os.name=="nt" else ""))).resolve()
            cmd=[str(binary),"--port",str(port),"--data",str(root/"data"),"--downloads",str(root/"downloads"),"--disable-dht","--disable-trackers"]
            password="test-password-only-123"
            origin=f"http://127.0.0.1:{port}"
            def req(path,body=None,token=None,headers=None):
                h=dict(headers or {})
                if token:h["Authorization"]="Bearer "+token
                if body is not None:h["Content-Type"]="application/json"
                request=urllib.request.Request(origin+"/api"+path,data=None if body is None else json.dumps(body).encode(),headers=h)
                try:
                    with urllib.request.urlopen(request,timeout=10) as res:
                        b=res.read();return res.status,json.loads(b) if b else None,res.headers
                except urllib.error.HTTPError as e:
                    with e:
                        try:b=json.loads(e.read())
                        except ValueError:b=None
                        return e.code,b,e.headers
            def ready(p):
                for _ in range(150):
                    if p.poll() is not None:self.fail("Daemon terminated")
                    try:
                        if req("/status")[0]==200:return
                    except OSError:pass
                    time.sleep(.1)
                self.fail("Daemon not ready")
            def websocket(token,ws_origin):
                sock=socket.create_connection(("127.0.0.1",port),timeout=8)
                key=base64.b64encode(os.urandom(16)).decode()
                request=f"GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {ws_origin}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: flux.v1, auth.{token}\r\n\r\n"
                sock.sendall(request.encode())
                stream=sock.makefile("rb")
                status=int(stream.readline().split()[1])
                headers={}
                while True:
                    line=stream.readline()
                    if line in (b"\r\n",b""):break
                    a,b=line.decode().split(":",1);headers[a.lower()]=b.strip()
                return sock,stream,status,headers
            with open(root/"mfa.log","w+") as log:
                p=subprocess.Popen(cmd,stdout=log,stderr=log)
                try:
                    ready(p);log.seek(0);setup=re.search(r"Local setup code \(one time\): ([a-f0-9]{64})",log.read()).group(1)
                    self.assertEqual(req("/setup",{"code":setup,"password":password,"policy":"vpn_required"})[0],200)
                    status,body,headers=req("/login",{"password":password});self.assertEqual(status,200);token=body["token"]
                    self.assertEqual(req("/mfa",token=token)[1],{"enabled":False,"recovery_remaining":0})
                    status,body,_=req("/mfa/start",{"password":password},token);self.assertEqual(status,200)
                    self.assertIn(b"<svg",base64.b64decode(body["qr_svg_base64"]))
                    key=base64.b32decode(body["secret"]);step=int(time.time())//30
                    mac=hmac.new(key,struct.pack(">Q",step),hashlib.sha1).digest();offset=mac[-1]&15
                    code=f"{(int.from_bytes(mac[offset:offset+4],'big')&0x7fffffff)%1000000:06d}"
                    status,body,_=req("/mfa/confirm",{"code":code},token);self.assertEqual(status,200);codes=body["recovery_codes"];self.assertEqual(len(set(codes)),10)
                    self.assertEqual(req("/login",{"password":password})[:2],(401,{"error":"mfa_required"}))
                    self.assertEqual(req("/login",{"password":password,"code":code})[:2],(401,{"error":"mfa_invalid"}))
                    status,body,_=req("/login",{"password":password,"code":codes[0]});self.assertEqual(status,200);new=body["token"]
                    self.assertEqual(req("/mfa",token=new)[1]["recovery_remaining"],9)
                    self.assertEqual(req("/me",headers={"Cookie":"flux_media="+new})[0],401)
                    for auth,where,expected in [(new,"https://evil.example",403),("0"*64,origin,401),(new,origin,101)]:
                        sock,stream,status,headers=websocket(auth,where)
                        try:
                            self.assertEqual(status,expected)
                            if expected==101:
                                self.assertEqual(headers.get("sec-websocket-protocol"),"flux.v1")
                                first,second=stream.read(2);n=second&127
                                if n==126:n=int.from_bytes(stream.read(2),"big")
                                elif n==127:n=int.from_bytes(stream.read(8),"big")
                                self.assertEqual(first&15,1)
                                self.assertEqual(json.loads(stream.read(n))["error"],"network_locked")
                        finally:stream.close();sock.close()
                    self.assertEqual(req("/mfa/disable",{"password":password,"code":codes[1]},new)[0],204)
                    self.assertEqual(req("/me",token=token)[0],401)
                    self.assertEqual(req("/mfa",token=new)[1]["enabled"],False)
                    # The global login limiter allows five requests per minute; exercise password change in the fresh process below.
                    status,events,_=req("/security/events",token=new);self.assertEqual(status,200)
                    self.assertIn("login_success",[e["event"] for e in events["events"]])
                    self.assertIn("mfa_failed",[e["event"] for e in events["events"]])
                finally:p.terminate();p.wait(timeout=10)
                p=subprocess.Popen(cmd+["--remote-origin","https://flux.example.test"],stdout=log,stderr=log)
                try:
                    ready(p);host={"Host":"flux.example.test"};same={**host,"Origin":"https://flux.example.test"}
                    self.assertEqual(req("/login",{"password":password},headers=host)[0],403)
                    self.assertEqual(req("/login",{"password":password},headers={**host,"Origin":"https://evil.example"})[0],403)
                    self.assertEqual(req("/setup",{},headers=same)[0],403)
                    status,body,headers=req("/login",{"password":password},headers=same);self.assertEqual(status,200);self.assertIn("Secure",headers["Set-Cookie"]);new=body["token"]
                    self.assertEqual(req("/me",token=new,headers=host)[0],200)
                    self.assertEqual(req("/logout",{},new,host)[0],403)
                    self.assertEqual(req("/account/password",{"current":password,"new_password":"new-password-test-456"},new,same)[0],204)
                    self.assertIn("password_changed",[e["event"] for e in req("/security/events",token=new,headers=host)[1]["events"]])
                    self.assertEqual(req("/logout",{},new,same)[0],204)
                    status,body,_=req("/login",{"password":"new-password-test-456"},headers=same);self.assertEqual(status,200);new=body["token"]
                    self.assertEqual(req("/me",token=new)[0],401)
                    # A real response must stop after remote access is revoked, not just reject new requests.
                    transfer_size=64*1024*1024
                    with open(root/"downloads"/"revocation.bin","wb") as fixture:fixture.truncate(transfer_size)
                    transfer=socket.socket();transfer.setsockopt(socket.SOL_SOCKET,socket.SO_RCVBUF,16384);transfer.settimeout(10)
                    transfer.connect(("127.0.0.1",port))
                    transfer.sendall((f"GET /api/files/content?path=revocation.bin HTTP/1.1\r\nHost: flux.example.test\r\nAuthorization: Bearer {new}\r\nConnection: close\r\n\r\n").encode())
                    try:
                        with transfer.makefile("rb") as stream:
                            self.assertIn(b"200",stream.readline())
                            while stream.readline() not in (b"\r\n",b""):pass
                            first=stream.read(1024);self.assertEqual(len(first),1024)
                            self.assertEqual(req("/remote/enabled",{"enabled":False},new,same)[0],204)
                            time.sleep(1.2)
                            received=len(first)
                            try:
                                while received<transfer_size:
                                    chunk=stream.read(65536)
                                    if not chunk:break
                                    received+=len(chunk)
                            except ConnectionResetError:pass
                            self.assertLess(received,transfer_size,"revoked transfer delivered complete payload")
                    finally:transfer.close()
                    self.assertEqual(req("/status",headers=host)[0],403)
                    status,body,_=req("/login",{"password":"new-password-test-456"});self.assertEqual(status,200);local=body["token"]
                    self.assertFalse(req("/remote/status",token=local)[1]["enabled"])
                    self.assertEqual(req("/remote/enabled",{"enabled":True},local)[0],204)
                    self.assertEqual(req("/status",headers=host)[0],200)
                    self.assertEqual(req("/me",token=new,headers=host)[0],401)
                    self.assertEqual(req("/remote/tunnel/start",{"provider":"tailscale","password":"new-password-test-456"},local)[0],400)
                    self.assertEqual(req("/remote/tunnel/stop",{},local)[0],204)
                finally:p.terminate();p.wait(timeout=10)
    def test_managed_daemon_stdin_shutdown(self):
        with tempfile.TemporaryDirectory() as d:
            root=pathlib.Path(d)
            with socket.socket() as s:
                s.bind(("127.0.0.1",0));port=s.getsockname()[1]
            binary=pathlib.Path(os.environ.get("FLUX_BINARY","target/debug/fluxd"+(".exe" if os.name=="nt" else ""))).resolve()
            with open(root/"managed.log","w+") as log:
                p=subprocess.Popen([str(binary),"--port",str(port),"--data",str(root/"data"),"--downloads",str(root/"downloads"),"--shutdown-on-stdin-eof"],stdin=subprocess.PIPE,stdout=log,stderr=log)
                try:
                    for _ in range(150):
                        if p.poll() is not None:self.fail("Managed daemon exited early")
                        try:
                            with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/status",timeout=1) as res:
                                if res.status==200:break
                        except OSError:pass
                        time.sleep(.1)
                    else:self.fail("Managed daemon startup timed out")
                    p.stdin.close()
                    self.assertEqual(p.wait(timeout=15),0)
                finally:
                    if p.poll() is None:p.kill();p.wait(timeout=10)
    @unittest.skipUnless(os.environ.get("FLUX_TEST_FFMPEG"),"FFmpeg qualification enabled in Linux CI")
    def test_real_ffmpeg_stream(self):
        ffmpeg=os.environ["FLUX_TEST_FFMPEG"]
        with tempfile.TemporaryDirectory() as d:
            root=pathlib.Path(d)
            with socket.socket() as s:
                s.bind(("127.0.0.1",0));port=s.getsockname()[1]
            binary=pathlib.Path(os.environ.get("FLUX_BINARY","target/debug/fluxd"+(".exe" if os.name=="nt" else ""))).resolve()
            origin=f"http://127.0.0.1:{port}"
            def req(path,body=None,token=None):
                headers={}
                if body is not None:headers["Content-Type"]="application/json"
                if token:headers["Authorization"]="Bearer "+token
                return urllib.request.urlopen(urllib.request.Request(origin+"/api"+path,data=None if body is None else json.dumps(body).encode(),headers=headers),timeout=30)
            with open(root/"ffmpeg.log","w+") as log:
                p=subprocess.Popen([str(binary),"--port",str(port),"--data",str(root/"data"),"--downloads",str(root/"downloads"),"--ffmpeg",ffmpeg],stdout=log,stderr=log)
                try:
                    for _ in range(150):
                        if p.poll() is not None:self.fail("daemon exited")
                        try:
                            with req("/status") as res:
                                self.assertTrue(json.load(res)["transcode_available"]);break
                        except OSError:pass
                        time.sleep(.1)
                    else:self.fail("daemon startup timed out")
                    log.seek(0);setup=re.search(r"Local setup code \(one time\): ([a-f0-9]{64})",log.read()).group(1)
                    with req("/setup",{"code":setup,"password":"ffmpeg-password-123","policy":"vpn_required"}) as res:self.assertEqual(res.status,200)
                    with req("/login",{"password":"ffmpeg-password-123"}) as res:token=json.load(res)["token"]
                    source=root/"downloads"/"fixture.mkv"
                    subprocess.run([ffmpeg,"-hide_banner","-loglevel","error","-f","lavfi","-i","testsrc2=size=160x120:rate=10","-t","1","-c:v","mpeg4","-y",str(source)],check=True,timeout=20)
                    with self.assertRaises(urllib.error.HTTPError) as e:req("/files/content?transcode=true&path=fixture.mkv")
                    self.assertEqual(e.exception.code,401);e.exception.close()
                    with req("/files/content?transcode=true&path=fixture.mkv",token=token) as res:
                        self.assertEqual(res.headers["Content-Type"],"video/mp4");data=res.read()
                    self.assertIn(b"ftyp",data[:64]);self.assertIn(b"moof",data)
                    subprocess.run([ffmpeg,"-hide_banner","-loglevel","error","-i","pipe:0","-f","null","-"],input=data,check=True,timeout=20)
                finally:p.terminate();p.wait(timeout=10)
    def test_managed_daemon_detach_keeps_service_running(self):
        with tempfile.TemporaryDirectory() as d:
            root=pathlib.Path(d)
            with socket.socket() as s:
                s.bind(("127.0.0.1",0));port=s.getsockname()[1]
            binary=pathlib.Path(os.environ.get("FLUX_BINARY","target/debug/fluxd"+(".exe" if os.name=="nt" else ""))).resolve()
            with open(root/"detach.log","w+") as log:
                p=subprocess.Popen([str(binary),"--port",str(port),"--data",str(root/"data"),"--downloads",str(root/"downloads"),"--shutdown-on-stdin-eof"],stdin=subprocess.PIPE,stdout=log,stderr=log)
                try:
                    url=f"http://127.0.0.1:{port}/api/status"
                    for _ in range(150):
                        if p.poll() is not None:self.fail("managed daemon exited early")
                        try:
                            with urllib.request.urlopen(url,timeout=1) as res:
                                if res.status==200:break
                        except OSError:pass
                        time.sleep(.1)
                    else:self.fail("managed daemon startup timed out")
                    p.stdin.write(b"DETACH\n");p.stdin.flush();p.stdin.close()
                    # Verify the pipe is closed but the real service continues responding.
                    for _ in range(5):
                        time.sleep(.2)
                        self.assertIsNone(p.poll())
                        with urllib.request.urlopen(url,timeout=2) as res:
                            self.assertEqual(res.status,200)
                            self.assertEqual(json.load(res)["product"],"coreor-flux")
                finally:
                    if p.poll() is None:p.terminate()
                    try:p.wait(timeout=10)
                    except subprocess.TimeoutExpired:p.kill();p.wait(timeout=10)
if __name__=="__main__": unittest.main()
