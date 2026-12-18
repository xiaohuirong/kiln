"""Build a read-only inventory from a Git archive and optional hook replay."""
from pathlib import Path
from collections import Counter, defaultdict
import ast, argparse, json, subprocess, tempfile, re
import yaml

cli=argparse.ArgumentParser()
cli.add_argument("root",type=Path)
cli.add_argument("revision")
cli.add_argument("--binary",default="target/debug/kiln",type=Path)
cli.add_argument("--hooks",type=Path)
cli.add_argument("--out",type=Path,default=Path("reports"))
args=cli.parse_args()
assert re.fullmatch("[0-9a-f]{40}",args.revision)
root=args.root.resolve()
hooks=json.loads(args.hooks.read_text()) if args.hooks else {}
paths=sorted({f.parent for name in ("lilac.yaml","PKGBUILD") for f in root.rglob(name) if f.is_file() and not f.is_symlink()})
rows=[]
missing=defaultdict(list)
fields=Counter()
sources=Counter()
with tempfile.TemporaryDirectory() as tmp:
    config=Path(tmp)/"audit.toml"
    for parent in sorted({p.parent for p in paths}):
        group=str(parent.relative_to(root))
        config.write_text("source="+json.dumps(str(parent))+"\n")
        checks=json.loads(subprocess.check_output([args.binary.resolve(),"audit",config],cwd=tmp))
        for row in checks:
            p=parent/row["name"]
            path=str(p.relative_to(root))
            y=p/"lilac.yaml"
            py=p/"lilac.py"
            cfg=(yaml.safe_load(y.read_text()) or {}) if y.exists() else {}
            fields.update(cfg.keys())
            tags=set(row["tags"])
            for u in cfg.get("update_on",[]):
                key=u.get("alias") or u.get("source","unknown")
                sources[key]+=1
                if "source" in u:tags.add("declared/"+key)
                if "lilac_throttle" in u:tags.add("throttle/"+u["lilac_throttle"])
            for k in ["repo_depends","repo_makedepends"]:
                for dep in cfg.get(k,[]):
                    base=dep if isinstance(dep,str) else next(iter(dep))
                    if not (parent/base/"PKGBUILD").is_file():
                        missing[group+"/"+base].append(row["name"])
                        tags.add("missing dependency")
            if not (p/"PKGBUILD").exists():tags.add("no PKGBUILD")
            if len(p.relative_to(root).parts)>2:tags.add("nested directory")
            if (p/"PKGBUILD").exists():
                script=(p/"PKGBUILD").read_text(errors="replace")
                if re.search(r"^pkgname=\(",script,re.M):tags.add("PKGBUILD/split")
                if re.search(r"^pkgver\s*\(\)",script,re.M):tags.add("PKGBUILD/VCS")
                if re.search(r"^check\s*\(\)",script,re.M):tags.add("PKGBUILD/check")
                if re.search(r"^(source|\w+sums)_\w+=",script,re.M):tags.add("PKGBUILD/arch sources")
                if "validpgpkeys=" in script:tags.add("PKGBUILD/PGP")
                if ".patch" in script:tags.add("PKGBUILD/patch")
            code=py.read_text() if py.exists() else ""
            for script in (code,cfg.get('pre_build_script'),cfg.get('post_build_script')):
                if not script:continue
                tree=ast.parse(script)
                for n in ast.walk(tree):
                    if isinstance(n,ast.Call) and isinstance(n.func,ast.Name) and n.func.id!="print":
                        tags.add("call/"+n.func.id)
                        for a in n.keywords:
                            if a.arg: tags.add("keyword/"+a.arg)
                    if isinstance(n,ast.Attribute) and ast.unparse(n).startswith("_G."): tags.add(ast.unparse(n))
            if path in hooks:
                tags.add("replay failed" if hooks[path].get("failed") else "replayed")
            if row["errors"]: tags.add("needs review")
            if cfg.get("post_build") or "post_build_script" in cfg:tags.add("review writeback")
            # Exclude maintainer contact details from the report.
            example={k:v for k,v in cfg.items() if k!="maintainers"}
            row.update(name=path,tags=sorted(tags),example=yaml.safe_dump(example,allow_unicode=True,sort_keys=False) if example else "",python=code)
            rows.append(row)
