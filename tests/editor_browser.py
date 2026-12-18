"""Optional Firefox integration test. Uses only local temporary state and a fake GitHub endpoint."""
import tempfile,subprocess,socket,json,time
from pathlib import Path
with tempfile.TemporaryDirectory() as state:
    root=Path(state)
    (root/'packages/demo').mkdir(parents=True)
    (root/'packages/demo/PKGBUILD').write_text("pkgname=demo")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        host="127.0.0.1:%d"%sock.getsockname()[1]
    url="http://"+host+"/"
    (root/'config').write_text(f'listen="{host}"\nsource="packages"\nbuilder="archive"\n[targets.aarch64]\nbuilder="archive"')
    server=subprocess.Popen([Path('target/debug/kiln').resolve(),'serve','config'],cwd=root)
    try:
        with tempfile.TemporaryDirectory() as tmp:
            with socket.socket() as sock:
                sock.bind(("127.0.0.1",0))
                port=sock.getsockname()[1]
            Path(tmp,"user.js").write_text('user_pref("marionette.port", %d);'%port)
            p=subprocess.Popen(["firefox","--headless","--no-remote","--profile",tmp,"--marionette","about:blank"],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            try:
                for _ in range(180):
                    try:
                        s=socket.create_connection(("127.0.0.1",port),timeout=30)
                        break
                    except ConnectionRefusedError: time.sleep(.1)
                f=s.makefile("rb")
                def recv():
                    n=b""
                    while (c:=f.read(1))!=b":":
                        if not c: raise EOFError
                        n+=c
                    return json.loads(f.read(int(n)))
                assert recv()["applicationType"]=="gecko"
                def call(name,**params):
                    data=json.dumps([0,1,"WebDriver:"+name,params]).encode()
                    s.sendall(str(len(data)).encode()+b":"+data)
                    res=recv()
                    if res[2]: raise RuntimeError(res[2]["error"])
                    return res[3]
                call("NewSession",capabilities={"alwaysMatch":{"acceptInsecureCerts":False}})
                call("Navigate",url=url)
                def js(code,*args):
                    return call("ExecuteScript",script=code,args=args,newSandbox=True)["value"]
                assert js("return document.title").startswith("Kiln")
                key=(root/'state/token').read_text().strip()
                js("document.getElementById('key').value=arguments[0]; document.getElementById('auth').requestSubmit()",key)
                def wait(expr):
                    for _ in range(100):
                        if js("return "+expr):return
                        time.sleep(.05)
                    raise AssertionError(js("return document.getElementById('err').textContent"))
                def page(code):
                    return call("ExecuteScript",script=code,args=[],newSandbox=False,sandbox=None)["value"]
                wait("!document.getElementById('pages').hidden")
                page("document.getElementById('recipes').click()")
                wait("document.getElementById('code').value==='pkgname=demo'")
                page("""const c=document.getElementById('code');c.value+='#测试';c.dispatchEvent(new Event('input'));document.getElementById('compare').click()""")
                assert '测试' in js("return document.getElementById('diff').textContent")
                page("document.getElementById('save').click()")
                wait("!document.getElementById('trial').disabled")
                page("""
                    const real=window.fetch
                    window.fetch=async(url,opt)=>{
                      if(url.startsWith('https://api.github.com/')){
                        if(opt.method==='PUT'){window.put=JSON.parse(opt.body);return new Response('{}',{status:409})}
                        return new Response(JSON.stringify({type:'file',content:btoa('pkgname=demo'),sha:'abc'}))
                      }
                      const res=await real(url,opt)
                      if(url.endsWith('/PKGBUILD'))return new Response(JSON.stringify({...await res.json(),github:'test/demo',revision:'abc',folder:'packages'}))
                      return res
                    }
                    document.getElementById('reload').click()
                """)
                wait("!document.getElementById('commit').hidden")
                page("document.getElementById('commit').click();document.getElementById('pat').value='fake';document.getElementById('send').click()")
                wait("document.getElementById('err').textContent.includes('409')")
                assert page("return window.put.sha==='abc' && window.put.branch==='main' && !document.getElementById('pat').value")
                page("window.confirm=()=>true;document.getElementById('trial').click()")
                wait("document.getElementById('title').textContent.includes('试构建')")
                assert js("return document.getElementById('pub').hidden")
                page("document.querySelector('#architectures button:last-child').click()")
                wait("document.getElementById('meta').textContent.includes('aarch64')")
                assert not js("return document.getElementById('title').textContent.includes('试构建')")
                wait("!document.getElementById('pages').hidden")
                page("document.querySelector('#architectures button:first-child').click()")
                wait("document.getElementById('title').textContent.includes('试构建')")
                wait("!document.getElementById('pages').hidden")
                page("document.getElementById('recipes').click()")
                wait("document.getElementById('code').value.includes('测试')")
                assert js("return document.getElementById('architectures').hidden")
                page("document.getElementById('trialArch').value='aarch64';document.getElementById('trial').click()")
                wait("document.getElementById('meta').textContent.includes('aarch64') && document.getElementById('title').textContent.includes('试构建')")
                page("document.getElementById('nodes').click()")
                wait("document.querySelectorAll('#nodeCards article').length===2")
                page("document.querySelector('#nodeCards article:last-child button:last-child').click()")
                wait("document.getElementById('nodeCards').textContent.includes('恢复接单')")
                page("document.querySelector('#nodeCards article:last-child button:last-child').click()")
                wait("!document.getElementById('nodeCards').textContent.includes('恢复接单')")
                page("document.getElementById('audit').click()")
                wait("document.getElementById('auditName').textContent==='demo'")
                page("document.getElementById('auditOpen').click()")
                wait("!document.getElementById('repo').hidden && document.getElementById('code').value.includes('测试')")
                print("Firefox editor and compatibility panel OK")
            finally:
                p.terminate()
                p.wait(timeout=15)
    finally:
        server.terminate()
        server.wait()
