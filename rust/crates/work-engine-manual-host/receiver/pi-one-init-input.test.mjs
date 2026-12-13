import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {PassThrough,Readable} from 'node:stream';
import test from 'node:test';
import {checkMetadata,readOneAuthorizedTask} from './pi-one-init-input.mjs';

const hash=s=>createHash('sha256').update(s).digest('hex');
const sessionId='00000000-0000-0000-0000-000000000000';
const selection=checkMetadata({attemptId:'a'.repeat(64),operationId:'b'.repeat(64),sha256:hash('task\ný'),byteBound:16,workspaceTools:true,deadlineMs:21});
const task={type:'bridge_prompt',sessionId,invocationId:selection.operationId,prompt:'task\ný',workspaceTools:true,consumptionDeadlineMs:20,turnCorrelation:hash(JSON.stringify(['work-engine.direct-runc.turn.v1',selection.attemptId,selection.operationId,sessionId]))};
const encode=(v=task)=>Buffer.from(JSON.stringify(v)+'\n');
const read=(chunks,now=10)=>readOneAuthorizedTask(Readable.from(chunks),sessionId,selection,()=>now);

test('task uses exact bytes and the one writer must close first',async()=>{
 const input=new PassThrough();
 let consumed=false;
 const result=readOneAuthorizedTask(input,sessionId,selection,()=>10).then(f=>{consumed=true;return f;});
 const bytes=encode();input.write(bytes.subarray(0,17));input.write(bytes.subarray(17));
 await new Promise(setImmediate);
 assert.equal(consumed,false);
 input.end();assert.deepEqual(await result,{frame:task,input:{frameSha256:hash(bytes),frameBytes:bytes.length}});
});

test('FD0 refuses relay, crossed bindings, partial, duplicated, oversize, bad UTF-8 and expired input',async()=>{
 for(const update of [{type:'tool_result'},{type:'bridge_replace'},{type:'bridge_close'},{prompt:'other'},{sessionId:'other'},{invocationId:'c'.repeat(64)},{turnCorrelation:'f'.repeat(64)},{workspaceTools:false},{consumptionDeadlineMs:22},{extra:1}]){
  await assert.rejects(read([encode({...task,...update})]));
 }
 const raw=encode();
 for(const chunks of [[],[raw.subarray(0,-1)],[raw,raw],[Buffer.alloc(4097)],[Buffer.from([0xff,10])]])await assert.rejects(read(chunks));
 await assert.rejects(read([raw],20));
 assert.throws(()=>checkMetadata({...selection,task:task.prompt}));
 assert.throws(()=>checkMetadata({...selection,byteBound:4096}));
});
