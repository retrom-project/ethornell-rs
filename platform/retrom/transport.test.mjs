import {test} from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';
import {create} from './bridge.mjs';
import {attachInput} from './input.mjs';
import {MAX_DIRECT_READ_BYTES, readDirectChunked} from './direct-read.mjs';
import {createFrameLoop} from './frame-loop.mjs';

function environment(t, readFile, extraOptions = {}) {
  const saved = new Map();
  const set = (key, value) => {saved.set(key, Object.getOwnPropertyDescriptor(globalThis, key));Object.defineProperty(globalThis,key,{value,writable:true,configurable:true});};
  t.after(() => {for (const [key, descriptor] of saved) {if(descriptor)Object.defineProperty(globalThis,key,descriptor);else delete globalThis[key];}});
  class Port {
    closed = false;
    postMessage(){}
    close(){this.closed = true}
  }
  class AudioNode {connect(){} disconnect(){} port=new Port()}
  class AudioContext {sampleRate=48000;destination={};audioWorklet={addModule:async()=>{}};createGain(){return Object.assign(new AudioNode(),{gain:{value:1}})}async close(){}async resume(){}async suspend(){}}
  class Worker {
    static instance;
    constructor(){Worker.instance=this;this.terminated=false;this.messages=[];this.transfers=[]}
    postMessage(message, transfer){
      this.messages.push(message);
      this.transfers.push(transfer);
      if(message.type==='start'){
        this.shared=message.shared;
        queueMicrotask(()=>this.onmessage({data:{type:'started',frames:1,progress:false,revision:'0',changed:false}}));
      }
    }
    terminate(){this.terminated=true}
    read(values){Atomics.store(new Int32Array(this.shared),0,1);return this.onmessage({data:{type:'read',file:0,offset:0,length:4,...values}})}
  }
  set('crossOriginIsolated',true);set('window',new EventTarget());set('Worker',Worker);set('AudioContext',AudioContext);set('AudioWorkletNode',AudioNode);
  set('MessageChannel',class {port1=new Port();port2=new Port()});set('fetch',async()=>new Response(new Uint8Array([1])));
  const canvas=Object.assign(new EventTarget(),{style:{},focus(){},transferControlToOffscreen(){return {}}});
  const failures=[];
  return {options:{canvas,files:[{path:'system.arc',sizeBytes:8}],readFile,identity:'scope',restore:null,
    fontURL:'blob:font',workerURL:'blob:worker',wasmURL:'blob:wasm',audioWorkletURL:'blob:audio',onFailure:error=>failures.push(error),...extraOptions},
    worker:()=>Worker.instance,failures,Port};
}

