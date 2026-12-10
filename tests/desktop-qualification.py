"""Use the real GTK/WebKit desktop and managed daemon in an isolated X11 session."""
import json, os, pathlib, socket, subprocess, tempfile, urllib.request
repo=pathlib.Path(__file__).resolve().parents[1]
with tempfile.TemporaryDirectory(prefix="flux-desktop-") as d:
    root=pathlib.Path(d)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0));port=sock.getsockname()[1]
    for name in ("data","downloads","config"): (root/name).mkdir()
    env={**os.environ,"XDG_CONFIG_HOME":str(root/"config"),"WEBKIT_DISABLE_COMPOSITING_MODE":"1"}
    desktop=repo/"apps/desktop/src-tauri/target/debug/coreor-flux-desktop"
    daemon=repo/"target/debug/fluxd"
    result=subprocess.run([str(desktop),"--port",str(port),"--daemon",str(daemon),"--data",str(root/"data"),"--downloads",str(root/"downloads"),"--web",str(repo/"apps/web/dist"),"--qualify-desktop"],env=env,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True,timeout=55)
    # The first-setup console contains an ephemeral secret; do not print it into CI logs.
    import re
    print(re.sub(r"(?i)(Local setup code \(one time\): )[a-f0-9]{64}",r"\1[redacted]",result.stdout))
    assert result.returncode==0, result.returncode
    assert "PASS desktop:" in result.stdout
    with socket.socket() as sock:
        sock.settimeout(1)
        assert sock.connect_ex(("127.0.0.1",port))!=0,"managed daemon still listening"
    assert not list((root/"config").glob("autostart/*.desktop")),"autostart registration left behind"
    print("PASS managed daemon stopped and autostart cleaned")
