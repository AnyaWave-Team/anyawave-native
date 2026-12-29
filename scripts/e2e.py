#!/usr/bin/env python3
"""End-to-end API check. Run from the repo root after `cargo build -p aw-server`.
Needs: ffmpeg and `pip install websockets`."""
import asyncio, base64, io, json, os, subprocess, sys, tempfile, time, urllib.error, urllib.parse, urllib.request
import websockets

B='http://127.0.0.1:2399'; PW='test-password-123456789'; MP3='http://127.0.0.1:8765/a.mp3'

def call(m,p,body=None,auth=PW):
    r=urllib.request.Request(B+p,method=m,data=None if body is None else json.dumps(body).encode(),
        headers={'Content-Type':'application/json',**({} if auth is None else {'Authorization':auth})})
    try:
        with urllib.request.urlopen(r,timeout=20) as x: t=x.read().decode(); s=x.status
    except urllib.error.HTTPError as e: t=e.read().decode(); s=e.code
    try: t=json.loads(t)
    except ValueError: pass
    return s,t

def check(name,ok,detail=''):
    print(('ok   ' if ok else 'FAIL ')+name)
    if not ok: sys.exit(f'{name}: {detail}')

DOCS='QAAAjQIAJVJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXAADlJpY2tBc3RsZXlWRVZPAAAAAAADPCAAC2RRdzR3OVdnWGNRAAEAK2h0dHBzOi8vd3d3LnlvdXR1YmUuY29tL3dhdGNoP3Y9ZFF3NHc5V2dYY1EAB3lvdXR1YmUAAAAAAAAAAA=='

def read_track(encoded):
    """independent reader of the lavaplayer format (DefaultAudioPlayerManager.decodeTrack)"""
    d=io.BytesIO(base64.b64decode(encoded)); num=lambda n:int.from_bytes(d.read(n),'big'); text=lambda:d.read(num(2)).decode()
    head=num(4); assert head>>30==1 and head&0x3fffffff==len(d.getvalue())-4
    v=num(1); t={'title':text(),'author':text(),'length':num(8),'identifier':text(),'isStream':bool(num(1))}
    t['uri']=text() if num(1) else None
    if v>=3:
        t['artworkUrl']=text() if num(1) else None; t['isrc']=text() if num(1) else None
    t['sourceName']=text(); t['position']=num(8); assert d.read()==b''
    return t

async def conn(extra={}):
    w=await websockets.connect('ws://127.0.0.1:2399/v4/websocket',
        additional_headers={'Authorization':PW,'User-Id':'1','Client-Name':'e2e/1',**extra})
    return w,json.loads(await w.recv())

async def event(w):
    while True:
        m=json.loads(await asyncio.wait_for(w.recv(),5))
        if m['op']=='event': return m

