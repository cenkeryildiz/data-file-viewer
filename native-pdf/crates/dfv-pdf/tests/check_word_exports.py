"""Word/start/line edits checked by PyMuPDF; run with W=<native worker> python check_word_exports.py <synthetic.pdf> ..."""
import json, subprocess, os, tempfile, hashlib, shutil, re, sys, collections, difflib
import pymupdf, numpy as np
W = os.environ['W']
TMP = tempfile.mkdtemp(prefix='dfv-word-exports-'); os.makedirs(TMP + '/rec')
ENV = {'PATH': '/nonexistent', 'TMPDIR': TMP, 'DFV_PDF_RECOVERY_ROOT': TMP + '/rec', 'HOME': TMP}
sha = lambda f: hashlib.sha256(open(f, 'rb').read()).hexdigest()

def session():
    p = subprocess.Popen([W, '--stdio'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(TMP+'/stderr.log','a'), env=ENV, cwd=TMP); n = [0]
    def call(method, s=None, params=None, rev=None):
        n[0] += 1; f = {'protocol_version': 1, 'request_id': n[0], 'method': method}
        if s: f['session_id'] = s
        if rev is not None: f['expected_revision'] = rev
        if params is not None: f['params'] = params
        p.stdin.write((json.dumps(f) + '\n').encode()); p.stdin.flush()
        while True:
            line = p.stdout.readline()
            if not line: raise SystemExit('worker exited')
            r = json.loads(line)
            if 'event' in r: continue
            if r.get('request_id') == n[0]: return r
    return p, call

def content(path, pg):
    d = pymupdf.open(path); return d[pg].read_contents()

def render(path, pg, k=2):
    d = pymupdf.open(path); px = d[pg].get_pixmap(dpi=72 * k)
    return np.frombuffer(px.samples, np.uint8).reshape(px.h, px.w, px.n).astype(int)

def run(src, maxper=10, pages=None):
    src = os.path.abspath(src); before = sha(src); res = collections.Counter(); fails = []; verified = 0
    doc = pymupdf.open(src); npages = len(doc) if pages is None else pages
    for pg in range(npages):
        p, call = session(); st = call('open_document', params={'source_path': src})['result']; s = st['session_id']
        lines = call('get_page_lines', s, {'page_no': pg})['result']['lines']; tried = 0
        for l in lines:
            t = ''.join(c['c'] for c in l['chars']); words = re.findall(r'[A-Za-z]{4,}', t)
            if len(set(words)) < 2 or tried >= maxper: continue
            w1, w2 = words[0], [w for w in words if w != words[0]][0]
            for mode in ('word', 'start', 'line'):
                if mode == 'word' and len(words) > 2: w1m = words[1]; w2m = words[0] if words[0] != words[1] else w2
                else: w1m, w2m = w1, w2
                i = t.index(w1m); cb = l['chars'][i + len(w1m) // 2]['bbox']; x = (cb[0] + cb[2]) / 2; y = (cb[1] + cb[3]) / 2
                pr = call('probe_text', s, {'page': pg, 'x': x, 'y': y})
                if 'error' in pr or not pr['result'].get('found'):
                    res['probe:' + (pr.get('error', {}).get('reason') or 'notfound')] += 1; break
                engine = pr['result']['text']
                if w1m not in engine: res['word not in engine line'] += 1; break
                if mode == 'word': new = w2m; old = w1m; expect = engine.replace(old, new, 1)
                elif mode == 'start':
                    old = next((w for w in engine.split(' ') if w), None) or w1m; new = (words[-1] if words[-1] != old else w2); expect = engine.replace(old, new, 1)
                else: old = None; ws = engine.split(' '); new = ' '.join(reversed(ws)); expect = new
                cmd = {'kind': 'text.replace', 'page': pg, 'x': x, 'y': y, 'geo': pr['result']['geo'], 'new_text': new, 'allow_shift': os.environ.get('ALLOW_SHIFT','1') == '1'}
                if old: cmd['expect_old'] = old
                rev = call('get_state', s, {})['result']['revision']
                before_revision = rev
                r = call('apply_edit', s, {'command': cmd}, rev=rev); tried += 1 if mode == 'word' else 0
                if 'error' in r:
                    e = r['error']; res[mode + ' REFUSED ' + (e.get('reason') or e['code'])] += 1; fails.append((pg, mode, e.get('reason'), e.get('message', '')[:90], e.get('details', {}).get('engine'))); continue
                rev = r['result'].get('revision') or call('get_state', s, {})['result']['revision']
                out = TMP + '/out.pdf'
                if os.path.exists(out): os.remove(out)
                e = call('export_verified', s, {'destination': out}, rev=rev)
                if 'error' in e: res[mode + ' EXPORT FAIL ' + e['error']['code']] += 1; call('undo', s, {}, rev=rev); continue
                if rev == before_revision:
                    unchanged = expect == engine and all(content(out, q) == content(src, q) for q in range(len(pymupdf.open(src))))
                    res[mode + (' NOOP verified' if unchanged else ' CHECK-FAIL')] += 1
                    continue
                # independent readback
                a, b = pymupdf.open(src)[pg], pymupdf.open(out)[pg]
                ta, tb = a.get_text('text'), b.get_text('text')
                ok_text = (expect.replace('  ', ' ') in tb.replace('\n', ' ') or expect.strip() in tb.replace('\n', ' '))
                wa, wb = a.get_text('words'), b.get_text('words')
                sm = difflib.SequenceMatcher(a=[w[4] for w in wa], b=[w[4] for w in wb], autojunk=False)
                changed = sum(max(i2 - i1, j2 - j1) for tag, i1, i2, j1, j2 in sm.get_opcodes() if tag != 'equal')
                A, B = render(src, pg), render(out, pg); diff = np.abs(A - B).sum(2) > 0
                bb = pr['result']['bbox']; k = 2; y0, y1 = int((bb[1] - 2) * k), int((bb[3] + 2) * k)
                outside = diff.copy(); outside[max(y0, 0):y1, :] = False
                same_content_other_pages = all(content(src, q) == content(out, q) for q in range(len(pymupdf.open(src))) if q != pg)
                good = ok_text and int(outside.sum()) == 0 and same_content_other_pages and (old is None or changed <= len(new.split()) + len(old.split()) + 2)
                res[mode + (' OK' if good else ' CHECK-FAIL')] += 1
                if not good: fails.append((pg, mode, 'check', f'text={ok_text} outside={int(outside.sum())} changed_words={changed} old={old!r} new={new!r} diff={[ (t_, [w[4] for w in wa][i1:i2], [w[4] for w in wb][j1:j2]) for t_, i1, i2, j1, j2 in sm.get_opcodes() if t_ != "equal"][:4]}'))
                else: verified += 1
                # undo returns the original page content; redo returns the edited content, byte for byte
                cid = r['result'].get('change_id'); edited = content(out, pg)
                def exp(name):
                    f = TMP + '/' + name
                    if os.path.exists(f): os.remove(f)
                    rv = call('get_state', s, {})['result']['revision']
                    call('export_verified', s, {'destination': f}, rev=rv)
                    return f if os.path.exists(f) else None
                u = call('undo', s, {'change_id': cid}, rev=call('get_state', s, {})['result']['revision'])
                if 'result' in u:
                    f = exp('undo.pdf'); res['undo identical' if f and content(f, pg) == content(src, pg) else 'undo DIFFERENT'] += 1
                    rd = call('redo', s, {'change_id': cid}, rev=call('get_state', s, {})['result']['revision'])
                    if 'result' in rd:
                        f = exp('redo.pdf'); res['redo identical' if f and content(f, pg) == edited else 'redo DIFFERENT'] += 1
                        restored = call('undo', s, {'change_id': cid}, rev=call('get_state', s, {})['result']['revision'])
                        if 'error' in restored: res['restore ERR ' + restored['error'].get('reason', restored['error']['code'])] += 1
                    else: res['redo ERR ' + rd['error'].get('reason', rd['error']['code'])] += 1
                else: res['undo ERR ' + u['error'].get('reason', u['error']['code'])] += 1
        p.stdin.close(); p.wait(timeout=10)
    res['source sha unchanged' if before == sha(src) else 'SOURCE CHANGED'] += 1
    return dict(res), fails[:6]

if __name__ == '__main__':
    failed = False
    try:
        if len(sys.argv) == 1:
            raise SystemExit('Give at least one PDF to verify.')
        for f in sys.argv[1:]:
            r, _ = run(f); print(os.path.basename(f), json.dumps(r, sort_keys=True))
            failed |= any(any(marker in k for marker in ('CHECK-FAIL', 'DIFFERENT', 'EXPORT FAIL', 'undo ERR', 'redo ERR', 'restore ERR', 'SOURCE CHANGED')) and v for k, v in r.items())
    finally:
        shutil.rmtree(TMP)
    sys.exit(1 if failed else 0)
