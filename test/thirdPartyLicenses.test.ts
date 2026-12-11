import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { resolve } from 'node:path';
import test from 'node:test';

test('licence closure includes vendored runtime crates, excluding build/dev-only dependencies', () => {
  const script = resolve('scripts/third_party_licenses.py');
  const code = `import importlib.util, json, subprocess
spec = importlib.util.spec_from_file_location('licenses', ${JSON.stringify(script)})
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
def package(name): return {'id': name, 'name': name, 'version': '1', 'source': None}
def dep(name, kind): return {'pkg': name, 'dep_kinds': [{'kind': kind}]}
meta = {'packages': [package(n) for n in ['dfv-pdf','vendored','dev','build']], 'workspace_members':['dfv-pdf'],
        'resolve': {'nodes': [{'id':'dfv-pdf','deps':[dep('vendored',None),dep('dev','dev'),dep('build','build')]},
                              {'id':'vendored','deps':[]}, {'id':'dev','deps':[]}, {'id':'build','deps':[]}]}}
class Result: stdout=json.dumps(meta)
m.subprocess.run=lambda *args, **kwargs: Result()
result=m.rust_closure('.', ('dfv-pdf',))
assert {p['name'] for p in result} == {'dfv-pdf','vendored'}
assert next(p for p in result if p['name']=='vendored')['workspace_member'] is False
`;
  const python = process.env.DFV_REF_PYTHON ?? resolve(process.env.HOME!, 'miniforge3/envs/myproject/bin/python');
  assert.doesNotThrow(() => execFileSync(python, ['-I', '-c', code], { env: { ...process.env, PYTHONDONTWRITEBYTECODE: '1' } }));
});
