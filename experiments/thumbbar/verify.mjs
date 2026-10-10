import fs from 'node:fs';
import path from 'node:path';
import assert from 'node:assert/strict';

const directory = process.argv[2];
const load = name => fs.readFileSync(path.join(directory, name), 'utf8').trim().split(/\r?\n/).map(JSON.parse);
const report = [];

for (const mode of ['icons', 'list']) {
  const events = load(`thumbbar-early-${mode}.jsonl`);
  const add = events.find(e => e.kind === 'add');
  assert.equal(add.hr, 0);
  assert.deepEqual(add.buttons.map(b => b.id), [701, 11, 4093]);
  assert.deepEqual(add.buttons.map(b => b.flags), [0, 1, 8]);
  assert.deepEqual(add.buttons.map(b => String.fromCharCode(...b.tip)), ['Play 播放', 'Next', 'Hidden']);
  assert.equal(events.find(e => e.kind === 'install').vtable, events.find(e => e.kind === 'fixture_com').vtable);
  if (mode === 'icons') {
    for (const b of add.buttons) assert.deepEqual(b.icon, events.find(e => e.kind === 'oracle_icon' && e.id === b.id).pixels);
  } else {
    const lists = events.filter(e => e.kind === 'list');
    assert.equal(lists.length, 2);
    assert.deepEqual(lists[0].images, events.find(e => e.kind === 'oracle_list').images);
    assert.deepEqual(lists[1].images, events.find(e => e.kind === 'oracle_replacement').images);
    assert.notDeepEqual(lists[0].images, lists[1].images);
  }
  const update = events.find(e => e.kind === 'update');
  assert.equal(update.hr, 0);
  assert.deepEqual(update.buttons.map(b => [b.id,b.mask]), [[4093,8],[701,4],[11,8]]);
  assert.equal(update.buttons[1].flags, null);
  assert.equal(update.buttons[1].icon, null); // Unmasked poisoned handle must never be dereferenced.
  assert.equal(update.buttons[1].bitmap, null);
  assert.ok(events.findIndex(e => e.kind === 'originals_destroyed') < events.indexOf(update));
  assert.ok(events.some(e => e.kind === 'click' && e.id === 701 && e.notification === 0x1800 && e.lparam === 0));
  report.push({case:`early-${mode}`,passed:true,originalOrder:[701,11,4093],copiedPixelsEqual:true});
}

const late = load('thumbbar-late-no-replay.jsonl');
assert.equal(late.filter(e => e.kind === 'add').length, 0);
assert.equal(late.filter(e => e.kind === 'update').length, 1);
assert.ok(late.filter(e => e.kind === 'taskbar_created').length >= 2);
report.push({case:'late-no-replay',passed:true,complete:false,observedOnlyPartialUpdate:true});

const replay = load('thumbbar-late-replay.jsonl');
assert.ok(replay.findIndex(e=>e.kind==='originals_destroyed') < replay.findIndex(e=>e.kind==='install'));
assert.equal(replay.find(e=>e.kind==='add').hr,0);
report.push({case:'late-cooperative-replay',passed:true,requestCaptured:true,complete:false});
const repeated = load('thumbbar-repeat-add.jsonl').filter(e=>e.kind==='add');
assert.equal(repeated.length,2);
assert.ok(repeated.every(e=>e.hr===0));
assert.deepEqual(repeated[1].buttons.map(b=>b.flags),[0,1,8]);
report.push({case:'repeated-add',passed:true,returnedSuccess:true,
  visualObservation:'shell retained three visible buttons; see before/after screenshots',
  conclusion:'success does not prove a duplicate Add replaced the current toolbar'});
fs.writeFileSync(path.join(directory,'verified.json'),JSON.stringify(report,null,2));
console.log(JSON.stringify(report,null,2));
