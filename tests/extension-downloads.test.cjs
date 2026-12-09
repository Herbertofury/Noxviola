'use strict';
const {test} = require('node:test');
const assert = require('node:assert/strict');
const {EventEmitter} = require('node:events');
const {ExtensionDownloads} = require('../browser/extension-downloads.cjs');

function fixture(){
  const manager=new EventEmitter(),rows=new Map(),nativeCalls=[],sources=[],events=[];
  manager.requestFrom=async (session,identity,source,url,options)=>{
    assert.equal(source.session,session);
    assert.equal(options.allowed(),true);
    const id='native-'+(nativeCalls.length+1);
    nativeCalls.push({id,session,identity,url,options});
    rows.set(id,{identity,state:'choosing-location',path:'',received:0,total:5,terminal:false,url});
    return id;
  };
  manager.read=(id,identity)=>rows.get(id)?.identity===identity?{...rows.get(id)}:undefined;
  manager.action=(id,action)=>assert.equal(action,'cancel');
  const current=new Map();
  function context(identity,id,epoch=1){
    const value={identity,id,epoch,session:{}};
    current.set(identity+'\0'+id,value);return value;
  }
  const adapter=new ExtensionDownloads({manager,current:c=>current.get(c.identity+'\0'+c.id)===c,
    emit:(context,name,args)=>events.push({context,name,args}),
    createSource:session=>{const source={contents:{session},closed:false,close(){this.closed=true;}};sources.push(source);return source;}});
  return {manager,adapter,context,rows,nativeCalls,sources,events};
}
test('browser downloads receipts stay in their extension and identity',async()=>{
  const f=fixture(), a=f.context('one','extension'), b=f.context('two','extension'), c=f.context('one','another-extension');
  const id=await f.adapter.invoke(a,'download',[{url:'https://example.invalid/a',filename:'MediaForge/image.png',saveAs:false,conflictAction:'uniquify'}]);
  assert.equal(f.nativeCalls[0].options.suggestedFilename,'image.png');
  assert.deepEqual(await f.adapter.invoke(b,'search',[{id}]),[]);
  assert.deepEqual(await f.adapter.invoke(c,'search',[{id}]),[]);
  assert.deepEqual(await f.adapter.invoke(a,'search',[{id}]),[{id,state:'in_progress',url:'https://example.invalid/a',filename:'',bytesReceived:0,totalBytes:5}]);
  const row=f.rows.get(f.nativeCalls[0].id);
  Object.assign(row,{path:'/fixture/image.png',received:5,terminal:true,state:'completed'});
  f.manager.emit('change');
  assert.equal(f.sources[0].closed,true);
  assert.equal(f.events.length,1);assert.equal(f.events[0].context,a);
  assert.equal(f.events[0].args[0].state.current,'complete');
  assert.equal((await f.adapter.invoke(a,'search',[{id}]))[0].state,'complete');
  f.adapter.revoke(a);
  const reenrolled=f.context('one','extension',2);
  assert.deepEqual(await f.adapter.invoke(reenrolled,'search',[{id}]),[]);
  f.adapter.dispose();
});
test('input refusal does not create a native source or pretend to support automatic overwrite',async()=>{
  const f=fixture(),a=f.context('one','extension');
  for(const details of [
    {url:'file:///not-web'},
    {url:'https://u:p@x.invalid/file'},
    {url:'https://x.invalid/file',filename:'../a'},
    {url:'https://x.invalid/file',filename:'C:/a'},
    {url:'https://x.invalid/file',filename:'COM1.txt'},
    {url:'https://x.invalid/file',conflictAction:'overwrite'},
  ]) await assert.rejects(f.adapter.invoke(a,'download',[details]));
  assert.deepEqual(f.sources,[]);
  await assert.rejects(f.adapter.invoke(a,'search',[{}]),/owned download ID/);
  f.adapter.dispose();
});

test('generated exports require a live own extension document and reuse that initiator',async()=>{
  const f=fixture(), a=f.context('one','own-extension'), own='a'.repeat(32);
  const source={session:a.session};let current=true;
  const documentSource={contents:source,current:()=>current};
  a.runtimeId=own;
  const url='blob:chrome-extension://'+own+'/8426ae86-606e-4da6-9355-1fd71e4dfab2';
  await assert.rejects(f.adapter.invoke(a,'download',[{url}]),/live extension document/);
  await assert.rejects(f.adapter.invoke(a,'download',[{url:url.replace(own,'b'.repeat(32))}],documentSource),/live extension document/);
  const id=await f.adapter.invoke(a,'download',[{url}],documentSource);
  assert.equal(f.sources.length,0);
  assert.equal(f.nativeCalls.length,1);
  assert.equal(f.nativeCalls[0].options.generated,true);
  const row=f.rows.get(f.nativeCalls[0].id);
  Object.assign(row,{state:'completed',terminal:true,received:5});
  f.manager.emit('change');
  assert.equal((await f.adapter.invoke(a,'search',[{id}]))[0].fileSize,5);
  current=false;
  await assert.rejects(f.adapter.invoke(a,'download',[{url}],documentSource),/live extension document/);
  f.adapter.dispose();
});
