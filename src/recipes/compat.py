"""Executed only inside the disposable build namespace."""
import contextlib, io, json, os, re, runpy, shlex, subprocess, sys, tarfile, types
from pathlib import Path

cfg=json.loads(os.environ["KILN_RECIPE"])
name=cfg["name"]
yaml=cfg["yaml"]
_G=types.SimpleNamespace(newver=os.environ.get("KILN_VERSION"),pkgbase=name)

def run_cmd(args):
    return subprocess.check_output(args,text=True)

def edit_file(path):
    p=Path(path)
    buf=io.StringIO()
    with contextlib.redirect_stdout(buf):
        yield from p.read_text().splitlines()
    p.write_text(buf.getvalue())

def verify_packager(pkg,allowed):
    from html.parser import HTMLParser
    class Cells(HTMLParser):
        def __init__(self):
            super().__init__()
            self.rows={}
            self.key=None
            self.tag=None
        def handle_starttag(self,tag,attrs):
            if tag in ("th","td"):
                self.tag=tag
                self.value=[]
        def handle_data(self,text):
            if self.tag:self.value.append(text)
        def handle_endtag(self,tag):
            if tag!=self.tag:return
            text="".join(self.value).strip()
            if tag=="th": self.key=text
            elif self.key:
                self.rows[self.key]=text
                self.key=None
            self.tag=None
    cache=Path('/aur',pkg+'.html')
    page=cache.read_text() if cache.is_file() else run_cmd(["curl","-fsS","--proto","=https","--max-time","30","--max-filesize","2097152","https://aur.archlinux.org/pkgbase/"+pkg])
    doc=Cells()
    doc.feed(page)
    who=doc.rows.get("Last Packager:")
    if who=="lilac":
        who=doc.rows.get("Maintainer:","").split(" ",1)[0]
    if not who or who not in ([allowed] if isinstance(allowed,str) else allowed):
        raise ValueError("AUR packager mismatch or unavailable")

def aur_pre_build(aur_name=None, *, do_vcs_update=None,maintainers=()):
    old,oldrel=get_pkgver_and_pkgrel()
    pkg=aur_name or next((i.get('aur') for i in yaml.get('update_on',[]) if i.get('source')=='aur'),None) or name
    if not re.fullmatch(r'[a-zA-Z0-9_][a-zA-Z0-9+_.@-]*',pkg):
        raise ValueError('invalid AUR package')
    if maintainers: verify_packager(pkg,maintainers)
    archive=Path('/aur',pkg+'.tar.gz')
    if not archive.exists():
        archive=Path('/tmp/aur.tar.gz')
        subprocess.run(['curl','-fsSL','--proto','=https','--max-time','90','--max-filesize','33554432','-o',str(archive),'https://aur.archlinux.org/cgit/aur.git/snapshot/'+pkg+'.tar.gz'],check=True)
    with tarfile.open(archive) as t:
        found=False
        for item in t:
            if not item.isfile(): continue
            parts=Path(item.name).parts
            if len(parts)!=2 or parts[0]!=pkg or parts[1].startswith('.') or parts[1] in ('lilac.py','lilac.yaml'): continue
            if item.size>33554432: raise ValueError('oversized AUR file')
            Path(parts[1]).write_bytes(t.extractfile(item).read())
            found |= parts[1]=='PKGBUILD'
        if not found: raise ValueError('AUR archive missing PKGBUILD')

    new,newrel=get_pkgver_and_pkgrel()
    if old==new and int(run_cmd(["vercmp",f"1-{oldrel}",f"1-{newrel}"]))>=0:
        update_pkgrel()
    if do_vcs_update or (do_vcs_update is None and pkg.endswith(("-git","-svn","-hg","-bzr"))):
        vcs_update()
        new,newrel=get_pkgver_and_pkgrel()
        if old==new and int(run_cmd(["vercmp",f"1-{next_release(oldrel)}",f"1-{newrel}"]))>0:
            update_pkgrel(next_release(oldrel))

def add_depends(deps):
    with open("PKGBUILD","a") as f: print("\ndepends+=("+shlex.join(deps)+")",file=f)
def add_makedepends(deps):
    with open("PKGBUILD","a") as f: print("\nmakedepends+=("+shlex.join(deps)+")",file=f)
def try_remove_pkgrel_and_epoch(ver):
    return re.sub(r'-[0-9.]+$','',ver.split(':')[-1])
