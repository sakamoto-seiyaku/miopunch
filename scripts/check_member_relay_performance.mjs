import assert from 'node:assert/strict';
import {execFileSync, spawn} from 'node:child_process';
import {createServer} from 'node:http';
import net from 'node:net';
import {appendFileSync, mkdirSync} from 'node:fs';
import {cpus, platform, arch, release} from 'node:os';
import {createInterface} from 'node:readline';
import {mkdtempSync, readFileSync, writeFileSync, rmSync, existsSync} from 'node:fs';
import {join, resolve} from 'node:path';
import {createRequire} from 'node:module';
import {tmpdir} from 'node:os';
import {once} from 'node:events';

const workspace = resolve(import.meta.dirname, '..');
const require = createRequire(workspace + '/browser-probe/harness/package.json');
const {chromium} = require('playwright-core');
const [clientBinary, relayBinary, browserPkg, output] = process.argv.slice(2);
assert(clientBinary && relayBinary && browserPkg && output, 'usage: node scripts/check_member_relay_performance.mjs CLIENT_PIN RELAY_PIN BROWSER_PKG OUTPUT');
mkdirSync(output, {recursive:true});
const delayMs = Number(process.env.MIO_PERF_DELAY_MS ?? 0);
const fileBytes = Number(process.env.MIO_PERF_FILE_BYTES ?? 16777216);
const cases = process.env.MIO_PERF_CASES?.split(',');
const nativeOnly = cases?.every(label=>['outer-d-c','outer-e-c','outer-c-d','outer-c-e','mid1-native-native','iroh-native-native'].includes(label));
if(!nativeOnly)for(const name of ['miopunch_browser_probe.js','miopunch_browser_probe_bg.wasm'])
  assert(existsSync(join(browserPkg,name)),'browser package is missing '+name);
const fileChannelEvidence=process.env.MIO_PERF_FILE_CHANNEL_EVIDENCE==='1';
const reference = process.env.MIO_PERF_ROUTE === 'iroh';
const diagnosticMode=process.env.MIO_PERF_DIAGNOSTIC??null;
const caseWatchdogs=JSON.parse(process.env.MIO_PERF_CASE_WATCHDOGS??'{}');
// Cover each original file watchdog, its control/cleanup work, and startup.
// Shared-exit and same-source pause cases each include a second full file.
const fileSlots=(cases?.length??13)+['shared-exit','slow-reader-same-source','relay-local-shared-exit']
  .filter(label=>cases?.includes(label)).length;
const relayLifetimeMs=180000+fileSlots*(Math.max(Number(process.env.MIO_PERF_FILE_TIMEOUT_MS??300000),...Object.values(caseWatchdogs))+60000);
const emit = value => { const row={at:new Date().toISOString(),...value}; console.log(JSON.stringify(row)); appendFileSync(join(output,'measurements.jsonl'),JSON.stringify(row)+'\n'); };
const proxies=[];
const temp = mkdtempSync(join(tmpdir(), 'mio-default-relay-field-'));
const processes = [];
const nativeClients=[];
const browserContexts=new Map();
let relayFixture,relayFixtureStarted,cleaningUp=false;
const deadline = (promise, label, ms = 25000) => {
  let timer;
  return Promise.race([
    promise, new Promise((_, reject) => { timer = setTimeout(() => reject(Error(label)), ms); }),
  ]).finally(() => clearTimeout(timer));
};
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
async function debuggerEvent(cdp,event,request,watchdogMs,{replyBeforeEvent=true}={}) {
  const listener=new AbortController();
  try {
    const announced=once(cdp,event,{signal:listener.signal}).then(([details])=>({ms:performance.now(),details}));
    const sent=request();
    const observed=replyBeforeEvent
      ? Promise.all([announced,sent]).then(([result])=>result)
      : Promise.race([announced,sent.then(()=>{throw Error('reader returned without pausing');})]);
    return await deadline(observed,event,watchdogMs);
  }finally{listener.abort();}
}
async function until(operation, label, ms = 20000) {
  const limit = Date.now() + ms;
  let last;
  while (Date.now() < limit) {
    try { if (await operation()) return; } catch (error) { last = error; }
    await sleep(120);
  }
  throw Error(label + (last ? '\n' + last : ''));
}

function start(binary, args, name, environment={}) {
  const proc = spawn(binary, args, {
    stdio: ['pipe','pipe','pipe'],
    env: {...process.env, ...environment, RUST_MIN_STACK: '8388608'},
  });
  processes.push(proc);
  const buffered = [];
  const events = new Set();
  const stderr = [];
  proc.stderr.on('data', data => {
    stderr.push(String(data));
    if (stderr.length > 48) stderr.shift();
  });
  if(process.env.MIOPUNCH_TRACE_STREAM_FLOW)createInterface({input:proc.stderr}).on('line',line=>{
    if(line.startsWith('STREAM_FLOW '))appendFileSync(join(output,'stream-flow-'+name.replace(/[^a-zA-Z0-9_-]/g,'_')+'.log'),line+'\n',{mode:0o600});
  });
  createInterface({input: proc.stdout}).on('line', line => {
    buffered.push(line);
    for (const update of events) update();
  });
  proc.on('exit', () => { for (const update of events) update(); });
  const find = (pred, label) => deadline(new Promise((resolve, reject) => {
    function update() {
      const line = buffered.find(pred);
      if (line) { events.delete(update); resolve(line); }
      else if (proc.exitCode !== null || proc.signalCode) {
        events.delete(update); reject(Error(name + ' exited\n' + stderr.join('').slice(-10000)));
      }
    }
    events.add(update);
    update();
  }), name + ' ' + label);
  let id = 0;
  return {
    proc,
    line: find,
    async ready() {
      return JSON.parse(await find(line => line.includes('"event":"ready"'), 'ready'));
    },
    async run(op, params = {}) {
      const command = {id: ++id, op, ...params};
      proc.stdin.write(JSON.stringify(command) + '\n');
      const response = JSON.parse(await find(line => {
        try { return JSON.parse(line).id === command.id; } catch { return false; }
      }, op));
      if (!response.ok) throw Error(name + ' ' + op + ' ' + JSON.stringify(response) + '\n' + stderr.join('').slice(-5000));
      return response.result;
    },
  };
}

