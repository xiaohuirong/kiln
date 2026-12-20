"""Run real Lilac scripts with fixture inputs inside an offline namespace.

No host PKGBUILD is sourced. Each recipe runs in a new temporary directory.
The AUR file, upstream version, makepkg and updpkgsums are test doubles.
"""
import json,os,shutil,subprocess,sys,tarfile,tempfile
from pathlib import Path
import yaml

src=Path(sys.argv[1]).resolve()
helper=Path(__file__).resolve().parents[1]/"src/recipes/compat.py"
results={}
with tempfile.TemporaryDirectory() as temp:
    base=Path(temp)
    tools=base/"bin"
    tools.mkdir()
    for exe in ("makepkg","updpkgsums"):
        p=tools/exe
        p.write_text("#!/bin/sh\necho fixture "+exe+"\n")
        p.chmod(0o755)
    for cfg in sorted(src.rglob("lilac.yaml")):
        conf=yaml.safe_load(cfg.read_text()) or {}
        script=cfg.with_name("lilac.py")
        if not (script.is_file() or "pre_build_script" in conf or "post_build_script" in conf or conf.get("pre_build")=="vcs_update"):
            continue
        path=str(cfg.parent.relative_to(src))
        name=cfg.parent.name
        with tempfile.TemporaryDirectory(dir=base) as tmp:
            root=Path(tmp)
            work=root/"work"
            work.mkdir()
            if script.exists():shutil.copyfile(script,work/"lilac.py")
            pkg=work/"PKGBUILD"
            pkg.write_text("pkgname=fixture\npkgver=1\npkgrel=1\narch=(any)\ndepends=()\nmakedepends=()\nbuild() { :; }\n")
            aur=root/"aur"
            aur.mkdir()
            source=next((x.get("aur") for x in conf.get("update_on",[]) if x.get("source")=="aur"),None) or name
            assert Path(source).name==source
            (aur/(source+".html")).write_text("<th>Maintainer:</th><td>agkphysics</td><th>Last Packager:</th><td>lilac</td>")
            with tarfile.open(aur/(source+".tar.gz"),"w:gz") as f:
                f.add(pkg,arcname=source+"/PKGBUILD")
            results[path]={"python":script.exists(),"stages":[]}
            for stage in ("pre_build","post_build"):
                cmd=["bwrap","--unshare-all","--die-with-parent","--new-session","--cap-drop","ALL","--clearenv",
                     "--ro-bind","/usr","/usr","--symlink","usr/lib","/lib","--symlink","usr/lib","/lib64",
                     "--symlink","usr/bin","/bin","--dev","/dev","--proc","/proc","--tmpfs","/tmp",
                     "--ro-bind",str(aur),"/aur","--ro-bind",str(tools),"/tools","--ro-bind",str(helper),"/compat.py",
                     "--bind",str(work),"/work","--chdir","/work","--setenv","PATH","/tools:/usr/bin",
                     "--setenv","KILN_VERSION","2.0","--setenv","KILN_STAGE",stage,
                     "--setenv","KILN_RECIPE",json.dumps(dict(name=name,yaml=conf)),"/usr/bin/python","-I","/compat.py"]
                result=subprocess.run(cmd,capture_output=True,text=True,timeout=8)
                if result.returncode:
                    print(path,stage,result.stderr[-180:],file=sys.stderr)
                    results[path]["failed"]=stage
                    break
                results[path]["stages"].append(stage)
print(json.dumps(results,indent=2))
if any("failed" in r for r in results.values()):sys.exit(1)
