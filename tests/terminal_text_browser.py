"""Terminal text, clipboard, workspace picker and port preview checks in an isolated WebTerm and Chrome.

Usage: WEBTERM_BIN=target/release/webterm python3 tests/terminal_text_browser.py [output-dir]
"""
import base64, json, os, re, secrets, shutil, socket, subprocess, sys, tempfile, time, urllib.error, urllib.request
from pathlib import Path
import websocket

BIN = str(Path(os.environ.get("WEBTERM_BIN", "target/release/webterm")).resolve())
OUT = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else None
MOD_SHIFT, MOD_CTRL = 8, 2
passed = []
APP = """
import base64, hashlib, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        print(self.path, self.headers.get('Cookie'), file=sys.stderr, flush=True)
        key = self.headers.get('Sec-WebSocket-Key')
        if key:
            accept = base64.b64encode(hashlib.sha1((key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest()).decode()
            self.connection.sendall(f'HTTP/1.1 101 X\\r\\nUpgrade: websocket\\r\\nConnection: Upgrade\\r\\nSec-WebSocket-Accept: {accept}\\r\\n\\r\\n'.encode() + b'\\x81\\x06socket')
            self.rfile.read(1); self.close_connection = True
            return
        kind = 'text/javascript' if self.path.endswith('.js') else 'text/html'
        body = {'/src/a.js': "import {n} from './b.js'; const d = await (await fetch('/data')).text(); new WebSocket('ws://' + location.host + '/live').onmessage = e => { document.title = n + ' ' + d + ' ' + e.data; };",
                '/src/b.js': "export {n} from '/src/c.js';", '/src/c.js': "export const n = 'nested';", '/data': 'data'}.get(self.path)
        body = (body or f'<h1>APP {self.path}</h1><a href=/about>about</a><script type=module src=/src/a.js></script>').encode()
        self.send_response(200); self.send_header('Content-Type', kind); self.send_header('Content-Length', str(len(body))); self.end_headers(); self.wfile.write(body)
ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), H).serve_forever()
"""
PAGE = """<!doctype html><link rel=stylesheet href=style.css><h1>Live page</h1><script type=module>
import {m} from './mod.js';
const get = u => fetch(u).then(r => r.status, () => 'blocked');
let storage = 'open'; try { localStorage.length } catch { storage = 'blocked' }
parent.postMessage({page: 1, done: 1, module: m, storage, color: getComputedStyle(document.querySelector('h1')).color,
  css: await fetch('style.css').then(r => r.text()), hidden: await get('.env'), outside: await get('../secret.txt'), api: await get('/api/v1/workspaces'),
  allowed: ['camera', 'microphone', 'geolocation'].map(n => document.featurePolicy.allowsFeature(n))}, '*');
</script>"""


def freeport():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def expect(name, ok, detail=None):
    if not ok:
        raise AssertionError(f"{name}: {detail!r}")
    passed.append(name)
    print("ok", name, flush=True)


