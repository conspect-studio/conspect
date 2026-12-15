import { expect, it, vi } from 'vitest';
import { inspect } from './api';

const post = vi.hoisted(() => vi.fn());
vi.mock('../api/client', () => ({ createApiClient: () => ({ POST: post }) }));
const jpeg = new Uint8Array([255, 216, 1, 255, 217]);
const metadata = {source:'cam',epoch:'e',pts_ns:'12',utc_ms:5,token:'t',id:null,record:{scene:{},summary:'test',objects:[],text:[],relations:[],events:[],classification:null}};
function record(data: Uint8Array): Uint8Array {
  const bytes = new Uint8Array(data.length+4);
  new DataView(bytes.buffer).setUint32(0,data.length);
  bytes.set(data,4);
  return bytes;
}
function stream(): ReadableStreamDefaultController<Uint8Array> {
  let writer!: ReadableStreamDefaultController<Uint8Array>;
  const data = new ReadableStream<Uint8Array>({start(controller){writer=controller;}});
  const response = new Response(data, {headers:{'content-type':'application/vnd.conspect.inspection.v1'}});
  post.mockResolvedValueOnce({data,response});
  return writer;
}
function run(onFrame = vi.fn()) {
  return inspect('cam',[],false,new AbortController().signal,false,'en',onFrame);
}
it('shows the exact frame before metadata and accepts fragmented and coalesced chunks', async () => {
  const writer=stream(); const show=vi.fn(); const result=run(show);
  for(const byte of record(jpeg)) writer.enqueue(Uint8Array.of(byte));
  await vi.waitFor(()=>{expect(show).toHaveBeenCalledTimes(1);});
  writer.enqueue(record(new TextEncoder().encode(JSON.stringify(metadata))));writer.close();
  const frame=await result;
  expect(frame.jpeg).toBe(show.mock.calls[0]?.[0]);
  expect(frame.jpeg).toBeInstanceOf(Blob);
  expect(frame.record.summary).toBe('test');
  expect(post).toHaveBeenCalledTimes(1);
});
it.each([new Uint8Array([0,0,0]),new Uint8Array([0,64,0,1]),record(jpeg),new Uint8Array([...record(jpeg),...record(new TextEncoder().encode(JSON.stringify(metadata))),0])])('rejects incomplete, oversized or trailing bytes',async bytes=>{
  const writer=stream();writer.enqueue(bytes);writer.close();await expect(run()).rejects.toThrow();
});
it('propagates a late worker failure without replay', async()=>{
  const writer=stream();writer.enqueue(new Uint8Array([...record(jpeg),...record(new TextEncoder().encode('{"status":429}'))]));writer.close();
  await expect(run()).rejects.toMatchObject({status:429});
});
it('accepts an older JSON server without a second POST',async()=>{
  const text=JSON.stringify({...metadata,jpeg:'YQ=='});
  const response=new Response(text,{headers:{'content-type':'application/json'}});
  post.mockResolvedValueOnce({response,data:response.body});
  await expect(run()).resolves.toMatchObject({jpeg:'YQ=='});
});
