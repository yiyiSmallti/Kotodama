"""Bounded document extraction through an explicitly enabled desktop bash tool."""

import json
import shlex
from pathlib import PurePosixPath

from .feedback import Rejection

# A single fixed program for all chunks. Arguments are data, including query strings.
# No archive extraction to disk. Each invocation has the usual local approval and deadline.
_SCAN = r"""
import json,sys,time,subprocess,zipfile,io,re
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
a=json.loads(sys.argv[1])
end=time.monotonic()+8
files=[]
ext=('.pdf','.txt','.md','.docx','.csv','.tsv')
def walk(d,level=0):
 for f in sorted(d.iterdir()):
  if f.is_symlink():continue
  if a['recursive'] and f.is_dir() and not f.name.startswith('.'):
   if level>=8:raise ValueError('narrow the directory')
   yield from walk(f,level+1)
  else:yield f
for s in a['paths']:
 src,sep,member=s.partition('::')
 p=Path(src)
 if p.is_absolute() or '..' in p.parts or any(x.is_symlink() for x in [p,*p.parents]):
  raise ValueError('unsafe path')
 if not p.exists():
  files.append((str(p),member))
  continue
 if p.is_dir() and not sep:
  entries=walk(p)
 else:entries=[p]
 for f in entries:
  if f.is_symlink() or not f.is_file():continue
  if f.suffix.lower()=='.zip':
   with zipfile.ZipFile(f) as z:
    for n in sorted(z.namelist()):
     if n.lower().endswith(ext) and (not sep or member==n):
      files.append((str(f),n))
  elif f.suffix.lower() in ext and not sep:files.append((str(f),''))
  if len(files)>2048:raise ValueError('narrow the directory')
def extract(pair):
 p,n=pair
 try:
  if n:
   with zipfile.ZipFile(p) as z:
    if z.namelist().count(n)!=1 or z.getinfo(n).file_size>33554432:return 'ambiguous or large'
    b=z.read(n)
  else:
   if Path(p).stat().st_size>33554432:return 'large'
   b=Path(p).read_bytes()
  if (n or p).lower().endswith('.pdf'):
   b=subprocess.run(['pdftotext','-f',str(a['first']),'-l',str(a['last']),'-','-'],
       input=b,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,timeout=4,check=True).stdout
  if (n or p).lower().endswith('.docx'):
   with zipfile.ZipFile(io.BytesIO(b)) as z:
    x='word/document.xml'
    if z.getinfo(x).file_size>8388608:return 'large'
    b=re.sub(b'<[^>]*>',b' ',z.read(x))
  t=' '.join(b.decode('utf-8','replace').split())
  if not t:return 'no text'
  if a['terms']:
   hits=[t.lower().find(x.lower()) for x in a['terms']]
   hits=[x for x in hits if x>=0]
   if not hits:return 'no literal match'
   t=t[max(0,min(hits)-50):]
  return t[:a['chars']]+('…' if len(t)>a['chars'] else '')
 except Exception as e:return 'error '+type(e).__name__
i=a['offset']
rows=[]
size=0
with ThreadPoolExecutor(2) as pool:
 while i<len(files) and time.monotonic()<end and size<6000:
  pairs=files[i:i+2]
  for (p,n),s in zip(pairs,pool.map(extract,pairs)):
   row=[p+('::'+n if n else ''),s]
   size+=len(json.dumps(row,ensure_ascii=False).encode())
   rows.append(row)
   i+=1
print(json.dumps(dict(total=len(files),offset=a['offset'],rows=rows,next=i if i<len(files) else None),ensure_ascii=False))
"""


def scan_request(spec, tools):
    if not isinstance(spec, dict) or "bash" not in tools:
        raise Rejection("documents_capability", "documents requires bash and an object")
    args = dict(offset=0, first=1, last=2, chars=280, terms=[], recursive=False)
    if spec.keys() - args.keys() - {"paths"}:
        raise Rejection("documents_fields", "unknown documents parameter")
    args.update(spec)
    if "first" in spec and "last" not in spec:
        args["last"] = args["first"]
    paths = args.get("paths")
    if not isinstance(paths, list) or not 1 <= len(paths) <= 16:
        raise Rejection("documents_count", "specify 1..16 document paths")
    for path in paths:
        if not isinstance(path, str) or not path.partition("::")[0] or "\x00" in path:
            raise Rejection("documents_path", "invalid document path")
        p = PurePosixPath(path.partition("::")[0])
        if (p.is_absolute() or ".." in p.parts or path.startswith("~")
                or args["recursive"] and not p.parts):
            raise Rejection("document_scope", "workspace-relative document paths required")
    if (type(args["recursive"]) is not bool or not isinstance(args["terms"], list) or len(args["terms"]) > 10
            or any(not isinstance(t, str) or not t or len(t) > 100 for t in args["terms"])
            or any(type(args[k]) is not int for k in ("offset", "first", "last", "chars"))
            or not 0 <= args["offset"] <= 2048 or not 1 <= args["first"] <= args["last"] <= 5000
            or args["last"] - args["first"] >= 20 or not 40 <= args["chars"] <= 1200):
        raise Rejection("document_range", "Use 1..20 pages starting at 1 or later, 40..1200 chars and up to 10 literal terms.")
    cmd = shlex.join(["python3", "-I", "-c", _SCAN, json.dumps(args, ensure_ascii=False, separators=(",", ":"))])
    if len(json.dumps({"command": cmd}, ensure_ascii=False)) > 4000:
        raise Rejection("document_length", "document request too long, use fewer paths")
    return {"name": "bash", "args": {"command": cmd}}


def next_scan(spec, result):
    """Only a strictly advancing integer offset may influence a subsequent command."""
    try:
        page = json.loads(result["stdout"])
        cursor = page["next"]
        if (type(cursor) is int and type(page["total"]) is int and page["total"] <= 2048
                and type(page["offset"]) is int and isinstance(page["rows"], list)
                and page["offset"] == spec.get("offset", 0) and page["offset"] < cursor < page["total"]
                and cursor == page["offset"] + len(page["rows"])):
            return dict(spec, offset=cursor)
    except (ValueError, KeyError, TypeError):
        pass
    return None
