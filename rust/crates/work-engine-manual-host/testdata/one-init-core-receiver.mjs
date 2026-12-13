// Exercise the production frame engine with inherited FD0 and FD3, pinned
// Core/Codex, real spool files and no sockets. Root-owned seals and namespaces
// are not simulated by changing system state; the test supplies an observation.
import assert from 'node:assert/strict';
import dgram from 'node:dgram';
import {readFileSync,writeFileSync} from 'node:fs';
import {Socket} from 'node:net';
const [pi,receiverDir,profile,spool]=process.argv.slice(2);
const socket=dgram.createSocket('udp4');
const denial=await new Promise(resolve=>{
 socket.once('error',e=>resolve(e.code));
 socket.bind(0,'127.0.0.1',()=>{socket.close();resolve('unexpected-bound');});
});
assert.equal(denial,'EPERM');
globalThis.fetch=async()=>{throw Error('ambient fetch forbidden in fixture');};
const {localCore,runOneInit}=await import(`${receiverDir}/pi-one-init-core.mjs`);
const core=await localCore(`${pi}/node_modules/@earendil-works`);
const {streamSimple}=core;
core.streamSimple=(...args)=>{
 const response=streamSimple(...args);
 return {result:()=>response.result(),async *[Symbol.asyncIterator](){
  for await(const event of response){
   if(event.type==='error')process.stderr.write(`${event.error.errorMessage}\n`);
   yield event;
  }
 }};
};
await runOneInit({config:JSON.parse(readFileSync(profile,'utf8')),core,
 control:new Socket({fd:3,readable:true,writable:false}),openTask:()=>new Socket({fd:0,readable:true,writable:false}),
 observeInput:()=>({device:'synthetic-device',inode:'synthetic-inode',denied:[denial,'ENOENT']}),
 sendBytes:bytes=>process.stdout.write(bytes),
 spoolWrite:(name,bytes)=>writeFileSync(`${spool}/${name}`,bytes,{flag:'wx',mode:0o600})});
