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

def aur_pre_build(aur_name=None):
    pkg=aur_name or next((i.get('aur') for i in yaml.get('update_on',[]) if i.get('source')=='aur'),None) or name
    if not re.fullmatch(r'[a-zA-Z0-9_][a-zA-Z0-9+_.@-]*',pkg):
        raise ValueError('invalid AUR package')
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

def add_depends(deps):
    with open("PKGBUILD","a") as f: print("\ndepends+=("+shlex.join(deps)+")",file=f)
def add_makedepends(deps):
    with open("PKGBUILD","a") as f: print("\nmakedepends+=("+shlex.join(deps)+")",file=f)
def try_remove_pkgrel_and_epoch(ver):
    return re.sub(r'-[0-9.]+$','',ver.split(':')[-1])
def update_pkgver_and_pkgrel(version,updpkgsums=True):
    if not version or not re.fullmatch(r'[a-zA-Z0-9.+_~]+',version): raise ValueError("invalid version")
    for line in edit_file('PKGBUILD'):
        print('pkgver='+version if line.startswith('pkgver=') else 'pkgrel=1' if line.startswith('pkgrel=') else line)
    if updpkgsums: run_cmd(["updpkgsums"])

def deferred(*args,**kwargs):
    print("Kiln: Git/AUR write deferred, local changes only",flush=True)
aur_post_build=git_pkgbuild_commit=git_commit=git_add_files=update_aur_repo=deferred
lib=types.ModuleType('lilaclib')
lib.__dict__.update(globals())
lib.__all__=['_G','aur_pre_build','edit_file','run_cmd','add_depends','add_makedepends','try_remove_pkgrel_and_epoch','update_pkgver_and_pkgrel','aur_post_build','git_pkgbuild_commit','git_commit','git_add_files','update_aur_repo']
sys.modules['lilaclib']=lib
scope={k:getattr(lib,k) for k in lib.__all__}
module=runpy.run_path('lilac.py',init_globals=scope) if Path('lilac.py').exists() else {}
def hook(stage):
    if stage in module: module[stage]()
    elif stage+'_script' in yaml: exec(yaml[stage+'_script'],scope)
    elif stage in yaml: scope[yaml[stage]]()
if os.environ.get("KILN_STAGE"):
    hook(os.environ["KILN_STAGE"])
    sys.exit(0)
hook('pre_build')
subprocess.run(['makepkg','--syncdeps','--noconfirm','--holdver','--nosign'],check=True)
hook('post_build')