function localConfig(urls) {
  return {
    defaults: {revision: 1, resources: urls.map(url => ({
      url, uses: ['DataRelay'], limitation: 'owned loopback relay',
    }))},
    replacement: null, disabled: [], disabled_uses: [], lan_discovery: 'Disabled',
    member_data_relay_disabled: reference,
    port_mapping: 'Disabled', udp_direct_disabled: true, tcp_direct_disabled: true,
    maintenance: {contact_timeout_ms: 8000, exploration_interval_ms: 60000},
  };
}
function browserConfig(url) {
  return JSON.stringify({relays: [url], disabled: [], rtc_enabled: false,
    maintenance: {contact_timeout_ms: 8000, exploration_interval_ms: 60000}});
}

const server = createServer((req, res) => {
  if (req.url === '/') return res.writeHead(200, {'Content-Type':'text/html'}).end(`<script type="module">import init,{BrowserNetwork} from "/miopunch_browser_probe.js";window.fixtureByte=${fixtureByte};window.initSdk=init().then(()=>window.BrowserNetwork=BrowserNetwork);</script>`);
  const path = resolve(browserPkg, '.' + new URL(req.url, 'http://localhost').pathname);
  if (!path.startsWith(resolve(browserPkg) + '/') || !existsSync(path)) return res.writeHead(404).end();
  res.setHeader('Content-Type', path.endsWith('.wasm') ? 'application/wasm' : 'text/javascript');
  res.end(readFileSync(path));
});
async function sdk(name) {
  const profile=join(temp,'chromium-'+name);
  const context=await chromium.launchPersistentContext(profile,{
    executablePath:process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE??chromium.executablePath(),
    headless:true,args:['--no-sandbox'],
  });
  browserContexts.set(name,context);
  const browser=context.browser();
  assert(browser,name+' Chromium browser handle is missing');
  const version=browser.version();
  emit({event:'browser_profile',node:name,mode:'temporary-persistent',profile,version});
  const tab=context.pages()[0]??await context.newPage();
  tab.on('pageerror',error=>emit({event:'browser_error',error:String(error)}));
  await tab.goto('http://127.0.0.1:'+server.address().port);
  await tab.waitForFunction(()=>window.initSdk!==undefined);
  await tab.evaluate(async()=>{await window.initSdk;});
  return {context,tab,browser,version};
}
async function browserProcesses(browser) {
  const cdp=await browser.newBrowserCDPSession();
  try {
    return (await cdp.send('SystemInfo.getProcessInfo')).processInfo;
  } finally {
    await cdp.detach();
  }
}
const relayAddress = (id, url) => ({id, addrs: [{Relay: url}]});
function containsRelay(path) {
  return Object.keys(path ?? {}).some(key => key.toLowerCase() === 'relay');
}


