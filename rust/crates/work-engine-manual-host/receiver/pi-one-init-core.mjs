// Direct-runc A11 only. Core owns one in-memory conversation; Work Engine
// owns release, workspace execution, provider effects and settlement.
import {createHash,randomUUID} from 'node:crypto';
import {closeSync,constants,fstatSync,fsyncSync,openSync,readFileSync,writeFileSync} from 'node:fs';
import {Socket} from 'node:net';
import {TextDecoder} from 'node:util';
import {checkMetadata,readOneAuthorizedTask} from './pi-one-init-input.mjs';
import {governedFetch} from './pi-native-tools.mjs';

const schema='work-engine.pi-coding-hosted-battery.v1';
const historyFormat='work-engine.pi-agent-core.one-init.v1';
const instructions='You are a Work Engine coding builder. Follow the released task within the admitted workspace capabilities.';
const marker='syntactic.'+Buffer.from(JSON.stringify({'https://api.openai.com/auth':{chatgpt_account_id:'nonsecret-marker'}})).toString('base64url')+'.nonsecret';
const frameBytes=65536, observationBytes=1024*1024, bodyBytes=16*1024*1024;
const responseTypes=new Set(['response-head','response-chunk','response-end','response-failure','response-unavailable','response-cancelled']);
const sha=bytes=>createHash('sha256').update(bytes).digest('hex');
const positive=n=>Number.isSafeInteger(n)&&n>0;
const decoder=new TextDecoder('utf-8',{fatal:true,ignoreBOM:true});

// Only the pinned local packages. No Coding Agent, ModelRuntime, resource
// discovery, auth store or provider registry participates in this path.
export async function localCore(packages){
 for(const name of ['pi-agent-core','pi-ai']){
  const manifest=JSON.parse(readFileSync(`${packages}/${name}/package.json`,'utf8'));
  if(manifest.name!==`@earendil-works/${name}`||manifest.version!=='1.5.2')throw Error('one-init Pi package mismatch');
 }
 const {runAgentLoop}=await import(`${packages}/pi-agent-core/dist/agent-loop.js`);
 const {streamSimple}=await import(`${packages}/pi-ai/dist/api/openai-codex-responses.js`);
 return {runAgentLoop,streamSimple,producer:'pi-1.5.2'};
}