assert len(rows)==len(paths)
assert set(hooks)<={x["name"] for x in rows}
out=args.out
out.mkdir(exist_ok=True,parents=True)
report=dict(revision=args.revision,recipes=rows,fields=fields,update_sources=sources,missing=missing)
(out/"lilac.json").write_text(json.dumps(report,ensure_ascii=False,separators=(",",":")))
groups=defaultdict(list)
for row in rows:
    for t in row["tags"]:groups[t].append(row["name"])
def link(n):
    return f"[{n}](https://github.com/xiaohuirong/lilac/tree/{args.revision}/{n})"
intro=f"""# Lilac 配方兼容性清单

快照取自 [xiaohuirong/lilac 的 {args.revision[:12]}](https://github.com/xiaohuirong/lilac/tree/{args.revision})，生产自动打包目录为 archoream。其余目录单独解析，嵌套目录在各自父目录内解析依赖。

| 目录 | 配方目录 | PKGBUILD | YAML | Python | 静态检查无报错 | 需复核 |
|---|---:|---:|---:|---:|---:|---:|"""
lines=[intro]
for label in sorted({r["name"].split("/")[0] for r in rows})+["总计"]:
    selected=[r for r in rows if label=="总计" or r["name"].split("/")[0]==label]
    counts=[len(selected)]+[sum((root/r["name"]/f).is_file() for r in selected) for f in ["PKGBUILD","lilac.yaml","lilac.py"]]+[sum(not r["errors"] for r in selected),sum(bool(r["errors"]) for r in selected)]
    lines.append("| "+" | ".join(map(str,[label]+counts))+" |")
lines.extend(["",f"""静态检查覆盖配置解析、更新源规范化、参数检查和仓库依赖计划。无报错不代表架构可用、远端可达、脚本通过或产物正确。共有 {len(hooks)} 份脚本配置参与无网络回放，包含 {sum(x['python'] for x in hooks.values())} 份 lilac.py。回放使用替代的 PKGBUILD、AUR 快照、版本和命令，未发布或写回。

## 迁移边界

- 依赖项使用包目录及实际子包名。缺失目录需要确认是否已移入官方仓库，不能直接删掉声明。依赖图的上游异常也会阻断下游。
- managed=false 跳过自动任务。手工构建仍需有效 PKGBUILD。pre_build_scripts 是未知字段，请核对后改成 pre_build_script。
- update_on_build 支持本仓使用的 pkgbase 形式。正则变换、跨实例联动以及外部构建事件尚未覆盖。附加架构默认只接受手工任务。
- 显式启用的 Worker 配置才允许切换 devtools 构建前缀。GOPROXY 仅接受仓库已用的固定值。超时受控制端和 Worker 的上限约束。
- 兼容钩子仍由 Python 执行。代码提交、AUR 推送、邮件通知和维护者策略需要独立验收。禁止将离线回放当成生产替代签收。

## 用法索引

每项计数为包含该特征的配方目录数，允许重叠。declared 表示声明的源，source 表示展开别名后的执行源。PKGBUILD 特征采用文本匹配。

| 用法 | 数量 | 示例 |
|---|---:|---|"""])
for tag,items in sorted(groups.items()):
    lines.append(f"| `{tag}` | {len(items)} | {link(items[0])} |")
lines+=["","## 缺失的本仓依赖","","| 依赖目录 | 直接引用者 |","|---|---|"]
for name,users in sorted(missing.items()):lines.append(f"| {name} | {', '.join(users)} |")
lines+=["","## 所有静态检查异常","","| 包 | 原因 |","|---|---|"]
for r in rows:
    if r["errors"]:lines.append(f"| {link(r['name'])} | {' · '.join(r['errors'])} |")
(out/"lilac.md").write_text("\n".join(lines)+"\n")
print("\n".join(lines[:6]))
print("feature groups",len(groups),"missing",len(missing),"sources",dict(sources))
