"""Compare (or with repin=1 adopt) the engine-built PDF files against native/pdf-mvp-assets.json.

usage: pdf_pin.py <manifest> <commit> <engine-src-dir> <built-dfv-pdf> <built-notices> <viewer-root> <repin 0|1>
Called by `scripts/stage-vsix.sh build-pdf`; the engine commit pin is the manifest's "engine.commit".
"""
import hashlib, json, os, shutil, sys

manifest, commit, src, built, notices, root, repin = sys.argv[1:]
repin = repin == "1"
m = json.load(open(manifest))
parts = {"bin/dfv-pdf": built, "ui/nativeTransport.js": f"{src}/ui/nativeTransport.js",
         "licenses/OFL-Inter.txt": f"{src}/assets/fonts/OFL-Inter.txt", "licenses/font-manifest.json": f"{src}/assets/fonts/manifest.json"}
records = {f["path"]: f for f in m["files"]}
differs = 0
for name, path in parts.items():
    data = open(path, "rb").read()
    now = {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
    same = records[name]["bytes"] == now["bytes"] and records[name]["sha256"] == now["sha256"]
    differs += not same
    print(f"{'same   ' if same else 'DIFFERS'} {name} {now['bytes']} {now['sha256']}")
    if repin:
        dest = os.path.join(root, "media/pdf", name)
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        shutil.copyfile(path, dest)
        os.chmod(dest, 0o755 if name == "bin/dfv-pdf" else 0o644)
        records[name].update(now)
tracked = os.path.join(root, "native/pdf-third-party-licenses.txt")
notices_same = open(notices, "rb").read() == open(tracked, "rb").read()
print(f"{'same   ' if notices_same else 'DIFFERS'} native/pdf-third-party-licenses.txt")
if repin:
    shutil.copyfile(notices, tracked)
    m["engine"]["commit"] = commit
    with open(manifest, "w") as f:
        json.dump(m, f, indent=2, ensure_ascii=False)
        f.write("\n")
    print(f"repinned engine {commit}")
elif commit != m["engine"]["commit"]:
    print(f"not repinned: the manifest still pins {m['engine']['commit']}")
elif differs or not notices_same:
    sys.exit("the build does not reproduce the pinned files (rerun with --repin to accept this build)")
