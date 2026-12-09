'use strict';

// Deliberately partial: direct web transfers with the existing native save
// prompt, live per-extension receipts, and no access to ordinary history.
function http(value) {
  let url;
  try { url = new URL(value); } catch { throw new Error('A direct web download URL is required.'); }
  if (typeof value !== 'string' || !['http:','https:'].includes(url.protocol) || url.username || url.password) {
    throw new Error('A direct web download URL without credentials is required.');
  }
  return url.href;
}
function suggestion(value) {
  if (value === undefined) return undefined;
  if (typeof value !== 'string' || !value || value.length > 240) throw new Error('A relative download filename is required.');
  const segments = value.split('/');
  if (segments.some(part=>!part || part==='.' || part==='..' ||
        /[\\:*?"<>|\u0000-\u001f]|[. ]$/.test(part) ||
        /^(?:con|prn|aux|nul|com[1-9¹²³]|lpt[1-9¹²³])(?:[.]|$)/iu.test(part))) {
    throw new Error('The download filename is not supported.');
  }
  // The native prompt owns the destination. Do not create directories
  // or let an extension choose an absolute filesystem path.
  return segments.at(-1);
}
function options(value, allowed) {
  if (!value || typeof value!=='object' || Array.isArray(value) ||
      Object.keys(value).some(key=>!allowed.includes(key))) throw new Error('Unsupported download options.');
  return value;
}
function snapshot(row,id,url) {
  const state = row.state==='completed'?'complete':row.terminal?'interrupted':'in_progress';
  return {
    id,state,url,filename:row.path,bytesReceived:row.received,totalBytes:row.total,
    ...(state==='complete'?{fileSize:row.received}:{}),
    ...(state==='interrupted'?{error:row.state==='cancelled'?'USER_CANCELED':'FILE_FAILED'}:{}),
  };
}

class ExtensionDownloads {
  constructor({manager,createSource,current,emit}) {
    this.manager=manager; this.createSource=createSource; this.current=current; this.emit=emit;
    this.scopes=new Map(); this.active=new Set(); this.next=0; this.closed=false;
    this.changed=()=>{for(const row of this.active) this.refresh(row);};
    manager.on('change',this.changed);
  }
  key(context){return context.identity+'\0'+context.id;}
  scope(context) {
    const key=this.key(context);
    let scope=this.scopes.get(key);
    if (!scope || scope.context.epoch!==context.epoch || scope.context.session!==context.session) {
      if(scope)this.revoke(scope.context);
      scope={context,rows:new Map(),pending:new Set()};this.scopes.set(key,scope);
    }
    return scope;
  }
  refresh(row) {
    if(!this.current(row.context)){this.active.delete(row);return;}
    const current=this.manager.read(row.nativeId,row.context.identity);
    if(!current){
      this.active.delete(row); row.scope.rows.delete(row.id); this.release(row);
      return;
    }
    const next=snapshot(current,row.id,row.url),previous=row.snapshot;
    row.snapshot=next;
    if(next.state!==previous.state || next.filename!==previous.filename){
      const delta={id:row.id};
      for(const name of ['state','filename','error'])if(next[name]!==previous[name])delta[name]={previous:previous[name],current:next[name]};
      this.emit(row.context,'downloads.onChanged',[delta]);
    }
    if(current.terminal){this.active.delete(row);this.release(row);}
  }
  release(row){if(row.source){row.source.close();row.source=null;}}
  revoke(context){
    const key=this.key(context),scope=this.scopes.get(key);
    if(!scope)return;
    this.scopes.delete(key);
    for(const pending of scope.pending) pending.close();
    for(const row of scope.rows.values()){
      this.active.delete(row);
      if(row.source){try{this.manager.action(row.nativeId,'cancel');}catch{} this.release(row);}
    }
  }
  async invoke(context,method,args,documentSource) {
    if(this.closed||!this.current(context))throw new Error('This extension download grant is no longer active.');
    if(args.length!==1)throw new Error('One download argument is required.');
    const scope=this.scope(context);
    if(method==='search'){
      const {id}=options(args[0],['id']);
      if(!Number.isSafeInteger(id)||id<1)throw new Error('Only a single extension-owned download ID can be queried.');
      const row=scope.rows.get(id);
      if(row)this.refresh(row);
      return scope.rows.has(id)?[{...row.snapshot}]:[];
    }
    if(method!=='download')throw new Error('Unsupported extension download API.');
    const details=options(args[0],['url','filename','saveAs','conflictAction']);
    const generated=typeof details.url==='string'&&details.url.startsWith('blob:');
    const generatedMatch=generated&&/^blob:chrome-extension:\/\/([a-p]{32})\/[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i.exec(details.url);
    if(generated&&(!documentSource?.current()||generatedMatch?.[1]!==context.runtimeId)){
      throw new Error('Generated files must belong to the live extension document that created them.');
    }
    const url=generated?details.url:http(details.url),name=suggestion(details.filename);
    if(details.saveAs!==undefined&&typeof details.saveAs!=='boolean')throw new Error('saveAs must be true or false.');
    if(details.conflictAction!==undefined&&details.conflictAction!=='uniquify')throw new Error('This host does not support automatic file replacement.');
    let count=scope.pending.size;
    for(const row of scope.rows.values())if(row.source) count++;
    if(count>=8)throw new Error('Finish a download in this identity before starting another.');
    for(const [id,row] of scope.rows){
      if(scope.rows.size<256)break;
      if(!row.source)scope.rows.delete(id); // Native browser history is untouched.
    }
    if(!Number.isSafeInteger(this.next+1))throw new Error('Extension download handles exhausted; restart the browser.');
    const id=++this.next;
    let source;
    try{
      source=generated?{contents:documentSource.contents,close:()=>{}}:this.createSource(context.session);
      scope.pending.add(source);
      const ownedSource=source;
      const nativeId=await this.manager.requestFrom(context.session,context.identity,source.contents,url,{
        suggestedFilename:name,generated,allowed:()=>!this.closed&&this.current(context)&&this.scopes.get(this.key(context))===scope&&(!generated||documentSource.current()),
      }).finally(()=>scope.pending.delete(ownedSource));
      if(!this.current(context)||this.scopes.get(this.key(context))!==scope){
        try{this.manager.action(nativeId,'cancel');}catch{}
        throw new Error('The extension no longer owns this download.');
      }
      const current=this.manager.read(nativeId,context.identity);
      if(!current)throw new Error('No native download receipt is available.');
      const row={context,id,nativeId,scope,url,snapshot:snapshot(current,id,url),source};
      scope.rows.set(id,row);source=null;
      if (!current.terminal) this.active.add(row); else this.release(row);
      return id;
    } finally {source?.close();}
  }
  dispose(){
    if(this.closed)return;
    this.closed=true;this.manager.removeListener('change',this.changed);
    for(const scope of this.scopes.values())this.revoke(scope.context);
  }
}
module.exports={ExtensionDownloads};
