'use strict';
// Runs in an ordinary isolated Electron fixture, never in the shipped main.
// Only the fixture's native event is assigned a predetermined output path;
// the production DownloadManager still requests its normal native chooser.
const {app,session,WebContentsView} = require('electron');
const {DownloadManager} = require('../../browser/downloads.cjs');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const http = require('node:http');
const path = require('node:path');
const root = process.env.NOXVIOLA_DOWNLOAD_FIXTURE_ROOT;
if (!root || !path.isAbsolute(root)) throw new Error('Select a fresh isolated fixture directory.');
app.setPath('userData',path.join(root,'profile'));

async function run() {
  const fixture = Buffer.from('<svg xmlns="http://www.w3.org/2000/svg" width="220" height="130"><rect fill="steelblue" width="220" height="130"/></svg>');
  const server = http.createServer((request,response)=>{
    if (request.url==='/go') return response.writeHead(302,{Location:'/media.svg'}).end();
    if (request.url==='/media.svg') return response.writeHead(200,{
      'Content-Type':'image/svg+xml','Content-Length':fixture.length,
      'Content-Disposition':'attachment; filename="fixture.svg"',
    }).end(fixture);
    return response.writeHead(404).end();
  });
  let owner, manager, timeout;
  const output = path.join(root,'fixture.svg');
  try {
    await new Promise((resolve,reject)=>{server.once('error',reject);server.listen(0,'127.0.0.1',resolve);});
    assert.equal(await fs.stat(output).catch(error=>error.code),'ENOENT','Fixture output must not preexist');
    const first = session.fromPartition('persist:download-fixture-first');
    const other = session.fromPartition('persist:download-fixture-second');
    owner = new WebContentsView({webPreferences:{session:first,sandbox:true,nodeIntegration:false,contextIsolation:true}});
    manager = new DownloadManager({directory:root,reveal:()=>{}});
    manager.attach(first,'test-first'); manager.attach(other,'test-second');
    const done = new Promise((resolve,reject)=>{
      first.once('will-download',(_event,item,source)=>{
        try {
          assert.equal(source,owner.webContents,'Native event must identify the dedicated initiator');
          assert.deepEqual(item.getURLChain(),[
            'http://127.0.0.1:'+server.address().port+'/go',
            'http://127.0.0.1:'+server.address().port+'/media.svg',
          ]);
          item.setSavePath(output);
          item.once('done',(_event,state)=>resolve(state));
        } catch (error) {item.cancel();reject(error);}
      });
      timeout=setTimeout(()=>reject(new Error('Native item did not finish within the fixture budget.')),15000);
    });
    const start = manager.requestFrom(first,'test-first',owner.webContents,
      'http://127.0.0.1:'+server.address().port+'/go');
    const [id,state] = await Promise.all([start,done]);
    const [row] = manager.list({identity:'test-first'});
    assert.equal(state,'completed'); assert.equal(row.state,'completed'); assert.equal(row.id,id);
    assert.equal(row.path,output); assert.deepEqual(await fs.readFile(output),fixture);
    assert.deepEqual(manager.list({identity:'test-second'}),[]);
    const proof = {nativeInitiator:true,redirectChain:true,completed:true,exactBytes:true,secondIdentityEmpty:true,electron:process.versions.electron};
    await fs.writeFile(path.join(root,'receipt.json'),JSON.stringify(proof)+'\n',{flag:'wx'});
    console.log(JSON.stringify(proof));
  } finally {
    clearTimeout(timeout); manager?.dispose(); owner?.webContents.close();
    server.closeAllConnections();
    await new Promise(resolve=>server.close(resolve));
  }
}

app.whenReady().then(run).then(()=>app.exit(0),async error=>{
  console.error(error);
  await fs.writeFile(path.join(root,'failure.txt'),String(error?.stack||error)+'\n',{flag:'wx'}).catch(()=>{});
  app.exit(1);
});
