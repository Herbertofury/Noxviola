'use strict';
const {test} = require('node:test');
const assert = require('node:assert/strict');
const {EventEmitter} = require('node:events');
const {DownloadManager, filename} = require('../browser/downloads.cjs');
class Item extends EventEmitter {
  constructor() { super(); this.path = ''; this.state = 'progressing'; this.paused = false; this.withinCallback = true; }
  getFilename() { return 'synthetic.txt'; } getURL() { return 'https://example.com/file'; }
  getTotalBytes() { return 100; } getReceivedBytes() { return 30; }
  getSavePath() { return this.path; } getState() { return this.state; }
  isPaused() { return this.paused; } canResume() { return this.paused; }
  setSaveDialogOptions(options) { assert.equal(this.withinCallback, true); this.options = options; }
  pause() { this.paused = true; this.emit('updated', {}, this.state); }
  resume() { this.paused = false; this.emit('updated', {}, this.state); }
  cancel() { this.state = 'cancelled'; this.emit('done', {}, this.state); }
}
test('native download destination is configured synchronously and actual item lifecycle is retained', async () => {
  const session = new EventEmitter(), revealed = [];
  const manager = new DownloadManager({directory:'/tmp/synthetic-downloads', reveal:file => revealed.push(file)});
  manager.attach(session, 'personal'); manager.attach(session, 'personal'); assert.equal(session.listenerCount('will-download'), 1);
  const item = new Item(); session.emit('will-download', {}, item); item.withinCallback = false;
  assert.ok(item.options.defaultPath.endsWith('synthetic.txt'));
  assert.equal(manager.list()[0].state, 'choosing-location');
  item.path = '/tmp/synthetic-downloads/chosen.txt'; item.emit('updated', {}, 'progressing');
  const id = manager.list()[0].id; manager.action(id, 'pause'); assert.equal(manager.list()[0].paused, true);
  manager.action(id, 'resume'); assert.equal(manager.list()[0].paused, false);
  item.emit('done', {}, 'completed'); assert.equal(manager.activeCount(), 0);
  manager.action(id, 'reveal'); assert.deepEqual(revealed, [item.path]);
  assert.throws(() => manager.action(id, 'resume'), /finished/); manager.dispose();
  assert.equal(session.listenerCount('will-download'), 0);
});
test('cancelled chooser is not reported as completed and arbitrary names cannot escape default directory', () => {
  const session = new EventEmitter(), manager = new DownloadManager({directory:'/tmp', reveal:()=>{}}); manager.attach(session, 'creator');
  const item = new Item(); session.emit('will-download', {}, item); manager.action(manager.list()[0].id, 'cancel');
  assert.equal(manager.list()[0].state, 'cancelled'); assert.equal(manager.list()[0].identity, 'creator');
  assert.throws(() => manager.action(manager.list()[0].id, 'reveal'), /completed/);
  assert.equal(filename('..'), 'download'); assert.equal(filename('..\\private.exe'), 'private.exe');
  assert.equal(filename('../../private.exe'),'private.exe');
  assert.equal(filename('folder\\nested/file.txt'),'file.txt');
});
test('resumable interruptions remain active; terminal interrupted items cannot resume', () => {
  const session = new EventEmitter(), manager = new DownloadManager({directory:'/tmp',reveal:()=>{}}); manager.attach(session,'personal');
  const item = new Item(); session.emit('will-download',{},item); item.path = '/tmp/example.txt'; item.paused = true;
  item.emit('updated',{},'interrupted'); assert.equal(manager.activeCount(),1); assert.equal(manager.list()[0].canResume,true);
  item.emit('done',{},'interrupted'); assert.equal(manager.activeCount(),0); assert.equal(manager.list()[0].canResume,false);
  assert.throws(()=>manager.action(manager.list()[0].id,'resume'),/finished/);
});
test('pause and immediate resume do not depend on an updated event; chooser setup failure is terminal', () => {
  const session = new EventEmitter(), manager = new DownloadManager({directory:'/tmp',reveal:()=>{}}); manager.attach(session,'personal');
  const item = new Item(); item.pause = () => {item.paused = true;}; item.resume = () => {item.paused = false;};
  session.emit('will-download',{},item); item.path = '/tmp/example.txt'; item.emit('updated',{},'progressing');
  const id = manager.list()[0].id; manager.action(id,'pause'); assert.equal(manager.list()[0].paused,true);
  manager.action(id,'resume'); assert.equal(manager.list()[0].paused,false); manager.action(id,'cancel');
  const failed = new Item(); failed.setSaveDialogOptions = () => {throw new Error('destination unavailable');};
  session.emit('will-download',{},failed); assert.equal(manager.activeCount(),0); assert.equal(manager.list()[1].terminal,true);
  assert.equal(manager.list()[1].error,'destination unavailable');
});


