"""Run the actual Tauri window, OS autostart backend and managed daemon on a fresh CI user."""
import os, pathlib, socket, subprocess, tempfile, time, re
repo=pathlib.Path(__file__).resolve().parents[1]
with tempfile.TemporaryDirectory(prefix="flux-desktop-") as d:
    root=pathlib.Path(d)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0));port=sock.getsockname()[1]
    for name in ("data","downloads","config"): (root/name).mkdir()
    env={**os.environ,"XDG_CONFIG_HOME":str(root/"config"),"WEBKIT_DISABLE_COMPOSITING_MODE":"1"}
    suffix=".exe" if os.name=="nt" else ""
    desktop=repo/"apps/desktop/src-tauri/target/debug"/("coreor-flux-desktop"+suffix)
    daemon=repo/"target/debug"/("fluxd"+suffix)
    cmd=[str(desktop),"--port",str(port),"--daemon",str(daemon),"--data",str(root/"data"),"--downloads",str(root/"downloads"),"--web",str(repo/"apps/web/dist"),"--qualify-desktop"]
    with open(root/"desktop.log","w+",encoding="utf-8") as log:
        process=subprocess.Popen(cmd,env=env,stdout=log,stderr=subprocess.STDOUT)
        try:
            code=process.wait(timeout=90)
        except subprocess.TimeoutExpired:
            process.kill();process.wait(timeout=10)
            raise AssertionError("actual desktop qualification timed out")
        finally:
            log.seek(0)
            output=log.read()
            print(re.sub(r"(?i)(Local setup code \(one time\): )[a-f0-9]{64}",r"\1[redacted]",output))
    assert code==0, code
    assert "PASS desktop:" in output
    # Poll briefly for the real managed process to close its listening socket.
    for _ in range(50):
        with socket.socket() as sock:
            sock.settimeout(.2)
            if sock.connect_ex(("127.0.0.1",port))!=0:break
        time.sleep(.1)
    else:raise AssertionError("managed daemon still listening")
    if os.name!="nt":
        assert not list((root/"config").glob("autostart/*.desktop")),"autostart registration left behind"
    print("PASS managed daemon stopped and autostart cleaned")
