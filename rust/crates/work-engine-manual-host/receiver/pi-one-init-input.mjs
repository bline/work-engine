// Private direct-runc input. FD0 has exactly one bounded task frame and EOF.
// The caller owns the distinct relay reader; it cannot enqueue a task.
import {createHash} from 'node:crypto';
import {TextDecoder} from 'node:util';

const atomicInputBytes=4096;
const sha=/^[a-f0-9]{64}$/;
const fields='consumptionDeadlineMs,invocationId,prompt,sessionId,turnCorrelation,type,workspaceTools';

export async function readOneAuthorizedTask(input,sessionId,selection,now=Date.now){
 const chunks=[];let length=0;
 for await(const chunk of input){
  if(!Buffer.isBuffer(chunk)||(length+=chunk.length)>atomicInputBytes)throw Error('one-init task bound exceeded');
  chunks.push(chunk);
 }
 const bytes=Buffer.concat(chunks,length);
 if(!length||bytes.indexOf(10)!==length-1)throw Error('one-init requires exactly one task line and EOF');
 const frame=JSON.parse(new TextDecoder('utf-8',{fatal:true,ignoreBOM:true}).decode(bytes.subarray(0,-1)));
 // The UTF-8 serializer is the Host's bounded atomic writer. All provenance
 // here is selected metadata, not facts supplied by the relay or Pi SDK.
 if(!frame||Object.keys(frame).sort().join(',')!==fields||frame.type!=='bridge_prompt'||frame.sessionId!==sessionId||
    frame.invocationId!==selection.operationId||!sha.test(frame.invocationId)||
    frame.turnCorrelation!==createHash('sha256').update(JSON.stringify(['work-engine.direct-runc.turn.v1',selection.attemptId,selection.operationId,sessionId])).digest('hex')||
    typeof frame.prompt!=='string'||!frame.prompt||Buffer.byteLength(frame.prompt)>selection.byteBound||
    createHash('sha256').update(frame.prompt).digest('hex')!==selection.sha256||
    typeof selection.workspaceTools!=='boolean'||frame.workspaceTools!==selection.workspaceTools||
    !Number.isSafeInteger(frame.consumptionDeadlineMs)||frame.consumptionDeadlineMs>selection.deadlineMs||now()>=frame.consumptionDeadlineMs)throw Error('one-init task binding refused');
 return {frame, input: {frameSha256:createHash('sha256').update(bytes).digest('hex'), frameBytes:length}};
}

export function checkMetadata(selection){
 if(!selection||Object.keys(selection).sort().join(',')!=='attemptId,byteBound,deadlineMs,operationId,sha256,workspaceTools'||
    ![selection.attemptId,selection.operationId,selection.sha256].every(s=>typeof s==='string'&&sha.test(s))||
    !Number.isSafeInteger(selection.byteBound)||selection.byteBound<1||selection.byteBound>=atomicInputBytes||
    !Number.isSafeInteger(selection.deadlineMs)||selection.deadlineMs<=0||typeof selection.workspaceTools!=='boolean')throw Error('one-init task metadata refused');
 return selection;
}
