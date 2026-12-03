# Records every HTTP/1.1 request sent to it like http_raw.py and answers the first POST /v1/messages with a canned
# streamed tool_use answer for Read on the file named on the command line, so the client runs the tool and its
# pre-turn token count reaches the wire; every other request is answered a canned 400. Never connects anywhere.
# Usage: count_receiver.py <port> <output-dir> <seconds> <file-path> [<tool-name> <tool-input-json>]
# With the pair, as scripts/capture-feature-hellos.sh starts it, the tool_use calls that tool with that input in place
# of Read.
import json, os, signal, socket, sys, tempfile, threading, time
PORT=int(sys.argv[1]); OUT=sys.argv[2]; DUR=int(sys.argv[3]); FILE=sys.argv[4]; reqs=[]; lock=threading.RLock(); answered=[False]
TOOL,INPUT=(sys.argv[5],sys.argv[6]) if len(sys.argv)>=7 else ('Read',json.dumps({"file_path":FILE}))
UMASK=os.umask(0); os.umask(UMASK)
os.makedirs(OUT,exist_ok=True)
# Moved into place whole. A write that a stop cuts short keeps .tmp, since the fixture builder reads each *.json.
# mkstemp makes the file 0600, and another user can read a capture, as the router capture reads a baseline.
def dump(*_):
    with lock:
        fd,tmp=tempfile.mkstemp(suffix='.tmp',dir=OUT); os.fchmod(fd,0o666&~UMASK)
        with os.fdopen(fd,'w') as f: json.dump(reqs,f,indent=1)
        os.replace(tmp,os.path.join(OUT,'clean_modes.json'))
signal.signal(signal.SIGTERM, lambda *a:(dump(),sys.exit(0)))
def sse(events):
    return ''.join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()
def tool_use_answer():
    return sse([
        {"type":"message_start","message":{"id":"msg_capture_0001","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":None,"stop_sequence":None,"usage":{"input_tokens":10,"output_tokens":1}}},
        {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_capture_0001","name":TOOL,"input":{}}},
        {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":INPUT}},
        {"type":"content_block_stop","index":0},
        {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":None},"usage":{"output_tokens":20}},
        {"type":"message_stop"},
    ])
def handle(c):
    try:
        c.settimeout(8); buf=b''
        while b'\r\n\r\n' not in buf:
            d=c.recv(65536)
            if not d: break
            buf+=d
        head,_,rest=buf.partition(b'\r\n\r\n'); lines=head.split(b'\r\n'); clen=0
        for ln in lines[1:]:
            k,_,v=ln.partition(b':')
            if k.strip().lower()==b'content-length': clen=int(v.strip())
        while len(rest)<clen:
            d=c.recv(65536)
            if not d: break
            rest+=d
        line=lines[0].decode()
        with lock:
            open(os.path.join(OUT,'clean_body_%d.json'%len(reqs)),'wb').write(rest)
            reqs.append({'t':round(time.time(),2),'request_line':line,'headers':[l.decode() for l in lines[1:]],'body':rest.decode('utf8','replace')})
            dump()
            parts=line.split(' ')
            first=len(parts)>1 and parts[0]=='POST' and parts[1].split('?')[0]=='/v1/messages' and not answered[0]
            if first: answered[0]=True
        if first:
            body=tool_use_answer()
            c.sendall(b'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: '+str(len(body)).encode()+b'\r\nConnection: close\r\n\r\n'+body)
        else:
            body=b'{"type":"error","error":{"type":"invalid_request_error","message":"capture"}}'
            c.sendall(b'HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: '+str(len(body)).encode()+b'\r\nConnection: close\r\n\r\n'+body)
    finally: c.close()
s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind(('127.0.0.1',PORT)); s.listen(16); s.settimeout(1); end=time.time()+DUR
while time.time()<end:
    try: c,_=s.accept(); threading.Thread(target=handle,args=(c,),daemon=True).start()
    except socket.timeout: pass
dump()
