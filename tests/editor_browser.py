"""Optional Firefox integration test. Uses only local temporary state and a fake GitHub endpoint."""
import os,tempfile,subprocess,socket,json,time
from pathlib import Path
with tempfile.TemporaryDirectory() as state:
    root=Path(state)
    (root/'packages/demo').mkdir(parents=True)
    (root/'packages/demo/PKGBUILD').write_text("pkgname=demo")
    (root/'packages/other').mkdir()
    (root/'packages/other/PKGBUILD').write_text("pkgname=other")
    (root/'history.jsonl').write_text(json.dumps({
        'id':1,'pkgbase':'demo','pkg_version':'0.9-1','result':'successful',
        'ts':'2025-01-01T00:00:00Z','elapsed':12,
    })+'\n')
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        host="127.0.0.1:%d"%sock.getsockname()[1]
    url="http://"+host+"/"
    (root/'config').write_text(f'listen="{host}"\nsource="packages"\nbuilder="archive"\nhistory="history.jsonl"\n[targets.aarch64]\nbuilder="archive"')
    server=subprocess.Popen([Path('target/debug/kiln').resolve(),'serve','config'],cwd=root,env={**os.environ,'TZ':'Asia/Kathmandu'})
    try:
        with tempfile.TemporaryDirectory() as tmp:
            with socket.socket() as sock:
                sock.bind(("127.0.0.1",0))
                port=sock.getsockname()[1]
            Path(tmp,"user.js").write_text('user_pref("marionette.port", %d);'%port)
            p=subprocess.Popen(["firefox","--headless","--no-remote","--profile",tmp,"--marionette","about:blank"],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,env={**os.environ,'TZ':'UTC'})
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
                page("document.getElementById('settingsTab').click()")
                preview="document.getElementById('cfgSchedulePreview').textContent"
                wait(preview+".includes('未启用 Cron')")
                def schedule(expr):
                    js("const input=document.getElementById('cfgSchedule');input.value=arguments[0];input.dispatchEvent(new Event('input'))",expr)
                schedule('0 7 29 2 *')
                wait(preview+".includes('02-29 07:00（服务端时区 UTC+05:45）')")
                page("""
                    window.realScheduleFetch=window.fetch
                    window.fetch=async(url,opts)=>{
                      const res=await window.realScheduleFetch(url,opts)
                      if(!url.endsWith('/settings/validate')||JSON.parse(opts.body).patch?.schedule!=='0 8 29 2 *')return res
                      const data=await res.json()
                      await new Promise(resolve=>window.releaseScheduleResponse=resolve)
                      return {ok:res.ok,json:async()=>{
                        setTimeout(()=>window.staleScheduleRead=true,0)
                        return data
                      }}
                    }
                """)
                schedule('0 8 29 2 *')
                wait("!"+preview+".includes('07:00')")
                wait("typeof window.releaseScheduleResponse==='function'")
                schedule('0 0 31 2 *')
                wait(preview+".includes('never matches')")
                page("window.releaseScheduleResponse()")
                wait("window.staleScheduleRead===true")
                assert js("return "+preview+".includes('never matches')")
                page("window.fetch=window.realScheduleFetch")
                schedule('0 25 * * *')
                wait(preview+".includes('invalid cron expression')")
                schedule('  ')
                assert js("return "+preview+".includes('未启用 Cron')")
                page(r"""document.getElementById('cfgModeRaw').click()
                    const input=document.getElementById('cfgCode');input.value='schedule="0 9 29 2 *"\n'+input.value
                    input.dispatchEvent(new Event('input'));document.getElementById('cfgValidateBtn').click()""")
                raw_preview="document.getElementById('cfgRawSchedulePreview').textContent"
                wait(raw_preview+".includes('02-29 09:00（服务端时区 UTC+05:45）')")
                page("document.getElementById('cfgRawReset').click();document.getElementById('tasks').click()")
                assert js("return "+raw_preview+"===''")
                assert 'schedule' not in (root/'config').read_text()
                page("""const search=document.getElementById('packageSearch');search.value='demo';search.dispatchEvent(new Event('input'))""")
                assert js("return document.querySelectorAll('#list button').length")==1
                page("document.querySelector('#list button').click()")
                wait("document.getElementById('archiveRows').textContent.includes('0.9-1')")
                assert js("return document.getElementById('jobDetail').hidden")
                page("document.getElementById('recipes').click()")
                wait("document.getElementById('code').value==='pkgname=demo'")
                page(r"""const c=document.getElementById('code');c.value+='\npkgver=1.0\npkgrel=1\n#测试';c.dispatchEvent(new Event('input'));document.getElementById('compare').click()""")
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
                wait("document.querySelector('#buildRows tr')?.textContent.includes('1.0-1') && document.getElementById('title').textContent.includes('成功')")
                assert js("return document.getElementById('pub').hidden")
                logfile=root/'state/jobs/1/log'
                logfile.write_text('\x1b[31m旧\x1b[0m版本 <b>literal</b>\n'+('normal output\n'*5200)+'旧版本\n')
                wait("!document.getElementById('logFull').hidden")
                assert js("return !document.getElementById('log').textContent.includes('literal')")
                page("document.getElementById('logFull').click()")
                wait("document.getElementById('log').textContent.includes('<b>literal</b>')")
                assert js("return !document.querySelector('#log b') && document.querySelector('#log span').style.color")
                page("""const input=document.getElementById('logSearch');input.value='旧版本';input.dispatchEvent(new Event('input'))""")
                assert js("return document.getElementById('logCount').textContent")== '1 / 2'
                page("document.getElementById('logNext').click();document.getElementById('logExpand').click()")
                assert js("return document.getElementById('logDialog').open && document.getElementById('logCount').textContent==='2 / 2'")
                page("document.getElementById('logDialog').close()")
                with logfile.open('a') as output:
                    output.write('增量输出\n')
                wait("document.getElementById('log').textContent.includes('增量输出')")
                page("document.getElementById('recipes').click()")
                wait("!document.getElementById('repo').hidden")
                page("""const c=document.getElementById('code');c.value=c.value.replace('1.0','2.0');c.dispatchEvent(new Event('input'));document.getElementById('save').click()""")
                wait("!document.getElementById('trial').disabled")
                page("document.getElementById('trial').click()")
                wait("document.querySelectorAll('#buildRows tr').length===2")
                assert js("return document.querySelector('#buildRows tr:first-child').textContent.includes('2.0-1')")
                page("document.querySelector('#buildRows tr:last-child button').click()")
                wait("!document.getElementById('jobDetail').hidden && document.getElementById('title').textContent.startsWith('#1 ')")
                page("document.querySelector('#architectures button:last-child').click()")
                wait("document.getElementById('meta').textContent.includes('aarch64')")
                assert js("return document.getElementById('jobDetail').hidden")
                wait("!document.getElementById('pages').hidden")
                page("document.querySelector('#architectures button:first-child').click()")
                wait("document.querySelectorAll('#buildRows tr').length===2")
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
                print("Firefox Cron settings preview, package history, build logs, editor and compatibility panel OK")
            finally:
                p.terminate()
                p.wait(timeout=15)
    finally:
        server.terminate()
        server.wait()
