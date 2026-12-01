import test from 'node:test';
import assert from 'node:assert/strict';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { createServer } from 'node:http';
import { mkdtempSync,writeFileSync,rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { resolve,join } from 'node:path';
const binary=process.env.DEEPSEARCH_BIN || resolve(import.meta.dirname,'../../target/x86_64-unknown-linux-gnu/debug/deepsearch');
async function fixture(fn){
 const requests=[];const server=createServer((req,res)=>{let text='';req.on('data',d=>text+=d);req.on('end',()=>{requests.push({path:req.url,auth:req.headers.authorization,body:text?JSON.parse(text):null});res.setHeader('Content-Type','application/json');if(req.headers.authorization!=='Bearer fixture-token'){res.writeHead(401);res.end('{"error":"unauthorized"}');return;}const data=req.url==='/health'?{providers:[],runtime:{language:'rust'}}:req.url==='/research/start'?{job_id:'job',status:'queued'}:req.url==='/research/result'?{job_id:'job',status:'done',available:true,report:'Evidence',citations:[]}:{status:'ok',results:[],providers:[],path:req.url};res.end(JSON.stringify(data));});});
 await new Promise(r=>server.listen(0,'127.0.0.1',r));const dir=mkdtempSync(join(tmpdir(),'deepsearch-rust-mcp-'));writeFileSync(join(dir,'token'),'fixture-token\n');writeFileSync(join(dir,'engine-host'),`http://127.0.0.1:${server.address().port}`);const client=new Client({name:'rust-protocol-test',version:'1'});
 try{await client.connect(new StdioClientTransport({command:binary,args:['mcp','--config-dir',dir],stderr:'pipe'}));await fn(client,requests);}finally{await client.close();await new Promise(r=>server.close(r));rmSync(dir,{recursive:true,force:true});}
}
test('Rust stdio initializes and exposes exactly the seven tools',async()=>fixture(async(c)=>{const r=await c.listTools();assert.deepEqual(r.tools.map(t=>t.name),['search','fetch','health','research_start','research_status','research_result','research_cancel']);assert.equal(c.getServerVersion().version,'2.0.0');}));
test('Rust MCP forwards all operations and authenticates every HTTP request',async()=>fixture(async(c,requests)=>{
 const cases=[['search',{query:'sqlite',limit:50},'/search'],['fetch',{url:'https://example.com',max_chars:1000},'/fetch'],['health',{},'/health'],['research_start',{question:'Question',max_minutes:2,notify:false},'/research/start'],['research_status',{job_id:'job'},'/research/status'],['research_result',{job_id:'job'},'/research/result'],['research_cancel',{job_id:'job'},'/research/cancel']];
 for(const[name,args,path]of cases){const r=await c.callTool({name,arguments:args});assert.equal(r.isError,false);assert.equal(requests.at(-1).path,path);assert.equal(requests.at(-1).auth,'Bearer fixture-token');assert.deepEqual(requests.at(-1).body,name==='health'?null:args);assert.ok(r.structuredContent);}
}));
test('Rust MCP rejects invalid tool arguments without HTTP',async()=>fixture(async(c,requests)=>{for(const[name,args]of [['search',{query:' '}],['search',{query:'q',limit:51}],['fetch',{url:'file:///etc/passwd'}],['research_start',{question:'q',max_minutes:21}],['research_cancel',{job_id:''}]]){const r=await c.callTool({name,arguments:args});assert.equal(r.isError,true);}assert.equal(requests.length,0);}));
test('Rust MCP accepts concurrent independent calls without losing response IDs',async()=>fixture(async(c,requests)=>{const responses=await Promise.all(Array.from({length:8},(_,i)=>c.callTool({name:'search',arguments:{query:`query-${i}`}})));assert.equal(responses.length,8);assert.equal(requests.length,8);assert.ok(responses.every(r=>r.structuredContent.status==='ok'));}));
test('Rust MCP cancellation cannot cut a partially written stdout frame',{timeout:15000},async()=>{
 const {spawn}=await import('node:child_process');
 let respond;const gotRequest=new Promise(r=>respond=r);
 const server=createServer((req,res)=>{req.resume();req.on('end',()=>{res.setHeader('Content-Type','application/json');res.end(JSON.stringify({status:'done',available:true,report:'e'.repeat(1024*1024)}));respond();});});
 await new Promise(r=>server.listen(0,'127.0.0.1',r));
 const dir=mkdtempSync(join(tmpdir(),'deepsearch-framing-'));writeFileSync(join(dir,'token'),'test');writeFileSync(join(dir,'engine-host'),`http://127.0.0.1:${server.address().port}`);
 const child=spawn(binary,['mcp','--config-dir',dir],{stdio:['pipe','pipe','pipe']});
 child.stdout.pause();let stderr='';child.stderr.on('data',b=>stderr+=b);
 const send=v=>child.stdin.write(JSON.stringify(v)+'\n');
 try{
  send({jsonrpc:'2.0',id:1,method:'initialize',params:{protocolVersion:'2025-06-18',capabilities:{},clientInfo:{name:'framing-test',version:'1'}}});
  send({jsonrpc:'2.0',id:2,method:'tools/call',params:{name:'research_result',arguments:{job_id:'large'}}});
  await gotRequest;await new Promise(r=>setTimeout(r,500));
  send({jsonrpc:'2.0',method:'notifications/cancelled',params:{requestId:2}});send({jsonrpc:'2.0',id:3,method:'ping'});
  const frames=[];let buffer='';await new Promise((resolve,reject)=>{const timer=setTimeout(()=>reject(Error('No complete ping frame: '+stderr)),8000);child.stdout.on('data',b=>{buffer+=b;let i;while((i=buffer.indexOf('\n'))>=0){const line=buffer.slice(0,i);buffer=buffer.slice(i+1);try{const v=JSON.parse(line);frames.push(v);if(v.id===3){clearTimeout(timer);resolve();}}catch(e){clearTimeout(timer);reject(e);}}});child.stdout.resume();});
  assert.ok(frames.some(f=>f.id===1));assert.ok(frames.some(f=>f.id===3));
  const large=frames.find(f=>f.id===2);if(large)assert.equal(large.result.structuredContent.report.length,1024*1024);
 }finally{child.kill('SIGKILL');await new Promise(r=>child.once('close',r));await new Promise(r=>server.close(r));rmSync(dir,{recursive:true,force:true});}
});
