import os, socket, threading, sys, time, json, struct, signal, tempfile
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__))); from hello_lib import parse_hello
PORT=int(sys.argv[1]); OUT=sys.argv[2]; DUR=int(sys.argv[3]); res=[]; lock=threading.RLock()
UMASK=os.umask(0); os.umask(UMASK)
# Moved into place whole. A write that a stop cuts short keeps .tmp, since the fixture builder reads each *.json.
# mkstemp makes the file 0600, and another user can read a capture, as the router capture reads a baseline.
def dump(*_):
    with lock:
        fd,tmp=tempfile.mkstemp(suffix='.tmp',dir=os.path.dirname(OUT)); os.fchmod(fd,0o666&~UMASK)
        with os.fdopen(fd,'w') as f: json.dump(res,f,indent=1)
        os.replace(tmp,OUT)
signal.signal(signal.SIGTERM, lambda *a:(dump(),sys.exit(0)))
def handle(c):
    try:
        c.settimeout(10); buf=b''
        while b'\r\n\r\n' not in buf:
            d=c.recv(4096)
            if not d: break
            buf+=d
        head=buf.split(b'\r\n\r\n',1)[0].decode('latin1'); line=head.split('\r\n')[0]
        if not line.startswith('CONNECT'):
            with lock: res.append({'kind':'plain','head':head[:800]}); dump()
            return
        target=line.split()[1]; c.sendall(b'HTTP/1.1 200 Connection established\r\n\r\n')
        tb=buf.split(b'\r\n\r\n',1)[1]
        while len(tb)<5:
            d=c.recv(4096)
            if not d: break
            tb+=d
        need=5+struct.unpack('!H',tb[3:5])[0]
        while len(tb)<need:
            d=c.recv(4096)
            if not d: break
            tb+=d
        h=parse_hello(tb); h['target']=target; h['proxy_head']=head.split('\r\n')[1:]; h['t']=round(time.time(),2)
        with lock: res.append(h); dump()
    except Exception as e:
        with lock: res.append({'error':str(e)}); dump()
    finally: c.close()
s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind(('127.0.0.1',PORT)); s.listen(16); s.settimeout(1); end=time.time()+DUR
while time.time()<end:
    try: c,_=s.accept(); threading.Thread(target=handle,args=(c,),daemon=True).start()
    except socket.timeout: pass
dump()
