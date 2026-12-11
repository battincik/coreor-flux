"""Linux acceptance: real legacy daemon, offline CLI migration and native daemon recheck."""
import base64, hashlib, json, os, pathlib, pty, re, select, socket, subprocess, tempfile, time, urllib.request
legacy=pathlib.Path(os.environ["FLUX_LEGACY_BINARY"]).resolve()
native=pathlib.Path(os.environ["FLUX_NATIVE_BINARY"]).resolve()
password="migration-fixture-password-123"
with tempfile.TemporaryDirectory(prefix="flux-migration-") as d:
    root=pathlib.Path(d);data=root/"data";downloads=root/"downloads"
    with socket.socket() as s:
        s.bind(("127.0.0.1",0));port=s.getsockname()[1]
    args=["--port",str(port),"--data",str(data),"--downloads",str(downloads),"--disable-dht","--disable-trackers"]
    def req(path,body=None,token=None):
        h={"Authorization":"Bearer "+token} if token else {}
        if body is not None:h["Content-Type"]="application/json"
        q=urllib.request.Request(f"http://127.0.0.1:{port}/api"+path,data=json.dumps(body).encode() if body is not None else None,headers=h)
        with urllib.request.urlopen(q,timeout=10) as r:
            b=r.read();return json.loads(b) if b else None
    def until(predicate,seconds=30):
        deadline=time.monotonic()+seconds
        while time.monotonic()<deadline:
            result=predicate()
            if result:return result
            time.sleep(.1)
        raise AssertionError("expected state not reached")
    def run(binary,log):
        p=subprocess.Popen([str(binary),*args,"--shutdown-on-stdin-eof"],stdin=subprocess.PIPE,stdout=log,stderr=log)
        def ready():
            assert p.poll() is None,"daemon exited"
            try:return req("/status")
            except OSError:return None
        try:return p,until(ready)
        except BaseException:
            p.kill();p.wait();raise
    def stop(p):
        if p.poll() is None:
            p.stdin.close()
            try:assert p.wait(timeout=20)==0
            except subprocess.TimeoutExpired:p.kill();p.wait();raise
    def rows(token):return req("/torrents",token=token)["torrents"]
    def migrated():
        master,slave=pty.openpty()
        try:
            p=subprocess.Popen([str(native),*args,"--migrate-to-native"],stdin=slave,stdout=slave,stderr=slave)
        finally:os.close(slave)
        output=b"";sent=False;deadline=time.monotonic()+30
        try:
            while time.monotonic()<deadline:
                if select.select([master],[],[],.1)[0]:
                    try:output+=os.read(master,4096)
                    except OSError:break
                if not sent and b"Type MIGRATE" in output:
                    os.write(master,b"MIGRATE\n");sent=True
                if p.poll() is not None:break
            assert sent,output.decode(errors="replace")
            assert p.wait(timeout=2)==0,output.decode(errors="replace")
            assert b"Migrated 1 paused transfers" in output,output.decode(errors="replace")
        finally:
            os.close(master)
            if p.poll() is None:p.kill();p.wait()
    payload=b"hello"
    meta=b"d4:infod6:lengthi5e4:name11:fixture.bin12:piece lengthi16384e6:pieces20:"+hashlib.sha1(payload).digest()+b"ee"
    with open(root/"legacy.log","w+") as log:
        p,status=run(legacy,log)
        try:
            assert status["engine"]=="librqbit"
            log.seek(0);code=re.search(r"Local setup code \(one time\): ([a-f0-9]{64})",log.read()).group(1)
            req("/setup",{"code":code,"password":password,"policy":"direct"})
            token=req("/login",{"password":password})["token"]
            added=req("/torrents",{"metainfo":base64.b64encode(meta).decode(),"folder":"existing","paused":True},token)
            tid=added["id"];path=f"/torrents/{tid}"
            old=until(lambda:next((r for r in rows(token) if r["id"]==tid and r["paused"]),None))
            req(path+"/labels",{"category":"migration","tags":["retained"]},token)
            req(path+"/files",{"ids":[0]},token)
            # Existing payload is created after registration, without overwriting a running transfer.
            file=downloads/"existing"/"fixture.bin";file.write_bytes(payload)
        finally:stop(p)
    old_session=(data/"resume"/"session.json").read_bytes()
    migrated()
    assert (data/"resume"/"session.json").read_bytes()==old_session
    assert file.read_bytes()==payload
    with open(root/"native.log","w+") as log:
        p,status=run(native,log)
        try:
            assert status["engine"]=="libtorrent"
            token=req("/login",{"password":password})["token"]
            result=until(lambda:next((r for r in rows(token) if r["id"]==tid and r["paused"]),None))
            assert result["hash"]==old["hash"]
            assert result["labels"]=={"category":"migration","tags":["retained"]}
            detail=req(path,token=token);assert detail["files"][0]["included"]
            req(path+"/native",{"recheck":True},token)
            req(path+"/pause",{"paused":False},token)
            verified=until(lambda:next((r for r in rows(token) if r["id"]==tid and r["stats"]["finished"]),None),60)
            assert verified["stats"]["progress_bytes"]==len(payload)
            assert file.read_bytes()==payload
        finally:stop(p)
    print("PASS real daemon migration: original JSON and payload preserved; IDs, hash, labels, login, file selection and recheck")
