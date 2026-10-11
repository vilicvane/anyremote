import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';

const directory=process.argv[2];
const cases=JSON.parse(fs.readFileSync(path.join(directory,'progress-cases.json'),'utf8').replace(/^\uFEFF/,''));
const early=cases.find(c=>c.case==='early');
const late=cases.find(c=>c.case==='late');
const step=(c,name)=>c.steps.find(s=>s.name===name).snapshot.progress;
const primary=(c,name)=>step(c,name)[String(c.hwnd)];
for(const [name,state,completed,total] of [
  ['none','none'],['value-only','normal','37','100'],['indeterminate','indeterminate'],
  ['error-without-number','error'],['error-value','error','55','100'],
  ['paused','paused','55','100'],['paused-value','paused','60','100'],['resumed','normal','60','100'],
  ['cleared','none'],['complete-not-cleared','normal','100','100'],
  ['u64','normal','18446744073709551614','18446744073709551615'],
  ['value-clears-indeterminate','normal','1','3']
]) {
  const actual=primary(early,name);
  assert.equal(actual.state,state,name);
  assert.deepEqual(actual.value,completed?{completed,total}:null,name);
}
assert.equal(Object.keys(step(late,'attached')).length,0);
assert.deepEqual(primary(late,'value-only'),{state:null,value:{completed:'45',total:'100'}});
assert.deepEqual(primary(late,'explicit-state'),{state:'paused',value:{completed:'45',total:'100'}});
assert.deepEqual(primary(late,'cleared'),{state:'none',value:null});
const windows=step(early,'two-windows');
assert.equal(Object.keys(windows).length,2);
assert.deepEqual(windows[String(early.hwnd)],{state:'normal',value:{completed:'75',total:'100'}});
assert.ok(Object.values(windows).some(p=>p.state==='error'&&p.value.completed==='12'));
// Compare intercepted arguments against the fixture's independent call records.
for(const c of cases) {
  const records=fs.readFileSync(path.join(directory,`progress-${c.case}.jsonl`),'utf8').trim().split(/\r?\n/).map(JSON.parse);
  const start=records.findIndex(e=>e.kind==='installed');
  const captured=records.slice(start).filter(e=>e.kind==='progress_state'||e.kind==='progress_value');
  const original=records.slice(start).filter(e=>e.kind==='fixture_progress');
  assert.equal(captured.length,original.length);
  for(let i=0;i<captured.length;i++) {
    const a=captured[i],b=original[i];
    assert.equal(a.hwnd,b.hwnd);assert.equal(a.hr,b.hr);assert.equal(a.hr,0);
    assert.equal(a.kind==='progress_state',b.state_call);
    assert.equal(b.state_call?String(a.flag):a.completed,b.a);
    if(!b.state_call)assert.equal(a.total,b.b);
  }
}
const result={passed:true,earlySteps:early.steps.length,lateSteps:late.steps.length,
  independentWindows:2,fullU64Preserved:true,lateValueKeepsStateUnknown:true,
  laterExplicitStateCompletesSnapshot:true};
const uia=JSON.parse(fs.readFileSync(path.join(directory,'uia-cases.json'),'utf8').replace(/^\uFEFF/,''));
assert.equal(uia.hook_loaded,false);
for(const state of ['normal','paused','error']) {
  const rows=uia.cases.find(c=>c.state===state).rows;
  assert.ok(rows.some(r=>r.range && Math.abs(r.range.value-0.75)<0.00002));
  assert.ok(rows.some(r=>r.help==='Operation 74.999237 percent complete'));
}
assert.ok(uia.cases.find(c=>c.state==='indeterminate').rows.some(r=>r.class.includes('ProgressBar') && r.range===null));
assert.ok(!uia.cases.find(c=>c.state==='none').rows.some(r=>r.class.includes('ProgressBar')));
result.nonInjectedApproximateProgress=true;
fs.writeFileSync(path.join(directory,'verified.json'),JSON.stringify(result,null,2));
console.log(JSON.stringify(result,null,2));
