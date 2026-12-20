from pathlib import Path
import subprocess
s=Path("src/interface/ui.html").read_text()
assert "fetch('/api/" not in s and "base='/mirror/" not in s
for i in ["retry","cancel","activate"]:
    assert f'id="{i}"' in s and f'/{i}' in s
subprocess.run(["node","--check"],input=s.split("<script>")[1].split("</script>")[0],text=True,check=True)