// Frame engine shared with the inert offline composition fixture. The real
// entry below supplies only the fixed private FDs, public metadata and spool.
export async function runOneInit({config,core,control,openTask,observeInput,sendBytes,spoolWrite}){
 const abort=new AbortController(),signal=abort.signal;
 let task,deadline,active=false,closing=false,waiter=null,readResponse=null,sequence=0,sid;
 let queue=[],remainder=Buffer.alloc(0);
 const state={messages:[],tools:[]};
 // The Host catalog projection need not carry Pi's input modalities. This
 // receiver can produce only text (including its single workspace result).
 const model={...config?.selected,input:['text']};
 const emit=fields=>{
  const frame={schema,sessionId:sid,...fields};
  let bytes=Buffer.from(JSON.stringify(frame)+'\n');
  if(bytes.length>frameBytes){
   if(!['coding_history','native_event'].includes(frame.type)||bytes.length>observationBytes)throw Error('one-init output frame bound');
   const n=++sequence,path=`observation-${n}.json`;
   spoolWrite(path,bytes);
   bytes=Buffer.from(JSON.stringify({schema,sessionId:sid,type:frame.type,observationSequence:n,observationSpool:{path,bytes:bytes.length,sha256:sha(bytes)}})+'\n');
  }
  sendBytes(bytes);
 };
 const fail=()=>{
  if(signal.aborted||closing)return;
  abort.abort(Error('one-init relay refused'));
  task?.destroy();
  waiter?.reject(signal.reason);
  readResponse?.reject(signal.reason);
 };
 const frames={open:false,get queue(){return queue;},set queue(v){queue=v;},read(){
  if(signal.aborted)return Promise.reject(signal.reason);
  if(readResponse)throw Error('one-init concurrent response read');
  if(queue.length)return Promise.resolve(queue.shift());
  return new Promise((resolve,reject)=>{readResponse={resolve,reject};});
 }};
 const accept=line=>{
  const value=JSON.parse(decoder.decode(line));
  if(!active||signal.aborted)throw Error('one-init relay outside active turn');
  if(responseTypes.has(value?.type)&&frames.open){
   if(readResponse){const r=readResponse;readResponse=null;r.resolve(value);}
   else if(queue.length<2)queue.push(value);
   else throw Error('one-init unexpected queued response');
  }else if(waiter&&value?.type===waiter.type&&value.id===waiter.id&&
    (value.type==='tool_result'||value.sessionId===sid)){
   const w=waiter;waiter=null;w.resolve(value);
  }else throw Error('one-init unexpected relay frame');
 };
 const data=bytes=>{
  try{
   if(!Buffer.isBuffer(bytes))throw Error('one-init relay requires bytes');
   for(let pos=0;pos<bytes.length;){
    const newline=bytes.indexOf(10,pos),end=newline<0?bytes.length:newline;
    const part=bytes.subarray(pos,end);
    if(remainder.length+part.length>131072)throw Error('one-init input frame bound');
    const line=remainder.length?Buffer.concat([remainder,part]):part;
    if(newline<0){remainder=line;break;}
    remainder=Buffer.alloc(0);
    accept(line);
    pos=end+1;
   }
  }catch{fail();}
 };
 const check=until=>{
  if(signal.aborted)throw signal.reason;
  if(!positive(until)||Date.now()>=until)throw Error('one-init consumption deadline');
 };
 const exchange=(envelope,type)=>new Promise((resolve,reject)=>{
  if(waiter||frames.open)throw Error('one-init concurrent effect');
  waiter={type,id:envelope.id,resolve,reject};
  emit(envelope);
 });
 const snapshot=idle=>({sessionId:sid,idle,observedMs:Date.now(),observedAt:new Date().toISOString(),
  model:{id:model.id,provider:model.provider,contextWindow:model.contextWindow},usage:null});
 try{
  if(config?.schema!==schema||Object.hasOwn(config,'task')||config.provider!=='openai-codex'||config.model!=='gpt-6-luna'||
    model?.id!==config.model||model.provider!==config.provider||model.api!=='openai-codex-responses'||model.baseUrl!=='https://chatgpt.com/backend-api'||
    !positive(model.contextWindow)||!positive(model.maxTokens)||!positive(config.deadline*1000)||!positive(config.maxRequests)||
    !positive(config.maxContextBytes)||config.allowBackground!==false||config.maxResets!==0)throw Error('one-init receiver profile refused');
  const selection=checkMetadata(config.authorizedTask);
  if(selection.deadlineMs>config.deadline*1000||(selection.workspaceTools&&config.allowShell!==true))throw Error('one-init task metadata exceeds profile');
  check(selection.deadlineMs);
  const directStdin=observeInput();
  sid=randomUUID();
  control.on('error',fail).on('end',fail).on('close',fail).on('data',data);
  const arm=until=>{
   clearTimeout(deadline);
   deadline=setTimeout(fail,Math.min(0x7fffffff,Math.max(1,until-Date.now())));
  };
  arm(selection.deadlineMs);
  const {id,provider,api,contextWindow,maxTokens,cost}=model;
  emit({type:'ready',historyFormat,tools:[],snapshot:snapshot(true),directStdin,model:{id,provider,api,contextWindow,maxTokens,cost}});
  // Nothing has opened the read side of FD0 until this task-free Ready cut.
  task=openTask();
  const {frame:op,input}=await readOneAuthorizedTask(task,sid,selection);
  const until=op.consumptionDeadlineMs;
  check(until);
  arm(until);
  active=true;
  const seenToolIds=new Set();
  if(op.workspaceTools)state.tools=[{
   name:'workspace_exec',label:'Workspace command',executionMode:'sequential',
   description:'Execute one shell command in the separate disposable network-disabled workspace. The repository clone is at /workspace; commits there persist. The offline Rust toolchain and locked dependencies are read-only at /toolchain. Use CARGO_HOME=/toolchain/cargo-home and cargo --offline, and scope builds to the target crate.',
   parameters:{type:'object',properties:{command:{type:'string'}},required:['command'],additionalProperties:false},
   async execute(id,args){
    check(until);
    if(typeof id!=='string'||!id||id.length>=128||seenToolIds.has(id)||typeof args?.command!=='string'||
       !args.command.trim()||Buffer.byteLength(args.command)>8192||args.command.includes('\0'))throw Error('one-init tool call refused');
    seenToolIds.add(id);
    const result=await exchange({type:'tool_request',id,command:args.command},'tool_result');
    check(until);
    if(typeof result.ok!=='boolean'||typeof result.output!=='string')throw Error('one-init tool result malformed');
    return {content:[{type:'text',text:result.output}],details:{hostReportedSuccess:result.ok}};
   },
  }];
  let calls=0,agentMessages;
  const stream=async(requestModel,context,options)=>{
   check(until);
   const id=++calls,contextBytes=Buffer.byteLength(JSON.stringify(context));
   if(!active||requestModel!==model||id>config.maxRequests||contextBytes>config.maxContextBytes||!agentMessages)throw Error('one-init logical request bound');
   const doc=Buffer.from(JSON.stringify({messages:context.messages,agentMessages}));
   if(doc.length>observationBytes)throw Error('one-init context observation bound');
   const path=`ctx-${id}.json`;
   spoolWrite(path,doc);
   const grant=await exchange({type:'coding_provider_request',id,producer:core.producer,
    invocationId:op.invocationId,turnCorrelation:op.turnCorrelation,prompt_sha256:selection.sha256,
    requestModel:{id:model.id,provider:model.provider,contextWindow:model.contextWindow},usage:null,contextBytes,
    contextSpool:{path,bytes:doc.length,sha256:sha(doc)}},'bridge_provider');
   const stream=grant.stream;
   if(grant.mode!=='live'||!positive(grant.consumptionDeadlineMs)||!positive(grant.headTimeoutMs)||
     !stream?.binding||typeof stream.binding!=='object'||!positive(stream.sequence)||!positive(stream.stream))throw Error('one-init grant refused');
   const effectUntil=Math.min(until,grant.consumptionDeadlineMs);
   check(effectUntil);
   const response=core.streamSimple(model,context,{apiKey:marker,identity:options.identity,signal,
    transport:'sse',maxRetries:0,cacheRetention:'none',timeoutMs:Math.min(grant.headTimeoutMs,effectUntil-Date.now()),
    fetch:governedFetch({requestId:id,stream,bodyLimit:bodyBytes,check:()=>check(effectUntil),spoolWrite,send:emit,frames})});
   return {result:()=>response.result(),async *[Symbol.asyncIterator](){
    for await(const event of response){
     if(event.type==='done'||event.type==='error'){
      const message=event.type==='done'?event.message:event.error;
      check(effectUntil);
      if(frames.open)throw Error('one-init response not retired');
      emit({type:'provider_complete',id,stopReason:message.stopReason,usage:message.usage});
     }
     yield event;
    }
   }};
  };
  const sys={role:'system',content:instructions,timestamp:Date.now()};
  const user={role:'user',content:op.prompt,timestamp:Date.now()};
  const messages=await core.runAgentLoop([sys,user],state,{
   model,convertToLlm:m=>m,prepareRequest:({context})=>{agentMessages=context.messages;},
  },event=>{
   check(until);
   if(event.type==='tool_execution_end'&&event.isError)throw Error('one-init tool evidence unsettled');
   if(event.type!=='message_update')emit({type:'native_event',event});
  },signal,stream);
  check(until);
  if(waiter||frames.open||readResponse||queue.length||remainder.length||!calls||messages.at(-1)?.role!=='assistant'||messages.at(-1)?.stopReason!=='stop')throw Error('one-init Core turn unsettled');
  const history={type:'coding_history',historyFormat,producer:core.producer,sessionId:sid,invocationId:op.invocationId,
   messages,snapshot:snapshot(true),oneInitInput:{...input,turnCorrelation:op.turnCorrelation,consumptionDeadlineMs:until}};
  const counts={providerRequests:calls,resets:0};
  const finalDoc={schema,historyFormat,producer:core.producer,provider:model.provider,model:model.id,sessionId:sid,messages,counts};
  for(const [name,value] of [[`coding-history-${op.invocationId}.json`,history],['coding-native-history.json',finalDoc]]){
   const bytes=Buffer.from(JSON.stringify(value)+'\n');
   if(bytes.length>observationBytes)throw Error('one-init terminal observation bound');
   spoolWrite(name,bytes);
  }
  check(until);
  emit(history);
  // Natural exit must not race the Host applying terminal history and
  // independently sealing the tool slot. FD3 receipt carries no effect grant.
  await exchange({type:'complete',id:op.invocationId,historyFormat,provider:model.provider,counts},'bridge_terminal');
  check(until);
  if(remainder.length)throw Error('one-init trailing relay bytes');
  active=false;
 }catch(cause){
  fail();
  if(sid)emit({type:'error',message:'Pi Core one-init refused'});
  throw new Error('Pi Core one-init refused',{cause});
 }finally{
  closing=true;
  clearTimeout(deadline);
  task?.destroy();control.destroy();
 }
}