async function delayedUrl(url) {
  if (!delayMs) return url;
  const target = new URL(url);
  const stats = {tx_bytes:0,rx_bytes:0,peak_pending:0};
  const sockets = new Set();
  const proxy = net.createServer(peer => {
    const upstream = net.connect(Number(target.port), target.hostname);
    peer.setNoDelay(true);upstream.setNoDelay(true);
    sockets.add(peer); sockets.add(upstream);
    function leg(from,to,key) {
      let pending=0, next=Promise.resolve();
      from.on('data', data => {
        const ready=performance.now()+delayMs;
        pending+=data.length;
        stats.peak_pending=Math.max(stats.peak_pending,pending);
        if(pending>=8*1024*1024) from.pause();
        next=next.then(async()=>{
          const remaining=ready-performance.now();
          if(remaining>0)await sleep(remaining);
          if(!to.destroyed) { stats[key]+=data.length; if(!to.write(data)) await once(to,'drain'); }
          pending-=data.length;
          if(pending<8*1024*1024) from.resume();
        }).catch(()=>to.destroy());
      });
      from.on('end',()=>next.then(()=>to.end()));
      from.on('error',()=>to.destroy());
      from.on('close',()=>{sockets.delete(from);to.destroy();});
    }
    leg(peer,upstream,'tx_bytes'); leg(upstream,peer,'rx_bytes');
  });
  await new Promise(resolve=>proxy.listen(0,'127.0.0.1',resolve));
  proxies.push({proxy,sockets,stats});
  return 'http://127.0.0.1:'+proxy.address().port+'/';
}
function resources(nodes) {
  const result={};
  for(const [name,node] of Object.entries(nodes)) {
    if(!node.proc) continue;
    try {
      const status=readFileSync('/proc/'+node.proc.pid+'/stat','utf8').split(' ');
      const memory=readFileSync('/proc/'+node.proc.pid+'/status','utf8');
      result[name]={cpu_ticks:Number(status[13])+Number(status[14]),rss_kib:Number(memory.match(/^VmRSS:\s+(\d+)/m)?.[1])};
    }catch{}
  }
  return result;
}
function native(name, cli, id) {
  nativeClients.push(cli);
  return {name,id,proc:cli.proc,
    ping:peer=>cli.run('ping',{address:{id:peer.id,addrs:[]}}),
    enable:directory=>cli.run('files_enable',{directory}),
    sync:peer=>cli.run('service_sync',{address:{id:peer.id,addrs:[]}}),
    status:()=>cli.run('files_status'),
    buffers:async()=>(await cli.run('forward_status')).channel_buffers,
    send:async(peer,name,file)=>{
      const path=join(temp,name); writeFileSync(path,file.bytes);
      return (await cli.run('file_send',{address:{id:peer.id,addrs:[]},path})).task;
    },
    approve:task=>cli.run('file_approve',{task}), cancel:task=>cli.run('file_cancel',{task}),
    verify:async(task,file)=>assert.deepEqual(readFileSync(task.local_path),file.bytes),
    terminal:async(op,peer,params={})=>cli.run('terminal_'+op,{address:{id:peer.id,addrs:[]},...params}),
    cli};
}
function web(name,user) {
  const call=(method,...args)=>user.tab.evaluate(async([method,args])=>{
    const result=await window.network[method](...args);
    if(typeof result==='string') { try{return JSON.parse(result);}catch{} } return result;
  },[method,args]);
  return {name,id:user.id,tab:user.tab,call,
    ping:peer=>call('ping',peer.id),
    terminal:async(op,peer,params={})=>{
      if(op==='create'||op==='list'||op==='end')return call('request_terminal',peer.id,JSON.stringify({operation:op,...params}));
      if(op==='attach')return call('attach_terminal',peer.id,params.workspace,80,24);
      if(op==='send')return call('send_terminal',params.attachment,JSON.stringify(params.message));
      if(op==='read')return call('read_terminal',params.attachment,100);
      if(op==='cancel')return call('cancel_terminal',params.attachment);
    },
    enable:()=>call('enable_files'), sync:peer=>call('sync_services',peer.id),
    buffers:async()=>(await call('forwarding_status')).channel_buffers,
    status:()=>call('file_status'), approve:task=>call('approve_file',task), cancel:task=>call('cancel_file',task),
    send:async(peer,name,{size,seed})=>user.tab.evaluate(async({peer,name,size,seed})=>{
      const bytes=new Uint8Array(size);for(let i=0;i<size;i++)bytes[i]=window.fixtureByte(i,seed);
      return window.network.send_file(peer,new File([bytes],name));
    },{peer:peer.id,name,size,seed}),
    verify:async(task,{size,seed})=>{
      const result=await user.tab.evaluate(async({name,size,seed})=>{
        const file=await window.network.received_file(name);
        const data=new Uint8Array(await file.arrayBuffer());
        if(data.length!==size)return {valid:false,size:data.length};
        for(let i=0;i<data.length;i++)if(data[i] !== window.fixtureByte(i,seed))return {valid:false,offset:i};
        return {valid:true,size:data.length};
      },{name:task.name,size,seed});
      assert.equal(result.valid,true,JSON.stringify(result));
    }};
}
function fixtureByte(index,seed) {return (index*31+seed)%251;}
function fileFixture(size,seed) {
  const bytes=Buffer.alloc(size);
  for(let i=0;i<size;i++)bytes[i]=fixtureByte(i,seed);
  return {size,seed,bytes};
}
let serial=0;
async function transfer(label,sender,receiver,file,nodes,{pause=false,other,healthyBulk,onFirstProgress,interact=true,observeTerminal=false}={}) {
  const name='perf-'+(++serial)+'.bin';
  const before=await sender.ping(receiver),receivedBefore=await receiver.ping(sender);
  for(const [status,peer] of [[before,receiver],[receivedBefore,sender]]) {
    assert.equal(status.reply,'PONG');assert.equal(status.transport.peer,peer.id);
    const selected=status.transport.paths.filter(p=>p.selected);
    if(label.startsWith('mid1')||label.startsWith('slow-reader')) {
      assert(selected.some(p=>p.remote.Custom?.id===0x6d696f646174 && Buffer.from(p.remote.Custom.data.slice(0,32)).toString('hex')===nodes.C.id),JSON.stringify(status));
    } else assert(selected.some(p=>p.remote.Relay),JSON.stringify(status));
  }
  const outerSnapshot=async phase=>{
    const c=nodes.C;
    if(sender===c||receiver===c)return undefined;
    const result={};
    for(const [role,from,to] of [['source',sender,c],['destination',receiver,c],['relay_source',c,sender],['relay_destination',c,receiver]]) {
      try {
        result[role]=await from.ping(to);
        emit({event:'outer_snapshot_item',label,phase,role,from:from.name,to:to.name,result:result[role]});
      }catch(error){emit({event:'outer_snapshot_item',label,phase,role,from:from.name,to:to.name,error:String(error)});throw error;}
    }
    return result;
  };
  const outerBefore=await outerSnapshot('before');
  if(healthyBulk)await sender.ping(healthyBulk.receiver);
  const collectionErrors=[],cleanupErrors=[],samples=[],pings=[],terminals=[];
  const terminal={requested:interact&&!!receiver.cli,workspace:null,attachment:null,setup_error:null};
  if(terminal.requested) {
    try {
      terminal.workspace=(await sender.terminal('create',receiver)).workspace;
      terminal.attachment=(await sender.terminal('attach',receiver,{workspace:terminal.workspace})).id;
      if(observeTerminal) {
        const status=await sender.cli.run('terminal_status');
        terminal.before=status.operations.find(operation=>operation.id===terminal.attachment)?.transport;
      }
    }catch(error){terminal.setup_error=String(error);}
  }
  const started=performance.now();
  const watchdog=Number(caseWatchdogs[label]??process.env.MIO_PERF_FILE_TIMEOUT_MS??300000);
  const cdpBudget=()=>Math.min(25000,Math.max(0,started+watchdog-performance.now()));
  let id,previous=-1,lastProgress=started,final,fileCompletedMs=null,matchedReceiptMs=null,fileVerified=false,diagnosticStart=null,diagnosticBytes=0;
  let paused=false,slowOccurred=false,pauseOccurred=false,resumeOccurred=false,debuggerActive=false,resumeAt=0,cdp,running=true;
  let after,receivedAfter,outerAfter,senderTransport,channelBudgets;
  let healthyTransfer,healthyProgress=false,pausedAt,resumedAt,healthyResult;
  const cpuProfiles=[];
  let hostCallback;
  const observeHostCallback=label==='mid1-browser-native'&&delayMs>0&&!diagnosticMode;
  const interactions=[];
  const observe=()=>({start_ms:performance.now()-started,bytes_at_start:previous,
    started_during_transfer:previous>0&&previous<file.size&&fileCompletedMs===null});
  try {
    if(pause) {
      cdp=await receiver.tab.context().newCDPSession(receiver.tab);
      await cdp.send('Emulation.setCPUThrottlingRate',{rate:4});slowOccurred=true;
      emit({event:'reader_slowed',label,cpu_throttling_rate:4});
    }
    id=await sender.send(receiver,name,file);
    if(process.env.MIO_PERF_CPU_PROFILE)for(const node of [sender,receiver]) {
      if(!node.tab)continue;
      const session=await node.tab.context().newCDPSession(node.tab);
      await session.send('Profiler.enable');await session.send('Profiler.start');
      cpuProfiles.push({name:node.name,session});
    }
    if(interact&&diagnosticMode!=='solo')interactions.push((async()=>{
      while(running) {
        if(!paused||other) {
          const observation=observe();
          try {observation.pong=await sender.ping(other??receiver);}
          catch(error){observation.error=String(error);}
          observation.finish_ms=performance.now()-started;
          observation.cli_total_ms=observation.finish_ms-observation.start_ms;
          pings.push(observation);
        }
        await sleep(200);
      }
    })());
    if(terminal.attachment&&diagnosticMode!=='solo')interactions.push((async()=>{
      let sequence=0;
      while(running) {
        const observation=observe(),token='PERF_'+serial+'_'+(++sequence);
        try {
          const sentAt=performance.now();
          await sender.terminal('send',receiver,{attachment:terminal.attachment,message:{type:'bytes',data:[...Buffer.from("printf 'MIO_%s\\n' '"+token+"'\r")]}});
          if(process.env.MIO_PERF_TERMINAL_TIMING){observation.send_call_ms=performance.now()-sentAt;observation.read_calls=[];}
          let text='';
          while(!text.includes('MIO_'+token)&&performance.now()-started-observation.start_ms<15000) {
            const readAt=performance.now();
            const result=await sender.terminal('read',receiver,{attachment:terminal.attachment});
            if(process.env.MIO_PERF_TERMINAL_TIMING)observation.read_calls.push({start_ms:readAt-started,duration_ms:performance.now()-readAt,pending:!!result.pending,bytes:result.message?.type==='bytes'?result.message.data.length:0});
            if(result.message?.type==='bytes')text+=Buffer.from(result.message.data).toString();
          }
          observation.echo=text.includes('MIO_'+token);
        }catch(error){observation.error=String(error);}
        observation.finish_ms=performance.now()-started;
        observation.cli_total_ms=observation.finish_ms-observation.start_ms;
        terminals.push(observation);
        await sleep(1000);
      }
    })());
    while(performance.now()-started<watchdog) {
      if(paused&&performance.now()>=resumeAt) {
        ({ms:resumedAt}=await debuggerEvent(cdp,'Debugger.resumed',()=>cdp.send('Debugger.resume'),cdpBudget()));
        paused=false;
        await deadline(cdp.send('Debugger.disable'),'disable reader debugger',cdpBudget());debuggerActive=false;
        await deadline(cdp.send('Emulation.setCPUThrottlingRate',{rate:1}),'restore reader CPU rate',cdpBudget());resumeOccurred=true;
        emit({event:'reader_resumed',label,elapsed_ms:resumedAt-started,restored_elapsed_ms:performance.now()-started,debugger_disabled:true,cpu_throttling_rate:1});
      }
      let task;
      if(!paused)task=(await receiver.status()).tasks.find(t=>t.name===name);
      if(task?.state==='awaiting_approval')await receiver.approve(task.id);
      if(task&&task.bytes>previous){
        previous=task.bytes;lastProgress=performance.now();
        if(task.bytes>0&&onFirstProgress){onFirstProgress();onFirstProgress=undefined;}
      }
      if(healthyBulk&&!healthyTransfer&&task?.bytes>0) {
        healthyTransfer=transfer('mid1-same-source-healthy',sender,healthyBulk.receiver,healthyBulk.file,nodes,{onFirstProgress:()=>{healthyProgress=true;}});
      }
      const channelSample=fileChannelEvidence && samples.length%4===0
        ? (await sender.status()).tasks.find(task=>task.id===id)?.transport : undefined;
      const sample={file_channel:channelSample&&{
        stream:channelSample.stream,control_stream:channelSample.control_stream,
        limit_bytes_per_direction:channelSample.channel_limit_bytes_per_direction,
        unconfirmed_bytes:channelSample.channel_unconfirmed_bytes,
        selected_quic_in_flight_bytes:channelSample.paths?.find(path=>path.selected)?.in_flight_bytes,
      },elapsed_ms:performance.now()-started,bytes:previous,quiet_ms:performance.now()-lastProgress,
        state:task?.state,resources:samples.length%10===0?resources(nodes):undefined,reader_paused:paused};
      samples.push(sample);
      if(diagnosticMode&&task?.bytes>0) {
        if(diagnosticStart===null){diagnosticStart=performance.now();diagnosticBytes=task.bytes;}
        if(performance.now()-diagnosticStart>=15000) {
          emit({event:'diagnostic_progress',label,diagnostic_mode:diagnosticMode,bytes:task.bytes-diagnosticBytes,
            seconds:(performance.now()-diagnosticStart)/1000,full_file_verified:false});
          throw Error('diagnostic window finished; full-file verification was not attempted');
        }
      }
      if(task?.state==='complete'){final=task;fileCompletedMs=performance.now()-started;break;}
      if(['failed','cancelled'].includes(task?.state))throw Error(JSON.stringify(task));
      if(pause&&!pauseOccurred&&(!healthyBulk||healthyProgress)&&performance.now()-started>=5000&&task?.state==='transferring'&&previous>=512*1024&&previous<file.size) {
        await deadline(cdp.send('Debugger.enable'),'enable reader debugger',cdpBudget());debuggerActive=true;
        // Snapshot synchronously in the same page task just before suspending it. The
        // previous host status sample could miss writes before the Debugger paused event.
        const stopped=await debuggerEvent(cdp,'Debugger.paused',()=>receiver.tab.evaluate(name=>{
          const bytes=JSON.parse(window.network.file_status()).tasks.find(task=>task.name===name)?.bytes;
          debugger;
          return bytes;
        },name),cdpBudget(),{replyBeforeEvent:false});
        pausedAt=stopped.ms;
        paused=true;pauseOccurred=true;resumeAt=pausedAt+10000;
        const {result}=await deadline(cdp.send('Debugger.evaluateOnCallFrame',{
          callFrameId:stopped.details.callFrames[0].callFrameId,expression:'bytes',returnByValue:true,
        }),'read suspended file progress',cdpBudget());
        assert(result.value>=previous&&result.value<file.size,'paused file must still be receiving');
        previous=result.value;
        emit({event:'reader_paused',label,bytes:previous,elapsed_ms:pausedAt-started});
      }
      if(observeHostCallback&&!hostCallback&&sample.elapsed_ms>=5000&&task?.state==='transferring'
        &&task.bytes>=512*1024&&task.bytes<file.size) {
        hostCallback=observe();
        // Queue one real browser task without changing the existing Ping or progress cadence.
        sender.tab.evaluate(()=>new Promise(resolve=>{
          const channel=new MessageChannel(),queued=performance.now();
          channel.port1.onmessage=()=>{
            const elapsed=performance.now()-queued;
            channel.port1.close();channel.port2.close();
            resolve(elapsed);
          };
          channel.port2.postMessage(null);
        })).then(waitMs=>{
          hostCallback.finish_ms=performance.now()-started;
          hostCallback.browser_wait_ms=waitMs;
        },error=>{hostCallback.error=String(error);});
      }
      if(samples.length%20===0)emit({event:'progress',label,...sample,last_ping_timing:pings.at(-1)?.pong?.timing,last_ping_paths:pings.at(-1)?.pong?.transport?.paths});
      await sleep(50);
    }
    if(!final)throw Error('file completion watchdog expired');
    await receiver.verify(final,file);fileVerified=true;
    if(fileChannelEvidence) {
      while(performance.now()-started<watchdog) {
        const send=(await sender.status()).tasks.find(task=>task.id===id);
        if(send?.state==='complete') {
          assert.deepEqual(send.receipt,final.receipt,'sender must receive the saved receipt for the original task');
          matchedReceiptMs=performance.now()-started;
          break;
        }
        assert(!['not_sent','result_unconfirmed','paused','failed','cancelled'].includes(send?.state),JSON.stringify(send));
        await sleep(50);
      }
      assert(matchedReceiptMs!==null,'sender did not receive the matching saved receipt');
      assert(final.transport?.control_stream!==undefined,'receiver must be using the paired file channel');
      assert(samples.some(s=>s.file_channel?.unconfirmed_bytes>0),'sample actual file channel tail');
      assert(samples.some(s=>s.file_channel?.selected_quic_in_flight_bytes>0),'sample actual selected QUIC path in-flight bytes');
    }
    if(pause&&(!pauseOccurred||!resumeOccurred))collectionErrors.push('slow reader pause/resume was not exercised');
    if(healthyBulk) {
      assert(healthyTransfer&&healthyProgress,'healthy bulk must receive valid bytes before the other receiver is paused');
      healthyResult=await healthyTransfer;
      assert.equal(healthyResult.collectionFailures+healthyResult.interactionFailures+healthyResult.cleanupFailures,0,'same-source healthy file and interactions');
      const during=healthyResult.samples.filter(s=>healthyResult.startedAtMs+s.elapsed_ms>=pausedAt&&healthyResult.startedAtMs+s.elapsed_ms<=resumedAt);
      assert(during.length>=2&&during.at(-1).bytes>Math.max(0,during[0].bytes),'same-source healthy file must advance while B is paused');
      emit({event:'same_source_isolation',source:sender.name,paused_target:receiver.name,healthy_target:healthyBulk.receiver.name,
        pause_ms:resumedAt-pausedAt,healthy_bytes_during_pause:during.at(-1).bytes-Math.max(0,during[0].bytes),
        healthy_file_verified:true});
    }
  }catch(error){
    collectionErrors.push(String(error));
    if(id){try{await sender.cancel(id);}catch(error){cleanupErrors.push('file cancel: '+error);}}
  }finally {
    running=false;
    for(const {name,session} of cpuProfiles) {
      try {
        const {profile}=await session.send('Profiler.stop');
        writeFileSync(join(output,label+'-'+name+'.cpuprofile'),JSON.stringify(profile));
        await session.detach();
      }catch(error){collectionErrors.push('CPU profile: '+error);}
    }
    if(debuggerActive){try{await deadline(cdp.send('Debugger.disable'),'release reader debugger');}catch(error){cleanupErrors.push('reader resume: '+error);}}
    if(healthyTransfer&&!healthyResult)try{healthyResult=await healthyTransfer;}catch(error){cleanupErrors.push('healthy bulk: '+error);}
    await Promise.all(interactions);
    if(observeTerminal&&terminal.attachment) {
      try {
        const status=await sender.cli.run('terminal_status');
        terminal.after=status.operations.find(operation=>operation.id===terminal.attachment)?.transport;
      }catch(error){collectionErrors.push('final terminal transport: '+error);}
    }
    if(cdp){
      try{await deadline(cdp.send('Emulation.setCPUThrottlingRate',{rate:1}),'restore reader CPU rate');}catch(error){cleanupErrors.push(String(error));}
      try{await deadline(cdp.detach(),'detach reader debugger');}catch(error){cleanupErrors.push(String(error));}
    }
    if(terminal.attachment){try{await sender.terminal('cancel',receiver,{attachment:terminal.attachment});}catch(error){cleanupErrors.push('terminal cancel: '+error);}}
    if(terminal.workspace){try{await sender.terminal('end',receiver,{workspace:terminal.workspace});}catch(error){cleanupErrors.push('terminal end: '+error);}}
  }
  if(fileVerified) {
    try {
      if(label==='outer-relay-local-file')senderTransport=(await sender.status()).tasks.find(task=>task.id===id)?.transport;
      if(fileChannelEvidence) {
        const [source,destination]=await Promise.all([sender.buffers(),receiver.buffers()]);
        channelBudgets={sender:source,receiver:destination};
        assert.equal(final.transport.channel_limit_bytes_per_direction,destination.file_channel_bytes_per_direction);
        for(const sample of samples)if(sample.file_channel) {
          assert.equal(sample.file_channel.limit_bytes_per_direction,source.file_channel_bytes_per_direction);
          assert(sample.file_channel.unconfirmed_bytes<=source.file_channel_bytes_per_direction);
        }
        for(const budget of [source,destination]) {
          assert(budget.peak_send_bytes<=budget.total_limit_bytes_per_direction);
          assert(budget.peak_receive_reserved_bytes<=budget.total_limit_bytes_per_direction);
        }
      }
      after=await sender.ping(receiver);receivedAfter=await receiver.ping(sender);outerAfter=await outerSnapshot('after');
      assert.equal(final.transport.connection,receivedBefore.transport.connection,'file uses the original receiver shared session');
      assert.equal(final.transport.peer,sender.id,'file peer is the admitted sender');
      assert.equal(after.transport.connection,before.transport.connection,'sender retains original shared session');
      assert.equal(receivedAfter.transport.connection,receivedBefore.transport.connection,'receiver retains original shared session');
      if(outerBefore)for(const key of Object.keys(outerBefore))assert.equal(outerAfter[key].transport.connection,outerBefore[key].transport.connection,'outer '+key+' retains its original shared session');
    }catch(error){collectionErrors.push('final path observations: '+error);}
  }
  const interactionSummary={ping_successes:pings.filter(p=>p.pong).length,ping_errors:pings.filter(p=>p.error).length,
    terminal_requested:terminal.requested,terminal_setup_succeeded:!!terminal.attachment,terminal_setup_error:terminal.setup_error,
    terminal_echoes:terminals.filter(t=>t.echo).length,terminal_errors:terminals.filter(t=>!t.echo).length};
  const interactionFailures=interactionSummary.ping_errors+interactionSummary.terminal_errors+(terminal.setup_error?1:0);
  const fixtureFailure=!!relayFixture&&(relayFixture.proc.exitCode!==null||relayFixture.proc.signalCode!==null)&&!cleaningUp;
  if(fixtureFailure)collectionErrors.push('owned Rust delay fixture exited before case completion');
  const complete=fileVerified&&collectionErrors.length===0;
  emit({event:'transfer',label,delay_ms_per_tcp_leg:delayMs,observation_watchdog_ms:watchdog,bytes:final?.bytes??previous,file_completed_ms:fileCompletedMs,matched_sender_receipt_ms:matchedReceiptMs,
    mib_per_second:fileCompletedMs===null?null:(final.bytes/1048576/(fileCompletedMs/1000)),file_verified:fileVerified,
    collection_complete:complete,collection_errors:collectionErrors,cleanup_errors:cleanupErrors,fixture_failure:fixtureFailure,thresholds_evaluated:false,
    interaction_summary:interactionSummary,slow_reader:pause?{slow_occurred:slowOccurred,pause_occurred:pauseOccurred,resume_occurred:resumeOccurred}:undefined,
    sender:sender.name,receiver:receiver.name,started_at_ms:started,before,after,receivedBefore,receivedAfter,outerBefore,outerAfter,
    channel_budgets:channelBudgets,sender_transport:senderTransport,receiver_transport:final?.transport,terminal_transport:observeTerminal?{before:terminal.before,after:terminal.after}:undefined,
    host_callback:hostCallback,samples,pings,terminals});
  return {collectionFailures:complete?0:1,interactionFailures,cleanupFailures:cleanupErrors.length,startedAtMs:started,samples};
}
try {
  const clockTicksPerSecond=platform()==='linux'?Number(execFileSync('getconf',['CLK_TCK'],{encoding:'utf8'})):null;
  emit({event:'environment',platform:platform(),arch:arch(),kernel:release(),cpu:cpus()[0],cpus:cpus().length,
    file_bytes:fileBytes,clock_ticks_per_second:clockTicksPerSecond,delay_ms_per_tcp_leg:delayMs,diagnostic_mode:diagnosticMode,relay_lifetime_ms:relayLifetimeMs,delay_pipeline:process.env.MIO_PERF_RUST_DELAY_FIXTURE?'rust':'javascript',client:clientBinary,relay:relayBinary,browser_pkg:browserPkg});
  const relays=[1,2,3,4].map(i=>start(relayBinary,['relay','0'],'relay '+i));
  const targets=[];
  for(const r of relays) {const line=await r.line(line=>line.startsWith('RELAY '),'address');targets.push(line.slice(6));}
  let urls;
  if(process.env.MIO_PERF_RUST_DELAY_FIXTURE) {
    const fixture=start(process.env.MIO_PERF_RUST_DELAY_FIXTURE,
      ['serve_rust_delayed_relays','--exact','--ignored','--nocapture'],'Rust delay fixture',
      {MIO_PERF_RELAY_TARGETS:JSON.stringify(targets),MIO_PERF_DELAY_MS:String(delayMs),MIO_PERF_RELAY_LIFETIME_MS:String(relayLifetimeMs)});
    relayFixture=fixture;relayFixtureStarted=performance.now();
    fixture.proc.once('exit',(code,signal)=>emit({event:'delay_fixture_exit',elapsed_ms:performance.now()-relayFixtureStarted,code,signal,cleanup:cleaningUp}));
    const line=await fixture.line(line=>line.includes('RUST_DELAY_RELAYS '),'existing delay fixture');
    urls=JSON.parse(line.slice(line.indexOf('RUST_DELAY_RELAYS ')+'RUST_DELAY_RELAYS '.length));
  }else{
    urls=[];for(const target of targets)urls.push(await delayedUrl('http://'+target+'/'));
  }
  const config=join(temp,'native.json');writeFileSync(config,JSON.stringify(localConfig(urls)));
  const cCli=start(clientBinary,['create',join(temp,'c'),config],'C');
  const cr=await cCli.ready();
  await cCli.run('export_recovery_card',{path:join(temp,'card')});await cCli.run('acknowledge_recovery_saved');
  const contact=(await cCli.run('address')).address;
  const primary=contact.addrs.find(containsRelay)?.Relay;
  assert(primary && urls.includes(primary),JSON.stringify(contact));
  const homes=[...urls];
  const nativeFileComparison=fileChannelEvidence&&cases?.[0]==='mid1-native-native'&&delayMs===50&&fileBytes===64*1024*1024;
  if(cases?.length===1&&(cases[0]==='relay-local-shared-exit'||nativeFileComparison)) {
    // Both frozen workloads used B's relay as C's initial home.
    // C may choose any of the four fresh relays at startup.
    const home=homes.indexOf(primary);
    [homes[1],homes[home]]=[homes[home],homes[1]];
  }
  const routes=Object.fromEntries(['A','B','D','E'].map((name,i)=>[name,reference?primary:homes[i]]));
  async function invite(name) {
    const path=join(temp,name+'.inv');await cCli.run('issue_precode',{path,seconds:600,max_uses:1});
    return {path,text:'miopunch://invite/'+readFileSync(path).toString('base64url')};
  }
  let a,b;
  const c=native('C',cCli,cr.address.id);
  const nodes={C:c};
  if(!nativeOnly) {
    await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
    const users={};
    for(const name of ['A','B']) {
      const user=await sdk(name);const invitation=await invite(name);
      user.id=await user.tab.evaluate(async([cfg,invitation])=>{
        window.network=await window.BrowserNetwork.join(cfg,invitation);
        if(await window.network.request_join(false)!=='Complete')await window.network.complete_admission();
        if(JSON.parse(window.network.status()).stage!=='Complete')throw Error('admission incomplete');
        return window.network.id();
      },[browserConfig(primary),invitation.text]);users[name]=user;
    }
    assert.equal(users.A.version,users.B.version);
    emit({event:'browser_version',version:users.A.version,profile_mode:'temporary-persistent-per-node'});
    for(const [name,user] of Object.entries(users)) {
      if(reference)await user.tab.evaluate(()=>window.network.set_member_data_relay_enabled(false));
      await user.tab.evaluate(async cfg=>{await window.network.close();window.network.free();window.network=await window.BrowserNetwork.start(cfg);},browserConfig(routes[name]));
    }
    [a,b]=[web('A',users.A),web('B',users.B)];
    Object.assign(nodes,{A:a,B:b});
    const seen=new Set();
    for(const [name,user] of Object.entries(users)) {
      const inventory=await browserProcesses(user.browser);
      emit({event:'browser_process_inventory',node:name,processes:inventory.map(({id,type})=>({id,type}))});
      for(const {id,type} of inventory) {
        if(seen.has(id))continue;
        seen.add(id);
        nodes['chromium-'+type+'-'+id]={proc:{pid:id}};
      }
    }
  }
  for(const [name,url] of [['D',routes.D],['E',routes.E]]) {
    const inv=await invite(name),path=join(temp,name),cfg=join(temp,name+'.json');
    writeFileSync(cfg,JSON.stringify(localConfig([primary])));
    let cli=start(clientBinary,['join',path,inv.path,cfg],name);const ready=await cli.ready();
    assert.equal((await cli.run('request',{path:inv.path})).stage,'Complete');
    const exited=once(cli.proc,'exit');await cli.run('stop');await exited;
    writeFileSync(join(path,'resources.json'),JSON.stringify(localConfig([url])));
    cli=start(clientBinary,['open',path],name+' isolated');assert.equal((await cli.ready()).address.id,ready.address.id);
    nodes[name]=native(name,cli,ready.address.id);
  }
  for(const node of Object.values(nodes).filter(n=>n.enable)) {
    await node.enable(join(temp,node.name+'-inbox'));
    if(node.cli)await node.cli.run('terminal_enable',{directory:join(temp,node.name+'-terminal')});
  }
  for(const node of [a,b,nodes.D,nodes.E].filter(Boolean)) {
    const route=routes[node.name];
    const pong=await cCli.run('ping',{address:relayAddress(node.id,route)});
    assert.equal(pong.reply,'PONG');await cCli.run('service_sync',{address:relayAddress(node.id,route)});
  }
  for(const node of [a,b,nodes.D,nodes.E].filter(Boolean))await node.sync(c);
  emit({event:'ready',identities:Object.fromEntries(Object.entries(nodes).filter(([,node])=>node.id).map(([name,node])=>[name,node.id])),primary,routes,reference});
  const file=fileFixture(fileBytes,17);
  const matrix=[['outer-d-c',nodes.D,c],['outer-e-c',nodes.E,c],['outer-a-c',a,c],['outer-b-c',b,c],
    ['outer-c-d',c,nodes.D],['outer-c-e',c,nodes.E],['outer-c-a',c,a],['outer-c-b',c,b],
    [reference?'iroh-native-native':'mid1-native-native',nodes.D,nodes.E],[reference?'iroh-native-browser':'mid1-native-browser',nodes.D,b],[reference?'iroh-browser-native':'mid1-browser-native',b,nodes.D],[reference?'iroh-browser-browser':'mid1-browser-browser',a,b],[reference?'iroh-browser-browser-reverse':'mid1-browser-browser-reverse',b,a]];
  let failures=0,interactionFailures=0,cleanupFailures=0;
  const runCase=async(label,sender,receiver,options,caseFile=file)=>{
    try {const result=await transfer(label,sender,receiver,caseFile,nodes,options);failures+=result.collectionFailures;interactionFailures+=result.interactionFailures;cleanupFailures+=result.cleanupFailures;}
    catch(error){failures++;emit({event:'case_failure',label,error:String(error),fixture_failure:!!relayFixture&&(relayFixture.proc.exitCode!==null||relayFixture.proc.signalCode!==null)});}
  };
  for(const [label,sender,receiver] of matrix) {
    if(cases&&!cases.includes(label))continue;
    await runCase(label,sender,receiver);
  }
  if(cases?.includes('slow-reader'))await runCase('slow-reader',nodes.D,b,{pause:true,other:nodes.E});
  if(cases?.includes('slow-reader-same-source'))await runCase('slow-reader-same-source',a,b,{
    pause:true,other:nodes.D,healthyBulk:{receiver:nodes.D,file:fileFixture(fileBytes,43)},
  });
  if(cases?.includes('shared-exit'))await Promise.all([
    runCase('mid1-shared-exit-browser-native',a,nodes.D),
    runCase('mid1-shared-exit-native-native',nodes.E,nodes.D),
  ]);
  if(cases?.includes('relay-local-shared-exit')) {
    assert(!reference&&!diagnosticMode,'shared member exit requires normal MID1 operation');
    const d=nodes.D;
    emit({event:'relay_local_idle',time_origin_ms:performance.timeOrigin,pong:await c.ping(d)});
    await b.ping(d);
    let firstForwardedByte;
    const warm=new Promise(resolve=>{firstForwardedByte=resolve;});
    const forwarding=runCase('mid1-relay-local-forwarded-file',b,d,{
      interact:false,onFirstProgress:firstForwardedByte,
    },fileFixture(fileBytes,43));
    assert(await Promise.race([warm.then(()=>true),forwarding.then(()=>false)]),
      'forwarded file must begin before starting the relay node’s local load');
    await Promise.all([
      runCase('outer-relay-local-file',c,d,{observeTerminal:true}),
      forwarding,
    ]);
  }
  if(cases?.includes('ping-authorization')) {
    const stranger=start(clientBinary,['create',join(temp,'stranger'),config],'unrelated network');
    const strangerReady=await stranger.ready();
    await assert.rejects(a.ping({id:strangerReady.address.id}),/identity or admission rejected/);
    await stranger.run('stop');
    assert.equal((await a.ping(nodes.E)).reply,'PONG');
    const proposal=await cCli.run('genesis_propose',{action:'remove-member',target:nodes.E.id});
    await cCli.run('device_execute',{operation:proposal.operation.id});
    await a.sync(c);
    await assert.rejects(a.ping(nodes.E),/identity or admission rejected/);
    emit({event:'ping_authorization',unrelated_network_rejected:true,current_member_ping_succeeded:true,removed_member_rejected:true});
  }
  if(process.env.MIOPUNCH_TRACE_STREAM_FLOW||process.env.MIO_PERF_RELAY_COUNTS)try{emit({event:'relay_queue_counts',...(await cCli.run('test_member_relay_counts'))});}catch(error){emit({event:'relay_queue_counts_error',error:String(error)});}
  emit({event:'proxy_stats',proxies:proxies.map(p=>p.stats)});
  emit({event:'run_result',collection_failures:failures,interaction_failures:interactionFailures,cleanup_failures:cleanupFailures,thresholds_evaluated:false});
  process.exitCode=failures||interactionFailures||cleanupFailures?1:0;
} finally {
  cleaningUp=true;
  const browsers=[...browserContexts];
  const browserCleanup=await Promise.allSettled(browsers.map(([,context])=>context.close()));
  const retainedProfiles=[];
  for(const [index,result] of browserCleanup.entries()) {
    if(result.status==='fulfilled')continue;
    const [name]=browsers[index];
    retainedProfiles.push(name);
    emit({event:'cleanup_error',browser:name,error:String(result.reason)});
    process.exitCode=1;
  }
  server.close();
  for(const {proxy,sockets} of proxies){for(const s of sockets)s.destroy();proxy.close();}
  await Promise.all(nativeClients.map(async cli=>{
    if(cli.proc.exitCode===null)try{await cli.run('stop');}catch(error){emit({event:'cleanup_error',error:String(error)});process.exitCode=1;}
  }));
  for(const proc of processes)if(proc.exitCode===null)proc.kill('SIGINT');
  if(!retainedProfiles.length)rmSync(temp,{recursive:true,force:true});
  if(browsers.length)emit({event:'browser_cleanup',retained_profiles:retainedProfiles,temporary_directory_removed:!existsSync(temp)});
}
