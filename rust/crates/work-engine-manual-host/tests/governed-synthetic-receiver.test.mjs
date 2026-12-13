// Explicit offline Node/Pi integration fixture. No image, daemon or SDK
// installation. The caller selects an existing local Pi package checkout.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {mkdtempSync,readFileSync,readdirSync,rmSync} from 'node:fs';
import {join,resolve} from 'node:path';
import {createInterface} from 'node:readline';
import test from 'node:test';
import {fileURLToPath} from 'node:url';

const sdk=process.env.WORK_ENGINE_GOVERNED_FIXTURE_PI;
const prompt='Work Engine governed receiver transport fixture.';
const invocationId='a'.repeat(64),turnCorrelation='b'.repeat(64);
const receiver=fileURLToPath(new URL('../receiver/pi-coding.mjs',import.meta.url));

async function run(control){
 const output=mkdtempSync(join(resolve('.'),'.governed-test-'));
 try{
  const args=['--unshare-all','--die-with-parent','--new-session','--clearenv',
   '--ro-bind','/usr','/usr','--symlink','usr/lib','/lib','--symlink','usr/lib64','/lib64',
   '--proc','/proc','--dev','/dev','--tmpfs','/tmp','--dir','/workspace',
   '--setenv','HOME','/tmp','--setenv','PATH','/usr/bin','--setenv','PI_OFFLINE','1',
   ...(control==='unsealed-direct'?['--setenv','WE_DIRECT_RUNC_STDIN','1']:[]),
   '--ro-bind',sdk,'/stock/pi','--bind',output,'/export',
   '--symlink','/stock/pi/packages/coding-agent','/pi/node_modules/@earendil-works/pi-coding-agent',
   '--symlink','/stock/pi/node_modules/@earendil-works/pi-ai','/pi/node_modules/@earendil-works/pi-ai',
   '--symlink','/stock/pi/node_modules/typebox','/pi/node_modules/typebox',
   '--ro-bind',receiver,'/receiver/pi-coding.mjs','--chdir','/workspace',
   '/usr/bin/node','/receiver/pi-coding.mjs','--lifecycle-bridge','--governed-synthetic'];
  const child=spawn('/usr/bin/bwrap',args,{timeout:15000,killSignal:'SIGKILL'});
  const frames=[];
  let stderr='';
  child.stderr.setEncoding('utf8').on('data',s=>{stderr+=s;});
  // Keep the writer open through accepted consumption: exit must not depend on
  // Host EOF (the stock shim may itself hold a writer open).
  child.stdin.on('error',()=>{});
  const lines=createInterface({input:child.stdout});
  lines.on('line',line=>{
   const f=JSON.parse(line);frames.push(f);
   if(f.type!=='ready')return;
   const frame={type:'bridge_prompt',sessionId:f.sessionId,invocationId,turnCorrelation,prompt,workspaceTools:false,consumptionDeadlineMs:Date.now()+10000};
   if(control==='crossed')frame.sessionId='00000000-0000-4000-8000-000000000000';
   if(control==='expired')frame.consumptionDeadlineMs=1;
   if(control==='payload')frame.prompt+=' changed';
   if(control==='tools')frame.workspaceTools=true;
   if(control==='alternate')frame.type='bridge_replace';
   const lineBytes=JSON.stringify(frame)+'\n';
   child.stdin.write(control==='duplicate'?lineBytes+lineBytes:lineBytes);
  });
  const exit=await new Promise((resolve,reject)=>{child.on('error',reject);child.on('close',(code,signal)=>resolve({code,signal}));});
  const retained=readdirSync(output).map(name=>[name,JSON.parse(readFileSync(join(output,name),'utf8'))]);
  return {exit,stderr,frames,retained};
 }finally{rmSync(output,{recursive:true,force:true});}
}

test('pinned local Pi SDK consumes only one fixed bridge frame and exits without EOF',{skip:!sdk,timeout:20000},async()=>{
 const {exit,stderr,frames,retained}=await run('pass');
 assert.deepEqual(exit,{code:0,signal:null},JSON.stringify({stderr,frames}));
 assert.deepEqual(frames.map(f=>f.type),['ready','coding_history','complete']);
 const [ready,history,complete]=frames;
 assert.deepEqual(ready.tools,[]);
 assert.equal(ready.snapshot.idle,true);
 assert.equal(history.sessionId,ready.sessionId);
 assert.equal(history.snapshot.idle,true);
 assert.deepEqual(complete.counts,{providerRequests:0,resets:0});
 const [[name,branchProof],[finalName,finalHistory]]=retained.sort(([a],[b])=>a.localeCompare(b));
 assert.equal(name,`coding-history-${invocationId}.json`);
 assert.equal(finalName,'coding-native-history.json');
 assert.equal(finalHistory.sessionId,ready.sessionId);
 assert.deepEqual(branchProof.branch,history.branch);
 const markers=history.branch.filter(e=>!['model_change','thinking_level_change'].includes(e.type));
 assert.equal(markers.length,1);
 assert.equal(markers[0].type,'custom_message');
 assert.equal(markers[0].customType,'work-engine.governed-synthetic.v1');
 assert.equal(markers[0].content,prompt);
 assert.deepEqual(markers[0].details,{invocationId,turnCorrelation,prompt_sha256:createHash('sha256').update(prompt).digest('hex')});
 assert.equal(branchProof.header.id,ready.sessionId);
 assert.equal(branchProof.header.cwd,'/workspace');
 assert.equal(branchProof.leafId,markers[0].id);
 assert.equal(markers[0].display,false);
 assert.deepEqual(finalHistory.entries,history.branch);
 assert.equal(finalHistory.messages.length,1);
 assert.equal(finalHistory.messages[0].role,'custom');
 assert.equal(finalHistory.messages[0].content,prompt);
 assert.deepEqual(finalHistory.messages[0].details,markers[0].details);
});

test('direct receiver refuses a non-sealed inherited descriptor before Held',{skip:!sdk,timeout:20000},async()=>{
 const {exit,stderr,frames,retained}=await run('unsealed-direct');
 assert.notEqual(exit.code,0);
 assert.match(stderr,/direct pipe not sealed/);
 assert.deepEqual(frames,[]);
 assert.deepEqual(retained,[]);
});

for(const control of ['crossed','expired','payload','tools','alternate','duplicate']){
 test(`synthetic bridge refuses ${control} without a consumption record`,{skip:!sdk,timeout:20000},async()=>{
  const {exit,stderr,frames,retained}=await run(control);
  assert.deepEqual(exit,{code:2,signal:null},JSON.stringify({stderr,frames}));
  assert.equal(frames[0].type,'ready');
  assert.equal(frames.some(f=>f.type==='error'),true);
  assert.equal(frames.some(f=>f.type==='coding_history'||f.type==='complete'),false);
  assert.deepEqual(retained,[]);
 });
}