def get_pkgver_and_pkgrel():
    # PKGBUILD may derive pkgver from other variables. This runs in the hook sandbox.
    data=run_cmd(["/usr/bin/bash","-c",'source PKGBUILD >/dev/null && printf "%s\\n%s\\n" "$pkgver" "$pkgrel"'])
    version,release=data.splitlines()[-2:]
    return version, int(release) if release.isdigit() else release

def next_release(rel):
    return int(str(rel).split('.')[0])+1

def update_pkgrel(rel=None):
    if rel is None:
        rel=next_release(get_pkgver_and_pkgrel()[1])
    if not re.fullmatch(r'[0-9]+(?:\.[0-9]+)?',str(rel)):
        raise ValueError("invalid pkgrel")
    for line in edit_file("PKGBUILD"):
        print(f"pkgrel={rel}" if line.startswith("pkgrel=") else line)

def update_pkgver_and_pkgrel(version,updpkgsums=True):
    if not version or not re.fullmatch(r'[a-zA-Z0-9.+_~]+',version): raise ValueError("invalid version")
    old,rel=get_pkgver_and_pkgrel()
    release=next_release(rel) if old==version else 1
    for line in edit_file('PKGBUILD'):
        if line.startswith('pkgver=') and version!=old: line='pkgver='+version
        if line.startswith('pkgrel='): line=f'pkgrel={release}'
        print(line)
    if updpkgsums: run_cmd(["updpkgsums"])

def vcs_update():
    import shutil
    import tempfile
    global did_vcs_update
    did_vcs_update=True
    shutil.rmtree('src',ignore_errors=True)
    try:
        if os.environ.get("KILN_STAGE")=="prepare_update":
            with tempfile.TemporaryDirectory() as sources:
                subprocess.run(["makepkg","-od","--noprepare","-A"],env=dict(os.environ,SRCDEST=sources),check=True)
        else:
            run_cmd(["makepkg","-od","--noprepare","-A"])
    finally:
        shutil.rmtree('src',ignore_errors=True)

def deferred(*args,**kwargs):
    print("Kiln: Git/AUR write deferred, local changes only",flush=True)
aur_post_build=git_pkgbuild_commit=git_commit=git_add_files=update_aur_repo=deferred
lib=types.ModuleType('lilaclib')
lib.__dict__.update(globals())
lib.__all__=['_G','re','get_pkgver_and_pkgrel','update_pkgrel','vcs_update','aur_pre_build','edit_file','run_cmd','add_depends','add_makedepends','try_remove_pkgrel_and_epoch','update_pkgver_and_pkgrel','aur_post_build','git_pkgbuild_commit','git_commit','git_add_files','update_aur_repo']
sys.modules['lilaclib']=lib
scope={k:getattr(lib,k) for k in lib.__all__}
stage=os.environ.get("KILN_STAGE")
use_lilac=stage!="prepare_update" or os.environ.get("KILN_RUN_LILAC")=="1"
module=runpy.run_path('lilac.py',init_globals=scope) if use_lilac and Path('lilac.py').exists() else scope
def hook(stage):
    if stage in module: module[stage]()
    elif stage+'_script' in yaml:
        import textwrap
        exec('def _hook():\n'+textwrap.indent(yaml[stage+'_script'],'    '),module)
        module['_hook']()
    elif stage in yaml: scope[yaml[stage]]()
did_vcs_update=False
if stage=="prepare_update":
    if use_lilac:
        hook("pre_build")
    if not did_vcs_update and re.search(r"^\s*(?:function\s+)?pkgver\s*\(\s*\)",Path("PKGBUILD").read_text(),re.M):
        vcs_update()
    value=run_cmd(["/usr/bin/bash","-c",'source PKGBUILD >/dev/null && printf "%s%s-%s" "${epoch:+$epoch:}" "$pkgver" "$pkgrel"'])
    if not value or not re.fullmatch(r'(?:[0-9]+:)?[a-zA-Z0-9.+_~]+-[0-9]+(?:\.[0-9]+)?',value):
        raise ValueError("invalid prepared package version")
    Path(".kiln-prepared-version").write_text(value.removeprefix("0:"))
elif stage=="build_prepared":
    subprocess.run(["makepkg","--syncdeps","--noconfirm","--holdver","--nosign"],check=True)
    hook("post_build")
elif stage:
    hook(stage)
else:
    hook("pre_build")
    subprocess.run(["makepkg","--syncdeps","--noconfirm","--holdver","--nosign"],check=True)
    hook("post_build")