with tempfile.TemporaryDirectory(prefix="webterm-text-", ignore_cleanup_errors=True) as name:
    root = Path(name)
    for n in ["alpha-api", "beta-web", "gamma-tools"]:
        (root / "ws" / n / f"folder-of-{n}").mkdir(parents=True)
        (root / "ws" / n / f"file-of-{n}.txt").write_text("x")
    port, password, token = freeport(), secrets.token_urlsafe(24), secrets.token_urlsafe(32)
    (root / "token").write_text(token); (root / "token").chmod(0o600)
    # No workspace_roots: the default must allow any folder.
    (root / "config.toml").write_text(
        f'listen="0.0.0.0:{port}"\ndatabase_path="{root}/state.db"\nruntime_socket="{root}/rt.sock"\n'
        f'tmux_socket="{root}/tmux.sock"\nauth_token_file="{root}/token"\nautoboot_enabled=false\n')
    env = {k: v for k, v in os.environ.items() if not k.startswith("WEBTERM_")}
    env.update(WEBTERM_PASSWORD=password, WEBTERM_PROXY_LISTEN=f"127.0.0.1:{freeport()}",
               WEBTERM_FORWARD_PROXY_TOKEN_FILE=str(root / "token"), HOME=str(root))
    base = f"http://127.0.0.1:{port}"
    processes = []

    def spawn(args, log, **kw):
        handle = (root / log).open("wb")
        processes.append(subprocess.Popen(args, stdout=handle, stderr=handle, start_new_session=True, **kw))

    def rpc(cmd, **extra):
        body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "webterm", "arguments": {"cmd": cmd, **extra}}}
        request = urllib.request.Request(base + "/mcp", json.dumps(body).encode(), {
            "Authorization": "Bearer " + token, "Accept": "application/json", "Content-Type": "application/json"})
        value = json.load(urllib.request.urlopen(request, timeout=30))["result"]
        if value.get("isError"):
            raise AssertionError(value)
        return value["structuredContent"]

    try:
        # A private X server, so the user's own clipboard is never touched.
        read_fd, write_fd = os.pipe()
        spawn(["Xvfb", "-displayfd", str(write_fd), "-screen", "0", "640x480x24", "-nolisten", "tcp"], "xvfb.log", pass_fds=[write_fd])
        os.close(write_fd)
        display = os.read(read_fd, 16).decode().strip()
        env["DISPLAY"] = f":{display}"
        for mode in ["runtime", "serve"]:
            spawn([BIN, "--config", str(root / "config.toml"), mode], mode + ".log", env=env)
            time.sleep(.3)
        for _ in range(100):
            try:
                rpc("webterm status"); break
            except Exception:
                time.sleep(.1)
        else:
            raise AssertionError((root / "serve.log").read_text())
        terms = {n: rpc(f"webterm new {root}/ws/{n}")["terminal_id"] for n in ["alpha-api", "beta-web", "gamma-tools"]}
        chrome = shutil.which("google-chrome") or shutil.which("chromium") or shutil.which("chrome")
        profile = root / "chrome"
        spawn([chrome, "--headless=new", "--no-sandbox", "--disable-dev-shm-usage", "--remote-debugging-port=0",
               f"--user-data-dir={profile}", "--no-first-run", "about:blank"], "chrome.log")
        portfile = profile / "DevToolsActivePort"
        for _ in range(200):
            if portfile.exists() and portfile.read_text().strip():
                break
            time.sleep(.05)
        devtools = portfile.read_text().splitlines()[0]
        target = None
        for _ in range(100):
            pages = json.load(urllib.request.urlopen(f"http://127.0.0.1:{devtools}/json/list"))
            target = next((p for p in pages if p["type"] == "page"), None)
            if target:
                break
            time.sleep(.05)
        ws = websocket.create_connection(target["webSocketDebuggerUrl"], timeout=20, suppress_origin=True)
        seq, errors = 0, []

        def command(method, **params):
            global seq
            seq += 1
            ws.send(json.dumps({"id": seq, "method": method, "params": params}))
            while True:
                reply = json.loads(ws.recv())
                if reply.get("method") == "Runtime.exceptionThrown":
                    errors.append(reply["params"]["exceptionDetails"])
                if reply.get("id") == seq:
                    if "error" in reply:
                        raise RuntimeError((method, reply["error"]))
                    return reply["result"]

        def js(expression):
            r = command("Runtime.evaluate", expression=expression, returnByValue=True, awaitPromise=True, userGesture=True)
            if r.get("exceptionDetails"):
                raise RuntimeError(r["exceptionDetails"])
            return r["result"].get("value")

        def wait(name, expression, seconds=10):
            end = time.monotonic() + seconds
            while time.monotonic() < end:
                value = js(expression)
                if value:
                    expect(name, True)
                    return value
                time.sleep(.05)
            shot("failure")
            raise AssertionError((name, js("window.T ? T.text().slice(-1500) : document.body.innerText.slice(0,1500)"), errors))

        def shot(label):
            if OUT:
                OUT.mkdir(parents=True, exist_ok=True)
                (OUT / f"{label}.png").write_bytes(base64.b64decode(command("Page.captureScreenshot", format="png")["data"]))

        def mouse(kind, x, y, **kw):
            command("Input.dispatchMouseEvent", type=kind, x=x, y=y, **kw)

        def click(x, y):
            mouse("mousePressed", x, y, button="left", clickCount=1)
            mouse("mouseReleased", x, y, button="left", clickCount=1)

        def key(k, code, vk, text="", modifiers=0):
            command("Input.dispatchKeyEvent", type="keyDown" if text else "rawKeyDown", key=k, code=code,
                    windowsVirtualKeyCode=vk, text=text, modifiers=modifiers)
            command("Input.dispatchKeyEvent", type="keyUp", key=k, code=code, windowsVirtualKeyCode=vk, modifiers=modifiers)

        def type_line(text):
            for ch in text:
                command("Input.dispatchKeyEvent", type="keyDown", key=ch, text=ch,
                        windowsVirtualKeyCode=ord(ch.upper()) if ch.isalnum() else 0)
                command("Input.dispatchKeyEvent", type="keyUp", key=ch)
            key("Enter", "Enter", 13, "\r")

        def tap(x, y):
            command("Input.dispatchTouchEvent", type="touchStart", touchPoints=[{"x": x, "y": y}])
            command("Input.dispatchTouchEvent", type="touchEnd", touchPoints=[])

        def shell(term, text):
            rpc(f"webterm write {terms[term]} --enter", text=text)

        HELPERS = """window.T={
          surface:()=>document.querySelector('.terminal-surface:not([hidden])'),
          root:()=>T.surface()?.querySelector('.terminal-text'),
          lines:()=>[...(T.root()?.querySelectorAll('.terminal-line')||[])],
          text:()=>T.lines().map(x=>x.textContent).join('\\n'),
          line:t=>T.lines().findLast(x=>x.textContent.startsWith(t)),
          rect:n=>{const r=n.getBoundingClientRect();return{left:r.left,top:r.top,right:r.right,bottom:r.bottom,width:r.width,height:r.height}},
          button:()=>{const b=T.surface().querySelector('.terminal-copy');return b.hidden?null:T.rect(b)},
          sel:()=>T.rect(getSelection().getRangeAt(0)),
          atBottom:()=>{const r=T.root();return r.scrollHeight-r.clientHeight-r.scrollTop<=4}};
          window.copied=null;document.addEventListener('copy',e=>{window.copied=e.clipboardData.getData('text/plain')});true"""

        def login(url):
            command("Page.navigate", url=url)
            wait("login form", "!!document.querySelector('#password') && document.readyState==='complete'")
            js(f"document.querySelector('#password').value={json.dumps(password)};document.querySelector('#login-form').requestSubmit()")
            wait("application opens", "!!document.querySelector('#app-view:not([hidden])') && document.querySelectorAll('.workspace-group').length>0", 20)
            js(HELPERS)

        command("Page.enable"); command("Runtime.enable")
        command("Emulation.setDeviceMetricsOverride", width=1280, height=800, deviceScaleFactor=1, mobile=False)
        login(base + "/")

        # ---- workspace picker ----
        box = js("(()=>{const r=document.querySelector('#workspace-select').getBoundingClientRect();return[r.left+30,r.top+10]})()")
        click(*box)
        names = "[...document.querySelectorAll('.workspace-options:not([hidden]) .workspace-option')].map(x=>x.children[0].textContent)"
        expect("clicking the picker focuses it and lists every workspace",
               js("document.activeElement.id") == "workspace-select" and len(js(names)) == 3, js(names))
        for ch in "gmtl":
            command("Input.dispatchKeyEvent", type="keyDown", key=ch, text=ch)
        expect("fuzzy match is listed first and the others stay below", js(names)[0] == "gamma-tools" and len(js(names)) == 3, js(names))
        shot("picker")
        key("Enter", "Enter", 13)
        wait("picked workspace moves to the top", "document.querySelector('.workspace-group').textContent.includes('gamma-tools') && document.querySelector('.workspace-group').classList.contains('is-active-workspace')")
        wait("its folder content shows below it", "document.querySelector('.workspace-group').textContent.includes('file-of-gamma-tools.txt') && document.querySelector('.workspace-group').textContent.includes('folder-of-gamma-tools')")
        expect("list is scrolled to the top and the picker is closed",
               js("document.querySelector('#workspace-list').scrollTop===0 && document.querySelector('#workspace-options').hidden && document.querySelector('#workspace-select').value==='gamma-tools'"))
        shot("sidebar")

        # ---- typing and rendering ----
        wait("terminal text is drawn", "T.text().trim().length>0")
        wait("terminal has keyboard focus", "document.activeElement.classList.contains('xterm-helper-textarea')")
        type_line("echo typed-$((40+2))")
        wait("typed input reaches the shell", "T.text().includes('\\ntyped-42')")
        shell("gamma-tools", r"printf '\033[31mred\033[0m \033[1;44mboldblue\033[0m \xe4\xbd\xa0\xe5\xa5\xbd|end\n'")
        wait("colours are drawn", "(()=>{const l=T.line('red ');return l&&l.querySelector('span').style.color==='rgb(251, 113, 133)'&&!!l.querySelector('.t-b')})()")
        grid = js("(()=>{const l=T.line('red ');const r=document.createRange();const t=document.createTreeWalker(l,4);let n;while(n=t.nextNode())if(n.data.includes('|end'))break;const i=n.data.indexOf('|');r.setStart(n,i);r.setEnd(n,i+1);const s=T.surface().querySelector('.xterm-screen').getBoundingClientRect();const term=T.surface();return{x:(r.getBoundingClientRect().left-l.getBoundingClientRect().left),w:r.getBoundingClientRect().width}})()")
        expect("wide characters stay on the cell grid", abs(grid["x"] - 17 * grid["w"]) < 1.5, grid)

        # ---- drag selection freezes output, copy button 30px below ----
        shell("gamma-tools", "clear; printf 'select this line please\\nsecond line\\n'; n=0; while [ $n -lt 600 ]; do n=$((n+1)); echo tick-$n; sleep 0.05; done")
        wait("output is streaming", "T.text().includes('tick-3')")
        r = js("(()=>T.rect(T.line('select this')))()")
        mouse("mousePressed", r["left"] + 2, r["top"] + 8, button="left", clickCount=1)
        mouse("mouseMoved", r["left"] + 60, r["top"] + 8, button="left", buttons=1)
        mouse("mouseMoved", r["left"] + 130, r["top"] + 8, button="left", buttons=1)
        mouse("mouseReleased", r["left"] + 130, r["top"] + 8, button="left", clickCount=1)
        time.sleep(.1)
        before = js("({text:T.text(),sel:getSelection().toString(),button:T.button(),rect:T.sel()})")
        shot("selected")
        expect("dragging selects text", before["sel"].startswith("select th"), before["sel"])
        expect("copy button is 30px below the selection", before["button"] and abs(before["button"]["top"] - before["rect"]["bottom"] - 30) < 1.5, before)
        time.sleep(1.2)
        after = js("({text:T.text(),sel:getSelection().toString()})")
        expect("output is frozen while text is selected", after["text"] == before["text"] and after["sel"] == before["sel"])
        # localhost has navigator.clipboard; hide it to use the plain-HTTP path too.
        js("Object.defineProperty(navigator,'clipboard',{value:undefined,configurable:true});window.writes=[];const set=DataTransfer.prototype.setData;DataTransfer.prototype.setData=function(t,v){writes.push(v);return set.call(this,t,v)};true")
        b = before["button"]
        click((b["left"] + b["right"]) / 2, (b["top"] + b["bottom"]) / 2)
        wait("Copy copies the selection without the clipboard API", "writes.length===1 && writes[0]===" + json.dumps(before["sel"]))
        wait("output resumes after copying", "getSelection().isCollapsed && !T.button() && T.text().includes('tick-30')")

        # ---- keyboard while selected ----
        js("getSelection().selectAllChildren(T.line('tick-20'))")
        wait("selection shows the button", "!!T.button()")
        js("T.root().focus({preventScroll:true})")
        js("getSelection().selectAllChildren(T.line('tick-20'))")
        key("c", "KeyC", 67, modifiers=MOD_CTRL)
        wait("Ctrl+C with a selection copies", "writes.at(-1)==='tick-20' && getSelection().isCollapsed")
        key("c", "KeyC", 67, modifiers=MOD_CTRL)
        wait("Ctrl+C without a selection interrupts", "T.text().includes('^C')")

        # ---- scrollback ----
        shell("gamma-tools", "clear; seq -f 'row-%g' 1 500")
        wait("long output follows the end", "T.text().includes('row-500') && T.atBottom()")
        expect("scrollback is part of the page text", js("!!T.line('row-100')"))
        c = js("(()=>T.rect(T.root()))()")
        mouse("mouseWheel", c["left"] + 200, c["top"] + 200, deltaX=0, deltaY=-1500)
        time.sleep(.4)
        top = js("T.root().scrollTop")
        expect("wheel scrolls back", not js("T.atBottom()"), top)
        shell("gamma-tools", "echo while-scrolled")
        wait("new output arrives", "T.text().includes('\\nwhile-scrolled')")
        expect("reading position is kept while output arrives", abs(js("T.root().scrollTop") - top) < 2)
        js("T.surface().querySelector('.xterm-helper-textarea').focus()")
        type_line("echo back")
        wait("typing returns to the end", "T.atBottom() && T.text().includes('\\nback')")
        shell("gamma-tools", "seq -f 'big-%g' 1 12000")
        wait("scrollback limit trims old lines", "T.text().includes('big-12000') && !T.line('row-100') && T.lines().length<=10200", 20)
        shell("gamma-tools", "echo after-trim; seq 1 5")
        wait("output after trimming is correct", "T.text().trimEnd().split('\\n').slice(-7,-1).join(',')==='after-trim,1,2,3,4,5'")
        expect("lines match the terminal in order", js("(()=>{const n=T.text().split('\\n').filter(x=>/^big-\\d+$/.test(x)).map(x=>+x.slice(4));return n.every((v,i)=>!i||v===n[i-1]+1)&&n.at(-1)===12000})()"))

        # ---- soft wrap ----
        shell("gamma-tools", "clear; printf 'W%.0s' $(seq 1 300); echo")
        wait("long line wraps", "T.lines().filter(x=>/^W{20}/.test(x.textContent)).length>1")
        js("(()=>{const l=T.lines().filter(x=>/^W+/.test(x.textContent));const r=document.createRange();r.setStart(l[0],0);r.setEnd(l.at(-1),l.at(-1).childNodes.length);getSelection().removeAllRanges();getSelection().addRange(r)})()")
        wait("copy button for wrapped text", "!!T.button()")
        js("T.surface().querySelector('.terminal-copy-button').click()")
        wait("wrapped line is copied as one line", "writes.at(-1)==='W'.repeat(300)")

        # ---- full-screen app with mouse reporting ----
        (root / "mouse.py").write_text("import os,sys,termios,tty\nold=termios.tcgetattr(0);tty.setraw(0)\n"
            "sys.stdout.write('\\x1b[?1049h\\x1b[?1000h\\x1b[?1006h\\x1b[HMOUSE APP\\r\\n');sys.stdout.flush()\nwhile 1:\n"
            " d=os.read(0,99)\n if d==b'q':break\n sys.stdout.write(repr(d)+'\\r\\n');sys.stdout.flush()\n"
            "sys.stdout.write('\\x1b[?1000l\\x1b[?1006l\\x1b[?1049l');sys.stdout.flush();termios.tcsetattr(0,0,old)\n")
        shell("gamma-tools", f"python3 {root}/mouse.py")
        wait("alternate screen is drawn", "T.text().startsWith('MOUSE APP')")
        click(c["left"] + 100, c["top"] + 100)
        wait("clicks reach the app", "/\\[<0;\\d+;\\d+M/.test(T.text()) && /\\[<0;\\d+;\\d+m/.test(T.text())")
        mouse("mouseWheel", c["left"] + 100, c["top"] + 100, deltaX=0, deltaY=120)
        wait("wheel reaches the app", "/\\[<65;/.test(T.text())")
        type_line("q")
        wait("normal screen returns", "!T.text().includes('MOUSE APP') && T.text().includes('WWWW')")

        # ---- pasting text and images ----
        paste = lambda add: js("(()=>{const d=new DataTransfer();" + add + ";const e=new ClipboardEvent('paste',{clipboardData:d,bubbles:true,cancelable:true});T.surface().querySelector('.xterm-helper-textarea').dispatchEvent(e)})()")
        shell("gamma-tools", "clear; echo display=$DISPLAY")
        wait("new shells get the test display", f"T.text().includes('\\ndisplay=:{display}') || T.text().startsWith('display=:{display}')")
        paste("d.setData('text/plain','echo pasted-$((1+1))')")
        key("Enter", "Enter", 13, "\r")
        wait("text is pasted once", "T.text().includes('\\npasted-2') && T.text().split('echo pasted-').length===2")
        clip = lambda target: subprocess.run(["xclip", "-display", f":{display}", "-selection", "clipboard", "-t", target, "-o"], capture_output=True, timeout=5).stdout
        expect("pasted text is on the server clipboard", clip("UTF8_STRING") == b"echo pasted-$((1+1))", clip("UTF8_STRING"))
        (root / "key.py").write_text("import os,subprocess,tty,termios\nold=termios.tcgetattr(0);tty.setraw(0)\nprint('ready',end='\\r\\n',flush=True)\nk=os.read(0,9)\n"
            "d=subprocess.run(['xclip','-selection','clipboard','-t','image/png','-o'],capture_output=True).stdout\n"
            "termios.tcsetattr(0,0,old)\nprint('got',k,d[1:4],len(d)>50)\n")
        shell("gamma-tools", f"clear; python3 {root}/key.py")
        wait("key reader is ready", "/^ready/m.test(T.text())")
        js("window.shotBlob=new Promise(r=>{const c=document.createElement('canvas');c.width=c.height=64;c.getContext('2d').fillRect(3,3,30,30);c.toBlob(r,'image/jpeg')});shotBlob.then(b=>{window.shotFile=new File([b],'a.jpg',{type:b.type})})")
        paste("d.items.add(shotFile)")
        wait("pasted image is on the server clipboard before the app gets Ctrl+V", "T.text().includes(\"got b'\\\\x16' b'PNG' True\")")

        # ---- folder picker start ----
        js("document.querySelector('#workspace-create').click()")
        wait("adding a workspace starts in ~/project", "[...document.querySelectorAll('dialog[open] *')].some(x=>(x.value||x.textContent||'').includes('" + str(root) + "/project'))")
        command("Page.reload"); time.sleep(.5)

        # ---- phone, over a non-localhost address (no clipboard API) ----
        command("Emulation.setDeviceMetricsOverride", width=412, height=820, deviceScaleFactor=2, mobile=True)
        command("Emulation.setTouchEmulationEnabled", enabled=True)
        host = subprocess.run(["hostname", "-I"], capture_output=True, text=True).stdout.split()[0]
        login(f"http://{host}:{port}/")
        expect("other hosts can sign in; clipboard API is missing there", js("!window.isSecureContext && !navigator.clipboard"))
        js("document.querySelector('#drawer-open').click()"); time.sleep(.4)
        p = js("(()=>{const r=document.querySelector('#workspace-select').getBoundingClientRect();return[r.left+40,r.top+r.height/2]})()")
        tap(*p)
        wait("tapping the picker opens the list", names + ".length===3")
        p = js("(()=>{const r=[...document.querySelectorAll('.workspace-option')].find(x=>x.textContent.includes('beta-web')).getBoundingClientRect();return[r.left+40,r.top+r.height/2]})()")
        shot("mobile-picker")
        tap(*p)
        wait("drawer keeps showing the picked folder", "document.querySelector('.workspace-group').textContent.includes('file-of-beta-web.txt') && document.querySelector('#app-view').classList.contains('drawer-open')")
        time.sleep(.3); shot("mobile-sidebar")
        js("document.querySelector('#drawer-scrim').click()"); time.sleep(.4)
        shell("beta-web", "clear; seq -f 'touch line %g' 1 120")
        wait("terminal shows on the phone", "T.text().includes('touch line 120')")
        c = js("(()=>T.rect(T.root()))()")
        top = js("T.root().scrollTop")
        x, y = c["left"] + 150, c["top"] + 150
        command("Input.dispatchTouchEvent", type="touchStart", touchPoints=[{"x": x, "y": y}])
        for step in range(1, 11):
            command("Input.dispatchTouchEvent", type="touchMove", touchPoints=[{"x": x, "y": y + step * 25}])
            time.sleep(.016)
        command("Input.dispatchTouchEvent", type="touchEnd", touchPoints=[])
        time.sleep(.5)
        swiped = js("({top:T.root().scrollTop,height:T.root().scrollHeight,button:T.button(),box:T.rect(T.root())})")
        expect("swiping scrolls the text natively", swiped["top"] < top - 100 and not swiped["button"], (top, swiped))
        js("T.root().scrollTop=1e9"); time.sleep(.1)
        r = js("T.rect(T.line('touch line 110'))")
        command("Input.dispatchTouchEvent", type="touchStart", touchPoints=[{"x": r["left"] + 15, "y": r["top"] + 8}])
        time.sleep(.9)
        command("Input.dispatchTouchEvent", type="touchEnd", touchPoints=[])
        time.sleep(.2)
        native = js("getSelection().toString()")
        print("native long-press selected:", repr(native))
        if not native:
            js("getSelection().selectAllChildren(T.line('touch line 110'))"); time.sleep(.2)
        s = js("({button:T.button(),rect:T.sel(),w:innerWidth})")
        shot("mobile-selected")
        expect("copy button is 30px below the touch selection", s["button"] and abs(s["button"]["top"] - s["rect"]["bottom"] - 30) < 1.5 and s["button"]["right"] <= s["w"], s)
        shell("beta-web", "echo arrives-later"); time.sleep(.6)
        expect("phone output is frozen too", not js("T.text().includes('\\narrives-later')"))
        js("window.writes=[];const set2=DataTransfer.prototype.setData;DataTransfer.prototype.setData=function(t,v){writes.push(v);return set2.call(this,t,v)};true")
        tap((s["button"]["left"] + s["button"]["right"]) / 2, (s["button"]["top"] + s["button"]["bottom"]) / 2)
        wait("tapping Copy copies", "writes.length===1 && 'touch line 110'.includes(writes[0]) && writes[0].length>3")
        wait("phone output resumes", "T.text().includes('\\narrives-later')")
        # ---- terminal tabs: numbered, in creation order, menu on double-click ----
        tabs = "[...document.querySelectorAll('#terminal-tab-items .terminal-name')].map(n=>n.textContent).join()"
        for _ in range(2):
            count = js("document.querySelectorAll('#terminal-tab-items .terminal-tab').length")
            js("document.querySelector('#terminal-add-tab').click()")
            wait("a terminal tab is added", f"document.querySelectorAll('#terminal-tab-items .terminal-tab').length==={count + 1}")
        names = js(tabs).split(",")
        expect("tabs are numbered in creation order", all(re.fullmatch(r"\d{3}", n) for n in names[-2:]) and names[-2] < names[-1], names)
        def tabmenu(item):
            box = js("(r=>[r.x+r.width/2,r.y+r.height/2])(document.querySelector('#terminal-tab-items').lastElementChild.getBoundingClientRect())")
            for clicks in (1, 2):
                for kind in ("mousePressed", "mouseReleased"):
                    command("Input.dispatchMouseEvent", type=kind, x=box[0], y=box[1], button="left", clickCount=clicks)
            time.sleep(.4)
            labels = js("[...document.querySelectorAll('.tools-menu-item')].map(n=>n.textContent)")
            if item in labels:
                js(f"[...document.querySelectorAll('.tools-menu-item')].find(n=>n.textContent==={json.dumps(item)}).click()")
            return labels
        labels = tabmenu("Move left")
        expect("double-click opens the tab menu", labels == ["Rename…", "Move left", "Close…"], labels)
        moved = names[:-2] + [names[-1], names[-2]]
        wait("Move left moves the tab", f"{tabs}==={json.dumps(','.join(moved))}")
        command("Page.reload")
        wait("the order survives a reload", f"{tabs}==={json.dumps(','.join(moved))}", 20)
        tabmenu("Rename…")
        wait("Rename opens its dialog", "document.querySelector('#action-dialog').open")
        js("document.querySelector('#dialog-name').value='build';document.querySelector('#action-form').requestSubmit()")
        wait("the tab is renamed", f"{tabs}.endsWith(',build')")
        wait("the dialog closed", "!document.querySelector('#action-dialog').open")
        tabmenu("Close…")
        wait("Close asks first", "document.querySelector('#action-dialog').open")
        js("document.querySelector('#action-form').requestSubmit()")
        wait("the tab is closed", f"{tabs}==={json.dumps(','.join(moved[:-1]))}")

        # ---- file viewer: zoom and live HTML pages ----
        files = root / "ws" / "beta-web"
        for name, source in {"small.png": "color=red:s=200x100", "half.png": "color=red:s=1500x700",
                             "huge.png": "color=red:s=4000x2000", "clip.mp4": "testsrc=s=1500x700:d=1"}.items():
            subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", source, *([] if name.endswith("mp4") else ["-frames:v", "1"]),
                            "-pix_fmt", "yuv420p" if name.endswith("mp4") else "rgb24", str(files / name)], check=True)
        (files / "secret.txt").write_text("outside")
        site_dir = files / "site"; site_dir.mkdir()
        (site_dir / ".env").write_text("KEY")
        (site_dir / "style.css").write_text("h1{color:rgb(1, 2, 3)}")
        (site_dir / "mod.js").write_text("export const m='module';")
        (site_dir / "page.html").write_text(PAGE)
        command("Emulation.setDeviceMetricsOverride", width=1280, height=1000, deviceScaleFactor=1, mobile=False)
        def view(path):
            name = path.split("/")[-1]
            js("window.WebTermExplorer.refresh()")
            row = f"[...document.querySelectorAll('#workspace-list button')].find(b=>b.textContent.includes({json.dumps(name)}))"
            if "/" in path:
                folder = path.split("/")[0]
                if not js(f"!!{row}"):
                    wait("folder row", f"!![...document.querySelectorAll('#workspace-list button')].find(b=>b.textContent.includes({json.dumps(folder)}))")
                    js(f"[...document.querySelectorAll('#workspace-list button')].find(b=>b.textContent.includes({json.dumps(folder)})).click()")
            wait(f"{name} is listed", f"!!{row}")
            js(f"{row}.click()")
            wait("quick preview", f"document.querySelector('.file-mini-preview:not([hidden]) .preview-path')?.textContent.endsWith({json.dumps(name)})")
            js("[...document.querySelectorAll('.file-mini-preview button')].find(b=>b.textContent.startsWith('Open in viewer')).click()")
        level = "document.querySelector('.file-viewer .media-zoom-level')?.textContent"
        for name, zoom, width in [("small.png", "100%", 200), ("half.png", "50%", 750), ("huge.png", "20%", 800), ("clip.mp4", "50%", 750)]:
            view(name)
            wait(f"{name} opens at {zoom}", f"document.querySelector('.file-viewer .file-preview-card').dataset.path?.endsWith({json.dumps(name)}) && {level}==={json.dumps(zoom)} && Math.round(document.querySelector('.file-viewer .media-stage > *').getBoundingClientRect().width)==={width}")
        shot("viewer-zoom")
        expect("the quick preview makes room for the viewer", js("document.querySelector('.file-mini-preview').hidden"))
        expect("zoom buttons are at the top right", js("(()=>{const f=document.querySelector('.file-viewer .media-zoom').getBoundingClientRect(),b=document.querySelector('.file-viewer .media-zoom-bar').getBoundingClientRect();return b.top-f.top<20&&f.right-b.right<20})()"))
        js("document.querySelector('.file-viewer [aria-label=\"Zoom in\"]').click()")
        expect("zoom in", js(level) == "75%", js(level))
        for _ in range(2):
            js("document.querySelector('.file-viewer [aria-label=\"Zoom out\"]').click()")
        expect("zoom out", js(level) == "35%", js(level))
        js("window.addEventListener('message',e=>{if(e.data?.page)window.page=e.data});window.page=null")
        view("site/page.html")
        wait("HTML runs scripts, modules, styles and fetches", "window.page?.done")
        page = js("window.page")
        expect("page assets work", page["module"] == "module" and page["color"] == "rgb(1, 2, 3)" and page["css"].startswith("h1"), page)
        expect("pages may ask for camera, microphone and location", page["allowed"] == [True, True, True], page)
        expect("pages cannot reach WebTerm or files outside their folder", page["storage"] == "blocked" and page["api"] == "blocked" and page["hidden"] == "blocked" and page["outside"] == "blocked", page)
        shot("viewer-html")
        frame = "document.querySelector('.file-viewer iframe')"
        js("window.page=null;document.querySelector('#terminal-tab-items .terminal-tab').click()")
        wait("a hidden page is unloaded", f"!{frame}")
        js("document.querySelector('.file-viewer-tab').click()")
        wait("it loads again when shown", f"!!{frame} && window.page?.done")
        js("document.querySelector('#terminal-tab-items .terminal-tab').click()")

        # ---- port previews: / with ?proxyport= is the app, without it WebTerm ----
        app = freeport()
        (root / "app.py").write_text(APP)
        spawn([sys.executable, str(root / "app.py"), str(app)], "app.log")
        time.sleep(.5)
        site = f"http://{host}:{port}"
        def status(path, **headers):
            try:
                return urllib.request.urlopen(urllib.request.Request(site + path, headers=headers), timeout=5).status
            except urllib.error.HTTPError as e:
                return e.code
        expect("previews need a sign-in", status(f"/data?proxyport={app}") == 401)
        page = urllib.request.urlopen(urllib.request.Request(f"{site}/?proxyport={app}", headers={"Accept": "text/html"})).read()
        expect("signed-out visitors get the sign-in page", b"Sign in to WebTerm" in page and b"APP" not in page)
        command("Page.navigate", url=f"{site}/?proxyport={app}&x=1")
        wait("a signed-in browser opens the app at /", "document.querySelector('h1')?.textContent==='APP /?x=1'")
        wait("nested modules, fetch and WebSockets reach the app", "document.title==='nested data socket'")
        js("document.querySelector('a').click()")
        wait("links inside the app stay in the app", f"document.querySelector('h1')?.textContent==='APP /about' && location.search==='?proxyport={app}'")
        js("history.pushState(null,'','/dashboard');location.reload()")
        wait("a single-page app address survives a reload", "document.querySelector('h1')?.textContent==='APP /dashboard'")
        for path in ["/", "/wt"]:
            command("Page.navigate", url=site + path)
            wait(f"{path} without proxyport opens WebTerm", "!!document.querySelector('#app-view:not([hidden])') && document.querySelectorAll('.workspace-group').length>0", 20)
            expect(f"{path} address", js("location.pathname") == path)
        expect("the preview cookie does not open the API", js("fetch('/api/v1/session').then(r=>r.status)") == 401)
        expect("the preview cookie never reaches the app", "webterm" not in (root / "app.log").read_text())
        expect("no page errors", not errors, errors)
        print(json.dumps({"passed": len(passed), "failed": 0}))
    finally:
        for p in reversed(processes):
            if p.poll() is None:
                p.terminate()
            try:
                p.wait(timeout=6)
            except subprocess.TimeoutExpired:
                p.kill(); p.wait()
