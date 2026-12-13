import sys,json,time
src=open(sys.argv[1]).read()
if "LINTSLOW" in src: time.sleep(60)
if "LINTCRASH" in src: sys.exit(1)
if "LINTODD" in src: print(json.dumps({"ok": False, "errors": []})); sys.exit(1)
ok = "LINTBAD" not in src
# LINTSIB: main's files beside the file (the lint link farm), recorded in /tmp/ltsh/lint.sib
sib_err = []
if "LINTSIB" in src:
    import os
    own = os.path.dirname(sys.argv[1])
    ls = sorted(os.listdir(own))
    open("/tmp/ltsh/lint.sib", "w").write(json.dumps(ls))
    if not all(os.path.isfile(os.path.join(own, f)) for f in ls) or "zmain_a.lean" not in ls:
        sib_err = ["main's files are not beside the file"]
    ok = ok and not sib_err
d={"ok":ok,"file":sys.argv[1],"type":"proof","theorem":"OMA.solution","target":"type_of% @Foo.bar","imports":"Mathlib","errors":[] if ok else ["bad thing"]}
d["errors"] += sib_err
if "LINTBAD2" in src: d["errors"].append("forbidden: '#eval'")
# LINTMANY: 3000 errors (~200 KB: the rejection's reason and lint_errors over 128 KB)
if "LINTMANY" in src: d["ok"] = ok = False; d["errors"] = ["error %04d: " % k + "y" * 60 for k in range(3000)]
# LINTHUGE (r5): 40000 errors of ~110 characters (~4.4 MB: over the gateway's 4 MiB output limit without the caps)
if "LINTHUGE" in src: d["ok"] = ok = False; d["errors"] = ["error %05d: " % k + "z" * 98 for k in range(40000)]
if "STMT" in src: d.update(type="statement", theorem="OMA.S.main", target="")
if "REDUC" in src: d.update(type="reduction", theorem="OMA.R.main", target="Foo.stmt", hypotheses=["a","b"])
if "DISPROOF" in src: d.update(theorem="OMA.disproof")
if "VALUEQ" in src: d["skipAxiomsOf"]=["Foo.answer_ph"]
if "NOTHMNAME" in src: d["theorem"]=None
print(json.dumps(d)); sys.exit(0 if ok else 1)
