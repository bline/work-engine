// Minimal native SDK interoperability. Host owns dispatch and checked retention.
// No real access material, discovery or network permission. Native tools write only volatile isolated scratch.
import {createHash} from 'node:crypto';
import {zstdDecompressSync} from 'node:zlib';
import fs from 'node:fs';
import net from 'node:net';
import {syncBuiltinESMExports} from 'node:module';
const MAX=2*1024*1024;

// Host-relayed response for one fetch, under one immutable stream identity.
// The head is awaited here; an abort while waiting sends cancel(1). Body reads
// are consumer-driven (one host chunk per pull). A cancel may overtake an
// outstanding read (head or pull) and then owns the frame reader until the
// host confirms it, whatever terminal or head frame crossed it. After a host
// terminal frame the consumer acknowledges exactly once.
export function openResponse({id,sendRaw,read,idleMs=0,onIdle=()=>{},onSettled=()=>{},signal}){
 const key=JSON.stringify(id.binding);
 const env=(type,data)=>({type,binding:id.binding,sequence:id.sequence,stream:id.stream,...data});
 const mine=f=>{if(JSON.stringify(f.binding)!==key||f.sequence!==id.sequence||f.stream!==id.stream)throw Error('foreign_frame');return f;};
 let ordinal=0,done=false,inflight=null,cancelling=null;
 const settle=()=>{done=true;onSettled();};
 const crossing=['response-head','response-chunk','response-end','response-failure','response-unavailable'];
 const release=()=>{if(done)return Promise.resolve();if(cancelling)return cancelling;
   cancelling=(async()=>{const my=++ordinal;await sendRaw(env('cancel',{ordinal:my}));
     let f=inflight?await inflight.catch(()=>null):null;
     for(;;){if(f&&f.type==='response-cancelled'&&f.ordinal===my)break;
       if(f&&!crossing.includes(f.type))throw Error('stream_frame');
       f=mine(await read());}
     settle();})();return cancelling;};
 const terminal=async(f,c)=>{settle();const ack=sendRaw(env('ack',{ordinal:++ordinal}));
   if(f.type==='response-end')c?.close();else{const e=Error('relay_'+f.code);if(c)c.error(e);else{await ack;throw e;}}await ack;};
 const body=new ReadableStream({
   async pull(c){if(done||cancelling)return;const my=++ordinal;await sendRaw(env('pull',{ordinal:my}));
     const idle=idleMs?setTimeout(onIdle,idleMs):null;
     inflight=read().then(mine);let f;try{f=await inflight;}finally{clearTimeout(idle);inflight=null;}
     if(cancelling)return;
     if(f.ordinal!==my)throw Error('foreign_frame');
     if(f.type==='response-chunk'){c.enqueue(new Uint8Array(Buffer.from(f.body,'base64')));}
     else if(f.type==='response-end'||f.type==='response-failure'){await terminal(f,c);}
     else{const e=Error('stream_frame');release().catch(()=>{});throw e;}},
   cancel(){return release();}
 },{highWaterMark:0});
 const onAbort=()=>{release().catch(()=>{});};
 signal?.addEventListener('abort',onAbort,{once:true});
 const response=(async()=>{
   if(signal?.aborted)onAbort();
   inflight=read().then(mine);let f;
   try{f=await inflight;}finally{inflight=null;signal?.removeEventListener('abort',onAbort);}
   if(cancelling){await cancelling;throw Error('Request was aborted');}
   if(f.type==='response-unavailable'){settle();throw Error('route_unavailable_'+f.code);}
   if(f.type==='response-failure'&&f.ordinal===0){await terminal(f,null);}
   if(f.type!=='response-head'||!Number.isInteger(f.status)){settle();throw Error('response_head');}
   return new Response(body,{status:f.status,headers:{'content-type':'text/event-stream'}});
 })();
 return {response,release};
}
// Pi AI translates protocol bytes; only the Host can examine, authorize,
// attach credentials and dispatch this fetch. No network fallback is available.
export function governedFetch({requestId,stream,bodyLimit,check,spoolWrite,send,frames}){
 let used=false;
 return async(url,init)=>{
   check();
   if(used||frames.open)throw Error('hosted fetch already used');
   used=true;
   let body=typeof init.body==='string'?Buffer.from(init.body):Buffer.from(init.body??[]);
   const headers=Object.fromEntries(new Headers(init.headers));
   // Codex SSE may arrive zstd-compressed; the Host validates plain JSON.
   if(headers['content-encoding']==='zstd'){
     body=zstdDecompressSync(body,{maxOutputLength:bodyLimit+1});
     delete headers['content-encoding'];
   }else if(headers['content-encoding']!==undefined)throw Error('hosted request encoding');
   if(body.length>bodyLimit)throw Error('hosted request bound');
   frames.open=true;
   let payload;
   if(spoolWrite){
     const path=`body-${requestId}.bin`;
     spoolWrite(path,body);
     payload={bodySpool:{path,sha256:createHash('sha256').update(body).digest('hex'),bytes:body.length}};
   }else payload={body:body.toString('base64')};
   send({type:'provider_fetch',id:requestId,binding:stream.binding,sequence:stream.sequence,stream:stream.stream,url:String(url),method:init.method,headers,...payload});
   return openResponse({id:stream,sendRaw:async v=>send(v),read:()=>frames.read(),signal:init.signal,
     onSettled:()=>{frames.open=false;frames.queue=[];}}).response;
 };
}
// Runs only as the container entrypoint; importing for tests has no effects.
if(import.meta.url==='file:///receiver.mjs')await main();
async function main(){
const observation={writeAttempts:[],networkAttempts:0,streamIdleAborts:0};
net.Socket.prototype.connect=function(){observation.networkAttempts++;throw Error('native_network_refused');};
globalThis.fetch=()=>{observation.networkAttempts++;throw Error('global_fetch_refused');};
syncBuiltinESMExports();
let buffer=Buffer.alloc(0),waiting=null,ended=false;
process.stdin.on('data',b=>{buffer=Buffer.concat([buffer,b]);if(buffer.length>MAX+4){process.exit(3);}pump();});
process.stdin.on('end',()=>{ended=true;pump();});
function pump(){if(!waiting)return;if(buffer.length>=4){const n=buffer.readUInt32BE();if(n===0||n>MAX)process.exit(3);if(buffer.length>=4+n){const b=buffer.subarray(4,4+n);buffer=buffer.subarray(4+n);const w=waiting;waiting=null;try{w.resolve(JSON.parse(b));}catch{w.reject(Error('frame_json'));}return;}}if(ended){waiting.reject(Error('frame_eof'));waiting=null;}}
function read(){if(waiting)throw Error('concurrent_read');return new Promise((resolve,reject)=>{waiting={resolve,reject};pump();});}
// Any open host response stream is released before another envelope, so the
// host relay never observes an interleaved frame.
let open=null;
async function send(v){if(open){const o=open;open=null;await o.release();}await sendRaw(v);}
async function sendRaw(v){const b=Buffer.from(JSON.stringify(v));if(b.length>MAX)throw Error('frame_bound');const h=Buffer.alloc(4);h.writeUInt32BE(b.length);await new Promise((r,j)=>process.stdout.write(Buffer.concat([h,b]),e=>e?j(e):r()));}
let bind,seq=0,stream=0,streamIdleMs=0,headTimeoutMs=60000,session;
const envelope=(type,data={})=>({type,binding:bind,sequence:seq,stream,...data});
const observe=()=>({...observation,scratch:fs.readdirSync("/scratch",{recursive:true})});
function joined(v,type){if(v.type!==type||JSON.stringify(v.binding)!==JSON.stringify(bind)||v.sequence!==seq||v.stream!==stream)throw Error('foreign_frame');}
try {
 const init=await read();if(init.type!=='init'||init.binding?.profile!=='pi-native-inmemory-sse-v1'||init.binding?.generation!==1||init.sequence!==0||init.stream!==0)throw Error('init');bind=init.binding;streamIdleMs=Number.isInteger(init.streamIdleMs)?init.streamIdleMs:0;headTimeoutMs=Number.isInteger(init.headTimeoutMs)?init.headTimeoutMs:60000;
 const {createAgentSession,DefaultResourceLoader,ModelRuntime,SessionManager,SettingsManager,createWriteTool,createBashTool}=await import('/pi/node_modules/@earendil-works/pi-coding-agent/dist/index.js');
 const manager=SessionManager.inMemory('/scratch',{id:bind.session});
 const settings=SettingsManager.inMemory({compaction:{enabled:false},retry:{enabled:false},cacheWarming:'off',transport:'sse'});
 const loader=new DefaultResourceLoader({cwd:'/scratch',agentDir:'/scratch/empty',settingsManager:settings,noExtensions:true,disabledBuiltinExtensions:['mcp'],noSkills:true,noPromptTemplates:true,noThemes:true,noContextFiles:true});await loader.reload();
 const marker='syntactic.'+Buffer.from(JSON.stringify({'https://api.openai.com/auth':{chatgpt_account_id:'nonsecret-marker'}})).toString('base64')+'.nonsecret';
 const reject=async()=>{throw Error('credential_mutation');};
 const credentials={read:async p=>p==='openai-codex'?{type:'oauth',access:marker,refresh:'',expires:4102444800000,accountId:'nonsecret-marker'}:undefined,list:async()=>[{providerId:'openai-codex',type:'oauth'}],modify:reject,delete:reject};
 const runtime=await ModelRuntime.create({credentials,modelsPath:null,allowModelNetwork:false,refreshOnCreate:false});
 const model=runtime.getModel('openai-codex','gpt-6-luna');if(!model||model.api!=='openai-codex-responses')throw Error('model');
 let toolOrdinal=0;
 const tools=[createWriteTool('/scratch'),createBashTool('/scratch',{shellPath:'/bin/bash',exposeSessionEnvironment:false})];
 for(const tool of tools){const execute=tool.execute.bind(tool);tool.execute=async(id,parameters,signal,onUpdate,ctx)=>{
   const ordinal=++toolOrdinal;
   await send(envelope('tool',{id,name:tool.name,parameters,toolOrdinal:ordinal}));
   const grant=await read();joined(grant,'tool-grant');
   if(grant.id!==id||grant.toolOrdinal!==ordinal||grant.allow!==true)throw Error('tool_denied');
   // The host's exact-call capability is consumed here, immediately before the
   // actual SDK builtin. No native tool starts before this handshake.
   const result=await execute(id,parameters,signal,onUpdate,ctx);
   await send(envelope('tool-observed',{id,name:tool.name,toolOrdinal:ordinal,result}));
   return result;
 };}
 ({session}=await createAgentSession({cwd:'/scratch',agentDir:'/scratch/empty',sessionManager:manager,settingsManager:settings,resourceLoader:loader,modelRuntime:runtime,model,thinkingLevel:'off',noTools:'builtin',tools:['write','bash'],customTools:tools}));
 // Keep the actual native stream function and parser; inject only fetch transport.
 const original=runtime.streamSimple.bind(runtime);
 runtime.streamSimple=(m,c,o)=>original(m,c,{...o,transport:'sse',maxRetries:0,timeoutMs:headTimeoutMs,cacheRetention:'none',fetch:async(url,req)=>{
   stream++;const body=typeof req.body==='string'?Buffer.from(req.body):Buffer.from(req.body);if(body.length>131072)throw Error('request_bound');
   await send(envelope('fetch',{url:String(url),method:req.method,headers:Object.fromEntries(req.headers),body:body.toString('base64')}));
   // The response identity is fixed here; a later fetch cannot change it.
   let handle;handle=openResponse({id:{binding:bind,sequence:seq,stream},sendRaw,read,idleMs:streamIdleMs,signal:req.signal,
     onIdle:()=>{observation.streamIdleAborts++;session.abort();},onSettled:()=>{if(open===handle)open=null;}});
   open=handle;return handle.response;
 }});
 await send(envelope('ready',{sessionId:session.sessionId,header:manager.getHeader(),tools:session.getActiveToolNames(),observation:observe()}));
 for(;;){const op=await read();if(op.type==='close'){await session.dispose();await send(envelope('closed',{observation:observe()}));process.stdin.destroy();break;}seq++;stream=0;joined(op,'prompt');await session.prompt(op.prompt);await send(envelope('snapshot',{sessionId:session.sessionId,header:manager.getHeader(),entries:manager.getEntries(),leaf:manager.getLeafId(),messages:session.messages,exports:fs.existsSync('/scratch/dist.mjs')?[{name:'dist.mjs',data:fs.readFileSync('/scratch/dist.mjs').toString('base64')}]:[],observation:observe()}));}
}catch{try{await send(envelope('failure',{code:'native_refused',observation}));}catch{}process.exitCode=2;process.stdin.destroy();}
}