async def main():
    s,i=call('GET','/v4/info'); check('info',s==200 and i['version']['semver']=='4.2.2',i)
    s,l=call('GET','/v4/loadtracks?identifier='+MP3); check('load',l['loadType']=='track',l); enc=l['data']['encoded']
    s,l2=call('GET','/v4/loadtracks?identifier='+MP3); check('load cached',l2==l,l2)
    s,b=call('POST','/v4/loadtracks',[MP3,'nothing']); check('batch',[x['loadType'] for x in b]==['track','empty'],b)
    t=read_track(enc); check('encoded is the Lavalink format',all(t[k]==l['data']['info'][k] for k in t),(t,l['data']['info']))
    s,x=call('POST','/v4/decodetracks',[DOCS]); check('decodes a Lavalink-made track',s==200 and x[0]['info']['identifier']=='dQw4w9WgXcQ',(s,x))
    old=base64.b64encode(json.dumps(l['data']['info']).encode()).decode()
    s,x=call('POST','/v4/decodetracks',[old]); check('old encoded strings still work',s==200 and x[0]['encoded']==enc,(s,x))
    s,d=call('POST','/v4/decodetracks',[enc,enc]); check('decodetracks',s==200 and len(d)==2,d)
    s,e=call('POST','/v4/decodetracks',['zzz']); check('error format',s==400 and e['path']=='/v4/decodetracks',e)
    s,_=call('GET','/v4/routeplanner/status'); check('routeplanner',s==204,s)
    w,r=await conn(); sid=r['sessionId']; check('ready',r['resumed'] is False,r)
    P=f'/v4/sessions/{sid}/players/5'
    s,x=call('PATCH',f'/v4/sessions/{sid}',{'resuming':True,'timeout':3}); check('resuming on',x['resuming'] is True,x)
    s,p=call('PATCH',P,{'track':{'encoded':enc,'userData':{'a':1}},'volume':80}); check('play',s==200 and p['volume']==80,p)
    s,p=call('PATCH',P,{'track':{'userData':{'a':2}}}); check('userData only',p['track']['userData']=={'a':2},p)
    s,_=call('PATCH',P,{'track':{'encoded':enc,'identifier':'x'}}); check('encoded+identifier rejected',s==400,s)
    s,_=call('PATCH',P,{'volume':5000}); check('volume rejected',s==400,s)
    m=await event(w); check('TrackStartEvent',m['type']=='TrackStartEvent',m)
    await w.close(); await asyncio.sleep(.5)
    check('player kept while away',call('GET',P)[0]==200)
    call('PATCH',P,{'track':{'encoded':None}})
    w,r=await conn({'Session-Id':sid}); check('resumed',r['resumed'] is True,r)
    m=await event(w); check('queued event delivered',m.get('reason')=='stopped',m)
    Q=P+'/queue'
    s,q=call('POST',Q,{'identifiers':[MP3,MP3,MP3]}); check('queue add starts playing',s==200 and len(q['tracks'])==2,q)
    s,q=call('PATCH',Q,{'repeat':'queue'}); check('repeat mode',q['repeat']=='queue' and len(q['tracks'])==2,q)
    s,q=call('POST',Q+'/shuffle'); check('shuffle',s==200 and len(q['tracks'])==2,q)
    s,q=call('POST',Q+'/move',{'from':0,'to':1}); check('move',s==200,q)
    s,q=call('POST',Q+'/skip'); check('skip recycles',s==200 and len(q['tracks'])==2,q)
    s,q=call('POST',Q+'/previous'); check('previous',s==200 and len(q['tracks'])==2,q)
    s,q=call('DELETE',Q+'/0'); check('remove',len(q['tracks'])==1,q)
    s,q=call('DELETE',Q); check('clear',q['tracks']==[],q)
    s,_=call('POST',Q+'/move',{'from':5,'to':0}); check('bad move',s==400,s)
    await w.close(); await asyncio.sleep(4.5)
    check('session expires',call('GET',P)[0]==404)
    s,t=call('GET','/metrics'); check('metrics',s==200 and 'anyawave_load_cache_hits_total' in t,t)
    check('metrics needs password',call('GET','/metrics',auth='')[0]==401)
    w,r=await conn(); P=f"/v4/sessions/{r['sessionId']}/players/6"
    s,p=call('PATCH',P,{'track':{'identifier':MP3,'userData':{'b':1}}})
    check('play by identifier is loaded first',s==200 and p['track']['userData']=={'b':1} and p['track']['encoded']==enc,p)
    s,p=call('PATCH',P,{'track':{'identifier':'nothing'}}); check('unknown identifier rejected',s==400,(s,p))
    check('unknown identifier keeps the track',call('GET',P)[1]['track']['encoded']==enc)
    for name,bad in [('volume as text',{'volume':'50'}),('paused as text',{'paused':'yes'}),('position as text',{'position':'10'}),
                     ('filters as list',{'filters':[1]}),('track as text',{'track':'abc'}),('body as list',[1]),('half a voice update',{'voice':{'token':'x'}})]:
        s,x=call('PATCH',P,bad); check('rejects '+name,s==400,(s,x))
    s,x=call('PATCH',P,{'volume':50.6,'paused':None,'position':None}); check('decimal volume is rounded, null means unchanged',s==200 and x['volume']==51,(s,x))
    S=P.rsplit('/players',1)[0]
    s,x=call('PATCH',S,{'resuming':'true'}); check('rejects resuming as text',s==400,(s,x))
    check('queue mode needs the password first',call('PATCH',P+'/queue',{},auth=None)[0]==401)
    check('queue item needs the password first',call('DELETE',P+'/queue/abc',auth=None)[0]==401)
    s,x=call('POST','/v4/sessions/nope/players/1/queue',{'identifiers':['nothing']}); check('queue add: unknown session is 404',s==404,(s,x))
    await w.close()
    probe='/debug/probe?secs=1&url='+MP3
    check('debug endpoints are off by default',call('GET',probe)[0]==404)
    check('antutu is off by default',call('GET','/antutu/status')[0]==404)
    s,h=call('GET','/hifi/stream',auth=PW); check('hifi accepts the Authorization header',s==400,(s,h))
    s,h=call('GET','/hifi/stream?key='+PW,auth=None); check('hifi does not take the password in the URL',s==403,(s,h))
    check('hifi tiers need the password',call('GET','/hifi/tiers',auth=None)[0]==401)
    check('hifi tiers with the password',call('GET','/hifi/tiers')[0]==200)
    check('hifi link needs the password',call('GET','/hifi/link?url='+MP3,auth=None)[0]==401)
    check('hifi link needs a url and a known tier',[call('GET','/hifi/link'+q)[0] for q in ('','?url=x&tier=best')]==[400,400])
    s,h=call('GET','/hifi/link?tier=high&url='+urllib.parse.quote(MP3,safe='')); check('hifi link is made without the password',s==200 and PW not in h['path'],(s,h))
    with urllib.request.urlopen(B+h['path'],timeout=20) as x: sound=x.read()
    check('hifi link plays without the password',x.headers['Content-Type'].startswith('audio/') and len(sound)>10000,(dict(x.headers),len(sound)))
    for _ in range(8): s,_=call('GET',h['path'].replace('tier=high','tier=studio'),auth=None)
    check('a changed hifi link is refused, and does not lock the address',s==403 and call('GET','/v4/info')[0]==200,s)
    check('hifi needs a password',call('GET','/hifi/stream?url=x',auth=None)[0]==401)
    for _ in range(20): s,_=call('GET','/v4/info',auth='wrong')
    check('brute force locked',s==429,s)

d=tempfile.mkdtemp()
subprocess.run(['ffmpeg','-loglevel','error','-y','-f','lavfi','-i','sine=frequency=440:duration=5',d+'/a.mp3'],check=True)
files=subprocess.Popen([sys.executable,'-m','http.server','8765','-d',d],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
env={**os.environ,'PORT':'2399','AW_PASSWORD':PW,'AW_ALLOW_PRIVATE':'1','AW_AUTH_MAX_FAILS':'20'}   # the checks above send no password more than 5 times
server=subprocess.Popen([os.environ.get('AW_BIN','target/debug/aw-server')],env=env)
try:
    time.sleep(1.5); asyncio.run(main())
finally:
    server.terminate(); files.terminate()
