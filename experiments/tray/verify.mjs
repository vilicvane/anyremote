import fs from 'node:fs';
import assert from 'node:assert/strict';
import path from 'node:path';
const dir=process.argv[2];
const cases=JSON.parse(fs.readFileSync(path.join(dir,'cases.json'),'utf8').replace(/^\uFEFF/,''));
for(const test of cases) {
 const lines=fs.readFileSync(path.join(dir,`${test.pid}.jsonl`),'utf8').trim().split(/\r?\n/).map(JSON.parse);
 const captured=lines.filter(e=>e.kind==='capture');
 const step=name=>test.steps.find(e=>e.name===name).snapshot;
 assert.equal(lines.find(e=>e.kind==='installed').ok,true);
 if(test.case.startsWith('early')) {
  assert.equal(step('add').complete,true);assert.equal(step('add').state.version,0);
  assert.equal(step('version4').state.version,4);
  assert.equal(step('tip').state.tip,'Changed 提示');
  const expected=lines.filter(e=>e.kind==='oracle_icon');
  const images=captured.filter(e=>e.icon);
  assert.equal(images.length,expected.length);
  for(let i=0;i<images.length;i++)assert.deepEqual(images[i].icon,expected[i].pixels);
  assert.equal(step('add').identity.guid!==null,test.case==='early-guid');
  assert.deepEqual(step('tip').state.icon,step('add').state.icon);
 }else {
  assert.equal(captured.some(e=>e.operation===0),false);
  assert.equal(step('shown').complete,false);
  assert.equal(step('shown').state.callback,null);assert.equal(step('shown').state.version,null);
 }
 assert.equal(step('hidden').state.state&1,1);assert.equal(step('shown').state.state&1,0);
 assert.equal(step('deleted').state.present,false);assert.equal(step('deleted').state.icon,null);
 assert.equal(test.rect.ok,true);
 assert(lines.some(e=>e.kind==='callback'&&e.version===4&&e.event===1024&&e.id===407&&e.x===-40&&e.y===-80));
 assert(lines.some(e=>e.kind==='callback'&&e.version===0&&e.event===514&&e.id===407));
 assert(lines.some(e=>e.kind==='original_destroyed'));
}
const result={passed:true,cases:cases.length,checkpoints:cases.reduce((n,c)=>n+c.steps.length,0),verified:['independent IAT capture versus fixture pixel oracle','GUID and HWND/ID identities','mask-only updates','early/late completeness','post-return icon lifetime','signed v4 anchor and legacy callback packing','known-identity public rectangle']};
fs.writeFileSync(path.join(dir,'verified.json'),JSON.stringify(result,null,2));console.log(result);
