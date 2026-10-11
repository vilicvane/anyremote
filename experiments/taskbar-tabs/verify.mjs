import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
const directory=process.argv[2];
const cases=JSON.parse(fs.readFileSync(path.join(directory,'cases.json'),'utf8').replace(/^\uFEFF/,''));
let imageChecks=0;
for(const c of cases){
  const records=fs.readFileSync(path.join(directory,`${c.pid}.jsonl`),'utf8').split(/\r?\n/).filter(Boolean).map(s=>JSON.parse(s));
  assert.equal(records.find(r=>r.kind==='installed').ok,true);
  assert(!records.some(r=>['error','fatal'].includes(r.kind)));
  const sourceOrder=c.source_tabs;
  const initial=c.steps.find(s=>s.name==='initial');
  if(c.case==='early'){
    assert.equal(initial.complete,true);
    assert.deepEqual(initial.tabs.map(t=>t.source),sourceOrder);
    assert.deepEqual(c.steps.find(s=>s.name==='reorder').tabs.map(t=>t.source),[sourceOrder[2],sourceOrder[0],sourceOrder[1]]);
    for(const name of ['images','changed','minimized']){
      const step=c.steps.find(s=>s.name===name);
      assert(step.tabs.every(t=>t.thumbnail && t.peek));
      assert(step.tabs.every(t=>JSON.stringify(t.peek_offset)==='[12,40]'));
    }
    assert.equal(c.steps.find(s=>s.name==='activated').active,sourceOrder[1]);
  }else{
    assert(c.steps.every(s=>!s.complete && s.tabs.length===0));
    assert(records.some(r=>r.kind==='source_close' && r.remaining===2));
    assert(!records.some(r=>r.kind==='register'));
  }
  for(let i=0;i<records.length;i++){
    const r=records[i];
    if(!['thumbnail','peek'].includes(r.kind))continue;
    assert.equal(r.hr,0);assert.equal(r.error,null);
    const oracle=records.slice(i+1).find(o=>o.kind==='oracle_image' && o.tab===r.tab && o.image_kind===r.kind);
    assert(oracle);assert.equal(oracle.hr,0);
    assert.equal(r.image.width,oracle.width);assert.equal(r.image.height,oracle.height);
    const colors=[[60,70,210],[80,175,55],[205,110,55]];
    const color=colors[sourceOrder.indexOf(r.tab)];assert(color);
    const bytes=Buffer.from(r.image.bgra,'base64');assert.equal(bytes.length,r.image.width*r.image.height*4);
    for(let y=0;y<r.image.height;y++)for(let x=0;x<r.image.width;x++){
      const stripe=(Math.floor(x/12)+Math.floor(y/12)+oracle.generation)%2===0;
      const at=(y*r.image.width+x)*4;
      for(let k=0;k<3;k++)assert.equal(bytes[at+k],stripe?color[k]:Math.floor(color[k]/2));
      assert.equal(bytes[at+3],255);
    }
    imageChecks++;
  }
}
const result={passed:true,cases:cases.length,checkpoints:cases.reduce((n,c)=>n+c.steps.length,0),imageChecks};
fs.writeFileSync(path.join(directory,'verified.json'),JSON.stringify(result,null,2));
console.log(result);