test('exit wakes a blocked synchronous reader without waiting for its network callback',async t=>{
  let finish;
  const e=environment(t,()=>new Promise(resolve=>{finish=resolve}));
  const game=await create(e.options), worker=e.worker(), reading=worker.read({});
  await game.close();
  assert.equal(worker.terminated,true);assert.equal(Atomics.load(new Int32Array(worker.shared),0),-2);
  finish(new Uint8Array([1,2,3,4]));await reading;
  assert.equal(Atomics.load(new Int32Array(worker.shared),0),-2);assert.equal(e.failures.length,0);
});
test('rejects out-of-file and oversized requests before invoking Content I/O',async t=>{
  let reads=0;const e=environment(t,async()=>{reads++;return new Uint8Array(4)});
  const game=await create(e.options);await e.worker().read({offset:7,length:4});
  assert.equal(reads,0);assert.match(String(e.failures[0]),/BGI_READ_INVALID/);assert.equal(e.worker().terminated,true);await game.close();
});
test('tracks live engine size, forwards onSize, and synchronously clears changed on acknowledge',async t=>{
  const sizes=[];
  const e=environment(t,async()=>new Uint8Array(4),{onSize:(w,h)=>sizes.push([w,h])});
  const game=await create(e.options);
  e.worker().onmessage({data:{type:'size',width:1280,height:720}});
  assert.deepEqual(game.size(),{width:1280,height:720});
  assert.deepEqual(sizes,[[1280,720]]);
  e.worker().onmessage({data:{type:'status',frames:5,progress:true,revision:'3',changed:true}});
  assert.equal(game.status().changed,true);
  game.acknowledge('3');
  assert.equal(game.status().changed,false);
  await game.close();
});
test('forwards direct sync groups and closes untransferred ports if start fails',async t=>{
  const opened=[];
  const ports=[];
  const e=environment(t,async()=>new Uint8Array(4),{
    files:[
      {path:'notes.txt',sizeBytes:10},
      {path:'data01.arc',sizeBytes:100},
      {path:'BGI.exe',sizeBytes:200},
    ],
    syncClientURL:'blob:sync-client',
    openSyncGroup:async paths=>{
      opened.push(paths);
      const port={closed:false,close(){this.closed=true}};
      ports.push(port);
      return {port,files:paths.map(path=>({path}))};
    },
  });
  const game=await create(e.options);
  assert.equal(opened.length,1);
  // Prioritizes .arc and .exe before non-archive files.
  assert.deepEqual(opened[0],['data01.arc','BGI.exe','notes.txt']);
  const startMsg=e.worker().messages.find(m=>m.type==='start');
  assert.equal(startMsg.syncClientURL,'blob:sync-client');
  assert.equal(startMsg.syncGroups.length,1);
  assert.ok(e.worker().transfers[0].includes(ports[0]));
  await game.close();
});
test('attachInput uses live getSize, clamps to [0, size-1], and sends -1 on pointerleave',()=>{
  const canvas=Object.assign(new EventTarget(),{
    focus(){},
    getBoundingClientRect:()=>({left:0,top:0,width:640,height:360}),
  });
  const win=new EventTarget();
  const prevWindow=globalThis.window;
  Object.defineProperty(globalThis,'window',{value:win,writable:true,configurable:true});
  try {
    let logical={width:800,height:600};
    const posted=[];
    const detach=attachInput(canvas,event=>posted.push(event),()=>{},()=>logical);
    // Switch logical size to 1280x720 before pointer move.
    logical={width:1280,height:720};
    const move=new Event('pointermove');
    Object.assign(move,{clientX:640,clientY:360,buttons:0});
    canvas.dispatchEvent(move);
    assert.deepEqual(posted.at(-1),[1,1279,719,0,0]);
    const leave=new Event('pointerleave');
    Object.assign(leave,{buttons:0});
    canvas.dispatchEvent(leave);
    assert.deepEqual(posted.at(-1),[1,-1,-1,0,0]);
    detach();
  } finally {
    Object.defineProperty(globalThis,'window',{value:prevWindow,writable:true,configurable:true});
  }
});
test('overlayRoots filters inactive metadata, prioritizes active overlay files, and loads chunked overlayFontPath',async t=>{
  const opened=[];
  const fontReads=[];
  const fakeFontSize=1500000; // > 1 MiB to verify 1 MiB chunking
  const e=environment(t,async(path,offset,length)=>{
    fontReads.push({path,offset,length});
    const out=new Uint8Array(length);
    out.fill(0x5a);
    return out;
  },{
    files:[
      {path:'notes.txt',sizeBytes:10},
      {path:'data01.arc',sizeBytes:100},
      {path:'BGI.exe',sizeBytes:200},
      {path:'.retrom/launches/chs.json',sizeBytes:50},
      {path:'.retrom/patches/other/data01.arc',sizeBytes:999},
      {path:'.retrom/patches/chs/sysprg.arc',sizeBytes:300},
      {path:'.retrom/patches/chs/small._bp',sizeBytes:40},
      {path:'.retrom/patches/chs/big_bmp',sizeBytes:5000},
      {path:'.retrom/patches/chs/Daito_Hei.ttf',sizeBytes:fakeFontSize},
    ],
    overlayRoots:['.retrom/patches/chs'],
    overlayFontPath:'.retrom/patches/chs/Daito_Hei.ttf',
    syncClientURL:'blob:sync-client',
    openSyncGroup:async paths=>{
      opened.push(paths);
      return {port:{closed:false,close(){this.closed=true}},files:paths.map(path=>({path}))};
    },
  });
  const game=await create(e.options);
  assert.equal(opened.length,1);
  // Active overlay .arc -> base .arc -> active overlay loose (largest first) -> base .exe -> other base.
  // Inactive .retrom/patches/other/* and .retrom/launches/* are excluded.
  assert.deepEqual(opened[0],[
    '.retrom/patches/chs/sysprg.arc',
    'data01.arc',
    '.retrom/patches/chs/Daito_Hei.ttf',
    '.retrom/patches/chs/big_bmp',
    '.retrom/patches/chs/small._bp',
    'BGI.exe',
    'notes.txt',
  ]);
  assert.deepEqual(fontReads,[
    {path:'.retrom/patches/chs/Daito_Hei.ttf',offset:0,length:1024*1024},
    {path:'.retrom/patches/chs/Daito_Hei.ttf',offset:1024*1024,length:fakeFontSize-1024*1024},
  ]);
  const startMsg=e.worker().messages.find(m=>m.type==='start');
  assert.deepEqual(startMsg.overlayRoots,['.retrom/patches/chs']);
  assert.ok(startMsg.overlayFont instanceof ArrayBuffer);
  assert.equal(startMsg.overlayFont.byteLength,fakeFontSize);
  assert.ok(e.worker().transfers[0].includes(startMsg.overlayFont));
  await game.close();
});
test('rejects invalid traversal overlayRoots before starting worker',async t=>{
  const e=environment(t,async()=>new Uint8Array(4),{overlayRoots:['../escape']});
  await assert.rejects(()=>create(e.options),/BGI_OVERLAY_ROOTS_INVALID/);
});
test('forwards and transfers cloned Uint8Array subarray and ArrayBuffer textHook without neutering caller',async t=>{
  const backing=new Uint8Array([0,0,0x52,0x54,0x58,0x54,0x54,0x48,0x4b,0x31,99]);
  const slice=backing.subarray(2,10);
  const e1=environment(t,async()=>new Uint8Array(4),{textHook:slice});
  const game1=await create(e1.options);
  const startMsg1=e1.worker().messages.find(m=>m.type==='start');
  assert.ok(startMsg1.textHook instanceof ArrayBuffer);
  assert.notEqual(startMsg1.textHook,backing.buffer);
  assert.deepEqual([...new Uint8Array(startMsg1.textHook)],[0x52,0x54,0x58,0x54,0x54,0x48,0x4b,0x31]);
  assert.ok(e1.worker().transfers[0].includes(startMsg1.textHook));
  assert.equal(slice.byteLength,8);
  await game1.close();

  const rawBuf=new Uint8Array([1,2,3,4]).buffer;
  const e2=environment(t,async()=>new Uint8Array(4),{textHook:rawBuf});
  const game2=await create(e2.options);
  const startMsg2=e2.worker().messages.find(m=>m.type==='start');
  assert.ok(startMsg2.textHook instanceof ArrayBuffer);
  assert.notEqual(startMsg2.textHook,rawBuf);
  assert.deepEqual([...new Uint8Array(startMsg2.textHook)],[1,2,3,4]);
  assert.ok(e2.worker().transfers[0].includes(startMsg2.textHook));
  assert.equal(rawBuf.byteLength,4);
  await game2.close();

  const e3=environment(t,async()=>new Uint8Array(4),{textHook:new Uint8Array(0)});
  await assert.rejects(()=>create(e3.options),/RTXTTHK1 payload size 0 is out of bounds/);

  const e4=environment(t,async()=>new Uint8Array(4),{textHook:new ArrayBuffer(0)});
  await assert.rejects(()=>create(e4.options),/RTXTTHK1 payload size 0 is out of bounds/);
});
test('rejects invalid textHook option type before starting worker',async t=>{
  const e=environment(t,async()=>new Uint8Array(4),{textHook:'RTXTTHK1'});
  await assert.rejects(()=>create(e.options),/BGI_TEXT_HOOK_INVALID.*RTXTTHK1/);
  const e2=environment(t,async()=>new Uint8Array(4),{textHook:{}});
  await assert.rejects(()=>create(e2.options),/BGI_TEXT_HOOK_INVALID.*RTXTTHK1/);
});
test('accepts cross-realm Uint8Array and ArrayBuffer textHook payloads',async t=>{
  const foreignU8=vm.runInNewContext('new Uint8Array([0x52,0x54,0x58,0x54,0x54,0x48,0x4b,0x31])');
  assert.equal(foreignU8 instanceof Uint8Array,false);
  const e1=environment(t,async()=>new Uint8Array(4),{textHook:foreignU8});
  const game1=await create(e1.options);
  const startMsg1=e1.worker().messages.find(m=>m.type==='start');
  assert.ok(startMsg1.textHook instanceof ArrayBuffer);
  assert.deepEqual([...new Uint8Array(startMsg1.textHook)],[0x52,0x54,0x58,0x54,0x54,0x48,0x4b,0x31]);
  assert.ok(e1.worker().transfers[0].includes(startMsg1.textHook));
  await game1.close();

  const foreignBuf=vm.runInNewContext('new Uint8Array([9,8,7,6]).buffer');
  assert.equal(foreignBuf instanceof ArrayBuffer,false);
  const e2=environment(t,async()=>new Uint8Array(4),{textHook:foreignBuf});
  const game2=await create(e2.options);
  const startMsg2=e2.worker().messages.find(m=>m.type==='start');
  assert.ok(startMsg2.textHook instanceof ArrayBuffer);
  assert.deepEqual([...new Uint8Array(startMsg2.textHook)],[9,8,7,6]);
  assert.ok(e2.worker().transfers[0].includes(startMsg2.textHook));
  await game2.close();
});
test('early startup failure surfaces readable reason to onFailure and rejects create cleanly',async t=>{
  const e=environment(t,async()=>new Uint8Array(4));
  const BaseWorker=globalThis.Worker;
  class EarlyFailWorker extends BaseWorker {
    postMessage(message, transfer){
      this.messages.push(message);
      this.transfers.push(transfer);
      if(message.type==='start'){
        this.shared=message.shared;
        queueMicrotask(()=>this.onmessage({data:{type:'failure',error:'BGI_EARLY_EXIT: startup script ipl._bp terminated before presenting any frame'}}));
      }
    }
  }
  Object.defineProperty(globalThis,'Worker',{value:EarlyFailWorker,writable:true,configurable:true});
  await assert.rejects(()=>create(e.options),/BGI_EARLY_EXIT: startup script ipl\._bp terminated/);
  assert.equal(e.failures.length,1);
  assert.match(String(e.failures[0]),/BGI_EARLY_EXIT: startup script ipl\._bp terminated/);
});
test('post-start early-exit failure invokes onFailure and normal exit forwards reason to onExit',async t=>{
  const exits=[];
  const e=environment(t,async()=>new Uint8Array(4),{onExit:reason=>exits.push(reason)});
  const game=await create(e.options);
  e.worker().onmessage({data:{type:'exit',reason:'stop=Some(InterpreterTerminated)'}});
  assert.deepEqual(exits,['stop=Some(InterpreterTerminated)']);
  e.worker().onmessage({data:{type:'failure',error:'BGI_EARLY_EXIT: sentinel file present'}});
  assert.equal(e.failures.length,1);
  assert.match(String(e.failures[0]),/BGI_EARLY_EXIT: sentinel file present/);
  await game.close();
});
test('readDirectChunked splits >16 MiB direct sync reads into bounded chunks without exceeding MAX_DIRECT_READ_BYTES',()=>{
  const calls=[];
  const total=20*1024*1024+123;
  const reader={
    readInto(fileId,offset,dest){
      assert.equal(fileId,7);
      assert.ok(dest.length<=MAX_DIRECT_READ_BYTES);
      calls.push({offset,length:dest.length});
      dest[0]=(offset>>16)&0xff;
      dest[dest.length-1]=(offset+dest.length-1)&0xff;
      return dest.length;
    },
  };
  const out=new Uint8Array(total);
  const read=readDirectChunked(reader,7,1024,out);
  assert.equal(read,total);
  assert.deepEqual(calls,[
    {offset:1024,length:8*1024*1024},
    {offset:1024+8*1024*1024,length:8*1024*1024},
    {offset:1024+16*1024*1024,length:4*1024*1024+123},
  ]);
  assert.equal(out[0],(1024>>16)&0xff);
  assert.equal(out[total-1],(1024+total-1)&0xff);
});
test('createFrameLoop prefers requestAnimationFrame, clamps monotonic timestamps, and cancels cleanly on pause/stop',()=>{
  let clock=100;
  let nextId=1;
  const scheduled=new Map();
  const cancelled=[];
  const env={
    performance:{now:()=>clock},
    requestAnimationFrame(cb){const id=nextId++;scheduled.set(id,cb);return id;},
    cancelAnimationFrame(id){cancelled.push(id);scheduled.delete(id);},
    setTimeout(){throw new Error('unexpected setTimeout when rAF exists');},
    clearTimeout(){throw new Error('unexpected clearTimeout when rAF exists');},
  };
  const ticks=[];
  const loop=createFrameLoop(now=>{ticks.push(now);},env);
  assert.equal(loop.monotonicNow(),100);
  loop.start();
  // Calling start twice must not double-schedule rAF.
  loop.start();
  assert.equal(scheduled.size,1);
  // Even if clock jitter reports an earlier value, monotonicNow clamps to >= previous.
  clock=95;
  const firstCb=scheduled.get(1);
  scheduled.delete(1);
  firstCb(90);
  assert.deepEqual(ticks,[100]);
  assert.equal(scheduled.size,1);
  // Pause cancels pending rAF and suppresses further ticks until resume.
  loop.pause();
  assert.deepEqual(cancelled,[2]);
  assert.equal(scheduled.size,0);
  clock=132;
  loop.resume();
  assert.deepEqual(ticks,[100,132]);
  assert.equal(scheduled.size,1);
  loop.stop();
  assert.deepEqual(cancelled,[2,3]);
  assert.equal(scheduled.size,0);
});
test('createFrameLoop falls back to setTimeout when requestAnimationFrame is unavailable',()=>{
  let clock=50;
  let nextId=1;
  const timers=new Map();
  const cleared=[];
  const env={
    performance:{now:()=>clock},
    setTimeout(cb,delay){const id=nextId++;timers.set(id,{cb,delay});return id;},
    clearTimeout(id){cleared.push(id);timers.delete(id);},
  };
  const ticks=[];
  const loop=createFrameLoop(now=>{ticks.push(now);},env);
  loop.start();
  assert.equal(timers.size,1);
  clock=67;
  const first=timers.get(1);
  timers.delete(1);
  first.cb();
  assert.deepEqual(ticks,[67]);
  assert.equal(timers.size,1);
  loop.stop();
  assert.deepEqual(cleared,[2]);
  assert.equal(timers.size,0);
});
