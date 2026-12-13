// Fixture: real Pi Core and Codex adapter with the production hosted fetch
// wrapper. Only the receiver envelopes/FD0 task and its reply pipe are mocked.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import dgram from 'node:dgram';
import {readFileSync,writeFileSync} from 'node:fs';
import {createInterface} from 'node:readline';

// Exercise kernel denial before loading the adapter. The launcher blocks
// sockets even if the adapter falls back to something other than fetch.
const socket = dgram.createSocket('udp4');
const denial = await new Promise(resolve => {
  socket.once('error', e => resolve(e.code));
  socket.bind(0, '127.0.0.1', () => {socket.close(); resolve('unexpected-bound');});
});
assert.equal(denial, 'EPERM');
const [pi, adapter, spool] = process.argv.slice(2);
const core = JSON.parse(readFileSync(`${pi}/packages/agent/package.json`,'utf8'));
const ai = JSON.parse(readFileSync(`${pi}/packages/ai/package.json`,'utf8'));
assert.deepEqual([core.name,core.version,ai.name,ai.version],
  ['@earendil-works/pi-agent-core','1.5.2','@earendil-works/pi-ai','1.5.2']);
const {runAgentLoop} = await import(`${pi}/packages/agent/dist/agent-loop.js`);
const {streamSimple} = await import(`${pi}/packages/ai/dist/api/openai-codex-responses.js`);
const {governedFetch} = await import(adapter);
const lines = createInterface({input:process.stdin,crlfDelay:Infinity})[Symbol.asyncIterator]();
const receive = async () => {
  const {value,done} = await lines.next();
  if(done) throw Error('Host pipe closed');
  return JSON.parse(value);
};
const {task,schema,sessionId,invocationId,turnCorrelation,selected} = await receive();
const model = {...selected,baseUrl:'https://chatgpt.com/backend-api',input:['text'],reasoning:false};
const send = frame => process.stdout.write(JSON.stringify({...frame,schema,sessionId})+'\n');
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const spoolWrite = (name, bytes) => writeFileSync(`${spool}/${name}`,bytes,{flag:'wx'});
const marker = 'syntactic.'+Buffer.from(JSON.stringify({'https://api.openai.com/auth':{chatgpt_account_id:'nonsecret-marker'}})).toString('base64url')+'.nonsecret';
const system = {role:'system',content:'You are a Work Engine coding builder. Follow the released task within the admitted workspace capabilities.',timestamp:0};
const user = {role:'user',content:task,timestamp:1};
const signal = AbortSignal.timeout(4500);
let calls = 0;
let assistant;
send({type:'ready',tools:[],snapshot:{sessionId,idle:true},model});
await runAgentLoop([system,user],{messages:[],tools:[]},{model,convertToLlm:m=>m},e=>{
  if(e.type==='agent_end') assistant=e.messages.at(-1);
},signal,async (requestModel,context,options)=>{
  assert.equal(++calls,1);
  const id = 1;
  const contextBytes = Buffer.byteLength(JSON.stringify(context));
  const bytes = Buffer.from(JSON.stringify({messages:context.messages,agentMessages:[system,user]}));
  const path = 'ctx-1.json';
  spoolWrite(path,bytes);
  send({type:'coding_provider_request',id,invocationId,turnCorrelation,producer:`pi-${core.version}`,
    prompt_sha256:hash(task),requestModel:{id:requestModel.id,provider:requestModel.provider,contextWindow:requestModel.contextWindow},
    contextBytes,contextSpool:{path,bytes:bytes.length,sha256:hash(bytes)}});
  const grant = await receive();
  assert.deepEqual([grant.type,grant.id,grant.mode],['bridge_provider',id,'live']);
  const frames = {open:false,read:receive};
  const fetch = governedFetch({requestId:id,stream:grant.stream,bodyLimit:131072,spoolWrite,send,frames,check:()=>{
    if(Date.now() >= grant.consumptionDeadlineMs || signal.aborted) throw Error('fixture grant expired');
  }});
  return streamSimple(requestModel,context,{...options,apiKey:marker,transport:'sse',maxRetries:0,cacheRetention:'none',timeoutMs:3000,fetch});
});
assert.equal(assistant.stopReason,'stop');
assert.deepEqual(assistant.content.map(({type,text})=>({type,text})),[{type:'text',text:'synthetic subscription reply'}]);
send({type:'provider_complete',id:1,stopReason:assistant.stopReason,usage:assistant.usage});
send({type:'fixture_result',socketDenial:denial,calls,content:assistant.content,usage:assistant.usage});
process.stdin.destroy();