function checkPipes(){
 const task=fstatSync(0,{bigint:true}),control=fstatSync(3,{bigint:true});
 const sealed=m=>m.isFIFO()&&m.uid===0n&&(m.mode&0o7777n)===0n;
 if(!sealed(task)||!sealed(control)||(control.dev===task.dev&&control.ino===task.ino))throw Error('one-init pipes not distinct and sealed');
 const denied=[];
 for(const path of ['/proc/self/fd/0','/dev/stdin']){
  let fd;
  try{fd=openSync(path,constants.O_WRONLY|constants.O_NONBLOCK);}catch(e){
   if(!['EACCES','EPERM'].includes(e.code)&&!(path==='/dev/stdin'&&e.code==='ENOENT'))throw e;
   denied.push(e.code);continue;
  }
  closeSync(fd);throw Error('direct pipe write reopen was possible');
 }
 return {device:String(task.dev),inode:String(task.ino),denied};
}

if(import.meta.url==='file:///receiver/pi-one-init-core.mjs'){
 try{
  if(process.argv.length!==2||process.env.PI_OFFLINE!=='1'||process.env.WE_DIRECT_RUNC_STDIN!=='1')throw Error('one-init entry refused');
  globalThis.fetch=async()=>{throw Error('ambient fetch forbidden in one-init');};
  const directStdin=checkPipes();
  const core=await localCore('/pi/node_modules/@earendil-works');
  const config=JSON.parse(readFileSync('/profile/job.json','utf8'));
  await runOneInit({config,core,control:new Socket({fd:3,readable:true,writable:false}),
   openTask:()=>new Socket({fd:0,readable:true,writable:false}),observeInput:()=>directStdin,
   sendBytes:bytes=>process.stdout.write(bytes),spoolWrite:(name,bytes)=>{
    const fd=openSync(`/spool/${name}`,'wx',0o600);
    try{writeFileSync(fd,bytes);fsyncSync(fd);}finally{closeSync(fd);}
   }});
 }catch{process.exitCode=2;}
}