test('a dedicated native carrier binds only its own download to the selected identity', async () => {
  const session = new EventEmitter(), other = new EventEmitter();
  const manager = new DownloadManager({directory:'/tmp/synthetic-downloads', reveal:()=>{}});
  manager.attach(session,'personal'); manager.attach(other,'creator');
  const launches = [];
  const initiator = {session,downloadURL:url=>launches.push(url)};
  const requested = manager.requestFrom(session,'personal',initiator,'https://example.com/file#ignored');
  assert.deepEqual(launches,['https://example.com/file']);
  assert.throws(()=>manager.requestFrom(session,'personal',initiator,'https://example.com/file'),/already been used/);
  const unrelated = new Item(); session.emit('will-download',{},unrelated,{session});
  const cross = new Item(); other.emit('will-download',{},cross,initiator);
  assert.equal(cross.state,'cancelled');
  const redirect = new Item();
  redirect.getURLChain = ()=>['https://example.com/file','https://cdn.example.com/verified-file'];
  redirect.getURL = ()=> 'https://cdn.example.com/verified-file';
  session.emit('will-download',{},redirect,initiator);
  const launched = await requested;
  assert.deepEqual(manager.list({identity:'creator'}),[]);
  assert.equal(manager.list({identity:'personal'}).find(row=>row.id===launched).url,'https://cdn.example.com/verified-file');
  const duplicate = new Item(); session.emit('will-download',{},duplicate,initiator);
  assert.equal(duplicate.state,'cancelled');
  assert.equal(manager.list().length,2); // Ordinary row plus the native correlated row.
  manager.dispose();
});

test('wrong identity, unsupported sources, timeout and mismatched native items fail closed', async () => {
  const session = new EventEmitter(), manager = new DownloadManager({directory:'/tmp', reveal:()=>{}});
  manager.attach(session,'personal');
  const start = ()=>({session,downloadURL:()=>{}});
  assert.throws(()=>manager.requestFrom(session,'creator',start(),'https://example.com/file'),/browser identity/);
  assert.throws(()=>manager.requestFrom(session,'personal',start(),'file:///not-web'),/web download/);
  const slow=start();
  await assert.rejects(manager.requestFrom(session,'personal',slow,'https://example.com/file',{timeout:5}),{code:'DOWNLOAD_START_UNCONFIRMED'});
  const late=new Item(); session.emit('will-download',{},late,slow);
  assert.equal(late.state,'cancelled');
  const bad=start(), failure=manager.requestFrom(session,'personal',bad,'https://example.com/different');
  const mismatch=new Item(); session.emit('will-download',{},mismatch,bad);
  await assert.rejects(failure,{code:'DOWNLOAD_SOURCE_MISMATCH'});
  assert.equal(mismatch.state,'cancelled');
  assert.deepEqual(manager.list(),[]);
  const finishing=manager.requestFrom(session,'personal',start(),'https://example.com/file');
  manager.dispose();
  await assert.rejects(finishing,{code:'DISPOSED'});
});

test('a generated save uses only its matching native event and preserves ordinary document downloads', async () => {
  const session=new EventEmitter(), manager=new DownloadManager({directory:'/tmp',reveal:()=>{}});
  manager.attach(session,'personal');
  const blob='blob:chrome-extension://'+ 'a'.repeat(32)+'/8426ae86-606e-4da6-9355-1fd71e4dfab2';
  const initiator={session,downloadURL:url=>assert.equal(url,blob)};
  const completion=manager.requestFrom(session,'personal',initiator,blob,{generated:true});
  const ordinary=new Item();session.emit('will-download',{},ordinary,initiator);
  assert.equal(manager.list().length,1);
  const item=new Item();item.getURL=()=>blob;
  session.emit('will-download',{},item,initiator);
  const id=await completion;
  assert.equal(manager.read(id,'personal').url,blob);
  assert.equal(manager.read(id,'other'),undefined);
  let allowed=true;
  const another=manager.requestFrom(session,'personal',initiator,blob,{generated:true,allowed:()=>allowed});
  allowed=false;
  const revoked=new Item();revoked.getURL=()=>blob;
  session.emit('will-download',{},revoked,initiator);
  await assert.rejects(another,{code:'DOWNLOAD_REVOKED'});
  assert.equal(revoked.state,'cancelled');
  assert.equal(manager.list().length,2);
  manager.dispose();
});
